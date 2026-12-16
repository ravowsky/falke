use egui::{
    Align2, Color32, Context as eguiContext, CursorIcon, DragValue, FontId, Id, LayerId, Order,
    Pos2, Rect, Sense, Shape, Stroke, TopBottomPanel, Vec2,
};
use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU8, Ordering},
    },
    time::Instant,
};

use crate::{
    bone_camera::{self, BoneCamera},
    camera::{CameraPath, CameraPose, Keyframe, OrbitCamera, fov_approx_eq},
    capture,
    falke::version_string,
    game, look,
    math::Vec3,
    replay::{LoadedReplay, ReplayState},
    video,
};

pub static UI_SYSTEM: OnceLock<Mutex<UiSystem>> = OnceLock::new();

/// Narrowest the zoom window may get, in seconds.
const MIN_VISIBLE_DURATION: f32 = 0.5;

/// Fov for a pose built before the game has told us what the camera uses.
const DEFAULT_FOV: f32 = 90.0;

/// A selected keyframe the camera has since moved off.
const STALE_KEY_COLOR: Color32 = Color32::from_rgb(255, 95, 95);

/// How close two keyframe times have to be to count as the same time.
const KEYFRAME_EPSILON: f32 = 1e-3;

/// How far a new keyframe steps on when the playhead's time is taken.
const KEYFRAME_SPACING: f32 = 1.0;

/// How far ahead of the camera the orbit pivot lands when orbit mode starts.
const DEFAULT_ORBIT_DISTANCE: f32 = 300.0;

/// Radians of orbit per pixel dragged.
const ORBIT_ROTATE_SPEED: f32 = 0.005;

/// Target movement per pixel dragged, as a fraction of the orbit distance, so
/// panning feels the same close up and far away.
const ORBIT_PAN_SPEED: f32 = 0.002;

/// Zoom per point of wheel scroll, one notch is roughly 50 points.
const ORBIT_ZOOM_SPEED: f32 = 0.002;

/// Owns the camera path and timeline viewport state.
pub struct Timeline {
    pub path: CameraPath,
    /// The keyframe the playhead is on.
    pub selected_index: Option<usize>,
    pub dragging_index: Option<usize>,
    pub total_duration: f32,
    pub visible_duration: f32,
    pub scroll_offset: f32,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            path: CameraPath::new(),
            selected_index: None,
            dragging_index: None,
            total_duration: 90.0,
            visible_duration: 30.0,
            scroll_offset: 0.0,
        }
    }
}

impl Timeline {
    /// Add a keyframe.
    pub fn add_keyframe(&mut self, kf: Keyframe) {
        self.path.push(kf);
    }

    /// The keyframe the playhead is on, if it is on one.
    pub fn key_at(&self, time: f32) -> Option<usize> {
        self.path
            .frames()
            .iter()
            .position(|f| (f.time - time).abs() < KEYFRAME_EPSILON)
    }

    /// The time of the nearest keyframe before `time`.
    pub fn time_before(&self, time: f32) -> Option<f32> {
        self.path
            .frames()
            .iter()
            .rev()
            .map(|f| f.time)
            .find(|t| *t < time - KEYFRAME_EPSILON)
    }

    /// The time of the nearest keyframe after `time`.
    pub fn time_after(&self, time: f32) -> Option<f32> {
        self.path
            .frames()
            .iter()
            .map(|f| f.time)
            .find(|t| *t > time + KEYFRAME_EPSILON)
    }

    /// Where a new keyframe goes when the playhead is at `time`.
    pub fn free_time_at(&self, time: f32) -> f32 {
        let mut t = time;
        while self
            .path
            .frames()
            .iter()
            .any(|f| (f.time - t).abs() < KEYFRAME_EPSILON)
        {
            t += KEYFRAME_SPACING;
        }
        t
    }

    /// Delete the keyframe the playhead is on.
    pub fn delete_selected(&mut self) {
        if let Some(i) = self.selected_index.take() {
            self.path.remove(i);
        }
    }

    /// Re-sort the path. Nothing to preserve across it: selection is derived
    /// from the playhead, not from an index into this list.
    pub fn sort(&mut self) {
        self.path.sort();
    }

    /// Back to a pristine timeline: no path, default length and zoom.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// How much of the timeline is on screen, as a percentage: 100% is all of
    /// it, 50% is half, and smaller means zoomed further in.
    pub fn zoom_percent(&self) -> f32 {
        if self.total_duration > 0.0 {
            (self.visible_duration / self.total_duration) * 100.0
        } else {
            100.0
        }
    }

    /// Tightest zoom available — the strip showing `MIN_VISIBLE_DURATION`.
    pub fn min_zoom_percent(&self) -> f32 {
        ((MIN_VISIBLE_DURATION / self.total_duration) * 100.0).min(100.0)
    }

    /// Set the zoom by percentage, holding `anchor` (in seconds) still on screen.
    pub fn set_zoom_percent(&mut self, percent: f32, anchor: f32) {
        let percent = percent.clamp(self.min_zoom_percent(), 100.0);
        self.set_visible_duration(self.total_duration * (percent / 100.0), anchor);
    }

    /// The time at the centre of the current viewport — the natural anchor when
    /// zooming from a control rather than from the strip.
    pub fn viewport_centre(&self) -> f32 {
        self.scroll_offset + self.visible_duration / 2.0
    }

    /// Discard the authored path and re-base the timeline on a newly loaded
    /// replay. Destructive by design: the replay is the content, so keyframes
    /// authored against a different one do not carry over.
    pub fn reset_for_replay(&mut self, duration: f32) {
        self.path.clear();
        self.selected_index = None;
        self.dragging_index = None;
        self.scroll_offset = 0.0;
        self.visible_duration = duration.max(MIN_VISIBLE_DURATION);
        self.set_total_duration(duration);
    }

    /// Set the timeline's length, keeping the zoom window and scroll inside it.
    pub fn set_total_duration(&mut self, duration: f32) {
        self.total_duration = duration.max(MIN_VISIBLE_DURATION);
        self.visible_duration = self
            .visible_duration
            .clamp(MIN_VISIBLE_DURATION, self.total_duration);
        self.clamp_scroll();
    }

    /// Resize the zoom window, holding `anchor` (in seconds) still on screen.
    /// `anchor` is normally the time under the cursor, so zooming keeps the bit
    /// you are pointing at where it is.
    pub fn set_visible_duration(&mut self, visible: f32, anchor: f32) {
        let old = self.visible_duration;
        let new = visible.clamp(MIN_VISIBLE_DURATION, self.total_duration);
        if (new - old).abs() < f32::EPSILON {
            return;
        }
        // Fraction of the way across the viewport the anchor sits at.
        let frac = if old > 0.0 {
            ((anchor - self.scroll_offset) / old).clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.visible_duration = new;
        self.scroll_offset = anchor - frac * new;
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let max = (self.total_duration - self.visible_duration).max(0.0);
        self.scroll_offset = self.scroll_offset.clamp(0.0, max);
    }

    /// Scroll the viewport so `time` is visible (centred if outside).
    pub fn scroll_to(&mut self, time: f32) {
        let visible_start = self.scroll_offset;
        let visible_end = visible_start + self.visible_duration;
        if time < visible_start || time > visible_end {
            let max = (self.total_duration - self.visible_duration).max(0.0);
            self.scroll_offset = (time - self.visible_duration / 2.0).clamp(0.0, max);
        }
    }

    pub fn format_time_label(&self, seconds: f32, show_decimals: bool) -> String {
        if seconds < 0.0 {
            return "0s".to_string();
        }
        let minutes = (seconds / 60.0).floor() as u32;
        let remaining_seconds = seconds % 60.0;
        if minutes > 0 {
            if show_decimals {
                format!("{}m{:05.2}s", minutes, remaining_seconds)
            } else {
                format!("{}m{:02.0}s", minutes, remaining_seconds.floor())
            }
        } else if show_decimals {
            format!("{:.2}s", remaining_seconds)
        } else {
            format!("{}s", remaining_seconds.floor())
        }
    }
}

// PlaybackController

/// Owns playback time, play/pause state, and playback mode.
pub struct PlaybackController {
    pub time: f32,
    pub playing: bool,
    pub mode_active: bool,
    pub speed: f32,
    pub last_update: Option<Instant>,
}

impl Default for PlaybackController {
    fn default() -> Self {
        Self {
            time: 0.0,
            playing: false,
            mode_active: false,
            speed: 1.0,
            last_update: None,
        }
    }
}

impl PlaybackController {
    /// Advance `time` by wall-clock delta scaled by `speed` if currently playing.
    pub fn advance(&mut self) {
        if !self.playing {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_update {
            // TODO: when game timescale hook is implemented, drive this from the game's
            // own delta time instead of wall-clock so playback stays in sync automatically.
            self.time += (now - last).as_secs_f32() * self.speed;
        }
        self.last_update = Some(now);
    }

    /// Toggle play/pause. `end_time` is the total content duration; rewinds to 0
    /// when the playhead is at or past it.
    pub fn toggle(&mut self, end_time: f32) {
        self.playing = !self.playing;
        if self.playing {
            self.last_update = Some(Instant::now());
            self.mode_active = true;
            if self.time >= end_time {
                self.time = 0.0;
            }
        }
    }
}

/// Tracks recording state and drives the capture pipeline in `game`.
pub struct RecordingSession {
    pub active: bool,
    /// The name typed by the user (doubles as the active recording name).
    pub name: String,
    /// The replay buffer: always recording the last `buffer_minutes`, saved with F3.
    pub buffer_on: bool,
    pub buffer_minutes: u32,
}

/// The replay buffer length offered at first, and the longest one allowed.
const DEFAULT_BUFFER_MINUTES: u32 = 5;
const MAX_BUFFER_MINUTES: u32 = 60;
/// How long the "saved" note stays on screen.
const BUFFER_NOTE_SECS: f32 = 4.0;

impl Default for RecordingSession {
    fn default() -> Self {
        Self {
            active: false,
            name: String::new(),
            buffer_on: false,
            buffer_minutes: DEFAULT_BUFFER_MINUTES,
        }
    }
}

impl RecordingSession {
    /// Create the replay file and hand it to the capture pipeline.
    pub fn start(&mut self) -> anyhow::Result<()> {
        use crate::replay::Replay;
        let mut replay = Replay::new(&self.name);
        replay.create_file()?;
        capture::start(replay);
        self.active = true;
        Ok(())
    }

    /// Finish the replay file and stop capturing.
    pub fn stop(&mut self) {
        if let Some(mut replay) = capture::stop() {
            if let Err(e) = replay.finish() {
                log::error!("failed to finish replay: {e}");
            }
        }
        self.active = false;
        self.name.clear();
    }

    /// Turns the replay buffer on or off, or applies a new length while it is on.
    pub fn apply_buffer(&mut self) {
        self.buffer_minutes = self.buffer_minutes.clamp(1, MAX_BUFFER_MINUTES);
        if self.buffer_on {
            capture::buffer_start(self.buffer_minutes);
        } else {
            capture::buffer_stop();
        }
    }

    /// Saves the replay buffer as `<online name>_<local date and time>` (`buffer_...` when
    /// the game has no online name), with the typed-in name in front when there is one.
    pub fn save_buffer(&self) {
        let who = online_name().unwrap_or_else(|| "buffer".to_owned());
        let name = if self.name.is_empty() || self.active {
            format!("{who}_{}", local_timestamp())
        } else {
            format!("{}_{who}_{}", self.name, local_timestamp())
        };
        match capture::buffer_save(&name) {
            Ok(()) => log::debug!("saving replay buffer: {name}"),
            Err(e) => log::error!("failed to save replay buffer: {e}"),
        }
    }
}

/// The player's online name from reTHAWed (rthw.dll exports `RTHW_GetPlayerName`), made safe
/// for a file name. None outside reTHAWed or before a name is set.
fn online_name() -> Option<String> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::core::s;
    let module = unsafe { GetModuleHandleA(s!("rthw.dll")) }.ok()?;
    let func = unsafe { GetProcAddress(module, s!("RTHW_GetPlayerName")) }?;
    let get: unsafe extern "C" fn() -> *const std::ffi::c_char = unsafe { std::mem::transmute(func) };
    let ptr = unsafe { get() };
    if ptr.is_null() {
        return None;
    }
    let raw = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    let name = sanitize_file_name(&raw);
    (!name.is_empty()).then_some(name)
}

/// Keeps letters, digits, `-`, `_`, `.` and spaces (as `_`); drops THAW's `\cN` colour codes.
fn sanitize_file_name(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            // A colour / formatting code: the backslash and the letter + digit after it.
            chars.next();
            if chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                chars.next();
            }
            continue;
        }
        if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c);
        } else if c == ' ' && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches(|c| c == '_' || c == '.').chars().take(32).collect()
}

/// The local date and time as `2026-12-14_18-05-09`, for file names.
fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum CameraMode {
    /// You fly the camera, and the authored keyframe path moves it during
    /// playback. The camera the replay was shot with is ignored.
    #[default]
    Freecam,
    /// Play back through the camera the replay was recorded with. The authored
    /// path is ignored.
    Pov,
    /// Drag to circle a pivot, which may be a fixed point or the replay's
    /// skater. Keys placed here store the orbit rather than a world pose, so a
    /// run of them sweeps round the pivot at a constant radius. Paused, the
    /// mouse owns the camera, playing, the path does.
    Orbit,
    /// Fixed to one of the replayed skater's bones (board cam, head cam). The authored
    /// path is ignored.
    Bone,
}

impl CameraMode {
    const ALL: [CameraMode; 4] = [
        CameraMode::Freecam,
        CameraMode::Pov,
        CameraMode::Orbit,
        CameraMode::Bone,
    ];

    fn label(self) -> &'static str {
        match self {
            CameraMode::Freecam => "Freecam",
            CameraMode::Pov => "POV",
            CameraMode::Orbit => "Orbit",
            CameraMode::Bone => "Bone",
        }
    }

    /// Modes that fly no authored path (and need a replay).
    fn ignores_path(self) -> bool {
        matches!(self, CameraMode::Pov | CameraMode::Bone)
    }
}

/// The skater in a replay frame, as recorded: the root bone.
fn skater_position(frame: Option<&ReplayState>) -> Option<Vec3> {
    let pos = frame?.skaters.first()?.world_pos;
    Some(Vec3::new(pos[0], pos[1], pos[2]))
}

pub struct UiSystem {
    pub is_showing: bool,
    /// Was the panel on screen last frame? Only used to spot the frame it
    /// opens on, so focus can be cleared then.
    pub was_showing: bool,
    /// Orbit mode only: is the camera the rig's or the path's?
    rig_owns_camera: bool,
    /// `playback.time` as `update` last left it, so a playhead that moved from
    /// anywhere else can be recognised as a scrub.
    last_seen_time: f32,
    /// The fov the game had when freecam was entered, held for as long as we
    /// are in it. `Some` means we are in freecam and owe the game its fov back.
    pub entry_fov: Option<f32>,
    pub timeline: Timeline,
    pub playback: PlaybackController,
    pub recording: RecordingSession,
    pub loaded_replay: Option<LoadedReplay>,
    pub load_name: String,
    pub camera_mode: CameraMode,
    pub orbit: OrbitCamera,
    last_logged_frame: usize,
    pub bone_camera: BoneCamera,
    /// The replayed skater's bones as last shown, for picking one on screen.
    shown_bones: Vec<game::Bone>,
    pub capture: video::Settings,
    /// Why the last capture could not start.
    capture_error: Option<String>,
    /// The lens: its view, depth of field, flare and dirt.
    pub look: look::Look,
    /// Where the depth of field last focused (game units).
    last_focus: f32,
    /// Whether ffmpeg was found (checked when the Capture window first opens).
    ffmpeg: Option<bool>,
}

impl Default for UiSystem {
    fn default() -> Self {
        Self {
            is_showing: true,
            was_showing: false,
            rig_owns_camera: true,
            last_seen_time: 0.0,
            entry_fov: None,
            timeline: Timeline::default(),
            playback: PlaybackController::default(),
            recording: RecordingSession::default(),
            loaded_replay: None,
            load_name: String::new(),
            camera_mode: CameraMode::default(),
            orbit: OrbitCamera {
                target: Vec3::ZERO,
                yaw: 0.0,
                pitch: 0.3,
                distance: DEFAULT_ORBIT_DISTANCE,
                aim_height: OrbitCamera::DEFAULT_AIM_HEIGHT,
            },
            last_logged_frame: usize::MAX,
            bone_camera: BoneCamera::default(),
            shown_bones: Vec::new(),
            capture: video::Settings::default(),
            capture_error: None,
            ffmpeg: None,
            look: look::Look::default(),
            last_focus: 300.0,
        }
    }
}

impl UiSystem {
    /// Whether the overlay (F1) is switched on. The Replay window follows this in
    /// any camera mode; the authoring panels additionally need the freecam.
    pub fn is_showing(&self) -> bool {
        self.is_showing
    }

    pub fn toggle_showing(&mut self) {
        self.is_showing = !self.is_showing;
    }

    /// Per-frame update: advance time, apply the interpolated camera pose, and
    /// return the replay frame to draw this tick, if any.
    pub fn update(&mut self) -> Option<ReplayState> {
        // Take the player's fov before anything below can write one.
        if game::in_freecam() && self.entry_fov.is_none() {
            self.entry_fov = game::fov();
        }

        // POV plays back the camera a replay was shot with, so it cannot
        // outlive the replay: unloading one drops the mode with it. So does Bone.
        if self.camera_mode.ignores_path() && self.loaded_replay.is_none() {
            self.camera_mode = CameraMode::Freecam;
        }

        // Where playback mode is not a choice, it is not state either.
        if self.playback_mode_is_implied() {
            self.playback.mode_active = true;
        }

        // A running capture moves playback on by exactly one output frame a drawn frame.
        let capture_plan = video::plan();
        match capture_plan {
            Some(plan) => {
                self.playback.mode_active = true;
                self.playback.playing = false;
                self.playback.last_update = None;
                self.playback.time = plan.time;
                game::set_skater_hidden(plan.hide_skater);
            }
            None => {
                self.playback.advance();
                video::set_view_settings(self.capture.depth_far, self.capture.matte_threshold);
                game::set_skater_hidden(video::view_hides_skater());
            }
        }

        if (self.playback.time - self.last_seen_time).abs() > f32::EPSILON {
            self.rig_owns_camera = false;
        }
        self.last_seen_time = self.playback.time;

        let previously_selected = self.timeline.selected_index;
        self.timeline.selected_index = self.timeline.key_at(self.playback.time);
        if self.timeline.selected_index != previously_selected {
            self.load_selected_orbit();
        }

        let end_time = self.playback_end_time();

        // Replay playback
        let frame = if self.playback.mode_active {
            self.loaded_replay.as_ref().and_then(|r| {
                let t = self.playback.time;
                let frame_idx = r.frame_at(t);
                if frame_idx != self.last_logged_frame {
                    let player_pos = r
                        .frames
                        .get(frame_idx)
                        .and_then(|f| f.skaters.first())
                        .map(|s| {
                            format!(
                                "({:.1},{:.1},{:.1})",
                                s.world_pos[0], s.world_pos[1], s.world_pos[2]
                            )
                        })
                        .unwrap_or_else(|| "?".into());
                    log::debug!(
                        "[playback] frame={}/{} t={:.2}s player={}",
                        frame_idx,
                        r.frames.len(),
                        self.playback.time,
                        player_pos
                    );
                    self.last_logged_frame = frame_idx;
                }
                r.sample_with(t, game::blend_skaters)
            })
        } else {
            self.last_logged_frame = usize::MAX;
            None
        };

        // The game world (traffic, pedestrians, rain, cranes) runs at the playback speed
        // while a replay plays, stands (nearly) still while it is paused in the freecam, and
        // runs at normal speed otherwise.
        let world_speed = if let Some(plan) = capture_plan {
            plan.world_speed
        } else if self.playback.mode_active && self.playback.playing {
            self.playback.speed
        } else if self.playback.mode_active && self.loaded_replay.is_some() && game::in_freecam() {
            0.0
        } else {
            1.0
        };
        game::set_time_scale(world_speed);

        // Camera
        if !capture::is_recording() && game::in_freecam() {
            let skater = skater_position(frame.as_ref());
            let pose: Option<CameraPose> = match self.camera_mode {
                // `frame` is only Some in playback mode, which gates this.
                CameraMode::Pov => frame.as_ref().and_then(|f| f.camera),
                CameraMode::Bone => self.bone_pose(frame.as_ref()),
                CameraMode::Freecam => {
                    if self.playback.mode_active {
                        self.timeline.path.sample(self.playback.time, skater)
                    } else {
                        None
                    }
                }
                // The path runs while it is being played or scrubbed, the rig
                // runs while it is being flown. See `rig_owns_camera`.
                CameraMode::Orbit => {
                    let path_driving = self.playback.mode_active
                        && (self.playback.playing || !self.rig_owns_camera);
                    let from_path = path_driving
                        .then(|| self.timeline.path.sample(self.playback.time, skater))
                        .flatten();

                    match from_path {
                        Some(pose) => {
                            if let Some(orbit) = self.timeline.path.orbit_at(self.playback.time) {
                                self.orbit = orbit;
                            }
                            Some(pose)
                        }
                        None => Some(
                            self.orbit
                                .pose_around(self.orbit.pivot(skater), self.rig_fov()),
                        ),
                    }
                }
            };
            if let Some(pose) = pose {
                game::set_camera(&pose);
            }
        }
        self.update_look(frame.as_ref());

        self.shown_bones = frame.as_ref().map(game::skater_bones).unwrap_or_default();

        // Stop playing when we reach the end of all content.
        if self.playback.playing && end_time > 0.0 && self.playback.time >= end_time {
            self.playback.playing = false;
            // Make sure we end on the actual end keyframe.
            self.playback.time = end_time;
            log::debug!("[playback] reached end ({:.2}s), stopping", end_time);
        }

        frame
    }

    /// Hands the lens its settings, and the freecam its view and focus for this frame.
    fn update_look(&mut self, frame: Option<&ReplayState>) {
        look::set_look(&self.look);
        if !game::in_freecam() || capture::is_recording() {
            return;
        }
        if let Some(fov) = look::render_fov(&self.look) {
            game::set_fov(fov);
        }
        let dof = &self.look.dof;
        if dof.enabled {
            let focus = match dof.focus {
                look::FocusMode::Distance => dof.focus_distance,
                look::FocusMode::Skater => {
                    let skater = skater_position(frame).or_else(|| {
                        (self.camera_mode == CameraMode::Orbit).then(|| self.orbit.pivot(None))
                    });
                    match (skater, game::camera()) {
                        // The skater's middle, not its feet.
                        (Some(s), Some(c)) => {
                            let (s, c) = (s.to_array(), c.position.to_array());
                            let d = [s[0] - c[0], s[1] + 36.0 - c[1], s[2] - c[2]];
                            (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
                        }
                        _ => self.last_focus,
                    }
                }
            };
            self.last_focus = focus.max(1.0);
            look::set_focus(self.last_focus);
        }
    }

    pub fn update_lens(&mut self, ctx: &eguiContext) {
        egui::Window::new("Lens")
            .default_pos(egui::pos2(320.0, 120.0))
            .default_width(280.0)
            .default_open(false)
            .collapsible(true)
            .resizable(false)
            .show(ctx, |ui| {
                let l = &mut self.look;
                if let Some(e) = look::error() {
                    ui.colored_label(egui::Color32::from_rgb(230, 120, 90), e);
                }
                egui::CollapsingHeader::new("Lens")
                    .default_open(true)
                    .show(ui, |ui| lens_ui(ui, &mut l.lens));
                egui::CollapsingHeader::new("Depth of field")
                    .default_open(false)
                    .show(ui, |ui| dof_ui(ui, &mut l.dof, l.lens.enabled));
                egui::CollapsingHeader::new("Lens flare")
                    .default_open(false)
                    .show(ui, |ui| flare_ui(ui, &mut l.flare));
                egui::CollapsingHeader::new("Lens dirt")
                    .default_open(false)
                    .show(ui, |ui| dirt_ui(ui, &mut l.dirt));
                ui.separator();
                if ui.button("Reset all").clicked() {
                    *l = look::Look::default();
                }
            });
    }

    /// The bone camera's pose for the replay frame shown now.
    fn bone_pose(&self, frame: Option<&ReplayState>) -> Option<CameraPose> {
        let replay = self.loaded_replay.as_ref()?;
        let now = self.playback.time;
        self.bone_camera.pose(now, |t| {
            if (t - now).abs() < 1e-6 {
                frame.map(game::skater_bones).unwrap_or_default()
            } else {
                replay
                    .sample_with(t, game::blend_skaters)
                    .map(|f| game::skater_bones(&f))
                    .unwrap_or_default()
            }
        })
    }

    /// The time at which all playback content ends — max of replay duration and last keyframe.
    fn playback_end_time(&self) -> f32 {
        let replay_end = self
            .loaded_replay
            .as_ref()
            .map(|r| r.duration())
            .unwrap_or(0.0);
        let path_end = self
            .timeline
            .path
            .frames()
            .last()
            .map(|f| f.time)
            .unwrap_or(0.0);
        replay_end.max(path_end)
    }

    /// Is playback mode forced on rather than being the user's to pick?
    fn playback_mode_is_implied(&self) -> bool {
        self.loaded_replay.is_some()
            && matches!(
                self.camera_mode,
                CameraMode::Pov | CameraMode::Orbit | CameraMode::Bone
            )
    }

    /// The fov the orbit rig flies at.
    fn rig_fov(&self) -> f32 {
        self.timeline
            .selected_index
            .and_then(|i| self.timeline.path.get(i))
            .map(|k| k.pose.fov)
            .or_else(|| game::camera().map(|c| c.fov))
            .unwrap_or(DEFAULT_FOV)
    }

    /// Pivot the orbit around whatever the camera is looking at, so entering
    /// orbit mode does not jump the view.
    fn recentre_orbit(&mut self) {
        if let Some(pose) = game::camera() {
            self.orbit = OrbitCamera::from_pose(&pose, DEFAULT_ORBIT_DISTANCE)
                .with_yaw_near(self.orbit.yaw)
                .with_aim_height(self.orbit.aim_height);
        }
    }

    fn apply_would_change_selected(&self) -> bool {
        if self.camera_mode.ignores_path() {
            return false;
        }
        let Some(kf) = self
            .timeline
            .selected_index
            .and_then(|i| self.timeline.path.get(i))
        else {
            return false;
        };
        let Some(live) = game::camera() else {
            return false;
        };

        match (kf.orbit, self.orbit_for_new_keyframe()) {
            (Some(stored), Some(rig)) => {
                !stored.approx_eq(&rig) || !fov_approx_eq(kf.pose.fov, live.fov)
            }
            (None, None) => !kf.pose.approx_eq(&live),
            _ => true,
        }
    }

    /// Apply the camera to the selected keyframe.
    fn apply_camera_to_selected(&mut self) {
        let Some(i) = self.timeline.selected_index else {
            return;
        };
        let Some(pose) = game::camera() else {
            return;
        };
        let orbit = self.orbit_for_new_keyframe();
        if let Some(kf) = self.timeline.path.get_mut(i) {
            kf.pose = pose;
            kf.orbit = orbit;
        }
    }

    /// Resets the camera to the selected keyframe data.
    fn reset_camera_to_selected(&mut self) {
        let Some(kf) = self
            .timeline
            .selected_index
            .and_then(|i| self.timeline.path.get(i))
            .cloned()
        else {
            return;
        };

        if let Some(orbit) = kf.orbit {
            self.orbit = orbit;
        }
        self.rig_owns_camera = false;
        game::set_camera(&kf.resolve(None));
    }

    /// What a keyframe placed now should remember of the orbit, if anything.
    fn orbit_for_new_keyframe(&self) -> Option<OrbitCamera> {
        (self.camera_mode == CameraMode::Orbit).then_some(self.orbit)
    }

    /// Picking an orbit key while orbiting puts the mouse back where that key
    /// was, so it can be adjusted and overwritten.
    fn load_selected_orbit(&mut self) {
        if self.camera_mode != CameraMode::Orbit {
            return;
        }
        let selected = self
            .timeline
            .selected_index
            .and_then(|i| self.timeline.path.get(i));
        if let Some(orbit) = selected.and_then(|kf| kf.orbit) {
            self.orbit = orbit;
        }
    }

    /// Drag orbits, shift+drag pans the pivot, wheel zooms. Only over the game
    /// view: input aimed at the timeline or a window stays with egui.
    pub fn update_orbit_input(&mut self, ctx: &eguiContext) {
        // Playing, the path owns the camera; dragging then would only bank up
        // a jump for the moment it pauses.
        if self.camera_mode != CameraMode::Orbit
            || self.playback.playing
            || ctx.is_pointer_over_area()
            || ctx.is_using_pointer()
        {
            return;
        }

        let (dragging, shift, delta, scroll) = ctx.input(|i| {
            (
                i.pointer.primary_down() || i.pointer.secondary_down(),
                i.modifiers.shift,
                i.pointer.delta(),
                i.smooth_scroll_delta.y,
            )
        });

        let moved = dragging && delta != Vec2::ZERO;
        if moved && shift {
            let speed = self.orbit.distance * ORBIT_PAN_SPEED;
            self.orbit.pan(-delta.x * speed, delta.y * speed);
        } else if moved {
            self.orbit
                .rotate(-delta.x * ORBIT_ROTATE_SPEED, delta.y * ORBIT_ROTATE_SPEED);
        }
        if scroll != 0.0 {
            self.orbit.zoom((-scroll * ORBIT_ZOOM_SPEED).exp());
        }

        // Flying the rig is the input that takes the camera back off the path.
        if moved || scroll != 0.0 {
            self.rig_owns_camera = true;
        }
    }

    // egui panels

    /// The replay buffer controls: on/off, how many minutes, save, and what it holds.
    fn replay_buffer_ui(&mut self, ui: &mut egui::Ui) {
        let rec = &mut self.recording;
        let mut changed = false;
        ui.horizontal(|ui| {
            changed |= ui
                .checkbox(&mut rec.buffer_on, "Replay buffer")
                .on_hover_text(
                    "Records all the time and keeps only the last minutes in memory. \
                     F3 saves them as a replay (named after the date and time).",
                )
                .changed();
            changed |= ui
                .add(
                    DragValue::new(&mut rec.buffer_minutes)
                        .range(1..=MAX_BUFFER_MINUTES)
                        .speed(0.1)
                        .suffix(" min"),
                )
                .on_hover_text("How much the buffer keeps (and F3 saves).")
                .changed();
        });
        if changed {
            rec.apply_buffer();
        }
        let status = capture::buffer_status();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(status.is_some(), egui::Button::new("💾 Save buffer (F3)"))
                .clicked()
            {
                rec.save_buffer();
            }
            if let Some(st) = &status {
                let secs = st.seconds.max(0.0) as u32;
                ui.label(format!(
                    "{}:{:02} held, {:.1} MB",
                    secs / 60,
                    secs % 60,
                    st.bytes as f32 / (1024.0 * 1024.0)
                ));
            }
        });
        if let Some((result, _)) = status.as_ref().and_then(|s| s.last_save.as_ref()) {
            match result {
                Ok(name) => {
                    ui.label(format!("Last saved: {name}"));
                }
                Err(e) => {
                    ui.colored_label(Color32::LIGHT_RED, format!("Save failed: {e}"));
                }
            }
        }
    }

    pub fn update_replay_detail(&mut self, ctx: &eguiContext) {
        let top_padding = 880.0;
        let right_padding = 40.0;
        let window_width = 220.0;

        let screen_rect = ctx.screen_rect();
        let window_pos = egui::pos2(
            screen_rect.right() - window_width - right_padding,
            top_padding,
        );

        egui::Window::new("Replay")
            .default_pos(window_pos)
            .default_width(window_width)
            .collapsible(true)
            .resizable(false)
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.heading("Replay");
                    ui.horizontal(|ui| {
                        ui.label("Name:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.recording.name)
                                .desired_width(120.0),
                        );

                        let button_txt = if self.recording.active {
                            "⏹ Stop Recording"
                        } else {
                            "🔴 Record"
                        };
                        let can_record = self.recording.active || self.loaded_replay.is_none();

                        if ui
                            .add_enabled(can_record, egui::Button::new(button_txt))
                            .clicked()
                        {
                            if self.recording.active {
                                self.recording.stop();
                            } else if !self.recording.name.is_empty() {
                                match self.recording.start() {
                                    Ok(()) => {
                                        log::debug!("started recording: {}", self.recording.name)
                                    }
                                    Err(e) => log::error!("failed creating replay: {}", e),
                                }
                            }
                        }
                    });
                    ui.separator();
                    self.replay_buffer_ui(ui);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label("Load:");
                        ui.add_enabled_ui(self.loaded_replay.is_none(), |ui| {
                            // The replays in the Replays folder, newest first.
                            let shown = if self.load_name.is_empty() {
                                "Pick a replay...".to_owned()
                            } else {
                                self.load_name.clone()
                            };
                            let load_name = &mut self.load_name;
                            egui::ComboBox::from_id_salt("falke_load_replay")
                                .width(180.0)
                                .height(400.0)
                                .selected_text(shown)
                                .show_ui(ui, |ui| {
                                    let files = crate::replay::list_replays();
                                    if files.is_empty() {
                                        ui.label("No replays in the Replays folder");
                                    }
                                    for name in files {
                                        ui.selectable_value(load_name, name.clone(), name);
                                    }
                                });
                        });

                        let can_load = !self.load_name.is_empty() && self.loaded_replay.is_none();
                        if ui
                            .add_enabled(can_load, egui::Button::new("📂 Load"))
                            .clicked()
                        {
                            match LoadedReplay::load(&self.load_name) {
                                Ok(r) => {
                                    log::info!(
                                        "loaded replay: {} ({} frames)",
                                        r.name,
                                        r.frame_count
                                    );
                                    // The replay is the content: it defines the
                                    // timeline's length and clears any path authored
                                    // against a previous one.
                                    let replay_duration = r.duration();
                                    let discarded = self.timeline.path.len();
                                    self.timeline.reset_for_replay(replay_duration);
                                    if discarded > 0 {
                                        log::info!(
                                            "discarded {discarded} keyframe(s) on replay load"
                                        );
                                    }
                                    self.playback.time = 0.0;
                                    self.playback.playing = false;
                                    self.last_logged_frame = usize::MAX;
                                    self.loaded_replay = Some(r);
                                    // Make POV the default camera mode after loading a replay.
                                    // Maybe Orbit is better? Idk.
                                    self.camera_mode = CameraMode::Pov;
                                }
                                Err(e) => log::error!("failed to load replay: {e}"),
                            }
                        }

                        if self.loaded_replay.is_some() && ui.button("⏏ Unload").clicked() {
                            // Unloading the content resets the timeline with it.
                            self.timeline.reset();
                            self.playback.time = 0.0;
                            self.playback.playing = false;
                            self.last_logged_frame = usize::MAX;
                            self.loaded_replay = None;
                            self.load_name.clear();
                        }
                    });

                    if let Some(r) = &self.loaded_replay {
                        ui.label(format!("▶ {} ({} frames)", r.name, r.frame_count));
                    }

                    ui.separator();
                    let mut sync = game::sync_moving_objects();
                    if ui
                        .checkbox(&mut sync, "Sync moving objects (experimental)")
                        .on_hover_text(
                            "Also record and replay cranes, crates and similar objects. \
                             Needs to be on while recording and while playing back.",
                        )
                        .changed()
                    {
                        game::set_sync_moving_objects(sync);
                    }
                });
            });
    }

    pub fn update_bone_camera(&mut self, ctx: &eguiContext) {
        let count = self.shown_bones.len();
        let cam = &mut self.bone_camera;
        egui::Window::new("Bone camera")
            .default_pos(egui::pos2(40.0, 480.0))
            .default_width(230.0)
            .collapsible(true)
            .resizable(false)
            .show(ctx, |ui| {
                if count == 0 {
                    ui.label("No skater bones in this frame.");
                }
                ui.horizontal(|ui| {
                    ui.label("Bone");
                    if ui.small_button("◀").clicked() {
                        cam.bone = cam.bone.saturating_sub(1);
                    }
                    ui.add(DragValue::new(&mut cam.bone).range(0..=count.saturating_sub(1).max(0)));
                    if ui.small_button("▶").clicked() && cam.bone + 1 < count {
                        cam.bone += 1;
                    }
                    ui.checkbox(&mut cam.show_bones, "Show")
                        .on_hover_text("Show the bones' numbers; click one to pick it");
                });
                ui.label("Offset (along the bone's axes)");
                ui.horizontal(|ui| {
                    for (v, axis) in cam.offset.iter_mut().zip(["x", "y", "z"]) {
                        ui.add(DragValue::new(v).speed(0.5).prefix(format!("{axis} ")));
                    }
                });
                ui.label("Turn");
                ui.horizontal(|ui| {
                    ui.add(
                        DragValue::new(&mut cam.yaw)
                            .speed(0.5)
                            .suffix("°")
                            .prefix("yaw "),
                    );
                    ui.add(
                        DragValue::new(&mut cam.pitch)
                            .speed(0.5)
                            .suffix("°")
                            .prefix("pitch "),
                    );
                });
                ui.horizontal(|ui| {
                    ui.add_enabled(
                        !cam.level_horizon,
                        DragValue::new(&mut cam.roll)
                            .speed(0.5)
                            .suffix("°")
                            .prefix("roll "),
                    );
                    ui.add(
                        DragValue::new(&mut cam.fov)
                            .speed(0.2)
                            .range(5.0..=150.0)
                            .prefix("fov "),
                    );
                });
                ui.checkbox(&mut cam.follow_rotation, "Turn with the bone");
                ui.checkbox(&mut cam.level_horizon, "Keep the horizon level");
                ui.horizontal(|ui| {
                    ui.label("Stabilize");
                    ui.add(
                        DragValue::new(&mut cam.stabilize)
                            .speed(0.01)
                            .range(0.0..=1.0)
                            .suffix("s"),
                    )
                    .on_hover_text("Smooth the bone's motion over this much of the replay");
                });
                if ui.button("Reset").clicked() {
                    *cam = BoneCamera {
                        bone: cam.bone,
                        ..BoneCamera::default()
                    };
                }
            });

        // The bones' numbers over the game, to pick one by clicking it.
        if !self.bone_camera.show_bones {
            return;
        }
        let Some(pose) = game::camera() else { return };
        let screen = ctx.screen_rect();
        let painter = ctx.layer_painter(LayerId::new(Order::Background, Id::new("bone_numbers")));
        let click = ctx.input(|i| {
            i.pointer
                .primary_clicked()
                .then(|| i.pointer.interact_pos())
                .flatten()
        });
        let over_ui = ctx.is_pointer_over_area();
        let mut picked = None;
        for (k, b) in self.shown_bones.iter().enumerate() {
            let Some((x, y)) =
                bone_camera::project(&pose, (screen.width(), screen.height()), b.pos)
            else {
                continue;
            };
            let at = Pos2::new(screen.left() + x, screen.top() + y);
            let selected = k == self.bone_camera.bone;
            let color = if selected {
                Color32::YELLOW
            } else {
                Color32::from_white_alpha(200)
            };
            painter.circle_filled(at, if selected { 4.0 } else { 2.5 }, color);
            painter.text(
                at + Vec2::new(4.0, -4.0),
                Align2::LEFT_BOTTOM,
                k.to_string(),
                FontId::proportional(11.0),
                color,
            );
            if let Some(p) = click {
                if !over_ui && p.distance(at) < 8.0 {
                    picked = Some(k);
                }
            }
        }
        if let Some(k) = picked {
            self.bone_camera.bone = k;
        }
    }

    pub fn update_capture(&mut self, ctx: &eguiContext) {
        let end_time = self.playback_end_time();
        let has_content = end_time > 0.0;
        let status = video::status();
        let running = status.as_ref().is_some_and(|s| s.running);
        if self.ffmpeg.is_none() {
            self.ffmpeg = Some(video::find_ffmpeg().is_some());
        }

        egui::Window::new("Capture")
            .default_pos(egui::pos2(40.0, 120.0))
            .default_width(260.0)
            .default_open(false)
            .collapsible(true)
            .resizable(false)
            .show(ctx, |ui| {
                let c = &mut self.capture;
                ui.add_enabled_ui(!running, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Name");
                        ui.add(egui::TextEdit::singleline(&mut c.name).desired_width(150.0));
                    });
                    egui::ComboBox::from_label("Format")
                        .selected_text(c.format.label())
                        .show_ui(ui, |ui| {
                            for f in video::Format::ALL {
                                ui.selectable_value(&mut c.format, f, f.label());
                            }
                        });
                    let reshade = crate::final_image::connect();
                    ui.horizontal(|ui| {
                        ui.label("Image from");
                        egui::ComboBox::from_id_salt("CaptureSource")
                            .selected_text(if c.final_image { "Screen" } else { "Game" })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut c.final_image, false, "Game")
                                    .on_hover_text("The game's own image, before ReShade");
                                ui.add_enabled_ui(reshade.is_ok(), |ui| {
                                    let r = ui
                                        .selectable_value(&mut c.final_image, true, "Screen")
                                        .on_hover_text(
                                            "What reaches the screen: after ReShade and its \
                                             add-ons (DLSS, RenoDX, ...)",
                                        );
                                    if let Err(e) = &reshade {
                                        r.on_disabled_hover_text(e.as_str());
                                    }
                                });
                            });
                    });
                    if c.final_image {
                        match &reshade {
                            Ok(()) => {
                                ui.horizontal(|ui| {
                                    ui.label("Settle");
                                    ui.add(
                                        DragValue::new(&mut c.settle)
                                            .range(0..=16)
                                            .suffix(" frames"),
                                    )
                                    .on_hover_text(
                                        "Each frame is drawn this many more times, the world \
                                         held still, before it is saved, so effects that run \
                                         behind the game (DLSS, temporal AA) have caught up. \
                                         Raise it if frames come out one step late.",
                                    );
                                });
                                ui.label(
                                    "The overlay hides while capturing: press End to stop.",
                                );
                            }
                            Err(e) => {
                                ui.colored_label(STALE_KEY_COLOR, e);
                            }
                        }
                    }
                    if c.format.needs_ffmpeg() && self.ffmpeg == Some(false) {
                        ui.colored_label(
                            STALE_KEY_COLOR,
                            "ffmpeg.exe not found: put it next to the game's exe",
                        );
                        if ui.small_button("Look again").clicked() {
                            self.ffmpeg = None;
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("Frame rate");
                        ui.add(DragValue::new(&mut c.fps).range(1..=2000).suffix(" fps"));
                        for fps in [60, 120, 240, 500] {
                            if ui.small_button(fps.to_string()).clicked() {
                                c.fps = fps;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Speed");
                        ui.add(
                            DragValue::new(&mut c.speed)
                                .speed(0.01)
                                .range(0.01..=4.0)
                                .suffix("x"),
                        )
                        .on_hover_text(
                            "Replay seconds per second of video (0.1 = ten times slower)",
                        );
                        if ui.small_button("= playback").clicked() {
                            c.speed = self.playback.speed;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("From");
                        ui.add(
                            DragValue::new(&mut c.start)
                                .speed(0.01)
                                .range(0.0..=end_time)
                                .suffix("s"),
                        );
                        ui.label("to");
                        ui.add(
                            DragValue::new(&mut c.end)
                                .speed(0.01)
                                .range(0.0..=end_time)
                                .suffix("s"),
                        );
                    });
                    ui.horizontal(|ui| {
                        if ui.small_button("Start = playhead").clicked() {
                            c.start = self.playback.time;
                        }
                        if ui.small_button("End = playhead").clicked() {
                            c.end = self.playback.time;
                        }
                        if ui.small_button("All").clicked() {
                            c.start = 0.0;
                            c.end = end_time;
                        }
                    });
                    ui.label("Passes");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut c.image, "Image");
                        ui.checkbox(&mut c.depth, "Depth")
                            .on_hover_text("16-bit PNGs, black near, white at the distance below");
                    });
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut c.normals, "Normals").on_hover_text(
                            "Which way each surface faces, from the depth: X right (red), \
                             Y up (green), Z toward the camera (blue)",
                        );
                        ui.checkbox(&mut c.greenscreen, "Greenscreen").on_hover_text(
                            "The skater alone over green (the frame is drawn a second time \
                             without the skater to find it)",
                        );
                    });
                    if c.depth {
                        ui.horizontal(|ui| {
                            ui.label("Depth white at");
                            ui.add(
                                DragValue::new(&mut c.depth_far)
                                    .speed(10.0)
                                    .range(10.0..=100_000.0),
                            );
                        });
                    }
                    if c.greenscreen {
                        ui.horizontal(|ui| {
                            ui.label("Key threshold");
                            ui.add(DragValue::new(&mut c.matte_threshold).range(0..=128));
                        });
                    }
                    if c.end > c.start && c.fps > 0 {
                        let frames = c.frame_count();
                        ui.label(format!(
                            "{frames} frames, {:.1}s of video",
                            frames as f32 / c.fps as f32
                        ));
                    }
                });

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("View in game");
                    let mut view = video::view();
                    egui::ComboBox::from_id_salt("PassView")
                        .selected_text(view.label())
                        .width(70.0)
                        .show_ui(ui, |ui| {
                            for v in video::View::ALL {
                                ui.selectable_value(&mut view, v, v.label());
                            }
                        });
                    if view != video::view() {
                        video::set_view(view);
                    }
                })
                .response
                .on_hover_text(
                    "Show a capture pass in the game instead of the normal image. World and \
                     Skater need the replay loaded; Skater compares every other frame, so \
                     pause playback to check it.",
                );
                if let Some(e) = video::view_error() {
                    ui.colored_label(STALE_KEY_COLOR, format!("View: {e}"));
                }
                ui.separator();

                if running {
                    let s = status.as_ref().unwrap();
                    ui.add(
                        egui::ProgressBar::new(s.done as f32 / s.total.max(1) as f32)
                            .text(format!("{} / {}", s.done, s.total)),
                    );
                    if ui.button("⏹ Stop").clicked() {
                        video::stop();
                    }
                } else {
                    let can_start = has_content && game::in_freecam();
                    if ui
                        .add_enabled(can_start, egui::Button::new("🎬 Capture"))
                        .on_disabled_hover_text("Load a replay or make a path, in the freecam")
                        .clicked()
                    {
                        if c.end <= c.start {
                            c.start = 0.0;
                            c.end = end_time;
                        }
                        self.capture_error =
                            video::start(c.clone()).err().map(|e| format!("{e:#}"));
                    }
                    if let Some(e) = &self.capture_error {
                        ui.colored_label(STALE_KEY_COLOR, e);
                    } else if let Some(s) = &status {
                        match &s.error {
                            Some(e) => ui.colored_label(STALE_KEY_COLOR, format!("Stopped: {e}")),
                            None => ui.label(format!(
                                "Saved {} frames to {}",
                                s.done,
                                s.folder.display()
                            )),
                        };
                    }
                }
            });
    }

    pub fn update_keyframe_detail(&mut self, ctx: &eguiContext) {
        let top_padding = 480.0;
        let right_padding = 40.0;
        let window_width = 220.0;

        let screen_rect = ctx.screen_rect();
        let window_pos = egui::pos2(
            screen_rect.right() - window_width - right_padding,
            top_padding,
        );

        egui::Window::new("Keyframe")
            .default_pos(window_pos)
            .default_width(window_width)
            .collapsible(true)
            .resizable(false)
            .show(ctx, |ui| {
                let orbiting = self.camera_mode == CameraMode::Orbit;
                if let Some(i) = self.timeline.selected_index {
                    let Some(pre_edit) = self.timeline.path.get(i).cloned() else {
                        return;
                    };
                    let mut kf = pre_edit.clone();

                    ui.vertical(|ui| {
                        ui.heading("Keyframe details");
                        ui.horizontal(|ui| {
                            ui.label("Time");
                            ui.add(DragValue::new(&mut kf.time).speed(0.01).suffix("s"));
                        });
                        // An orbit key's position comes from its orbit, so the
                        // snapshot is not worth editing.
                        ui.add_enabled_ui(kf.orbit.is_none(), |ui| {
                            ui.horizontal(|ui| {
                                ui.label("Position");
                                ui.add(
                                    DragValue::new(&mut kf.pose.position.x)
                                        .speed(0.4)
                                        .prefix("x: "),
                                );
                                ui.add(
                                    DragValue::new(&mut kf.pose.position.y)
                                        .speed(0.4)
                                        .prefix("y: "),
                                );
                                ui.add(
                                    DragValue::new(&mut kf.pose.position.z)
                                        .speed(0.4)
                                        .prefix("z: "),
                                );
                            })
                        });
                        ui.horizontal(|ui| {
                            ui.label("Rotation");
                            ui.add_enabled_ui(false, |ui| {
                                ui.add(
                                    DragValue::new(&mut kf.pose.orientation.0)
                                        .speed(0.01)
                                        .prefix("x: "),
                                );
                                ui.add(
                                    DragValue::new(&mut kf.pose.orientation.1)
                                        .speed(0.01)
                                        .prefix("y: "),
                                );
                                ui.add(
                                    DragValue::new(&mut kf.pose.orientation.2)
                                        .speed(0.01)
                                        .prefix("z: "),
                                );
                                ui.add(
                                    DragValue::new(&mut kf.pose.orientation.3)
                                        .speed(0.01)
                                        .prefix("w: "),
                                );
                            });
                        });
                        ui.horizontal(|ui| {
                            ui.label("FOV");
                            ui.add(
                                DragValue::new(&mut kf.pose.fov)
                                    .speed(1.0)
                                    .range(15.0..=140.0),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("Path tension");
                            ui.add(DragValue::new(&mut kf.tension).speed(0.01).range(0.0..=1.0));
                        });
                        // Only while orbiting: these are the values the mouse
                        // is flying, so out of orbit mode they are neither
                        // editable nor worth looking at.
                        if let Some(orbit) = kf.orbit.as_mut().filter(|_| orbiting) {
                            ui.separator();
                            ui.label("Orbit");
                            ui.horizontal(|ui| {
                                ui.label("Distance");
                                ui.add(
                                    DragValue::new(&mut orbit.distance)
                                        .speed(1.0)
                                        .range(OrbitCamera::MIN_DISTANCE..=f32::MAX),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("Yaw");
                                ui.drag_angle(&mut orbit.yaw);
                                ui.label("Pitch");
                                ui.drag_angle(&mut orbit.pitch);
                            });
                            ui.horizontal(|ui| {
                                ui.label("Aim height");
                                ui.add(
                                    DragValue::new(&mut orbit.aim_height)
                                        .speed(0.5)
                                        .range(0.0..=f32::MAX),
                                );
                            })
                            .response
                            .on_hover_text(
                                "This key's pivot height above the skater. A run of keys \
                                 interpolates it, so a shot can rise.",
                            );
                            // Re-clamp whatever the drag fields let through.
                            orbit.rotate(0.0, 0.0);
                        }
                    });

                    if pre_edit != kf {
                        if let Some(frame) = self.timeline.path.get_mut(i) {
                            *frame = kf.clone();
                        }
                        if pre_edit.time != kf.time {
                            self.timeline.sort();
                            // The playhead is what marks this key as selected,
                            // so retiming the key takes the playhead with it.
                            self.playback.time = kf.time;
                            self.playback.last_update = Some(Instant::now());
                        }
                        if pre_edit.orbit != kf.orbit {
                            self.load_selected_orbit();
                        }

                        if self.playback.mode_active {
                            game::set_camera(&kf.resolve(None));
                        }
                    }
                } else {
                    ui.label("Playhead is not on a keyframe.");
                    ui.weak("Click a marker, or step with ⏪ ⏩, to edit one.");
                }

                // The pivot and the mouse bindings belong to the orbit rig
                // rather than to any one key, so they stay reachable with
                // nothing selected - you need them to frame the first key.
                if orbiting {
                    ui.separator();
                    ui.label("Orbit pivot");
                    ui.horizontal(|ui| {
                        ui.label("Aim height");
                        ui.add(
                            DragValue::new(&mut self.orbit.aim_height)
                                .speed(0.5)
                                .range(0.0..=f32::MAX),
                        );
                    })
                    .response
                    .on_hover_text(
                        "The live rig's pivot height above the skater - the recorded position \
                         is the root bone, between the feet. A new key takes this; an \
                         existing key keeps its own, editable above.",
                    );
                    if ui
                        .button("🎯 Re-centre on camera")
                        .on_hover_text(
                            "Pivot on whatever the camera is looking at now. Only bites \
                             with no replay skater to orbit, as does panning.",
                        )
                        .clicked()
                    {
                        self.recentre_orbit();
                    }
                    ui.weak("drag orbit · shift+drag pan · wheel zoom");
                }

                let mut apply = false;
                let mut reset = false;
                if self.apply_would_change_selected() {
                    ui.separator();
                    ui.colored_label(STALE_KEY_COLOR, "● Camera has moved off this keyframe");
                    apply = ui
                        .add_sized(
                            [ui.available_width(), 26.0],
                            egui::Button::new("⬇ Apply camera to keyframe"),
                        )
                        .on_hover_text(concat!(
                            "Overwrite this keyframe with the live camera: position, ",
                            "rotation, fov, and the orbit the mouse is flying.",
                        ))
                        .clicked();
                    reset = ui
                        .add_sized(
                            [ui.available_width(), 22.0],
                            egui::Button::new("↩ Reset camera to keyframe"),
                        )
                        .on_hover_text(concat!(
                            "Put the camera back on this keyframe, dropping framing ",
                            "that has not been applied.",
                        ))
                        .clicked();
                }

                if apply {
                    self.apply_camera_to_selected();
                }
                if reset {
                    self.reset_camera_to_selected();
                }
            });
    }

    pub fn update_timeline(&mut self, ctx: &eguiContext) {
        // Nothing in here selects anything: the strip moves the playhead and
        // `update` derives the selection from it.
        self.draw_timeline(ctx);
    }

    fn draw_timeline(&mut self, ctx: &eguiContext) {
        TopBottomPanel::bottom(egui::Id::new("TimelinePanel")).show(ctx, |ui| {
            // Two bars: what you are editing, then how you are looking at it.
            ui.horizontal(|ui| {
                ui.label("Keyframe");

                // POV flies the camera the replay was shot with and ignores the
                // authored path.
                let authoring = !self.camera_mode.ignores_path();
                const POV_HINT: &str =
                    "POV and Bone fly their own camera — keyframes are ignored";

                ui.add_enabled_ui(authoring, |ui| {
                    if ui
                        .button("➕ Add")
                        .on_disabled_hover_text(POV_HINT)
                        .clicked()
                    {
                        if let Some(pose) = game::camera() {
                            let orbit = self.orbit_for_new_keyframe();
                            let time = self.timeline.free_time_at(self.playback.time);
                            self.timeline.add_keyframe(Keyframe {
                                time,
                                pose,
                                tension: 0.25,
                                orbit,
                            });
                            self.playback.time = time;
                            self.playback.last_update = Some(Instant::now());
                        }
                    }
                });

                ui.add_enabled_ui(authoring && self.timeline.selected_index.is_some(), |ui| {
                    if ui.button("📋 Duplicate").clicked() {
                        if let Some(i) = self.timeline.selected_index {
                            if let Some(kf) = self.timeline.path.get(i).cloned() {
                                let mut dup = kf;
                                dup.time = self.timeline.free_time_at(dup.time + KEYFRAME_SPACING);
                                let time = dup.time;
                                self.timeline.add_keyframe(dup);
                                // Follow the copy, so it is the selected key.
                                self.playback.time = time;
                                self.playback.last_update = Some(Instant::now());
                            }
                        }
                    }
                });

                ui.add_enabled_ui(self.timeline.selected_index.is_some(), |ui| {
                    if ui.button("❌ Delete").clicked() {
                        self.timeline.delete_selected();
                    }
                });

                ui.separator();

                // Shown checked and locked in the modes that imply it, so the
                // one control that can stop a replay dead is never a mystery.
                let implied = self.playback_mode_is_implied();
                ui.add_enabled_ui(!implied, |ui| {
                    if ui
                        .checkbox(&mut self.playback.mode_active, "Playback mode")
                        .on_disabled_hover_text(
                            "Always on in this mode: it has no camera of its own                              without the replay running.",
                        )
                        .changed()
                        && !self.playback.mode_active
                    {
                        self.playback.playing = false;
                    }
                });

                let prev_key = self.timeline.time_before(self.playback.time);
                if ui
                    .add_enabled(prev_key.is_some(), egui::Button::new("⏪ Previous"))
                    .clicked()
                {
                    if let Some(time) = prev_key {
                        self.playback.time = time;
                        self.playback.last_update = Some(Instant::now());
                        self.timeline.scroll_to(time);
                    }
                }

                let play_pause_icon = if self.playback.playing {
                    "⏸ Pause"
                } else {
                    "▶ Play"
                };
                if ui.button(play_pause_icon).clicked() {
                    self.playback.toggle(self.playback_end_time());
                }

                let next_key = self.timeline.time_after(self.playback.time);
                if ui
                    .add_enabled(next_key.is_some(), egui::Button::new("⏩ Next"))
                    .clicked()
                {
                    if let Some(time) = next_key {
                        self.playback.time = time;
                        self.playback.last_update = Some(Instant::now());
                        self.timeline.scroll_to(time);
                    }
                }

                ui.separator();
                ui.label("Speed");
                ui.add(
                    DragValue::new(&mut self.playback.speed)
                        .speed(0.01)
                        .range(0.01..=4.0)
                        .suffix("x"),
                );
            });

            ui.horizontal(|ui| {
                let prev_mode = self.camera_mode;
                let pov_offered = game::is_replay_available();
                let pov_ready = self.loaded_replay.is_some();
                egui::ComboBox::from_id_salt("CameraMode")
                    .selected_text(self.camera_mode.label())
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        for mode in CameraMode::ALL {
                            if mode.ignores_path() {
                                if !pov_offered {
                                    continue;
                                }
                                if !pov_ready {
                                    ui.add_enabled_ui(false, |ui| {
                                        ui.selectable_label(false, mode.label())
                                            .on_disabled_hover_text("Load a replay first");
                                    });
                                    continue;
                                }
                            }
                            ui.selectable_value(&mut self.camera_mode, mode, mode.label());
                        }
                    });
                if self.camera_mode == CameraMode::Orbit && prev_mode != CameraMode::Orbit {
                    // Pick the rig up around whatever the camera already looks
                    // at, or where the selected orbit key left it, so entering
                    // the mode does not jump the view.
                    self.recentre_orbit();
                    self.load_selected_orbit();
                }

                ui.separator();

                ui.label("Duration");
                let mut total = self.timeline.total_duration;
                if ui
                    .add(
                        DragValue::new(&mut total)
                            .speed(1.0)
                            .range(MIN_VISIBLE_DURATION..=f32::MAX)
                            .suffix("s"),
                    )
                    .changed()
                {
                    self.timeline.set_total_duration(total);
                }

                ui.separator();

                ui.label("Zoom");
                let mut zoom = self.timeline.zoom_percent();
                if ui
                    .add(
                        DragValue::new(&mut zoom)
                            .speed(0.5)
                            .range(self.timeline.min_zoom_percent()..=100.0)
                            .fixed_decimals(1)
                            .suffix("%"),
                    )
                    .changed()
                {
                    let centre = self.timeline.viewport_centre();
                    self.timeline.set_zoom_percent(zoom, centre);
                }
                if ui.button("Fit").clicked() {
                    self.timeline.set_zoom_percent(100.0, 0.0);
                }

                ui.separator();

                // Takes the rest of the bar: a scrollbar you can actually aim at.
                ui.label("Scroll");
                let max_scroll =
                    (self.timeline.total_duration - self.timeline.visible_duration).max(0.0);
                ui.add_enabled(
                    max_scroll > 0.0,
                    egui::Slider::new(&mut self.timeline.scroll_offset, 0.0..=max_scroll)
                        .show_value(false),
                );
            });

            let (space_pressed, delete_pressed) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::Space),
                    i.key_pressed(egui::Key::Delete),
                )
            });
            if space_pressed {
                self.playback.toggle(self.playback_end_time());
            }
            if delete_pressed && self.timeline.selected_index.is_some() {
                self.timeline.delete_selected();
            }

            let pixels_per_second = ui.available_width() / self.timeline.visible_duration;
            let timeline_height = 50.0;
            let (timeline_rect, timeline_response) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), timeline_height),
                Sense::click_and_drag(),
            );
            let painter = ui.painter_at(timeline_rect);
            let timeline_top = timeline_rect.top();
            let timeline_left = timeline_rect.left();
            painter.rect_filled(timeline_rect, 0.0, Color32::DARK_GRAY);

            let visible_start = self.timeline.scroll_offset;
            let visible_end = visible_start + self.timeline.visible_duration;
            let start_second = visible_start.floor() as i32;
            let end_second = visible_end.ceil() as i32;
            let time_to_x = |t: f32| timeline_left + (t - visible_start) * pixels_per_second;

            for second_i32 in start_second..=end_second {
                let second = second_i32 as f32;
                if second < 0.0 {
                    continue;
                }
                let x = time_to_x(second);
                if x >= timeline_left && x <= timeline_rect.right() {
                    painter.line_segment(
                        [
                            Pos2::new(x, timeline_top),
                            Pos2::new(x, timeline_top + 10.0),
                        ],
                        (1.0, Color32::WHITE),
                    );
                    let time_text = self.timeline.format_time_label(second, false);
                    painter.text(
                        Pos2::new(x + 2.0, timeline_top + 12.0),
                        egui::Align2::LEFT_TOP,
                        time_text,
                        egui::FontId::monospace(10.0),
                        Color32::WHITE,
                    );
                }
            }

            let stale = self.apply_would_change_selected();
            let mut needs_sort = false;
            for i in 0..self.timeline.path.len() {
                let kf_time = {
                    let frames = self.timeline.path.frames();
                    let t = frames[i].time;
                    if t < visible_start || t > visible_end {
                        continue;
                    }
                    t
                };

                let x = time_to_x(kf_time);
                let kf_top = timeline_top + 24.0;
                let kf_bottom = timeline_rect.bottom() - 3.0;
                let color = if self.timeline.selected_index == Some(i) {
                    // Only the selected key can be stale: it is the only one
                    // being compared against the live camera.
                    if stale {
                        STALE_KEY_COLOR
                    } else {
                        Color32::YELLOW
                    }
                } else if self.timeline.path.frames()[i].orbit.is_some() {
                    Color32::from_rgb(255, 160, 60)
                } else {
                    Color32::LIGHT_BLUE
                };
                let line_rect =
                    Rect::from_min_max(Pos2::new(x - 3.0, kf_top), Pos2::new(x + 3.0, kf_bottom));
                let response = ui.allocate_rect(line_rect, Sense::click_and_drag());
                painter.rect_filled(line_rect, 4.0, color);

                // Going to a key is selecting it, so a click is a seek.
                if response.clicked() {
                    self.playback.time = kf_time;
                    self.playback.last_update = Some(Instant::now());
                }
                if response.drag_started() {
                    self.timeline.dragging_index = Some(i);
                }
                if response.dragged() && self.timeline.dragging_index == Some(i) {
                    if let Some(kf) = self.timeline.path.get_mut(i) {
                        kf.time += response.drag_delta().x / pixels_per_second;
                        kf.time = kf.time.clamp(0.0, self.timeline.total_duration);
                        // Carry the playhead along, or dragging a key would
                        // slide it out from under the selection.
                        self.playback.time = kf.time;
                    }
                    self.playback.last_update = Some(Instant::now());
                }
                if response.drag_stopped() {
                    needs_sort = true;
                }
            }
            if needs_sort {
                self.timeline.sort();
            }

            // Draw playhead.
            let pb_time = self.playback.time;
            if pb_time >= visible_start && pb_time <= visible_end {
                let playhead_x = time_to_x(pb_time);
                painter.line_segment(
                    [
                        Pos2::new(playhead_x, timeline_rect.top()),
                        Pos2::new(playhead_x, timeline_rect.bottom()),
                    ],
                    (2.0, Color32::GREEN),
                );
                let time_text = self.timeline.format_time_label(pb_time, true);
                painter.text(
                    Pos2::new(playhead_x + 4.0, timeline_rect.top()),
                    egui::Align2::LEFT_TOP,
                    time_text,
                    egui::FontId::monospace(12.0),
                    Color32::GREEN,
                );
            }

            // Wheel over the strip zooms around the time under the cursor.
            if timeline_response.hovered() {
                let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y != 0.0 {
                    let anchor = ui
                        .input(|i| i.pointer.hover_pos())
                        .map(|p| ((p.x - timeline_left) / pixels_per_second) + visible_start)
                        .unwrap_or(visible_start + self.timeline.visible_duration / 2.0);
                    // Wheel up zooms in (less of the timeline on screen), down out.
                    let step = if scroll_y > 0.0 { 1.0 / 1.15 } else { 1.15 };
                    let zoom = self.timeline.zoom_percent() * step;
                    self.timeline.set_zoom_percent(zoom, anchor);
                }
            }

            if timeline_response.clicked() || timeline_response.dragged() {
                if let Some(pointer_pos) = ui.input(|i| i.pointer.hover_pos()) {
                    let relative_x = pointer_pos.x - timeline_rect.left();
                    let new_time = (relative_x / pixels_per_second) + visible_start;
                    self.playback.time = new_time.clamp(0.0, self.timeline.total_duration);
                    self.playback.last_update = Some(Instant::now());
                }
            }
            if timeline_response.dragged() {
                self.playback.playing = false;
            }
        });
    }
}

// Render loop (called by egui-d3d9 every Present)

pub fn ui_render_loop(ctx: &eguiContext, _i: &mut i32) {
    let mut ui = UI_SYSTEM
        .get_or_init(|| Mutex::new(UiSystem::default()))
        .lock()
        .unwrap();

    if ctx.input(|i| i.key_pressed(egui::Key::F1)) {
        ui.toggle_showing();
    }

    ctx.request_repaint();

    // We have to restore games FOV.
    if !game::in_freecam() {
        if let Some(fov) = ui.entry_fov.take() {
            log::debug!("[camera] left freecam, restoring fov {:.1}", fov);
            game::set_fov(fov);
        }
    }

    // A backend with stubbed capture gets no recording UI at all: not the F2
    // shortcut, not the overlay, not the Replay window.
    let replay_available = game::is_replay_available();

    if replay_available {
        if ctx.input(|i| i.key_pressed(egui::Key::F2)) {
            if ui.recording.active {
                ui.recording.stop();
            } else if !ui.recording.name.is_empty() {
                match ui.recording.start() {
                    Ok(()) => log::debug!("started recording via F2: {}", ui.recording.name),
                    Err(e) => log::error!("failed creating replay: {}", e),
                }
            }
        }

        if ctx.input(|i| i.key_pressed(egui::Key::F3)) && ui.recording.buffer_on {
            ui.recording.save_buffer();
        }

        // A short note when the buffer was saved (or could not be).
        if let Some((result, at)) = capture::buffer_status().and_then(|s| s.last_save) {
            if at.elapsed().as_secs_f32() < BUFFER_NOTE_SECS {
                let (text, color) = match result {
                    Ok(name) => (format!("Replay buffer saved: {name}"), Color32::LIGHT_GREEN),
                    Err(e) => (format!("Replay buffer not saved: {e}"), Color32::LIGHT_RED),
                };
                ctx.debug_painter().text(
                    Pos2::new(0., 80.),
                    Align2::LEFT_TOP,
                    text,
                    FontId::default(),
                    color,
                );
            }
        }

        if ui.recording.active {
            ctx.debug_painter().text(
                Pos2::new(0., 40.),
                Align2::LEFT_TOP,
                format!("Recording: {}", ui.recording.name),
                FontId::default(),
                Color32::LIGHT_RED,
            );
            ctx.debug_painter().text(
                Pos2::new(0., 60.),
                Align2::LEFT_TOP,
                "Press F2 to stop recording.",
                FontId::default(),
                Color32::WHITE,
            );
        }
    }

    let has_camera = game::camera().is_some();
    if !ui.is_showing() {
        ui.was_showing = false;
        return;
    }
    let just_opened = !std::mem::replace(&mut ui.was_showing, true);

    ctx.debug_painter().text(
        Pos2::new(0., 0.),
        Align2::LEFT_TOP,
        version_string(),
        FontId::default(),
        Color32::LIGHT_YELLOW,
    );

    // The path and camera panels only make sense in the freecam. No camera yet
    // means freecam has never been entered, so there is nothing to author against.
    let authoring = game::in_freecam() && has_camera;

    if authoring {
        ui.update_timeline(ctx);
    }
    // The Replay window works in any camera mode, so a recording can be named and
    // started while skating, not only from the freecam.
    if replay_available {
        ui.update_replay_detail(ctx);
    }
    if authoring {
        ui.update_keyframe_detail(ctx);
        ui.update_orbit_input(ctx);
        if ui.camera_mode == CameraMode::Bone {
            ui.update_bone_camera(ctx);
        }
        if replay_available {
            ui.update_capture(ctx);
        }
        ui.update_lens(ctx);
    }

    // We don't want to autofocus any text inputs.
    if just_opened {
        ctx.memory_mut(|m| m.stop_text_input());
    }

    draw_cursor(ctx);
}

/// Use egui cursor.
fn draw_cursor(ctx: &eguiContext) {
    let Some(tip) = ctx.pointer_latest_pos() else {
        return;
    };
    if ctx.output(|o| o.cursor_icon) == CursorIcon::None {
        return;
    }

    const OUTLINE: [[f32; 2]; 7] = [
        [0.0, 0.0],
        [0.0, 17.0],
        [4.2, 13.2],
        [6.8, 18.8],
        [9.6, 17.5],
        [7.0, 12.0],
        [12.0, 12.0],
    ];
    let p = |i: usize| tip + Vec2::new(OUTLINE[i][0], OUTLINE[i][1]);

    let painter = ctx.layer_painter(LayerId::new(Order::Debug, Id::new("falke_cursor")));

    for piece in [
        vec![p(0), p(1), p(2)],
        vec![p(0), p(2), p(5)],
        vec![p(0), p(5), p(6)],
        vec![p(2), p(3), p(4), p(5)],
    ] {
        painter.add(Shape::convex_polygon(piece, Color32::WHITE, Stroke::NONE));
    }
    painter.add(Shape::closed_line(
        (0..OUTLINE.len()).map(p).collect(),
        Stroke::new(1.0f32, Color32::BLACK),
    ));
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::Quat;

    fn kf(time: f32) -> Keyframe {
        Keyframe {
            time,
            pose: CameraPose {
                position: Vec3::ZERO,
                orientation: Quat::IDENTITY,
                fov: 90.0,
            },
            tension: 0.25,
            orbit: None,
        }
    }

    /// Adding twice without moving the playhead - the normal way to frame two
    /// orbit angles in a row - must not stack both keys on one time, or the
    /// path has no span to interpolate across.
    #[test]
    fn adding_twice_at_one_playhead_time_leaves_a_span() {
        let mut timeline = Timeline::default();

        let first = timeline.free_time_at(0.0);
        timeline.add_keyframe(kf(first));
        let second = timeline.free_time_at(0.0);
        timeline.add_keyframe(kf(second));

        assert_eq!(first, 0.0);
        assert_eq!(second, KEYFRAME_SPACING);
        assert!(timeline.path.sample(KEYFRAME_SPACING / 2.0, None).is_some());
    }

    /// Selection is a question about the playhead, not a stored index, so a
    /// time between keys has nothing selected and the transport is measured
    /// from the playhead too.
    #[test]
    fn selection_is_whichever_key_the_playhead_is_on() {
        let mut timeline = Timeline::default();
        timeline.add_keyframe(kf(0.0));
        timeline.add_keyframe(kf(2.0));

        assert_eq!(timeline.key_at(0.0), Some(0));
        assert_eq!(timeline.key_at(2.0), Some(1));
        assert_eq!(timeline.key_at(1.0), None);

        assert_eq!(timeline.time_after(0.0), Some(2.0));
        assert_eq!(timeline.time_after(1.0), Some(2.0));
        assert_eq!(timeline.time_after(2.0), None);
        assert_eq!(timeline.time_before(2.0), Some(0.0));
        assert_eq!(timeline.time_before(1.0), Some(0.0));
        assert_eq!(timeline.time_before(0.0), None);
    }

    /// A key added before the existing ones is still the one the playhead ends
    /// up on - the old code selected `len - 1`, which `push`'s sort had made
    /// somebody else.
    #[test]
    fn adding_out_of_order_selects_the_new_key() {
        let mut timeline = Timeline::default();
        timeline.add_keyframe(kf(5.0));
        timeline.add_keyframe(kf(1.0));

        assert_eq!(timeline.key_at(1.0), Some(0));
        assert_eq!(timeline.path.len(), 2);
    }

    /// POV has no camera without the replay running and Orbit has nothing to
    /// pivot on, so with one loaded neither mode leaves playback mode to the
    /// user. Freecam authors against the level, so there it stays a choice.
    #[test]
    fn playback_mode_is_only_a_choice_in_freecam() {
        let mut ui = UiSystem::default();

        for mode in [CameraMode::Freecam, CameraMode::Pov, CameraMode::Orbit] {
            ui.camera_mode = mode;
            assert!(!ui.playback_mode_is_implied(), "{mode:?} with no replay");
        }

        ui.loaded_replay = Some(LoadedReplay {
            name: "test".into(),
            frame_count: 0,
            frames: Vec::new(),
        });

        ui.camera_mode = CameraMode::Freecam;
        assert!(!ui.playback_mode_is_implied());
        ui.camera_mode = CameraMode::Pov;
        assert!(ui.playback_mode_is_implied());
        ui.camera_mode = CameraMode::Orbit;
        assert!(ui.playback_mode_is_implied());
    }

    #[test]
    fn free_time_at_steps_past_every_taken_slot() {
        let mut timeline = Timeline::default();
        for t in [0.0, KEYFRAME_SPACING, 2.0 * KEYFRAME_SPACING] {
            timeline.add_keyframe(kf(t));
        }

        assert_eq!(timeline.free_time_at(0.0), 3.0 * KEYFRAME_SPACING);
        // An untaken time is left alone.
        assert_eq!(timeline.free_time_at(10.0), 10.0);
    }
}

fn slider(
    ui: &mut egui::Ui,
    label: &str,
    v: &mut f32,
    range: std::ops::RangeInclusive<f32>,
) -> egui::Response {
    ui.add(egui::Slider::new(v, range).text(label))
}

fn color_row(ui: &mut egui::Ui, label: &str, c: &mut [f32; 3]) {
    ui.horizontal(|ui| {
        ui.color_edit_button_rgb(c);
        ui.label(label);
    });
}

fn lens_ui(ui: &mut egui::Ui, l: &mut look::LensSettings) {
    ui.checkbox(&mut l.enabled, "On");
    ui.add_enabled_ui(l.enabled, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (i, p) in look::LENS_PRESETS.iter().enumerate() {
                if ui.small_button(p.0).clicked() {
                    l.apply_preset(i);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut l.projection, look::Projection::Rectilinear, "Rectilinear");
            ui.selectable_value(&mut l.projection, look::Projection::Fisheye, "Fisheye");
        });
        match l.projection {
            look::Projection::Rectilinear => {
                ui.add(
                    egui::Slider::new(&mut l.focal_length, 14.0..=135.0)
                        .logarithmic(true)
                        .suffix(" mm")
                        .text("Focal length"),
                )
                .on_hover_text("On a full-frame camera (36 mm across)");
                ui.checkbox(&mut l.sets_fov, "Sets the view")
                    .on_hover_text(format!(
                        "The freecam draws {:.1}° across, as the focal length gives",
                        look::fov_of(l.focal_length)
                    ));
            }
            look::Projection::Fisheye => {
                ui.add(
                    egui::Slider::new(&mut l.fisheye_fov, 100.0..=220.0)
                        .suffix("°")
                        .text("View"),
                );
                ui.checkbox(&mut l.circular, "Circular")
                    .on_hover_text("The whole circle in the picture, black round it");
                ui.add(
                    egui::Slider::new(&mut l.fisheye_max_view, 60.0..=150.0)
                        .suffix("°")
                        .text("Game draws at most"),
                )
                .on_hover_text(
                    "How wide the game itself draws. Wider fills more of the fisheye, but its \
                     middle is then made of fewer pixels and looks pixelated; narrower is \
                     sharper in the middle, and the edges stretch past it.",
                );
                ui.label(format!(
                    "The middle is enlarged {:.1}x.",
                    look::fisheye_center_zoom(l)
                ));
                ui.checkbox(&mut l.smooth_edges, "Smooth jagged edges")
                    .on_hover_text("Smooths the game's stair-stepped edges before they are enlarged");
            }
        }
        slider(ui, "Distortion", &mut l.distortion, -1.0..=1.0);
        ui.label("  barrel above 0, pincushion below");
        slider(ui, "Colour fringing", &mut l.chromatic, 0.0..=1.0);
        slider(ui, "Vignette", &mut l.vignette, 0.0..=1.0);
    });
}

fn dof_ui(ui: &mut egui::Ui, d: &mut look::DofSettings, lens_on: bool) {
    ui.checkbox(&mut d.enabled, "On");
    ui.add_enabled_ui(d.enabled, |ui| {
        ui.horizontal(|ui| {
            ui.label("Focus on");
            ui.selectable_value(&mut d.focus, look::FocusMode::Skater, "Skater");
            ui.selectable_value(&mut d.focus, look::FocusMode::Distance, "Distance");
        });
        if d.focus == look::FocusMode::Distance {
            ui.add(
                egui::Slider::new(&mut d.focus_distance, 10.0..=20000.0)
                    .logarithmic(true)
                    .text("Distance"),
            )
            .on_hover_text("Game units (inches)");
        }
        ui.add(
            egui::Slider::new(&mut d.aperture, 1.0..=22.0)
                .logarithmic(true)
                .prefix("f/")
                .text("Aperture"),
        );
        ui.checkbox(&mut d.follow_lens, "Focal length from the lens")
            .on_hover_text("The Lens's focal length, when the lens is on");
        if !(d.follow_lens && lens_on) {
            ui.add(
                egui::Slider::new(&mut d.focal_length, 14.0..=300.0)
                    .logarithmic(true)
                    .suffix(" mm")
                    .text("Focal length"),
            );
        }
        slider(ui, "Amount", &mut d.amount, 0.0..=4.0);
        slider(ui, "Largest blur", &mut d.max_size, 0.002..=0.08);
        ui.add(egui::Slider::new(&mut d.blades, 0..=9).text("Blades (0 round)"));
        slider(ui, "Bokeh highlights", &mut d.highlights, 0.0..=4.0);
        ui.add(egui::Slider::new(&mut d.quality, 16..=160).text("Samples"));
    });
}

fn flare_ui(ui: &mut egui::Ui, f: &mut look::FlareSettings) {
    ui.checkbox(&mut f.enabled, "On");
    ui.add_enabled_ui(f.enabled, |ui| {
        ui.horizontal(|ui| {
            ui.label("From");
            ui.selectable_value(&mut f.source, look::FlareSource::Auto, "Brightest lights");
            ui.selectable_value(&mut f.source, look::FlareSource::Point, "A point");
        });
        match f.source {
            look::FlareSource::Auto => {
                ui.add(egui::Slider::new(&mut f.auto_lights, 1..=4).text("Lights"));
                slider(ui, "Brighter than", &mut f.auto_threshold, 0.3..=0.99);
                slider(ui, "Apart", &mut f.auto_separation, 0.02..=0.5);
                ui.checkbox(&mut f.light_color, "Each light's own colour");
            }
            look::FlareSource::Point => {
                slider(ui, "Across", &mut f.point[0], 0.0..=1.0);
                slider(ui, "Down", &mut f.point[1], 0.0..=1.0);
            }
        }
        if !(f.light_color && f.source == look::FlareSource::Auto) {
            color_row(ui, "Colour", &mut f.color);
        }
        slider(ui, "Intensity", &mut f.intensity, 0.0..=4.0);
        ui.separator();
        slider(ui, "Glow", &mut f.glow, 0.0..=2.0);
        slider(ui, "Glow size", &mut f.glow_size, 0.01..=0.5);
        ui.add(egui::Slider::new(&mut f.rays, 0..=16).text("Rays"));
        slider(ui, "Ray amount", &mut f.ray_amount, 0.0..=2.0);
        slider(ui, "Ray length", &mut f.ray_length, 0.02..=1.0);
        slider(ui, "Ray rotation", &mut f.ray_rotation, 0.0..=180.0);
        slider(ui, "Ray sharpness", &mut f.ray_sharpness, 0.0..=1.0);
        slider(ui, "Streak", &mut f.streak, 0.0..=2.0);
        slider(ui, "Streak length", &mut f.streak_length, 0.05..=2.0);
        color_row(ui, "Streak colour", &mut f.streak_color);
        ui.add(egui::Slider::new(&mut f.ghosts, 0..=12).text("Ghosts"));
        slider(ui, "Ghost amount", &mut f.ghost_amount, 0.0..=1.0);
        slider(ui, "Ghost size", &mut f.ghost_size, 0.005..=0.2);
        slider(ui, "Ghost spacing", &mut f.ghost_spacing, 0.05..=0.6);
        slider(ui, "Ghost rainbow", &mut f.ghost_rainbow, 0.0..=1.0);
        slider(ui, "Halo", &mut f.halo, 0.0..=1.0);
        slider(ui, "Halo radius", &mut f.halo_radius, 0.05..=0.8);
        slider(ui, "Halo rainbow", &mut f.halo_rainbow, 0.0..=1.0);
    });
}

fn dirt_ui(ui: &mut egui::Ui, d: &mut look::DirtSettings) {
    ui.checkbox(&mut d.enabled, "On");
    ui.add_enabled_ui(d.enabled, |ui| {
        egui::ComboBox::from_label("Style")
            .selected_text(d.style.label())
            .show_ui(ui, |ui| {
                for s in look::DirtStyle::ALL {
                    ui.selectable_value(&mut d.style, s, s.label());
                }
            });
        if d.style == look::DirtStyle::Image {
            ui.horizontal(|ui| {
                ui.label("PNG");
                ui.add(egui::TextEdit::singleline(&mut d.image_path).desired_width(190.0))
                    .on_hover_text("A full path. Light dirt on black, as lens dirt textures are");
            });
            slider(ui, "Rotation", &mut d.image_rotation, -180.0..=180.0);
            slider(ui, "Scale", &mut d.image_scale, 0.25..=4.0);
        } else {
            slider(ui, "Density", &mut d.density, 0.0..=1.0);
            slider(ui, "Size", &mut d.size, 0.25..=4.0);
            slider(ui, "Softness", &mut d.softness, 0.0..=1.0);
            ui.add(egui::DragValue::new(&mut d.seed).prefix("Seed "));
        }
        ui.horizontal(|ui| {
            ui.label("Blend");
            ui.selectable_value(&mut d.blend, look::DirtBlend::Add, "Add");
            ui.selectable_value(&mut d.blend, look::DirtBlend::Screen, "Screen");
            ui.selectable_value(&mut d.blend, look::DirtBlend::Lighten, "Lighten");
        });
        slider(ui, "Amount", &mut d.amount, 0.0..=4.0);
        slider(ui, "Lit above", &mut d.threshold, 0.0..=0.95)
            .on_hover_text("How bright the picture must be to light the dirt");
        slider(ui, "Spread", &mut d.spread, 0.0..=1.0);
        color_row(ui, "Tint", &mut d.tint);
        slider(ui, "Lit by the flare", &mut d.flare_light, 0.0..=4.0);
        slider(ui, "Flare reach", &mut d.flare_spread, 0.05..=1.0);
    });
}
