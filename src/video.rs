//! Frame-locked video capture of replay playback.
//!
//! Every frame the game draws while a capture runs is one step of the output: the replay,
//! the camera path and the game world are all moved on by exactly one output frame
//! (`speed / fps` seconds of replay) per drawn frame, however long the frame takes to draw
//! and save. So a 500 fps capture is as smooth as a 30 fps one, and nothing is dropped.
//!
//! Each output frame can be drawn more than once ("passes", the world held still between
//! them):
//!   * Image: the frame as the game draws it, and its depth (Depth pass) read from the depth
//!     buffer, which is swapped for a readable one (INTZ) while capturing.
//!   * World: drawn again with the skater hidden.
//!   * Skater: the image with an alpha channel that keeps only where Image and World differ,
//!     i.e. the skater (and what it changes: its shadow, reflections).
//!
//! Timing: a step's settings (replay time, world speed, skater hidden) are applied in
//! `EndScene` and show in the frame drawn after it, so the image of a step is read at the
//! `Present` after the next `EndScene`.

use std::{
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::JoinHandle,
};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D9::*;
use windows::core::Interface;

use crate::{final_image, game};

// Settings

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    ProRes4444,
    ProRes422Hq,
    H264,
    PngSequence,
    TgaSequence,
}

impl Format {
    pub const ALL: [Format; 5] = [
        Format::ProRes4444,
        Format::ProRes422Hq,
        Format::H264,
        Format::PngSequence,
        Format::TgaSequence,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Format::ProRes4444 => "ProRes 4444 (.mov)",
            Format::ProRes422Hq => "ProRes 422 HQ (.mov)",
            Format::H264 => "H.264 (.mp4)",
            Format::PngSequence => "PNG sequence",
            Format::TgaSequence => "TGA sequence",
        }
    }

    /// Whether it is made by ffmpeg (else falke writes the files itself).
    pub fn needs_ffmpeg(self) -> bool {
        matches!(
            self,
            Format::ProRes4444 | Format::ProRes422Hq | Format::H264
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Folder name under `Captures`.
    pub name: String,
    pub fps: u32,
    pub format: Format,
    /// Replay time (seconds) the capture starts and ends at.
    pub start: f32,
    pub end: f32,
    /// Replay seconds per real second of output (the playback speed: 0.1 = ten times slower).
    pub speed: f32,
    pub image: bool,
    pub depth: bool,
    /// Which way surfaces face (from the depth buffer), as colours.
    pub normals: bool,
    /// The skater (and what moves with it) over a green background, for keying.
    pub greenscreen: bool,
    /// The distance (game units) the Depth pass reaches white at.
    pub depth_far: f32,
    /// How different (0-255, any colour channel) the frame with and without the skater
    /// must be for a pixel to count as the skater (Greenscreen).
    pub matte_threshold: u8,
    /// Image, World and Skater from what reaches the screen (after ReShade and its add-ons:
    /// DLSS, RenoDX, ...) instead of the game's own image. See `final_image`.
    pub final_image: bool,
    /// With `final_image`: frames each step is drawn again (the world held still) before it
    /// is read, so effects that lag behind the game (DLSS, temporal AA) have caught up.
    pub settle: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: String::new(),
            fps: 60,
            format: Format::PngSequence,
            start: 0.0,
            end: 0.0,
            speed: 1.0,
            image: true,
            depth: false,
            normals: false,
            greenscreen: false,
            depth_far: 3000.0,
            matte_threshold: 6,
            final_image: false,
            settle: 2,
        }
    }
}

impl Settings {
    /// Output frames from `start` to `end`.
    pub fn frame_count(&self) -> u32 {
        let span = (self.end - self.start).max(0.0);
        (span / self.speed.max(1e-4) * self.fps as f32).round() as u32 + 1
    }

    /// The replay time of output frame `k`.
    pub fn time_of(&self, k: u32) -> f32 {
        (self.start + k as f32 * self.speed / self.fps as f32).min(self.end.max(self.start))
    }

    /// Whether every frame is drawn a second time, without the skater.
    fn second_pass(&self) -> bool {
        self.greenscreen
    }

    /// Whether the depth buffer is read.
    fn reads_depth(&self) -> bool {
        self.depth || self.normals
    }
}

/// Where captures go: `Captures\<name>` next to the game.
pub fn folder_of(name: &str) -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    base.join("Captures").join(name)
}

/// ffmpeg.exe next to the game, or on the PATH.
pub fn find_ffmpeg() -> Option<PathBuf> {
    let local = std::env::current_exe().ok()?.parent()?.join("ffmpeg.exe");
    if local.is_file() {
        return Some(local);
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut cmd);
    cmd.status()
        .ok()
        .filter(|s| s.success())
        .map(|_| "ffmpeg".into())
}

fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

// The running capture

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// The game as drawn (Image and Depth).
    Main,
    /// Without the skater, the world held still (World and Skater).
    NoSkater,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Step {
    frame: u32,
    pass: Pass,
}

/// What the UI applies for the frame being set up.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// Replay time to show.
    pub time: f32,
    /// Game world speed for this frame (see `Game::set_time_scale`).
    pub world_speed: f32,
    pub hide_skater: bool,
}

/// What the UI shows about a capture.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub running: bool,
    pub done: u32,
    pub total: u32,
    pub folder: PathBuf,
    pub error: Option<String>,
}

struct Session {
    settings: Settings,
    folder: PathBuf,
    total: u32,
    /// The next step to set up.
    next: Option<Step>,
    /// Set up at the last `EndScene` before the frame being drawn now.
    shown: Option<Step>,
    /// Set up at this frame's `EndScene` (shown in the next frame).
    set_up: Option<Step>,
    /// Frames finished (all passes read).
    done: u32,
    gpu: Option<Gpu>,
    writer: Option<Writer>,
    /// The Image pass of the frame whose NoSkater pass is still to come.
    held: Option<Vec<u8>>,
    /// How many frames before showed the same step as `set_up` / `shown`: with
    /// `final_image` a step is drawn again until its final image has been read.
    set_up_hold: u32,
    shown_hold: u32,
    /// The step set up last (repeated while it is held).
    current: Option<Step>,
    /// The last step whose final image has been read.
    final_read: Option<Step>,
}

/// Stop asked for from the keyboard (the overlay is hidden during a final-image capture).
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Frames a step may wait for its final image before the capture gives up.
const FINAL_IMAGE_PATIENCE: u32 = 300;

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static LAST_STATUS: Mutex<Option<Status>> = Mutex::new(None);

fn session() -> std::sync::MutexGuard<'static, Option<Session>> {
    SESSION.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start capturing. Checks what can be checked up front (ffmpeg, the folder).
pub fn start(settings: Settings) -> Result<()> {
    if settings.name.trim().is_empty() {
        bail!("give the capture a name");
    }
    if !(settings.image || settings.depth || settings.normals || settings.greenscreen) {
        bail!("pick at least one pass");
    }
    if settings.end <= settings.start {
        bail!("the end must be after the start");
    }
    let ffmpeg =
        if settings.format.needs_ffmpeg() {
            Some(find_ffmpeg().context(
                "ffmpeg.exe not found: put it next to the game's exe, or pick PNG or TGA",
            )?)
        } else {
            None
        };
    if settings.final_image {
        final_image::connect().map_err(|e| {
            anyhow::anyhow!("{e} (or set Image from to Game)")
        })?;
        final_image::reset();
    }
    STOP_REQUESTED.store(false, Ordering::Relaxed);
    let folder = folder_of(settings.name.trim());
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("could not create {}", folder.display()))?;

    // The capture sets up its own passes.
    set_view(View::Image);

    let total = settings.frame_count();
    log::info!(
        "[capture] {} frames at {} fps ({:.2}s to {:.2}s at {}x) into {}",
        total,
        settings.fps,
        settings.start,
        settings.end,
        settings.speed,
        folder.display()
    );
    *session() = Some(Session {
        writer: Some(Writer::spawn(folder.clone(), ffmpeg, settings.clone())),
        settings,
        folder,
        total,
        next: Some(Step {
            frame: 0,
            pass: Pass::Main,
        }),
        shown: None,
        set_up: None,
        done: 0,
        gpu: None,
        held: None,
        set_up_hold: 0,
        shown_hold: 0,
        current: None,
        final_read: None,
    });
    *LAST_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(())
}

/// Stop capturing (finishing the files written so far).
pub fn stop() {
    let taken = session().take();
    if let Some(s) = taken {
        finish(s, None);
    }
}

fn finish(mut s: Session, error: Option<String>) {
    let mut error = error;
    if let Some(w) = s.writer.take() {
        if let Err(e) = w.finish() {
            error.get_or_insert(format!("{e:#}"));
        }
    }
    if let Some(gpu) = s.gpu.take() {
        gpu.release();
    }
    if s.settings.final_image {
        final_image::reset();
    }
    game::set_skater_hidden(false);
    match &error {
        Some(e) => log::error!("[capture] stopped: {e}"),
        None => log::info!(
            "[capture] done: {} frames in {}",
            s.done,
            s.folder.display()
        ),
    }
    *LAST_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Status {
        running: false,
        done: s.done,
        total: s.total,
        folder: s.folder,
        error,
    });
}

pub fn status() -> Option<Status> {
    if let Some(s) = session().as_ref() {
        return Some(Status {
            running: true,
            done: s.done,
            total: s.total,
            folder: s.folder.clone(),
            error: None,
        });
    }
    LAST_STATUS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Called from the UI's update (in `EndScene`): what to set up for the next frame drawn.
/// The same plan for every `EndScene` until the frame is presented.
pub fn plan() -> Option<Plan> {
    let mut guard = session();
    let s = guard.as_mut()?;
    if s.set_up.is_none() {
        let waiting = s.settings.final_image && s.current.is_some() && s.final_read != s.current;
        if waiting {
            // Drawn again, the world held still, until its final image has been read.
            s.set_up = s.current;
            s.set_up_hold += 1;
        } else {
            s.set_up = s.next.take();
            s.set_up_hold = 0;
            s.current = s.set_up;
            s.next = s
                .set_up
                .and_then(|step| successor(&s.settings, s.total, step));
        }
    }
    let step = s.set_up?;
    let world_speed = match step.pass {
        // Drawn again: the same moment.
        _ if s.set_up_hold > 0 => 0.0,
        // One output frame of game time a drawn frame (the game runs 60 frames a second).
        Pass::Main => s.settings.speed * 60.0 / s.settings.fps as f32,
        // Held (nearly) still: the same moment drawn again.
        Pass::NoSkater => 0.0,
    };
    Some(Plan {
        time: s.settings.time_of(step.frame),
        world_speed,
        hide_skater: step.pass == Pass::NoSkater,
    })
}

fn successor(settings: &Settings, total: u32, step: Step) -> Option<Step> {
    let next = match step.pass {
        Pass::Main if settings.second_pass() => Step {
            frame: step.frame,
            pass: Pass::NoSkater,
        },
        _ => Step {
            frame: step.frame + 1,
            pass: Pass::Main,
        },
    };
    (next.frame < total).then_some(next)
}

/// Called at `Present`, before the overlay is drawn: reads the frame just drawn.
pub fn on_present(dev: &IDirect3DDevice9) {
    let mut guard = session();
    let Some(s) = guard.as_mut() else {
        drop(guard);
        unsafe { present_view(dev) };
        return;
    };
    let result = if STOP_REQUESTED.swap(false, Ordering::Relaxed) {
        let s = guard.take().unwrap();
        drop(guard);
        finish(s, None);
        return;
    } else {
        unsafe { present_step(s, dev) }
    };
    s.shown = s.set_up.take();
    s.shown_hold = s.set_up_hold;
    let finished = s.shown.is_none() && s.next.is_none() && s.done >= s.total;
    match result {
        Err(e) => {
            let s = guard.take().unwrap();
            drop(guard);
            finish(s, Some(format!("{e:#}")));
        }
        Ok(()) if finished => {
            let s = guard.take().unwrap();
            drop(guard);
            finish(s, None);
        }
        Ok(()) => {}
    }
}

unsafe fn present_step(s: &mut Session, dev: &IDirect3DDevice9) -> Result<()> {
    if s.gpu.is_none() {
        s.gpu = Some(unsafe { Gpu::new(dev, s.settings.reads_depth().then_some(DEPTH_CAPTURE))? });
    }
    let mut jobs = Vec::new();
    if s.settings.final_image {
        unsafe { present_final(s, dev, &mut jobs)? };
    } else if let Some(step) = s.shown {
        let gpu = s.gpu.as_mut().unwrap();
        let size = (gpu.width, gpu.height);
        let image = unsafe { gpu.read_color(dev)? };
        if step.pass == Pass::Main && s.settings.reads_depth() {
            unsafe { read_depth_jobs(s, dev, step, &mut jobs)? };
        }
        consume_color(s, step, image, size, &mut jobs)?;
    }
    let writer = s.writer.as_mut().context("no writer")?;
    for job in jobs {
        writer.send(job)?;
    }
    Ok(())
}

/// A final-image capture: depth is still read from the game, the colour passes come from
/// the swap chain after ReShade, read on the present thread whenever it gets there.
unsafe fn present_final(s: &mut Session, dev: &IDirect3DDevice9, jobs: &mut Vec<Job>) -> Result<()> {
    if let Some(step) = s.shown {
        if step.pass == Pass::Main && s.shown_hold == 0 && s.settings.reads_depth() {
            unsafe { read_depth_jobs(s, dev, step, jobs)? };
        }
    }
    // This frame and the `settle` before it all show the step: whatever the present thread
    // shows next is it, even if it runs a little behind.
    let wanted = s
        .shown
        .filter(|step| s.shown_hold >= s.settings.settle && s.final_read != Some(*step));
    final_image::want(wanted.map(step_id));

    let (frames, error) = final_image::take();
    if let Some(e) = error {
        bail!("final image: {e}");
    }
    for f in frames {
        let step = step_of(f.id);
        if s.final_read == Some(step) {
            continue;
        }
        s.final_read = Some(step);
        consume_color(s, step, f.bgra, (f.width, f.height), jobs)?;
    }

    if s.shown.is_some() && s.shown_hold > s.settings.settle + FINAL_IMAGE_PATIENCE {
        if final_image::seen_present() {
            bail!("the final image stopped arriving from ReShade");
        }
        bail!(
            "no final image from ReShade: is the game presenting through ReShade (dgVoodoo's \
             D3D11 output with ReShade as dxgi.dll)? Set Image from to Game to capture without it"
        );
    }
    Ok(())
}

/// The Depth and Normals passes of a step, from the depth buffer.
unsafe fn read_depth_jobs(
    s: &mut Session,
    dev: &IDirect3DDevice9,
    step: Step,
    jobs: &mut Vec<Job>,
) -> Result<()> {
    let gpu = s.gpu.as_mut().context("no capture targets")?;
    let raw = unsafe { gpu.read_depth(dev)? };
    let (near, far) = game::depth_range().unwrap_or((2.0, 100_000.0));
    let size = (gpu.width, gpu.height);
    if s.settings.normals {
        jobs.push(Job::Color {
            pass: "normals",
            frame: step.frame,
            size,
            bgra: normals(&raw, size, near, far, view_tan()),
            alpha: false,
        });
    }
    if s.settings.depth {
        jobs.push(Job::Depth {
            frame: step.frame,
            size,
            depth: depth16(&raw, near, far, s.settings.depth_far),
        });
    }
    Ok(())
}

/// tan(half the view across) the game draws with now.
fn view_tan() -> f32 {
    let fov = game::camera().map(|c| c.fov).or_else(game::fov).unwrap_or(90.0);
    (fov.clamp(1.0, 179.0).to_radians() * 0.5).tan()
}

/// The colour image of a step: saved, or held for the matte until the NoSkater pass comes.
fn consume_color(
    s: &mut Session,
    step: Step,
    image: Vec<u8>,
    size: (u32, u32),
    jobs: &mut Vec<Job>,
) -> Result<()> {
    match step.pass {
        Pass::Main => {
            if s.settings.second_pass() {
                if s.settings.image {
                    jobs.push(Job::Color {
                        pass: "image",
                        frame: step.frame,
                        size,
                        bgra: image.clone(),
                        alpha: false,
                    });
                }
                s.held = Some(image);
            } else {
                if s.settings.image {
                    jobs.push(Job::Color {
                        pass: "image",
                        frame: step.frame,
                        size,
                        bgra: image,
                        alpha: false,
                    });
                }
                s.done = step.frame + 1;
            }
        }
        Pass::NoSkater => {
            let world = image;
            let image = s.held.take().context("the Image pass is missing")?;
            if image.len() != world.len() {
                bail!("the image changed size between the two renders of a frame");
            }
            if s.settings.greenscreen {
                jobs.push(Job::Color {
                    pass: "greenscreen",
                    frame: step.frame,
                    size,
                    bgra: greenscreen(&matte(&image, &world, s.settings.matte_threshold)),
                    alpha: false,
                });
            }
            s.done = step.frame + 1;
        }
    }
    Ok(())
}

fn step_id(step: Step) -> u64 {
    (step.frame as u64) << 1 | (step.pass == Pass::NoSkater) as u64
}

fn step_of(id: u64) -> Step {
    Step {
        frame: (id >> 1) as u32,
        pass: if id & 1 == 1 {
            Pass::NoSkater
        } else {
            Pass::Main
        },
    }
}

/// A final-image capture is running: falke's overlay would end up in it, so it isn't drawn.
pub fn hides_overlay() -> bool {
    session()
        .as_ref()
        .is_some_and(|s| s.settings.final_image)
}

/// Stop the capture at the next frame (from the keyboard).
pub fn request_stop() {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

/// The device is being reset: the capture's GPU resources are gone with it.
pub fn on_reset(dev: &IDirect3DDevice9) {
    if let Some(v) = VIEW_GPU.lock().unwrap_or_else(|e| e.into_inner()).take() {
        v.release();
    }
    let taken = session().take();
    if let Some(s) = taken {
        finish(
            s,
            Some("the game reset its display (resolution change?)".into()),
        );
    }    crate::look::on_reset(dev);
    depth_forget(dev);
}

/// While the depth pass runs, the game's depth buffer is swapped for one that can be read.
/// Called by the `SetDepthStencilSurface` hook with what the game binds.
pub fn depth_substitute(surface: *mut core::ffi::c_void) -> Option<*mut core::ffi::c_void> {
    let guard = DEPTH_SWAP.lock().unwrap_or_else(|e| e.into_inner());
    let swap = guard.as_ref()?;
    (surface as usize == swap.0).then_some(swap.1 as *mut core::ffi::c_void)
}

/// The game's depth surface and ours (raw COM pointers; ours is kept alive by `Gpu`).
static DEPTH_SWAP: Mutex<Option<(usize, usize)>> = Mutex::new(None);

// Viewing a pass in the game

/// What the game shows: as drawn, or one of the capture passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Image,
    Depth,
    Normals,
    Greenscreen,
}

impl View {
    pub const ALL: [View; 4] = [View::Image, View::Depth, View::Normals, View::Greenscreen];

    pub fn label(self) -> &'static str {
        match self {
            View::Image => "Image",
            View::Depth => "Depth",
            View::Normals => "Normals",
            View::Greenscreen => "Greenscreen",
        }
    }
}

/// The view, its settings, and whether the frame being drawn now is a Skater view frame
/// without the skater (every other one).
struct ViewState {
    view: View,
    depth_far: f32,
    matte_threshold: u8,
    hidden_frame: bool,
}

static VIEW: Mutex<ViewState> = Mutex::new(ViewState {
    view: View::Image,
    depth_far: 3000.0,
    matte_threshold: 6,
    hidden_frame: false,
});
static VIEW_GPU: Mutex<Option<ViewGpu>> = Mutex::new(None);
static VIEW_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn view_state() -> std::sync::MutexGuard<'static, ViewState> {
    VIEW.lock().unwrap_or_else(|e| e.into_inner())
}

/// Show `view` in the game from the next frame on.
pub fn set_view(view: View) {
    let mut v = view_state();
    if v.view == view {
        return;
    }
    v.view = view;
    v.hidden_frame = false;
    drop(v);
    *VIEW_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = None;
    // Set up again for the new view (the depth buffer swap only for Depth).
    if let Some(g) = VIEW_GPU.lock().unwrap_or_else(|e| e.into_inner()).take() {
        g.release();
    }
    if view == View::Image {
        game::set_skater_hidden(false);
    }
}

pub fn view() -> View {
    view_state().view
}

/// The Depth and Greenscreen views follow these capture settings.
pub fn set_view_settings(depth_far: f32, matte_threshold: u8) {
    let mut v = view_state();
    v.depth_far = depth_far;
    v.matte_threshold = matte_threshold;
}

/// Why the view could not be shown (it has gone back to Image).
pub fn view_error() -> Option<String> {
    VIEW_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Whether the skater is to be hidden in the frame being set up now (called in `EndScene`
/// while no capture runs).
pub fn view_hides_skater() -> bool {
    let v = view_state();
    match v.view {
        // The Greenscreen view draws every other frame without the skater, to compare.
        View::Greenscreen => !v.hidden_frame,
        _ => false,
    }
}

/// ps_2_0: the depth texture's value turned into a grey distance:
/// `saturate(c0.z / (c0.y + z * c0.x))`, alpha `c0.w`.
const DEPTH_VIEW_SHADER: [u32; 26] = [
    0xFFFF_0200, // ps_2_0
    0x0200_001F,
    0x8000_0000,
    0xB003_0000, // dcl t0.xy
    0x0200_001F,
    0x9000_0000,
    0xA00F_0800, // dcl_2d s0
    0x0300_0042,
    0x800F_0000,
    0xB0E4_0000,
    0xA0E4_0800, // texld r0, t0, s0
    0x0400_0004,
    0x800F_0001,
    0x8000_0000,
    0xA000_0000,
    0xA055_0000, // mad r1, r0.x, c0.x, c0.y
    0x0200_0006,
    0x800F_0001,
    0x8000_0001, // rcp r1, r1.x
    0x0300_0005,
    0x801F_0001,
    0x80E4_0001,
    0xA0AA_0000, // mul_sat r1, r1, c0.z
    0x0200_0001,
    0x8008_0001,
    0xA0FF_0000, // mov r1.w, c0.w
];
const DEPTH_VIEW_SHADER_END: [u32; 4] = [
    0x0200_0001,
    0x800F_0800,
    0x80E4_0001, // mov oC0, r1
    0x0000_FFFF, // end
];

/// What a view needs on the GPU: the capture's surfaces (and the depth swap for Depth and
/// Normals), a shader, and for Normals and Greenscreen a texture the picture is uploaded to.
struct ViewGpu {
    base: Gpu,
    depth_shader: Option<IDirect3DPixelShader9>,
    copy_shader: IDirect3DPixelShader9,
    /// Skater view: the composite, in video memory and its upload copy.
    shown: IDirect3DTexture9,
    upload: IDirect3DTexture9,
    /// Skater view: the last frame with the skater, and whether a composite exists yet.
    held: Option<Vec<u8>>,
    has_composite: bool,
}

unsafe impl Send for ViewGpu {}

impl ViewGpu {
    unsafe fn new(dev: &IDirect3DDevice9, view: View) -> Result<Self> {
        unsafe {
            let base = Gpu::new(
                dev,
                matches!(view, View::Depth | View::Normals).then_some(DEPTH_VIEW),
            )?;
            let depth_shader = if view == View::Depth {
                let code: Vec<u32> = DEPTH_VIEW_SHADER
                    .iter()
                    .chain(DEPTH_VIEW_SHADER_END.iter())
                    .copied()
                    .collect();
                Some(
                    dev.CreatePixelShader(code.as_ptr())
                        .context("could not create the depth view shader")?,
                )
            } else {
                None
            };
            let copy_shader = dev
                .CreatePixelShader(COPY_SHADER.as_ptr())
                .context("could not create the view shader")?;
            let texture = |pool: D3DPOOL, usage: u32| -> Result<IDirect3DTexture9> {
                let mut t = None;
                dev.CreateTexture(
                    base.width,
                    base.height,
                    1,
                    usage,
                    D3DFMT_A8R8G8B8,
                    pool,
                    &mut t,
                    std::ptr::null_mut(),
                )
                .context("could not create the view texture")?;
                t.context("no view texture")
            };
            Ok(Self {
                shown: texture(D3DPOOL_DEFAULT, 0)?,
                upload: texture(D3DPOOL_SYSTEMMEM, 0)?,
                base,
                depth_shader,
                copy_shader,
                held: None,
                has_composite: false,
            })
        }
    }

    fn release(self) {
        self.base.release();
    }
}

/// Draws the view over the frame just drawn (before the overlay).
unsafe fn present_view(dev: &IDirect3DDevice9) {
    let (view, depth_far, threshold) = {
        let v = view_state();
        (v.view, v.depth_far, v.matte_threshold)
    };
    if view == View::Image {
        return;
    }
    let mut guard = VIEW_GPU.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        match unsafe { ViewGpu::new(dev, view) } {
            Ok(g) => *guard = Some(g),
            Err(e) => {
                drop(guard);
                log::warn!("[view] {e:#}");
                set_view(View::Image);
                *VIEW_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
                return;
            }
        }
    }
    let g = guard.as_mut().unwrap();
    let result = unsafe {
        match view {
            View::Depth => view_depth(dev, g, depth_far),
            View::Normals => view_normals(dev, g),
            _ => view_greenscreen(dev, g, threshold),
        }
    };
    drop(guard);
    if let Err(e) = result {
        log::warn!("[view] {e:#}");
        set_view(View::Image);
        *VIEW_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
    }
}

unsafe fn view_depth(dev: &IDirect3DDevice9, g: &ViewGpu, depth_far: f32) -> Result<()> {
    let guard = shared_depth();
    let d = &guard.as_ref().context("depth is not set up")?.gpu;
    let shader = g.depth_shader.as_ref().context("no depth shader")?;
    let (near, far) = game::depth_range().unwrap_or((2.0, 100_000.0));
    // distance / depth_far = near * far / (far - z * (far - near)) / depth_far
    let consts = [-(far - near), far, near * far / depth_far.max(1.0), 1.0];
    unsafe {
        let back = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)?;
        fullscreen_pass(
            dev,
            &back,
            (g.base.width, g.base.height),
            &d.texture,
            shader,
            Some(consts),
        )
    }
}

/// The Normals pass, worked out from the depth buffer each frame.
unsafe fn view_normals(dev: &IDirect3DDevice9, g: &mut ViewGpu) -> Result<()> {
    unsafe {
        let raw = g.base.read_depth(dev)?;
        let (near, far) = game::depth_range().unwrap_or((2.0, 100_000.0));
        let size = (g.base.width, g.base.height);
        upload(g, &normals(&raw, size, near, far, view_tan()))?;
        show_upload(dev, g)
    }
}

/// Puts a BGRA picture of the frame's size into the view's texture.
unsafe fn upload(g: &mut ViewGpu, bgra: &[u8]) -> Result<()> {
    unsafe {
        let surface = g.upload.GetSurfaceLevel(0)?;
        let mut locked = D3DLOCKED_RECT::default();
        surface.LockRect(&mut locked, std::ptr::null(), 0)?;
        let row = g.base.width as usize * 4;
        for y in 0..g.base.height as usize {
            std::ptr::copy_nonoverlapping(
                bgra.as_ptr().add(y * row),
                (locked.pBits as *mut u8).add(y * locked.Pitch as usize),
                row,
            );
        }
        let _ = surface.UnlockRect();
        g.base.dev.UpdateTexture(&g.upload, &g.shown)?;
        g.has_composite = true;
        Ok(())
    }
}

/// Draws the view's texture over the frame.
unsafe fn show_upload(dev: &IDirect3DDevice9, g: &ViewGpu) -> Result<()> {
    unsafe {
        let back = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)?;
        fullscreen_pass(
            dev,
            &back,
            (g.base.width, g.base.height),
            &g.shown,
            &g.copy_shader,
            None,
        )
    }
}

/// Every other frame is drawn without the skater; the pair gives the Greenscreen pass,
/// which is shown on both (so the screen does not flicker between the two).
unsafe fn view_greenscreen(dev: &IDirect3DDevice9, g: &mut ViewGpu, threshold: u8) -> Result<()> {
    let hidden = {
        let mut v = view_state();
        // The frame just drawn was set up by `view_hides_skater` one frame ago.
        let hidden = v.hidden_frame;
        v.hidden_frame = !hidden;
        hidden
    };
    unsafe {
        let frame = g.base.read_color(dev)?;
        if hidden {
            if let Some(image) = g.held.take() {
                upload(g, &greenscreen(&matte(&image, &frame, threshold)))?;
            }
        } else {
            g.held = Some(frame);
        }
        if g.has_composite {
            show_upload(dev, g)?;
        }
    }
    Ok(())
}

/// The green of the Greenscreen pass (chroma key green), BGRA.
const KEY_GREEN: [u8; 4] = [64, 177, 0, 255];

/// A BGRA image with alpha (the matte) put over the key green, opaque.
fn greenscreen(bgra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bgra.len());
    for px in bgra.chunks_exact(4) {
        let a = px[3] as u32;
        for c in 0..3 {
            out.push(((px[c] as u32 * a + KEY_GREEN[c] as u32 * (255 - a)) / 255) as u8);
        }
        out.push(255);
    }
    out
}

/// Which way surfaces face, from the depth buffer (0..1 as stored, top to bottom), as BGRA:
/// the camera's view, X to the right red, Y up green, Z towards the camera blue (each -1..1
/// as 0..255). Each pixel takes its neighbours on the side nearer to it in depth, so edges
/// stay clean. The sky is black.
fn normals(raw: &[f32], (w, h): (u32, u32), near: f32, far: f32, tan_x: f32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let tan_y = tan_x * h as f32 / w.max(1) as f32;
    let distance = |i: usize| -> Option<f32> {
        let z = raw[i];
        (z < 1.0).then(|| near * far / (far - z * (far - near)))
    };
    let point = |x: usize, y: usize, d: f32| -> [f32; 3] {
        let nx = (x as f32 + 0.5) / w as f32 * 2.0 - 1.0;
        let ny = 1.0 - (y as f32 + 0.5) / h as f32 * 2.0;
        [nx * tan_x * d, ny * tan_y * d, -d]
    };
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let o = &mut out[i * 4..i * 4 + 4];
            o[3] = 255;
            let Some(d) = distance(i) else { continue };
            let p = point(x, y, d);
            // Across: the neighbour nearer in depth (right, else left).
            let side = |j: Option<usize>, jx: usize, jy: usize| {
                j.and_then(|j| distance(j).map(|dj| (point(jx, jy, dj), (dj - d).abs())))
            };
            let right = side((x + 1 < w).then(|| i + 1), x + 1, y);
            let left = side(x.checked_sub(1).map(|_| i - 1), x.wrapping_sub(1), y);
            let up = side(y.checked_sub(1).map(|_| i - w), x, y.wrapping_sub(1));
            let down = side((y + 1 < h).then(|| i + w), x, y + 1);
            let across = match (right, left) {
                (Some(r), Some(l)) if l.1 < r.1 => sub(p, l.0),
                (Some(r), _) => sub(r.0, p),
                (None, Some(l)) => sub(p, l.0),
                _ => continue,
            };
            let upward = match (up, down) {
                (Some(u), Some(dn)) if dn.1 < u.1 => sub(p, dn.0),
                (Some(u), _) => sub(u.0, p),
                (None, Some(dn)) => sub(p, dn.0),
                _ => continue,
            };
            let n = [
                across[1] * upward[2] - across[2] * upward[1],
                across[2] * upward[0] - across[0] * upward[2],
                across[0] * upward[1] - across[1] * upward[0],
            ];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            if !(len > 0.0) {
                continue;
            }
            let byte = |v: f32| ((v / len * 0.5 + 0.5) * 255.0).round().clamp(0.0, 255.0) as u8;
            // BGRA
            o[0] = byte(n[2]);
            o[1] = byte(n[1]);
            o[2] = byte(n[0]);
        }
    }
    out
}

// Image maths

/// The image with alpha 255 where it differs from `world` by more than `threshold` in any
/// channel (the skater), 0 elsewhere.
fn matte(image: &[u8], world: &[u8], threshold: u8) -> Vec<u8> {
    let mut out = image.to_vec();
    for (px, w) in out.chunks_exact_mut(4).zip(world.chunks_exact(4)) {
        let diff = (0..3).map(|c| px[c].abs_diff(w[c])).max().unwrap_or(0);
        px[3] = if diff > threshold { 255 } else { 0 };
    }
    out
}

/// Depth buffer values (0..1, perspective) to 16-bit distances: 0 at the camera, 65535 at
/// `max` units and beyond (and the sky).
fn depth16(raw: &[f32], near: f32, far: f32, max: f32) -> Vec<u16> {
    raw.iter()
        .map(|&z| {
            if !(z < 1.0) {
                return u16::MAX;
            }
            let d = near * far / (far - z * (far - near));
            ((d / max).clamp(0.0, 1.0) * 65535.0).round() as u16
        })
        .collect()
}

// GPU side

const INTZ: D3DFORMAT = D3DFORMAT(0x5A54_4E49); // MAKEFOURCC('I','N','T','Z')

/// ps_2_0: `texld r0, t0, s0; mov oC0, r0`. The INTZ depth texture returns the depth in its
/// colour channels.
const COPY_SHADER: [u32; 15] = [
    0xFFFF_0200, // ps_2_0
    0x0200_001F,
    0x8000_0000,
    0xB003_0000, // dcl t0.xy
    0x0200_001F,
    0x9000_0000,
    0xA00F_0800, // dcl_2d s0
    0x0300_0042,
    0x800F_0000,
    0xB0E4_0000,
    0xA0E4_0800, // texld r0, t0, s0
    0x0200_0001,
    0x800F_0800,
    0x80E4_0000, // mov oC0, r0
    0x0000_FFFF, // end
];

struct Gpu {
    dev: IDirect3DDevice9,
    width: u32,
    height: u32,
    /// A plain render target the back buffer is copied to (resolving multisampling), and
    /// its copy in system memory.
    target: IDirect3DSurface9,
    system: IDirect3DSurface9,
    /// Whom the shared readable depth buffer is held for (see `depth_acquire`).
    depth: Option<u8>,
}

// The readable depth buffer, shared by whoever needs it: a capture, a view, the lens.
pub const DEPTH_CAPTURE: u8 = 1;
pub const DEPTH_VIEW: u8 = 2;
pub const DEPTH_LOOK: u8 = 4;

struct SharedDepth {
    gpu: DepthGpu,
    users: u8,
}

unsafe impl Send for SharedDepth {}

static DEPTH: Mutex<Option<SharedDepth>> = Mutex::new(None);

fn shared_depth() -> std::sync::MutexGuard<'static, Option<SharedDepth>> {
    DEPTH.lock().unwrap_or_else(|e| e.into_inner())
}

/// Makes the game draw its depth into a buffer that can be read, for `user` (one of the
/// DEPTH_ bits), from the next frame on.
pub unsafe fn depth_acquire(dev: &IDirect3DDevice9, user: u8) -> Result<()> {
    let mut guard = shared_depth();
    // A depth buffer read in place that the game (reTHAWed) has since made again: follow it.
    if let Some(d) = guard.as_ref().filter(|d| d.gpu.borrowed) {
        let bound = unsafe { dev.GetDepthStencilSurface() }.ok();
        let moved = bound.is_some_and(|b| {
            let mut desc = D3DSURFACE_DESC::default();
            b.as_raw() != d.gpu.surface.as_raw()
                && unsafe { b.GetDesc(&mut desc) }.is_ok()
                && desc.Format == INTZ
                && unsafe { texture_of(&b) }.is_some()
        });
        if moved {
            let users = d.users;
            guard.take();
            drop(guard);
            unsafe { depth_acquire(dev, users)? };
            guard = shared_depth();
        }
    }
    if guard.is_none() {
        let back = unsafe { dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO) }
            .context("no back buffer")?;
        let mut desc = D3DSURFACE_DESC::default();
        unsafe { back.GetDesc(&mut desc)? };
        *guard = Some(SharedDepth {
            gpu: unsafe { DepthGpu::new(dev, desc.Width, desc.Height)? },
            users: 0,
        });
    }
    guard.as_mut().unwrap().users |= user;
    Ok(())
}

/// `user` no longer needs the depth buffer: given back to the game when nobody does.
pub fn depth_release(dev: &IDirect3DDevice9, user: u8) {
    let mut guard = shared_depth();
    if let Some(d) = guard.as_mut() {
        d.users &= !user;
        if d.users == 0 {
            guard.take().unwrap().gpu.release(dev);
        }
    }
}

/// The texture a surface is a level of, if it is one.
unsafe fn texture_of(surface: &IDirect3DSurface9) -> Option<IDirect3DTexture9> {
    use windows::core::Interface;
    let mut out: *mut core::ffi::c_void = std::ptr::null_mut();
    unsafe { surface.GetContainer(&IDirect3DTexture9::IID, &mut out) }.ok()?;
    (!out.is_null()).then(|| unsafe { IDirect3DTexture9::from_raw(out) })
}

/// The readable depth texture, while someone holds it.
pub fn with_depth<R>(f: impl FnOnce(&IDirect3DTexture9) -> R) -> Option<R> {
    shared_depth().as_ref().map(|d| f(&d.gpu.texture))
}

/// The device is going away: the depth buffer with it, for everyone.
fn depth_forget(dev: &IDirect3DDevice9) {
    if let Some(d) = shared_depth().take() {
        d.gpu.release(dev);
    }
}

// Only used on the game's render thread (the hooks); kept in a static for that thread.
unsafe impl Send for Gpu {}

struct DepthGpu {
    texture: IDirect3DTexture9,
    surface: IDirect3DSurface9,
    /// The game's own depth surface, put back when done.
    game: IDirect3DSurface9,
    target: IDirect3DSurface9,
    system: IDirect3DSurface9,
    shader: IDirect3DPixelShader9,
    /// The game's own depth buffer was readable already and is read in place.
    borrowed: bool,
}

impl Gpu {
    unsafe fn new(dev: &IDirect3DDevice9, depth: Option<u8>) -> Result<Self> {
        unsafe {
            let back = dev
                .GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)
                .context("no back buffer")?;
            let mut desc = D3DSURFACE_DESC::default();
            back.GetDesc(&mut desc)?;
            if desc.Format != D3DFMT_X8R8G8B8 && desc.Format != D3DFMT_A8R8G8B8 {
                bail!(
                    "the game draws to a {:?} back buffer, only 8-bit RGB can be captured",
                    desc.Format
                );
            }
            let mut target = None;
            dev.CreateRenderTarget(
                desc.Width,
                desc.Height,
                desc.Format,
                D3DMULTISAMPLE_NONE,
                0,
                false,
                &mut target,
                std::ptr::null_mut(),
            )
            .context("could not create a capture target")?;
            let mut system = None;
            dev.CreateOffscreenPlainSurface(
                desc.Width,
                desc.Height,
                desc.Format,
                D3DPOOL_SYSTEMMEM,
                &mut system,
                std::ptr::null_mut(),
            )
            .context("could not create a capture surface")?;
            if let Some(user) = depth {
                depth_acquire(dev, user)?;
            }
            log::info!(
                "[capture] {}x{} {:?}{}",
                desc.Width,
                desc.Height,
                desc.Format,
                if depth.is_some() { ", depth on" } else { "" }
            );
            Ok(Self {
                dev: dev.clone(),
                width: desc.Width,
                height: desc.Height,
                target: target.context("no capture target")?,
                system: system.context("no capture surface")?,
                depth,
            })
        }
    }

    /// The frame just drawn, BGRA top to bottom.
    unsafe fn read_color(&mut self, dev: &IDirect3DDevice9) -> Result<Vec<u8>> {
        unsafe {
            let back = dev.GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)?;
            dev.StretchRect(
                &back,
                std::ptr::null(),
                &self.target,
                std::ptr::null(),
                D3DTEXF_NONE,
            )
            .context("could not copy the back buffer")?;
            dev.GetRenderTargetData(&self.target, &self.system)
                .context("could not read the back buffer")?;
            let mut out = read_surface(&self.system, self.width, self.height, 4)?;
            // X8R8G8B8 leaves the alpha byte undefined.
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Ok(out)
        }
    }

    /// The depth of the frame just drawn (0..1 as stored), top to bottom.
    unsafe fn read_depth(&mut self, dev: &IDirect3DDevice9) -> Result<Vec<f32>> {
        if self.depth.is_none() {
            bail!("depth is not set up")
        }
        let guard = shared_depth();
        let Some(shared) = guard.as_ref() else {
            bail!("depth is not set up")
        };
        let d = &shared.gpu;
        unsafe {
            fullscreen_pass(
                dev,
                &d.target,
                (self.width, self.height),
                &d.texture,
                &d.shader,
                None,
            )
            .context("could not draw the depth")?;
            dev.GetRenderTargetData(&d.target, &d.system)
                .context("could not read the depth")?;
            let bytes = read_surface(&d.system, self.width, self.height, 4)?;
            Ok(bytes
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect())
        }
    }

    fn release(self) {
        if let Some(user) = self.depth {
            depth_release(&self.dev, user);
        }
    }
}

impl DepthGpu {
    unsafe fn new(dev: &IDirect3DDevice9, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let d3d = dev.GetDirect3D()?;
            let mut params = D3DDEVICE_CREATION_PARAMETERS::default();
            dev.GetCreationParameters(&mut params)?;
            let mut mode = D3DDISPLAYMODE::default();
            dev.GetDisplayMode(0, &mut mode)?;
            d3d.CheckDeviceFormat(
                params.AdapterOrdinal,
                D3DDEVTYPE_HAL,
                mode.Format,
                D3DUSAGE_DEPTHSTENCIL as u32,
                D3DRTYPE_TEXTURE,
                INTZ,
            )
            .context("the graphics driver has no readable depth buffers (INTZ): no Depth pass")?;
            d3d.CheckDeviceFormat(
                params.AdapterOrdinal,
                D3DDEVTYPE_HAL,
                mode.Format,
                D3DUSAGE_RENDERTARGET as u32,
                D3DRTYPE_SURFACE,
                D3DFMT_R32F,
            )
            .context("the graphics driver cannot draw to 32-bit float targets: no Depth pass")?;

            let game = dev
                .GetDepthStencilSurface()
                .context("the game has no depth buffer bound")?;
            let mut desc = D3DSURFACE_DESC::default();
            game.GetDesc(&mut desc)?;

            // Already readable (reTHAWed makes the game's depth buffer an INTZ texture for
            // its own effects: ambient occlusion, motion blur): read it where it is. Swapping
            // in ours would leave reTHAWed's texture holding the last frame for good.
            if desc.Format == INTZ && desc.MultiSampleType == D3DMULTISAMPLE_NONE {
                if let Some(texture) = texture_of(&game) {
                    log::info!("[capture] the game's depth buffer is readable: shared, not swapped");
                    return Ok(Self {
                        texture,
                        surface: game.clone(),
                        game,
                        target: Self::depth_target(dev, width, height)?,
                        system: Self::depth_system(dev, width, height)?,
                        shader: dev
                            .CreatePixelShader(COPY_SHADER.as_ptr())
                            .context("could not create the depth shader")?,
                        borrowed: true,
                    });
                }
            }
            if desc.MultiSampleType != D3DMULTISAMPLE_NONE {
                bail!("the game's depth buffer is multisampled (anti-aliasing on): no Depth pass");
            }
            if desc.Width != width || desc.Height != height {
                log::warn!(
                    "[capture] depth buffer {}x{}, back buffer {width}x{height}",
                    desc.Width,
                    desc.Height
                );
            }
            let mut texture = None;
            dev.CreateTexture(
                desc.Width,
                desc.Height,
                1,
                D3DUSAGE_DEPTHSTENCIL as u32,
                INTZ,
                D3DPOOL_DEFAULT,
                &mut texture,
                std::ptr::null_mut(),
            )
            .context("could not create a readable depth buffer")?;
            let texture = texture.context("no depth texture")?;
            let surface = texture.GetSurfaceLevel(0)?;
            let target = Self::depth_target(dev, width, height)?;
            let system = Self::depth_system(dev, width, height)?;
            let shader = dev
                .CreatePixelShader(COPY_SHADER.as_ptr())
                .context("could not create the depth shader")?;

            // From now on the game draws its depth into ours.
            *DEPTH_SWAP.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((game.as_raw() as usize, surface.as_raw() as usize));
            dev.SetDepthStencilSurface(&surface)?;

            Ok(Self {
                texture,
                surface,
                game,
                target,
                system,
                shader,
                borrowed: false,
            })
        }
    }

    unsafe fn depth_target(
        dev: &IDirect3DDevice9,
        width: u32,
        height: u32,
    ) -> Result<IDirect3DSurface9> {
        let mut target = None;
        unsafe {
            dev.CreateRenderTarget(
                width,
                height,
                D3DFMT_R32F,
                D3DMULTISAMPLE_NONE,
                0,
                false,
                &mut target,
                std::ptr::null_mut(),
            )
        }
        .context("could not create a depth target")?;
        target.context("no depth target")
    }

    unsafe fn depth_system(
        dev: &IDirect3DDevice9,
        width: u32,
        height: u32,
    ) -> Result<IDirect3DSurface9> {
        let mut system = None;
        unsafe {
            dev.CreateOffscreenPlainSurface(
                width,
                height,
                D3DFMT_R32F,
                D3DPOOL_SYSTEMMEM,
                &mut system,
                std::ptr::null_mut(),
            )
        }
        .context("could not create a depth surface")?;
        system.context("no depth surface")
    }

    fn release(self, dev: &IDirect3DDevice9) {
        if self.borrowed {
            // The game's own (and reTHAWed's): nothing was swapped.
            return;
        }
        *DEPTH_SWAP.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // Give the game its own depth buffer back if ours is still bound.
        unsafe {
            if let Ok(bound) = dev.GetDepthStencilSurface() {
                if bound.as_raw() == self.surface.as_raw() {
                    let _ = dev.SetDepthStencilSurface(&self.game);
                }
            }
        }
    }
}

/// Draws `texture` through `shader` over all of `target` (its constant c0 set to `consts`),
/// leaving the device's state as it was. The depth buffer is unbound meanwhile (the
/// readable depth texture cannot be read while bound).
unsafe fn fullscreen_pass(
    dev: &IDirect3DDevice9,
    target: &IDirect3DSurface9,
    (width, height): (u32, u32),
    texture: &IDirect3DTexture9,
    shader: &IDirect3DPixelShader9,
    consts: Option<[f32; 4]>,
) -> Result<()> {
    unsafe {
        let state = dev.CreateStateBlock(D3DSBT_ALL)?;
        let old_target = dev.GetRenderTarget(0).ok();
        let old_depth = dev.GetDepthStencilSurface().ok();

        dev.SetDepthStencilSurface(None)?;
        dev.SetRenderTarget(0, target)?;
        let vp = D3DVIEWPORT9 {
            X: 0,
            Y: 0,
            Width: width,
            Height: height,
            MinZ: 0.0,
            MaxZ: 1.0,
        };
        dev.SetViewport(&vp)?;
        dev.SetVertexShader(None)?;
        dev.SetPixelShader(shader)?;
        if let Some(c) = consts {
            dev.SetPixelShaderConstantF(0, c.as_ptr(), 1)?;
        }
        dev.SetFVF(D3DFVF_XYZRHW | D3DFVF_TEX1)?;
        dev.SetTexture(0, texture)?;
        for (state, value) in [
            (D3DSAMP_MINFILTER, D3DTEXF_POINT.0 as u32),
            (D3DSAMP_MAGFILTER, D3DTEXF_POINT.0 as u32),
            (D3DSAMP_MIPFILTER, D3DTEXF_NONE.0 as u32),
            (D3DSAMP_ADDRESSU, D3DTADDRESS_CLAMP.0 as u32),
            (D3DSAMP_ADDRESSV, D3DTADDRESS_CLAMP.0 as u32),
            (D3DSAMP_SRGBTEXTURE, 0),
        ] {
            dev.SetSamplerState(0, state, value)?;
        }
        for (state, value) in [
            (D3DRS_ZENABLE, 0),
            (D3DRS_ZWRITEENABLE, 0),
            (D3DRS_CULLMODE, D3DCULL_NONE.0 as u32),
            (D3DRS_ALPHABLENDENABLE, 0),
            (D3DRS_ALPHATESTENABLE, 0),
            (D3DRS_STENCILENABLE, 0),
            (D3DRS_SCISSORTESTENABLE, 0),
            (D3DRS_FOGENABLE, 0),
            (D3DRS_COLORWRITEENABLE, 0xF),
            (D3DRS_SRGBWRITEENABLE, 0),
        ] {
            dev.SetRenderState(state, value)?;
        }
        let (w, h) = (width as f32, height as f32);
        #[rustfmt::skip]
        let quad: [f32; 24] = [
            -0.5,     -0.5,     0.0, 1.0, 0.0, 0.0,
            w - 0.5,  -0.5,     0.0, 1.0, 1.0, 0.0,
            -0.5,     h - 0.5,  0.0, 1.0, 0.0, 1.0,
            w - 0.5,  h - 0.5,  0.0, 1.0, 1.0, 1.0,
        ];
        dev.BeginScene()?;
        let drawn = dev.DrawPrimitiveUP(
            D3DPT_TRIANGLESTRIP,
            2,
            quad.as_ptr().cast(),
            (6 * std::mem::size_of::<f32>()) as u32,
        );
        crate::dx_hooks::end_scene_unhooked(dev);

        // Put everything back before checking how it went.
        dev.SetTexture(0, None)?;
        if let Some(t) = &old_target {
            dev.SetRenderTarget(0, t)?;
        }
        dev.SetDepthStencilSurface(old_depth.as_ref())?;
        state.Apply()?;
        drawn?;
        Ok(())
    }
}

/// A locked surface's rows, `bpp` bytes a pixel, top to bottom without padding.
unsafe fn read_surface(surface: &IDirect3DSurface9, w: u32, h: u32, bpp: usize) -> Result<Vec<u8>> {
    unsafe {
        let mut locked = D3DLOCKED_RECT::default();
        surface
            .LockRect(&mut locked, std::ptr::null(), D3DLOCK_READONLY as u32)
            .context("could not lock the capture surface")?;
        let row = w as usize * bpp;
        let mut out = vec![0u8; row * h as usize];
        for y in 0..h as usize {
            let src = (locked.pBits as *const u8).add(y * locked.Pitch as usize);
            std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(y * row), row);
        }
        let _ = surface.UnlockRect();
        Ok(out)
    }
}

// Writing files

enum Job {
    Color {
        pass: &'static str,
        frame: u32,
        size: (u32, u32),
        bgra: Vec<u8>,
        alpha: bool,
    },
    Depth {
        frame: u32,
        size: (u32, u32),
        depth: Vec<u16>,
    },
}

/// Saves frames on a thread of its own (a few frames ahead at most, then the game waits).
struct Writer {
    jobs: Option<SyncSender<Job>>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Writer {
    fn spawn(folder: PathBuf, ffmpeg: Option<PathBuf>, settings: Settings) -> Self {
        let (tx, rx) = sync_channel::<Job>(4);
        let thread = std::thread::spawn(move || write_all(rx, &folder, ffmpeg, &settings));
        Self {
            jobs: Some(tx),
            thread: Some(thread),
        }
    }

    fn send(&mut self, job: Job) -> Result<()> {
        let jobs = self.jobs.as_ref().context("the writer has stopped")?;
        if jobs.send(job).is_err() {
            // The thread ended early: its error says why.
            return Err(self
                .join()
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("the writer stopped")));
        }
        Ok(())
    }

    fn join(&mut self) -> Result<()> {
        self.jobs = None;
        match self.thread.take().map(|t| t.join()) {
            Some(Ok(r)) => r,
            Some(Err(_)) => bail!("the writer crashed"),
            None => Ok(()),
        }
    }

    fn finish(mut self) -> Result<()> {
        self.join()
    }
}

/// One pass's output: an ffmpeg process, or files.
enum Sink {
    Ffmpeg(Child, BufWriter<ChildStdin>),
    Png { prefix: PathBuf },
    Tga { prefix: PathBuf },
}

fn write_all(
    jobs: Receiver<Job>,
    folder: &Path,
    ffmpeg: Option<PathBuf>,
    settings: &Settings,
) -> Result<()> {
    let mut sinks: Vec<(&'static str, Sink)> = Vec::new();
    let result = (|| -> Result<()> {
        for job in jobs {
            match job {
                Job::Color {
                    pass,
                    frame,
                    size: (w, h),
                    bgra,
                    alpha,
                } => {
                    if !sinks.iter().any(|(p, _)| *p == pass) {
                        let sink =
                            open_sink(folder, pass, ffmpeg.as_deref(), settings, (w, h), alpha)?;
                        sinks.push((pass, sink));
                    }
                    let sink = &mut sinks.iter_mut().find(|(p, _)| *p == pass).unwrap().1;
                    write_color(sink, frame, &bgra, (w, h), alpha)?;
                }
                Job::Depth {
                    frame,
                    size: (w, h),
                    depth,
                } => {
                    let path = folder.join(format!("depth_{frame:06}.png"));
                    let mut be = Vec::with_capacity(depth.len() * 2);
                    for v in depth {
                        be.extend_from_slice(&v.to_be_bytes());
                    }
                    write_png(
                        &path,
                        (w, h),
                        png::ColorType::Grayscale,
                        png::BitDepth::Sixteen,
                        &be,
                    )?;
                }
            }
        }
        Ok(())
    })();
    for (pass, sink) in sinks {
        if let Sink::Ffmpeg(mut child, stdin) = sink {
            drop(stdin);
            match child.wait() {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    log::error!("[capture] ffmpeg ({pass}) ended with {s}, see {pass}.ffmpeg.log")
                }
                Err(e) => log::error!("[capture] ffmpeg ({pass}): {e}"),
            }
        }
    }
    result
}

fn open_sink(
    folder: &Path,
    pass: &str,
    ffmpeg: Option<&Path>,
    settings: &Settings,
    (w, h): (u32, u32),
    alpha: bool,
) -> Result<Sink> {
    // Video without alpha support gets the skater pass as PNGs.
    let format = match settings.format {
        Format::H264 if alpha => Format::PngSequence,
        f => f,
    };
    match format {
        Format::PngSequence => Ok(Sink::Png {
            prefix: folder.join(pass),
        }),
        Format::TgaSequence => Ok(Sink::Tga {
            prefix: folder.join(pass),
        }),
        video => {
            let ffmpeg = ffmpeg.context("ffmpeg.exe not found")?;
            let (codec, ext): (&[&str], &str) = match (video, alpha) {
                (Format::ProRes4444, true) => (
                    &[
                        "-c:v",
                        "prores_ks",
                        "-profile:v",
                        "4444",
                        "-pix_fmt",
                        "yuva444p10le",
                        "-vendor",
                        "apl0",
                    ],
                    "mov",
                ),
                (Format::ProRes4444, false) => (
                    &[
                        "-c:v",
                        "prores_ks",
                        "-profile:v",
                        "4444",
                        "-pix_fmt",
                        "yuv444p10le",
                        "-vendor",
                        "apl0",
                    ],
                    "mov",
                ),
                (Format::ProRes422Hq, false) => (
                    &[
                        "-c:v",
                        "prores_ks",
                        "-profile:v",
                        "3",
                        "-pix_fmt",
                        "yuv422p10le",
                        "-vendor",
                        "apl0",
                    ],
                    "mov",
                ),
                // 422 has no alpha: the skater pass goes 4444.
                (Format::ProRes422Hq, true) => (
                    &[
                        "-c:v",
                        "prores_ks",
                        "-profile:v",
                        "4444",
                        "-pix_fmt",
                        "yuva444p10le",
                        "-vendor",
                        "apl0",
                    ],
                    "mov",
                ),
                _ => (
                    &[
                        "-c:v", "libx264", "-preset", "slow", "-crf", "12", "-pix_fmt", "yuv420p",
                    ],
                    "mp4",
                ),
            };
            let log = File::create(folder.join(format!("{pass}.ffmpeg.log")))?;
            let mut cmd = Command::new(ffmpeg);
            cmd.args(["-y", "-hide_banner", "-f", "rawvideo", "-pix_fmt", "bgra"])
                .args(["-s", &format!("{w}x{h}")])
                .args(["-framerate", &settings.fps.to_string()])
                .args(["-i", "-"])
                .args(codec)
                .arg(folder.join(format!("{pass}.{ext}")))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log));
            hide_window(&mut cmd);
            let mut child = cmd.spawn().context("could not start ffmpeg")?;
            let stdin = child.stdin.take().context("no pipe to ffmpeg")?;
            Ok(Sink::Ffmpeg(
                child,
                BufWriter::with_capacity(1 << 22, stdin),
            ))
        }
    }
}

fn write_color(
    sink: &mut Sink,
    frame: u32,
    bgra: &[u8],
    (w, h): (u32, u32),
    alpha: bool,
) -> Result<()> {
    match sink {
        Sink::Ffmpeg(_, pipe) => pipe
            .write_all(bgra)
            .context("ffmpeg stopped taking frames (see its .ffmpeg.log)"),
        Sink::Png { prefix } => {
            let path = PathBuf::from(format!("{}_{frame:06}.png", prefix.display()));
            let (color, bytes) = if alpha {
                (png::ColorType::Rgba, bgra_to(bgra, 4))
            } else {
                (png::ColorType::Rgb, bgra_to(bgra, 3))
            };
            write_png(&path, (w, h), color, png::BitDepth::Eight, &bytes)
        }
        Sink::Tga { prefix } => {
            let path = PathBuf::from(format!("{}_{frame:06}.tga", prefix.display()));
            let mut f = BufWriter::new(File::create(&path)?);
            let mut header = [0u8; 18];
            header[2] = 2; // uncompressed true colour
            header[12..14].copy_from_slice(&(w as u16).to_le_bytes());
            header[14..16].copy_from_slice(&(h as u16).to_le_bytes());
            header[16] = 32;
            header[17] = 0x28; // top-left origin, 8 alpha bits
            f.write_all(&header)?;
            f.write_all(bgra)?;
            f.flush()?;
            Ok(())
        }
    }
}

/// BGRA to RGB (`channels` 3) or RGBA (4).
fn bgra_to(bgra: &[u8], channels: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(bgra.len() / 4 * channels);
    for px in bgra.chunks_exact(4) {
        out.extend_from_slice(&[px[2], px[1], px[0]]);
        if channels == 4 {
            out.push(px[3]);
        }
    }
    out
}

fn write_png(
    path: &Path,
    (w, h): (u32, u32),
    color: png::ColorType,
    depth: png::BitDepth,
    data: &[u8],
) -> Result<()> {
    let file = BufWriter::new(
        File::create(path).with_context(|| format!("could not write {}", path.display()))?,
    );
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(color);
    enc.set_depth(depth);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header()?;
    writer.write_image_data(data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_cover_the_range() {
        let s = Settings {
            start: 1.0,
            end: 2.0,
            fps: 60,
            speed: 0.5,
            ..Default::default()
        };
        // One replay second at half speed is two seconds of output.
        assert_eq!(s.frame_count(), 121);
        assert!((s.time_of(0) - 1.0).abs() < 1e-6);
        assert!((s.time_of(120) - 2.0).abs() < 1e-5);
        assert!((s.time_of(60) - 1.5).abs() < 1e-5);
    }

    #[test]
    fn steps_go_through_both_passes() {
        let s = Settings {
            greenscreen: true,
            ..Default::default()
        };
        let a = Step {
            frame: 0,
            pass: Pass::Main,
        };
        let b = successor(&s, 2, a).unwrap();
        assert_eq!(
            b,
            Step {
                frame: 0,
                pass: Pass::NoSkater
            }
        );
        let c = successor(&s, 2, b).unwrap();
        assert_eq!(
            c,
            Step {
                frame: 1,
                pass: Pass::Main
            }
        );
        let d = successor(&s, 2, c).unwrap();
        assert!(successor(&s, 2, d).is_none());
    }

    #[test]
    fn step_ids_round_trip() {
        for step in [
            Step { frame: 0, pass: Pass::Main },
            Step { frame: 7, pass: Pass::NoSkater },
            Step { frame: 123_456, pass: Pass::Main },
        ] {
            assert_eq!(step_of(step_id(step)), step);
        }
    }

    #[test]
    fn matte_keeps_what_differs() {
        let image = [10, 10, 10, 255, 200, 50, 50, 255];
        let world = [12, 10, 10, 255, 20, 50, 50, 255];
        let m = matte(&image, &world, 6);
        assert_eq!(m[3], 0);
        assert_eq!(m[7], 255);
        assert_eq!(&m[4..7], &[200, 50, 50]);
    }

    #[test]
    fn greenscreen_keeps_the_skater_over_green() {
        let m = [200, 50, 50, 255, 9, 9, 9, 0];
        assert_eq!(greenscreen(&m), [200, 50, 50, 255, 64, 177, 0, 255]);
    }

    #[test]
    fn a_wall_facing_the_camera_is_blue() {
        let (near, far) = (2.0f32, 10_000.0f32);
        let z = far / (far - near) * (1.0 - near / 500.0);
        let n = normals(&[z; 16], (4, 4), near, far, 1.0);
        // The middle pixels face the camera: Z (blue) up, X and Y in the middle.
        let px = &n[(1 * 4 + 1) * 4..(1 * 4 + 1) * 4 + 4];
        assert!(px[0] > 250 && (px[1] as i32 - 128).abs() < 3 && (px[2] as i32 - 128).abs() < 3, "{px:?}");
        // The sky is black.
        assert_eq!(&normals(&[1.0; 4], (2, 2), near, far, 1.0)[..3], &[0, 0, 0]);
    }

    #[test]
    fn a_floor_faces_up() {
        // A floor below the camera, looking straight ahead: farther towards the top of the
        // picture. Rows of the picture: the camera height 100 below, so d = 100 / ny / tan.
        let (near, far, tan) = (2.0f32, 100_000.0f32, 1.0f32);
        let (w, h) = (8usize, 8usize);
        let mut raw = vec![1.0f32; w * h];
        for y in h / 2..h {
            let ny = (y as f32 + 0.5) / h as f32 * 2.0 - 1.0; // below the middle
            let d = 100.0 / (ny * tan);
            let z = far / (far - near) * (1.0 - near / d);
            for x in 0..w {
                raw[y * w + x] = z;
            }
        }
        let n = normals(&raw, (w as u32, h as u32), near, far, tan);
        let px = &n[(6 * w + 4) * 4..(6 * w + 4) * 4 + 4];
        // Y (green) up, X in the middle.
        assert!(px[1] > 250 && (px[2] as i32 - 128).abs() < 3, "{px:?}");
    }

    #[test]
    fn depth_is_linear_distance() {
        let (near, far) = (2.0, 10_000.0);
        // The stored value for a point 1500 units away.
        let d: f32 = 1500.0;
        let z = far / (far - near) * (1.0 - near / d);
        let v = depth16(&[z, 1.0], near, far, 3000.0);
        assert!((v[0] as i32 - 32768).abs() < 40, "{}", v[0]);
        assert_eq!(v[1], u16::MAX);
    }
}
