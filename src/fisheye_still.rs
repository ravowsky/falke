//! A fisheye still at full quality: the picture is put together from several ordinary views
//! instead of blowing one up.
//!
//! The live fisheye bends one frame the game draws very wide (up to 150° across), so its
//! middle is made of few pixels and gets enlarged several times: soft and pixelated. Here
//! the camera stays where it is and the game draws a set of narrower views round it, each
//! one as sharp in its middle as the still needs (the world held still, each view given a
//! few frames to settle so effects that lag behind the camera catch up). Each pixel of the
//! still then looks up its direction in the views that see it (blended where they overlap)
//! with the same equisolid mapping, colour fringes and vignette as the live lens, at up to
//! four times the screen's size, supersampled, and is saved as a PNG under `Captures`.
//!
//! Timing is as for a video capture: the view set up in `EndScene` shows in the frames drawn
//! after it, and is read at `Present` once it has been shown `settle` times.

use std::{path::PathBuf, sync::Mutex, thread::JoinHandle};

use anyhow::{Context, Result, bail};
use nalgebra_glm as glm;
use windows::Win32::Graphics::Direct3D9::*;

use crate::{
    camera::CameraPose,
    final_image, game,
    look::{self, LensSettings},
    video,
};

// Settings

#[derive(Clone, Debug, PartialEq)]
pub struct StillSettings {
    /// File name (without .png) under `Captures\Fisheye stills`.
    pub name: String,
    /// The still's size, in times the screen's.
    pub scale: u32,
    /// Frames each view is drawn (the world held still) before it is read.
    pub settle: u32,
    /// Read the views after ReShade and its add-ons (see `final_image`).
    pub final_image: bool,
    /// How many of the views' pixels make one of the still's across its middle (1: as many,
    /// more is sharper and takes more views).
    pub detail: f32,
}

impl Default for StillSettings {
    fn default() -> Self {
        Self {
            name: "fisheye".into(),
            scale: 2,
            settle: 20,
            final_image: false,
            detail: 1.2,
        }
    }
}

/// Where stills go: `Captures\Fisheye stills` next to the game.
pub fn folder() -> PathBuf {
    video::folder_of("Fisheye stills")
}

// The running still

/// One view of the set: its turn from the camera, and what was read of it.
struct View {
    /// Camera-relative turn (the freecam looks along -z, +y up, +x right).
    turn: glm::Quat,
    image: Option<Vec<u8>>,
}

struct Session {
    settings: StillSettings,
    lens: LensSettings,
    base: CameraPose,
    /// tan(half the view across / up) each view is drawn with.
    tan_x: f32,
    tan_y: f32,
    views: Vec<View>,
    /// The view set up at the last `EndScene`, and how often it has been presented.
    current: usize,
    shown: u32,
    size: (u32, u32),
    out_size: (u32, u32),
    gpu: Option<ReadGpu>,
    /// An id for `final_image` (one per view per still).
    serial: u64,
}

pub struct Status {
    pub running: bool,
    pub done: usize,
    pub total: usize,
    /// The view set is being put together (after all views were read).
    pub composing: bool,
    pub message: Option<String>,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static COMPOSE: Mutex<Option<JoinHandle<Result<PathBuf>>>> = Mutex::new(None);
static LAST: Mutex<Option<String>> = Mutex::new(None);
static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 40);

fn session() -> std::sync::MutexGuard<'static, Option<Session>> {
    SESSION.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_last(m: String) {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
}

/// A still is being drawn (the views): the lens draws nothing over them, the world is held.
pub fn running() -> bool {
    session().is_some()
}

/// The overlay is kept out of the views when they are read after ReShade.
pub fn hides_overlay() -> bool {
    session().as_ref().is_some_and(|s| s.settings.final_image)
}

pub fn status() -> Status {
    let composing = COMPOSE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|h| !h.is_finished());
    // A finished composition reports here.
    {
        let mut c = COMPOSE.lock().unwrap_or_else(|e| e.into_inner());
        if c.as_ref().is_some_and(|h| h.is_finished()) {
            let h = c.take().unwrap();
            match h.join() {
                Ok(Ok(path)) => {
                    log::info!("[still] saved {}", path.display());
                    set_last(format!("Saved {}", path.display()));
                }
                Ok(Err(e)) => {
                    log::error!("[still] {e:#}");
                    set_last(format!("Failed: {e:#}"));
                }
                Err(_) => set_last("Failed: the still's thread panicked".into()),
            }
        }
    }
    let message = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match session().as_ref() {
        Some(s) => Status {
            running: true,
            done: s.views.iter().filter(|v| v.image.is_some()).count(),
            total: s.views.len(),
            composing,
            message,
        },
        None => Status {
            running: false,
            done: 0,
            total: 0,
            composing,
            message,
        },
    }
}

/// Start a still with the lens as it is set now, from where the freecam is now.
pub fn start(settings: StillSettings, lens: &LensSettings) -> Result<()> {
    if running() {
        bail!("a still is already being taken");
    }
    if COMPOSE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|h| !h.is_finished())
    {
        bail!("the last still is still being put together");
    }
    if video::status().is_some_and(|s| s.running) {
        bail!("a video capture is running");
    }
    if !game::in_freecam() {
        bail!("take it from the freecam");
    }
    let base = game::camera().context("no camera yet")?;
    if !lens.enabled || lens.projection != look::Projection::Fisheye {
        bail!("set the lens to Fisheye first");
    }
    if settings.name.trim().is_empty() {
        bail!("give the still a name");
    }
    if settings.final_image {
        final_image::connect().map_err(|e| anyhow::anyhow!("{e} (or untick After ReShade)"))?;
        final_image::reset();
    }
    let (w, h) = look::screen_size().context("no frame drawn yet")?;
    let scale = settings.scale.clamp(1, 4);
    let out_size = (w * scale, h * scale);

    // The views: sharp enough that one of the still's pixels in its middle takes `detail`
    // of theirs, at most 90° across.
    let aspect = h as f32 / w as f32;
    let unit = if lens.circular { aspect } else { 1.0 };
    let half = lens.fisheye_fov.clamp(60.0, 220.0).to_radians() * 0.5;
    let out_px_per_rad = (out_size.0 as f32 * 0.5) * unit / (2.0 * (half * 0.5).sin());
    let tan_x =
        ((w as f32 * 0.5) / (out_px_per_rad * settings.detail.clamp(0.5, 3.0))).clamp(0.2, 1.0);
    let tan_y = tan_x * aspect;
    let turns = plan_views(lens, aspect, tan_x, tan_y);
    if turns.len() > 120 {
        bail!(
            "that needs {} views: lower the size or the detail, or narrow the fisheye",
            turns.len()
        );
    }
    log::info!(
        "[still] {}x{} from {} views of {:.1}° across",
        out_size.0,
        out_size.1,
        turns.len(),
        (2.0 * tan_x.atan()).to_degrees()
    );
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *session() = Some(Session {
        settings: StillSettings { scale, ..settings },
        lens: lens.clone(),
        base,
        tan_x,
        tan_y,
        views: turns
            .into_iter()
            .map(|turn| View { turn, image: None })
            .collect(),
        current: 0,
        shown: 0,
        size: (w, h),
        out_size,
        gpu: None,
        serial: SERIAL.fetch_add(1 << 8, std::sync::atomic::Ordering::Relaxed),
    });
    Ok(())
}

/// Stop the still being taken (nothing is saved).
pub fn cancel() {
    if let Some(s) = session().take() {
        finish(s);
        set_last("Cancelled".into());
    }
}

fn finish(mut s: Session) {
    if let Some(g) = s.gpu.take() {
        drop(g);
    }
    if s.settings.final_image {
        final_image::reset();
    }
}

/// From the UI's update (in `EndScene`), after its own camera: the view to draw next. The
/// world is held still and the camera turned for it.
pub fn apply_plan() -> bool {
    let guard = session();
    let Some(s) = guard.as_ref() else {
        return false;
    };
    let Some(view) = s.views.get(s.current) else {
        return true;
    };
    let base: glm::Quat = s.base.orientation.into();
    let pose = CameraPose {
        position: s.base.position,
        orientation: (base * view.turn).into(),
        fov: (2.0 * s.tan_x.atan()).to_degrees(),
    };
    game::set_time_scale(0.0);
    game::set_camera(&pose);
    game::set_fov(pose.fov);
    true
}

/// At `Present`, before the overlay: reads the view just drawn once it has settled.
pub fn on_present(dev: &IDirect3DDevice9) {
    let mut guard = session();
    let Some(s) = guard.as_mut() else {
        return;
    };
    match unsafe { present(s, dev) } {
        Err(e) => {
            let s = guard.take().unwrap();
            drop(guard);
            finish(s);
            log::error!("[still] {e:#}");
            set_last(format!("Failed: {e:#}"));
        }
        Ok(true) => {
            // All views read: put the still together off the game's thread.
            let s = guard.take().unwrap();
            drop(guard);
            let job = Compose {
                lens: s.lens.clone(),
                tan_x: s.tan_x,
                tan_y: s.tan_y,
                size: s.size,
                out_size: s.out_size,
                views: s
                    .views
                    .iter()
                    .map(|v| (v.turn, v.image.clone().unwrap_or_default()))
                    .collect(),
                path: unique_path(&s.settings.name),
            };
            finish(s);
            *COMPOSE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::thread::spawn(move || job.run()));
        }
        Ok(false) => {}
    }
}

/// Reads the current view when it is due. `true` when all views have been read.
unsafe fn present(s: &mut Session, dev: &IDirect3DDevice9) -> Result<bool> {
    if s.current >= s.views.len() {
        return Ok(true);
    }
    s.shown += 1;
    let id = s.serial + s.current as u64;
    if s.settings.final_image {
        if s.shown > s.settings.settle {
            final_image::want(Some(id));
        }
        let (frames, error) = final_image::take();
        if let Some(e) = error {
            bail!("final image: {e}");
        }
        for f in frames {
            if f.id == id && s.views[s.current].image.is_none() {
                if (f.width, f.height) != s.size {
                    bail!("the picture changed size while the still was taken");
                }
                s.views[s.current].image = Some(f.bgra);
            }
        }
        if s.views[s.current].image.is_none() && s.shown > s.settings.settle + 300 {
            bail!("no final image from ReShade (untick After ReShade to read the game's own)");
        }
    } else if s.shown > s.settings.settle {
        if s.gpu.is_none() {
            s.gpu = Some(unsafe { ReadGpu::new(dev)? });
        }
        let g = s.gpu.as_mut().unwrap();
        if (g.width, g.height) != s.size {
            bail!("the picture changed size while the still was taken");
        }
        s.views[s.current].image = Some(unsafe { g.read(dev)? });
    }
    if s.views[s.current].image.is_some() {
        final_image::want(None);
        s.current += 1;
        s.shown = 0;
    }
    Ok(s.current >= s.views.len())
}

fn unique_path(name: &str) -> PathBuf {
    let dir = folder();
    let base = name.trim();
    let mut path = dir.join(format!("{base}.png"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} {n}.png"));
        n += 1;
    }
    path
}

// Which views

/// The camera-relative direction (x right, y up, -z ahead) the fisheye shows at a point of
/// the picture (half widths from the middle, y down, in the same units), if any.
fn fisheye_dir(lens: &LensSettings, p: [f32; 2], aspect: f32) -> Option<glm::Vec3> {
    let unit = if lens.circular { aspect } else { 1.0 };
    let half = lens.fisheye_fov.clamp(60.0, 220.0).to_radians() * 0.5;
    let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
    if lens.circular && r > unit {
        return None;
    }
    let s = r / unit * (half * 0.5).sin();
    if s >= 1.0 {
        return None;
    }
    let theta = 2.0 * s.asin();
    let (st, ct) = theta.sin_cos();
    let (dx, dy) = if r > 0.0 {
        (p[0] / r, p[1] / r)
    } else {
        (0.0, 0.0)
    };
    Some(glm::vec3(st * dx, -st * dy, -ct))
}

/// A turn that looks along `d` (yaw about up, then pitch), keeping the horizon level.
fn turn_towards(d: &glm::Vec3) -> glm::Quat {
    let pitch = d.y.clamp(-1.0, 1.0).asin();
    let yaw = (-d.x).atan2(-d.z);
    glm::quat_angle_axis(yaw, &glm::vec3(0.0, 1.0, 0.0))
        * glm::quat_angle_axis(pitch, &glm::vec3(1.0, 0.0, 0.0))
}

/// Where a direction lands in a view (-1..1 across and down), if in front of it.
fn project(turn: &glm::Quat, tan_x: f32, tan_y: f32, d: &glm::Vec3) -> Option<(f32, f32)> {
    let l = glm::quat_rotate_vec3(&glm::quat_conjugate(turn), d);
    if l.z >= -1e-4 {
        return None;
    }
    Some((l.x / -l.z / tan_x, -l.y / -l.z / tan_y))
}

/// Views (turns from the camera) that together see every direction the still shows, each
/// direction well inside one of them (so the overlaps can be blended).
fn plan_views(lens: &LensSettings, aspect: f32, tan_x: f32, tan_y: f32) -> Vec<glm::Quat> {
    const INNER: f32 = 0.72;
    let mut dirs = Vec::new();
    let (nx, ny) = (72, (72.0 * aspect).ceil() as i32);
    for j in 0..=ny {
        for i in 0..=nx {
            let p = [
                i as f32 * 2.0 / nx as f32 - 1.0,
                (j as f32 * 2.0 / ny as f32 - 1.0) * aspect,
            ];
            if let Some(d) = fisheye_dir(lens, p, aspect) {
                dirs.push(d);
            }
        }
    }
    // The middle first (most ahead: lowest z), then outwards: each new view goes where
    // nothing sees well yet.
    dirs.sort_by(|a, b| a.z.partial_cmp(&b.z).unwrap_or(std::cmp::Ordering::Equal));
    let mut turns: Vec<glm::Quat> = Vec::new();
    for d in &dirs {
        let seen = turns.iter().any(|t| {
            project(t, tan_x, tan_y, d).is_some_and(|(u, v)| u.abs() < INNER && v.abs() < INNER)
        });
        if !seen {
            turns.push(turn_towards(d));
        }
    }
    turns
}

// Putting it together

struct Compose {
    lens: LensSettings,
    tan_x: f32,
    tan_y: f32,
    size: (u32, u32),
    out_size: (u32, u32),
    views: Vec<(glm::Quat, Vec<u8>)>,
    path: PathBuf,
}

impl Compose {
    fn run(self) -> Result<PathBuf> {
        let (ow, oh) = self.out_size;
        let aspect = oh as f32 / ow as f32;
        let unit = if self.lens.circular { aspect } else { 1.0 };
        let spread = self.lens.chromatic * 0.012;
        let vignette = self.lens.vignette;
        let px = 2.0 / ow as f32;
        let mut out = vec![0u8; (ow * oh * 3) as usize];
        // 2x2 samples a pixel.
        const SUB: [[f32; 2]; 4] = [[0.25, 0.25], [0.75, 0.25], [0.25, 0.75], [0.75, 0.75]];
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(16);
        let rows_per = (oh as usize).div_ceil(threads);
        std::thread::scope(|scope| {
            for (t, chunk) in out.chunks_mut(rows_per * ow as usize * 3).enumerate() {
                let this = &self;
                scope.spawn(move || {
                    let y0 = t * rows_per;
                    for (ry, row) in chunk.chunks_mut(ow as usize * 3).enumerate() {
                        let y = (y0 + ry) as f32;
                        for x in 0..ow as usize {
                            let mut c = [0f32; 3];
                            for s in SUB {
                                let p = [
                                    (x as f32 + s[0]) * px - 1.0,
                                    ((y + s[1]) * 2.0 / oh as f32 - 1.0) * aspect,
                                ];
                                if spread > 0.0 {
                                    for (ch, k) in
                                        [(0usize, 1.0 + spread), (1, 1.0), (2, 1.0 - spread)]
                                    {
                                        c[ch] += this.sample([p[0] * k, p[1] * k], aspect)[ch];
                                    }
                                } else {
                                    let s = this.sample(p, aspect);
                                    for ch in 0..3 {
                                        c[ch] += s[ch];
                                    }
                                }
                            }
                            for v in &mut c {
                                *v *= 0.25;
                            }
                            // The circle's soft edge.
                            let pc = [
                                (x as f32 + 0.5) * px - 1.0,
                                ((y + 0.5) * 2.0 / oh as f32 - 1.0) * aspect,
                            ];
                            let r = (pc[0] * pc[0] + pc[1] * pc[1]).sqrt();
                            let mut shown = 1.0;
                            if this.lens.circular {
                                shown = 1.0 - smoothstep(unit - 3.0 * px, unit, r);
                            }
                            // The corners darker, as the live lens does it.
                            let corner = (pc[0] * pc[0] + pc[1] * pc[1]) / (1.0 + aspect * aspect);
                            let dark = lerp(
                                1.0,
                                (1.0 - corner * corner * 1.2).clamp(0.0, 1.0)
                                    * (1.0 - 0.35 * corner),
                                vignette,
                            );
                            let o = x * 3;
                            for ch in 0..3 {
                                row[o + ch] =
                                    (c[ch] * shown * dark).round().clamp(0.0, 255.0) as u8;
                            }
                        }
                    }
                });
            }
        });
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("could not create {}", dir.display()))?;
        }
        let file = std::io::BufWriter::new(
            std::fs::File::create(&self.path)
                .with_context(|| format!("could not write {}", self.path.display()))?,
        );
        let mut enc = png::Encoder::new(file, ow, oh);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header()?;
        w.write_image_data(&out)?;
        Ok(self.path)
    }

    /// The still's colour (red, green, blue) at a point (half widths from the middle): the
    /// views that see its direction, blended by how far inside them it is.
    fn sample(&self, p: [f32; 2], aspect: f32) -> [f32; 3] {
        let Some(d) = fisheye_dir(&self.lens, p, aspect) else {
            return [0.0; 3];
        };
        let (w, h) = self.size;
        let mut sum = [0f32; 3];
        let mut total = 0.0;
        // (the view it is nearest the middle of, for where no view quite reaches)
        let mut nearest: Option<(usize, f32, f32, f32)> = None;
        for (i, (turn, image)) in self.views.iter().enumerate() {
            let Some((u, v)) = project(turn, self.tan_x, self.tan_y, &d) else {
                continue;
            };
            let edge = u.abs().max(v.abs());
            if edge < 1.0 {
                // Fully in up to 70% out from the middle, fading to nothing at the edge.
                let wgt = 1.0 - smoothstep(0.7, 0.98, edge);
                if wgt > 0.0 {
                    let c = bilinear(image, w, h, u, v);
                    for k in 0..3 {
                        sum[k] += wgt * c[k];
                    }
                    total += wgt;
                }
            }
            if nearest.is_none_or(|n| edge < n.1) {
                nearest = Some((i, edge, u, v));
            }
        }
        if total > 0.0 {
            return [sum[0] / total, sum[1] / total, sum[2] / total];
        }
        match nearest {
            Some((i, _, u, v)) => bilinear(
                &self.views[i].1,
                w,
                h,
                u.clamp(-1.0, 1.0),
                v.clamp(-1.0, 1.0),
            ),
            None => [0.0; 3],
        }
    }
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// A BGRA image's colour (red, green, blue) at (u, v) in -1..1 (across, down), bilinear.
fn bilinear(image: &[u8], w: u32, h: u32, u: f32, v: f32) -> [f32; 3] {
    if image.is_empty() {
        return [0.0; 3];
    }
    let x = ((u * 0.5 + 0.5) * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let y = ((v * 0.5 + 0.5) * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let mut out = [0f32; 3];
    for (ch, o) in out.iter_mut().enumerate() {
        // BGRA: red is byte 2, blue byte 0.
        let b = 2 - ch;
        let at = |xx: u32, yy: u32| image[((yy * w + xx) * 4) as usize + b] as f32;
        let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
        let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
        *o = top * (1.0 - fy) + bottom * fy;
    }
    out
}

// Reading the game's frame

struct ReadGpu {
    width: u32,
    height: u32,
    target: IDirect3DSurface9,
    system: IDirect3DSurface9,
}

unsafe impl Send for ReadGpu {}

impl ReadGpu {
    unsafe fn new(dev: &IDirect3DDevice9) -> Result<Self> {
        unsafe {
            let back = dev
                .GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)
                .context("no back buffer")?;
            let mut desc = D3DSURFACE_DESC::default();
            back.GetDesc(&mut desc)?;
            if desc.Format != D3DFMT_X8R8G8B8 && desc.Format != D3DFMT_A8R8G8B8 {
                bail!(
                    "the game draws to a {:?} back buffer, only 8-bit RGB can be read",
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
            .context("could not create a target to read the view from")?;
            let mut system = None;
            dev.CreateOffscreenPlainSurface(
                desc.Width,
                desc.Height,
                desc.Format,
                D3DPOOL_SYSTEMMEM,
                &mut system,
                std::ptr::null_mut(),
            )
            .context("could not create a surface to read the view into")?;
            Ok(Self {
                width: desc.Width,
                height: desc.Height,
                target: target.context("no target")?,
                system: system.context("no surface")?,
            })
        }
    }

    /// The frame just drawn, BGRA top to bottom.
    unsafe fn read(&mut self, dev: &IDirect3DDevice9) -> Result<Vec<u8>> {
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
            let mut locked = D3DLOCKED_RECT::default();
            self.system
                .LockRect(&mut locked, std::ptr::null(), D3DLOCK_READONLY as u32)
                .context("could not lock the read surface")?;
            let row = self.width as usize * 4;
            let mut out = vec![0u8; row * self.height as usize];
            for y in 0..self.height as usize {
                let src = (locked.pBits as *const u8).add(y * locked.Pitch as usize);
                std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(y * row), row);
            }
            let _ = self.system.UnlockRect();
            Ok(out)
        }
    }
}

/// The device was reset: the read surfaces are gone with it.
pub fn on_reset() {
    if let Some(s) = session().as_mut() {
        s.gpu = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fisheye(fov: f32) -> LensSettings {
        LensSettings {
            enabled: true,
            projection: look::Projection::Fisheye,
            fisheye_fov: fov,
            ..Default::default()
        }
    }

    #[test]
    fn the_middle_looks_ahead() {
        let d = fisheye_dir(&fisheye(160.0), [0.0, 0.0], 0.5625).unwrap();
        assert!((d - glm::vec3(0.0, 0.0, -1.0)).norm() < 1e-5);
    }

    #[test]
    fn a_turn_faces_its_direction() {
        let d = glm::vec3(0.4, 0.3, -0.8).normalize();
        let t = turn_towards(&d);
        let (u, v) = project(&t, 0.5, 0.3, &d).unwrap();
        assert!(u.abs() < 1e-4 && v.abs() < 1e-4, "{u} {v}");
    }

    #[test]
    fn every_direction_is_seen() {
        let lens = fisheye(180.0);
        let aspect = 0.5625;
        let turns = plan_views(&lens, aspect, 0.45, 0.45 * aspect);
        assert!(!turns.is_empty() && turns.len() < 120, "{}", turns.len());
        for j in 0..=20 {
            for i in 0..=20 {
                let p = [i as f32 / 10.0 - 1.0, (j as f32 / 10.0 - 1.0) * aspect];
                if let Some(d) = fisheye_dir(&lens, p, aspect) {
                    assert!(turns.iter().any(|t| {
                        project(t, 0.45, 0.45 * aspect, &d)
                            .is_some_and(|(u, v)| u.abs() < 1.0 && v.abs() < 1.0)
                    }));
                }
            }
        }
    }
}
