//! The lens: what the camera's glass does to the picture, drawn over each frame the game
//! draws (before it is captured, and before falke's overlay).
//!
//! - **Lens**: a focal length (14 to 135 mm on a full-frame camera, 36 mm across) that sets
//!   the freecam's field of view, or a fisheye (from a wider view the game draws); barrel or
//!   pincushion distortion, colour fringing and a vignette.
//! - **Depth of field**: a lens blur from the depth buffer, its strength from the focal
//!   length (the lens's, if it follows it) and the f-number; focused at a distance or on the
//!   skater; round or bladed bokeh.
//! - **Lens flare**: from the brightest lights found in the picture each frame, or from a
//!   point of the picture: a glow, rays, an anamorphic streak, ghosts and a halo.
//! - **Lens dirt**: dust, smudges or water drops (or an image of dirt), seen only where light
//!   catches them: by the bright parts of the picture and by the flare's lights.
//!
//! Order, as on a real camera: depth of field, then flare and dirt, then the lens bends the
//! whole picture (with its fringes and darker corners). The shaders are HLSL (shader model
//! 3), compiled when first needed with the system's d3dcompiler_47.dll.

use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU32, Ordering},
};

use anyhow::{Context, Result, bail};
use windows::{
    Win32::Graphics::{
        Direct3D::{Fxc::D3DCompile, ID3DBlob},
        Direct3D9::*,
    },
    core::PCSTR,
};

use crate::video;

// Settings

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Projection {
    Rectilinear,
    /// Equisolid.
    Fisheye,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LensSettings {
    pub enabled: bool,
    pub projection: Projection,
    /// mm on a full-frame camera (36 mm across).
    pub focal_length: f32,
    /// Rectilinear: the freecam's field of view from the focal length (else the camera's own).
    pub sets_fov: bool,
    /// Fisheye: degrees across the picture (or the circle).
    pub fisheye_fov: f32,
    /// Fisheye: the whole circle in the picture's height, black round it.
    pub circular: bool,
    /// Fisheye: the widest view (degrees across) the game is asked to draw. A wider one
    /// covers more of the picture, but the middle is then made of fewer of its pixels
    /// (blown up, pixelated); past it the edges stretch.
    pub fisheye_max_view: f32,
    /// Smooth the game's jagged edges before the lens enlarges them (fisheye).
    pub smooth_edges: bool,
    /// -1 pincushion to 1 barrel.
    pub distortion: f32,
    /// 0 to 1: colour fringes toward the edges.
    pub chromatic: f32,
    /// 0 to 1: darker corners.
    pub vignette: f32,
}

impl Default for LensSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            projection: Projection::Rectilinear,
            focal_length: 35.0,
            sets_fov: true,
            fisheye_fov: 160.0,
            circular: false,
            fisheye_max_view: 150.0,
            smooth_edges: true,
            distortion: 0.03,
            chromatic: 0.1,
            vignette: 0.15,
        }
    }
}

/// A lens to start from: (name, projection, focal length, distortion, chromatic, vignette).
pub const LENS_PRESETS: [(&str, Projection, f32, f32, f32, f32); 10] = [
    ("Fisheye", Projection::Fisheye, 8.0, 0.0, 0.35, 0.3),
    ("14 mm", Projection::Rectilinear, 14.0, 0.25, 0.25, 0.3),
    ("18 mm", Projection::Rectilinear, 18.0, 0.15, 0.2, 0.25),
    ("22 mm", Projection::Rectilinear, 22.0, 0.1, 0.18, 0.22),
    ("24 mm", Projection::Rectilinear, 24.0, 0.08, 0.15, 0.2),
    ("35 mm", Projection::Rectilinear, 35.0, 0.03, 0.1, 0.15),
    ("50 mm", Projection::Rectilinear, 50.0, 0.0, 0.05, 0.12),
    ("85 mm", Projection::Rectilinear, 85.0, -0.04, 0.05, 0.1),
    ("100 mm", Projection::Rectilinear, 100.0, -0.05, 0.04, 0.09),
    ("135 mm", Projection::Rectilinear, 135.0, -0.06, 0.03, 0.08),
];

impl LensSettings {
    pub fn apply_preset(&mut self, i: usize) {
        let (_, projection, f, distortion, chromatic, vignette) =
            LENS_PRESETS[i.min(LENS_PRESETS.len() - 1)];
        self.projection = projection;
        if projection == Projection::Rectilinear {
            self.focal_length = f;
        }
        self.distortion = distortion;
        self.chromatic = chromatic;
        self.vignette = vignette;
    }

    /// The focal length the depth of field takes (a fisheye's from its view).
    pub fn equivalent_focal_length(&self) -> f32 {
        match self.projection {
            Projection::Rectilinear => self.focal_length,
            // An equisolid fisheye: r = 2 f sin(theta / 2), half the frame (18 mm) at half
            // its view.
            Projection::Fisheye => {
                18.0 / (2.0 * (self.fisheye_fov.clamp(60.0, 220.0).to_radians() / 4.0).sin())
            }
        }
    }
}

/// The horizontal field of view (degrees) of a rectilinear lens of this focal length.
pub fn fov_of(focal_length: f32) -> f32 {
    (2.0 * (18.0 / focal_length.max(1.0)).atan()).to_degrees()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusMode {
    /// At `focus_distance`.
    Distance,
    /// On the skater, wherever it is.
    Skater,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DofSettings {
    pub enabled: bool,
    pub focus: FocusMode,
    /// Game units (inches).
    pub focus_distance: f32,
    /// The f-number: smaller blurs more.
    pub aperture: f32,
    /// The lens's focal length (if the lens is on), else `focal_length`.
    pub follow_lens: bool,
    pub focal_length: f32,
    /// Times the blur the lens gives.
    pub amount: f32,
    /// The biggest the blur may get, as a part of the picture's width.
    pub max_size: f32,
    /// 0 round, else the number of aperture blades.
    pub blades: u32,
    /// How much bright spots stand out in the blur.
    pub highlights: f32,
    /// Samples a pixel (more: smoother, slower).
    pub quality: u32,
}

impl Default for DofSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            focus: FocusMode::Skater,
            focus_distance: 300.0,
            aperture: 2.8,
            follow_lens: true,
            focal_length: 50.0,
            amount: 1.0,
            max_size: 0.025,
            blades: 0,
            highlights: 1.0,
            quality: 48,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlareSource {
    /// The brightest lights of each frame, found in the picture.
    Auto,
    /// A point of the picture.
    Point,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlareSettings {
    pub enabled: bool,
    pub source: FlareSource,
    /// Point: 0 to 1 across and down.
    pub point: [f32; 2],
    /// Auto: how many lights at most, how bright a light must be (0 to 1), how far apart
    /// two are (a part of the picture's height).
    pub auto_lights: u32,
    pub auto_threshold: f32,
    pub auto_separation: f32,
    pub intensity: f32,
    /// Take each light's own colour (Auto), else `color`.
    pub light_color: bool,
    pub color: [f32; 3],
    pub glow: f32,
    pub glow_size: f32,
    pub rays: u32,
    pub ray_amount: f32,
    pub ray_length: f32,
    pub ray_rotation: f32,
    pub ray_sharpness: f32,
    pub streak: f32,
    pub streak_length: f32,
    pub streak_color: [f32; 3],
    pub ghosts: u32,
    pub ghost_amount: f32,
    pub ghost_size: f32,
    pub ghost_spacing: f32,
    pub ghost_rainbow: f32,
    pub halo: f32,
    pub halo_radius: f32,
    pub halo_rainbow: f32,
}

impl Default for FlareSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            source: FlareSource::Auto,
            point: [0.5, 0.3],
            auto_lights: 3,
            auto_threshold: 0.85,
            auto_separation: 0.12,
            intensity: 1.0,
            light_color: true,
            color: [1.0, 0.85, 0.65],
            glow: 0.6,
            glow_size: 0.1,
            rays: 6,
            ray_amount: 0.4,
            ray_length: 0.3,
            ray_rotation: 0.0,
            ray_sharpness: 0.6,
            streak: 0.5,
            streak_length: 0.6,
            streak_color: [0.45, 0.65, 1.0],
            ghosts: 6,
            ghost_amount: 0.3,
            ghost_size: 0.05,
            ghost_spacing: 0.3,
            ghost_rainbow: 0.5,
            halo: 0.0,
            halo_radius: 0.35,
            halo_rainbow: 0.7,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtStyle {
    Dust,
    Smudges,
    Grime,
    WaterDrops,
    Image,
}

impl DirtStyle {
    pub const ALL: [DirtStyle; 5] = [
        DirtStyle::Dust,
        DirtStyle::Smudges,
        DirtStyle::Grime,
        DirtStyle::WaterDrops,
        DirtStyle::Image,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DirtStyle::Dust => "Dust",
            DirtStyle::Smudges => "Smudges",
            DirtStyle::Grime => "Dust and smudges",
            DirtStyle::WaterDrops => "Water drops",
            DirtStyle::Image => "An image",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtBlend {
    Add,
    Screen,
    Lighten,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirtSettings {
    pub enabled: bool,
    pub style: DirtStyle,
    /// Image: a picture of dirt, light on black (as dirt textures are). PNG.
    pub image_path: String,
    pub image_rotation: f32,
    pub image_scale: f32,
    pub blend: DirtBlend,
    /// How bright the dirt is where it is lit.
    pub amount: f32,
    /// 0 to 1: how bright the picture must be to light the dirt.
    pub threshold: f32,
    /// 0 to 1: how far from a bright spot the dirt is lit.
    pub spread: f32,
    /// 0 to 1: how much dirt.
    pub density: f32,
    /// The specks' and drops' size.
    pub size: f32,
    /// 0 to 1: how blurred (out of focus) it is.
    pub softness: f32,
    pub seed: u32,
    pub tint: [f32; 3],
    /// How much the flare's lights light it.
    pub flare_light: f32,
    /// How far from a flare's light (a part of the picture's height).
    pub flare_spread: f32,
}

impl Default for DirtSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            style: DirtStyle::Grime,
            image_path: String::new(),
            image_rotation: 0.0,
            image_scale: 1.0,
            blend: DirtBlend::Add,
            amount: 1.0,
            threshold: 0.6,
            spread: 0.5,
            density: 0.5,
            size: 1.0,
            softness: 0.5,
            seed: 1,
            tint: [1.0, 1.0, 1.0],
            flare_light: 1.0,
            flare_spread: 0.5,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Look {
    pub lens: LensSettings,
    pub dof: DofSettings,
    pub flare: FlareSettings,
    pub dirt: DirtSettings,
}

impl Look {
    fn draws_anything(&self) -> bool {
        self.dof.enabled || self.flare.enabled || self.dirt.enabled || self.lens_draws()
    }

    /// Whether the lens itself changes the picture (bends, fringes or darkens it).
    fn lens_draws(&self) -> bool {
        let l = &self.lens;
        l.enabled
            && (l.projection == Projection::Fisheye
                || l.distortion.abs() > 0.001
                || l.chromatic > 0.0
                || l.vignette > 0.0)
    }
}

static LOOK: Mutex<Option<Look>> = Mutex::new(None);
/// Where the depth of field is focused now (game units), set each frame by the UI.
static FOCUS: AtomicU32 = AtomicU32::new(0);
/// The back buffer's size, once a frame has been drawn: width << 16 | height.
static SIZE: AtomicU32 = AtomicU32::new(0);
static ERROR: Mutex<Option<String>> = Mutex::new(None);

pub fn look() -> Look {
    LOOK.lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

pub fn set_look(look: &Look) {
    *LOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(look.clone());
}

/// The distance the depth of field focuses at this frame (game units).
pub fn set_focus(distance: f32) {
    FOCUS.store(distance.max(1.0).to_bits(), Ordering::Relaxed);
}

/// Why the lens could not be drawn (its shaders, a missing image...).
pub fn error() -> Option<String> {
    ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_error(e: Option<String>) {
    let mut guard = ERROR.lock().unwrap_or_else(|e| e.into_inner());
    if *guard != e {
        if let Some(e) = &e {
            log::warn!("[lens] {e}");
        }
        *guard = e;
    }
}

/// The back buffer's size (once the lens has drawn a frame).
pub fn screen_size() -> Option<(u32, u32)> {
    let s = SIZE.load(Ordering::Relaxed);
    let (w, h) = (s >> 16, s & 0xffff);
    (w > 0 && h > 0).then_some((w, h))
}

/// Height / width of the picture (9/16 until a frame has been drawn).
fn aspect() -> f32 {
    let s = SIZE.load(Ordering::Relaxed);
    let (w, h) = (s >> 16, s & 0xffff);
    if w == 0 { 9.0 / 16.0 } else { h as f32 / w as f32 }
}

/// The field of view (degrees across) the freecam should draw with for the lens, if the
/// lens sets it: the focal length's, or what the fisheye needs to cover the picture.
pub fn render_fov(look: &Look) -> Option<f32> {
    let l = &look.lens;
    if !l.enabled {
        return None;
    }
    match l.projection {
        Projection::Rectilinear => l.sets_fov.then(|| fov_of(l.focal_length)),
        Projection::Fisheye => {
            Some((2.0 * fisheye_render_tan(l, aspect()).atan()).to_degrees())
        }
    }
}

/// How much a fisheye enlarges the game's picture in the middle (1: pixel for pixel).
pub fn fisheye_center_zoom(l: &LensSettings) -> f32 {
    let aspect = aspect();
    let unit = if l.circular { aspect } else { 1.0 };
    let half = l.fisheye_fov.clamp(60.0, 220.0).to_radians() * 0.5;
    // Near the middle the angle is r / unit * 2 sin(half / 2); the game's picture puts it
    // at tan(angle) / render tan.
    let angle_per_r = 2.0 * (half * 0.5).sin() / unit;
    fisheye_render_tan(l, aspect) / angle_per_r
}

/// The fisheye's angle (radians) at a point of the picture (in half widths from the
/// middle, y in the same units), or none outside the circle.
fn fisheye_angle(l: &LensSettings, point: [f32; 2], aspect: f32) -> Option<f32> {
    let unit = if l.circular { aspect } else { 1.0 };
    let half = l.fisheye_fov.clamp(60.0, 220.0).to_radians() * 0.5;
    let r = (point[0] * point[0] + point[1] * point[1]).sqrt();
    if l.circular && r > unit {
        return None;
    }
    let s = r / unit * (half * 0.5).sin();
    (s < 1.0).then(|| 2.0 * s.asin())
}

/// tan(half the view across) the game must draw for the fisheye to cover the picture (at
/// most `fisheye_max_view` across).
fn fisheye_render_tan(l: &LensSettings, aspect: f32) -> f32 {
    let max_half = (l.fisheye_max_view.clamp(60.0, 150.0) * 0.5).to_radians();
    let (mut need_x, mut need_y) = (0.01f32, 0.01f32);
    const STEPS: i32 = 32;
    for j in 0..=STEPS {
        for i in 0..=STEPS {
            let p = [
                i as f32 * 2.0 / STEPS as f32 - 1.0,
                (j as f32 * 2.0 / STEPS as f32 - 1.0) * aspect,
            ];
            let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
            let Some(angle) = fisheye_angle(l, p, aspect) else { continue };
            if r <= 0.0 {
                continue;
            }
            let t = angle.min(max_half).tan();
            need_x = need_x.max(t * (p[0] / r).abs());
            need_y = need_y.max(t * (p[1] / r).abs());
        }
    }
    need_x.max(need_y / aspect.max(0.01)).min(max_half.tan())
}

// Shaders

const VERTEX_SHADER: &str = r#"
float4 offset : register(c0);
struct VO { float4 pos : POSITION; float2 uv : TEXCOORD0; };
VO main(float3 pos : POSITION, float2 uv : TEXCOORD0)
{
    VO o;
    o.pos = float4(pos.xy + offset.xy, 0.0, 1.0);
    o.uv = uv;
    return o;
}
"#;

/// A quarter of the size: four bilinear taps, each the mean of four pixels.
const DOWN_SHADER: &str = r#"
sampler2D source : register(s0);
float4 texel : register(c0);
float4 main(float2 uv : TEXCOORD0) : COLOR
{
    float2 t = texel.xy;
    float3 c = tex2D(source, uv + t * float2(-1.0, -1.0)).rgb + tex2D(source, uv + t * float2(1.0, -1.0)).rgb
             + tex2D(source, uv + t * float2(-1.0, 1.0)).rgb + tex2D(source, uv + t * float2(1.0, 1.0)).rgb;
    return float4(c * 0.25, 1.0);
}
"#;

const DOF_SHADER: &str = r#"
sampler2D scene : register(s0);
sampler2D depthBuffer : register(s1);
float4 k0 : register(c0); // near, far, focus distance, blur radius (uv across) for |1 - focus / distance| = 1
float4 k1 : register(c1); // aspect (width / height), largest radius (uv across), blades, highlights
float4 k2 : register(c2); // blade rotation, a pixel (uv across), samples, 0

float distanceAt(float2 uv)
{
    float z = tex2Dlod(depthBuffer, float4(uv, 0.0, 0.0)).r;
    return z >= 0.99999 ? 10000000.0 : k0.x * k0.y / (k0.y - z * (k0.y - k0.x));
}
float radiusAt(float d) { return min(k0.w * abs(1.0 - k0.z / d), k1.y); }
// how far out the aperture's edge is at an angle (1 round)
float aperture(float a)
{
    if (k1.z < 2.5)
        return 1.0;
    float seg = 6.2831853 / k1.z;
    float x = a - k2.x;
    x = x - seg * floor(x / seg) - seg * 0.5;
    return cos(seg * 0.5) / cos(x);
}
float4 main(float2 uv : TEXCOORD0) : COLOR
{
    float d = distanceAt(uv);
    float r = radiusAt(d);
    float4 centre = tex2Dlod(scene, float4(uv, 0.0, 0.0));
    if (r < k2.y * 0.5)
        return centre;
    float3 sum = 0.0;
    float total = 0.0;
    [loop] for (int i = 0; i < 160; i++)
    {
        if (i >= k2.z)
            break;
        float f = (i + 0.5) / k2.z;
        float a = i * 2.39996323;
        float along = sqrt(f) * aperture(a);
        float dist = along * r;
        float2 at = uv + float2(cos(a), sin(a)) * dist * float2(1.0, k1.x);
        float dt = distanceAt(at);
        // what's in front blurs over what's behind it with its own blur; what's behind
        // reaches no further than this pixel's
        float rt = dt < d ? radiusAt(dt) : min(radiusAt(dt), r);
        float w = saturate((rt - dist) / max(k2.y, 0.00001) + 1.0);
        float3 c = tex2Dlod(scene, float4(at, 0.0, 0.0)).rgb;
        float luma = dot(c, float3(0.299, 0.587, 0.114));
        w *= 1.0 + k1.w * 4.0 * luma * luma * luma * luma;
        sum += c * w;
        total += w;
    }
    return float4(sum / max(total, 0.0001), 1.0);
}
"#;

/// The flare and the dirt, added to the picture.
const COMPOSITE_SHADER: &str = r#"
sampler2D scene : register(s0);
sampler2D glowNear : register(s1);
sampler2D glowWide : register(s2);
sampler2D dirtImage : register(s3);
float4 k0 : register(c0);   // aspect (width / height), lights, intensity, flare on
float4 lights[4] : register(c1);      // x, y (uv), strength, 0
float4 lightColors[4] : register(c5); // rgb, 0
float4 k9 : register(c9);   // glow, glow size, rays, ray amount
float4 k10 : register(c10); // ray length, ray rotation, ray sharpness, streak
float4 k11 : register(c11); // streak length, streak colour
float4 k12 : register(c12); // ghosts, ghost amount, ghost size, ghost spacing
float4 k13 : register(c13); // ghost rainbow, halo, halo radius, halo rainbow
float4 k14 : register(c14); // dirt on, style, amount, threshold
float4 k15 : register(c15); // tint, density
float4 k16 : register(c16); // size, softness, seed, has image
float4 k17 : register(c17); // image aspect, image rotation, image scale, flare light
float4 k18 : register(c18); // spread, blend, flare spread, 0

float hash(float2 p) { return frac(sin(dot(p, float2(127.1, 311.7))) * 43758.5453); }
float2 hash2(float2 p) { return frac(sin(float2(dot(p, float2(127.1, 311.7)), dot(p, float2(269.5, 183.3)))) * 43758.5453); }
float noise(float2 p)
{
    float2 i = floor(p);
    float2 f = frac(p);
    float2 u = f * f * (3.0 - 2.0 * f);
    return lerp(lerp(hash(i), hash(i + float2(1.0, 0.0)), u.x), lerp(hash(i + float2(0.0, 1.0)), hash(i + float2(1.0, 1.0)), u.x), u.y);
}
float fbm(float2 p)
{
    float sum = 0.0;
    float weight = 0.5;
    for (int i = 0; i < 4; i++)
    {
        sum += noise(p) * weight;
        p = p * 2.03 + 17.0;
        weight *= 0.5;
    }
    return sum;
}
float3 hue(float h) { return saturate(abs(frac(h + float3(0.0, 2.0 / 3.0, 1.0 / 3.0)) * 6.0 - 3.0) - 1.0); }

// soft round specks scattered on a grid of cells (one at most in each): their brightness, with a brighter rim
float specks(float2 p, float cells, float radius, float present, float rim, float layer)
{
    p *= cells;
    float2 cell = floor(p);
    float result = 0.0;
    [loop] for (int y = -1; y <= 1; y++)
    {
        [loop] for (int x = -1; x <= 1; x++)
        {
            float2 c = cell + float2(x, y);
            float2 key = c + k16.z * 7.31 + layer * 31.7;
            float2 centre = c + hash2(key);
            float r = radius * lerp(0.35, 1.0, hash(key + 9.7));
            float dd = length(p - centre) / r;
            float edge = lerp(0.04, 0.5, k16.y);
            float disc = 1.0 - smoothstep(1.0 - edge, 1.0, dd);
            float ring = disc * smoothstep(0.3, 1.0, dd);
            float shown = hash(key + 3.1) <= present ? 1.0 : 0.0;
            result += shown * lerp(disc, ring * 1.6, rim) * lerp(0.25, 1.0, hash(key + 5.3));
        }
    }
    return result;
}

float3 dirt(float2 uv)
{
    float style = k14.y;
    float aspect = k0.x;
    if (style > 3.5)
    {
        if (k16.w < 0.5)
            return 0.0;
        // the image covering the picture (cropped, not stretched), turned and scaled about its centre
        float2 a = (uv - 0.5) * float2(aspect, 1.0);
        float c = cos(k17.y);
        float s = sin(k17.y);
        a = float2(a.x * c - a.y * s, a.x * s + a.y * c) / max(k17.z, 0.05);
        float2 cover = k17.x > aspect ? float2(k17.x, 1.0) : float2(aspect, aspect / k17.x);
        float2 at = a / cover + 0.5;
        float inside = (at.x >= 0.0 && at.y >= 0.0 && at.x <= 1.0 && at.y <= 1.0) ? 1.0 : 0.0;
        return tex2Dlod(dirtImage, float4(at, 0.0, 0.0)).rgb * inside;
    }
    float2 p = (uv - 0.5) * float2(aspect, 1.0) + k16.z * 0.137;
    float scale = 1.0 / max(k16.x, 0.05);
    float density = k15.w;
    float result = 0.0;
    if (style < 0.5 || (style > 1.5 && style < 2.5))
    {
        float present = lerp(0.08, 0.6, density);
        result += specks(p, 5.0 * scale, 0.45, present * 0.6, 0.25, 0.0) * 0.9;
        result += specks(p, 11.0 * scale, 0.4, present, 0.15, 1.0) * 0.6;
        result += specks(p, 26.0 * scale, 0.35, present, 0.0, 2.0) * 0.35;
    }
    if (style > 0.5 && style < 2.5)
    {
        float patches = smoothstep(lerp(0.75, 0.4, density), 0.85, fbm(p * 2.2 + 4.0));
        float2 wipe = float2(p.x * 0.6 + p.y * 0.8, p.y * 0.6 - p.x * 0.8);
        float streaks = smoothstep(lerp(0.7, 0.45, density), 0.9, fbm(wipe * float2(1.5, 9.0) + 11.0));
        float detail = lerp(0.6, 1.0, noise(p * 40.0));
        result += (patches * 0.8 + streaks * 0.5) * detail * (style > 1.5 ? 0.7 : 1.0);
    }
    if (style > 2.5)
    {
        float present = lerp(0.1, 0.65, density);
        result += specks(p, 4.0 * scale, 0.42, present * 0.7, 0.75, 3.0) * 0.9;
        result += specks(p, 9.0 * scale, 0.38, present, 0.6, 4.0) * 0.6;
        result += specks(p, 20.0 * scale, 0.3, present, 0.3, 5.0) * 0.3;
    }
    return result;
}

// a hexagon's edge distance (negative inside)
float hexagon(float2 p, float r)
{
    p = abs(p);
    return max(p.x * 0.866025 + p.y * 0.5, p.y) - r;
}

float3 flareOf(float2 uv, float4 light, float3 colour)
{
    float aspect = k0.x;
    float2 d = (uv - light.xy) * float2(aspect, 1.0);
    float r = length(d);
    float3 result = 0.0;
    // the glow
    result += colour * k9.x * exp(-r * r / max(k9.y * k9.y, 0.000001));
    // the rays (a starburst)
    if (k9.z > 0.5)
    {
        float a = atan2(d.y, d.x) + k10.y;
        float spokes = pow(abs(cos(a * k9.z * 0.5)), lerp(2.0, 60.0, k10.z));
        result += colour * k9.w * spokes * exp(-r / max(k10.x * 0.3, 0.0001)) * saturate(1.0 - r / max(k10.x, 0.0001));
    }
    // the anamorphic streak, across
    if (k10.w > 0.0)
        result += k11.yzw * k10.w * exp(-(d.y * d.y) / 0.00002) * exp(-abs(d.x) / max(k11.x * 0.4, 0.0001));
    // the ghosts, along the line from the light through the picture's centre
    float2 axis = float2(0.5, 0.5) - light.xy;
    [loop] for (int i = 0; i < 12; i++)
    {
        if (i >= k12.x)
            break;
        float2 at = light.xy + axis * (2.0 * (i + 1) * k12.w);
        float size = k12.z * (0.5 + hash(float2(i, 1.7)));
        float edge = hexagon((uv - at) * float2(aspect, 1.0), size);
        float g = 1.0 - smoothstep(-size * 0.2, 0.0, edge);
        float3 c = lerp(colour, hue(i * 0.17 + 0.1), k13.x);
        result += c * g * k12.y * 0.5;
    }
    // the halo: a ring about the point halfway to the picture's centre
    if (k13.y > 0.0)
    {
        float2 h = lerp(light.xy, float2(0.5, 0.5), 0.5);
        float hr = length((uv - h) * float2(aspect, 1.0));
        float x = (hr - k13.z) / (k13.z * 0.08 + 0.0001);
        result += lerp(colour, hue(hr * 3.0), k13.w) * exp(-x * x) * k13.y * 0.4;
    }
    return result * light.z * k0.z;
}

float4 main(float2 uv : TEXCOORD0) : COLOR
{
    float3 original = tex2Dlod(scene, float4(uv, 0.0, 0.0)).rgb;
    float3 added = 0.0;
    float3 flareLight = 0.0;
    float aspect = k0.x;
    [loop] for (int i = 0; i < 4; i++)
    {
        if (i >= k0.y)
            break;
        if (k0.w > 0.5)
            added += flareOf(uv, lights[i], lightColors[i].rgb);
        float2 d = (uv - lights[i].xy) * float2(aspect, 1.0);
        flareLight += lightColors[i].rgb * lights[i].z * exp(-dot(d, d) / max(k18.z * k18.z, 0.0001));
    }
    float3 color = original + added;
    if (k14.x > 0.5)
    {
        // the bright parts, blurred (near and wide), light the dirt
        float3 nearGlow = tex2Dlod(glowNear, float4(uv, 0.0, 0.0)).rgb;
        float3 wideGlow = tex2Dlod(glowWide, float4(uv, 0.0, 0.0)).rgb;
        float3 bright = lerp(nearGlow, wideGlow, k18.x);
        float3 lit = max(bright - k14.w, 0.0) / max(1.0 - k14.w, 0.05) + flareLight * k17.w;
        float3 layer = max(dirt(uv) * lit * k15.rgb * k14.z, 0.0);
        float3 o = saturate(color);
        float3 l = saturate(layer);
        if (k18.y < 0.5)
            color = color + layer;
        else if (k18.y < 1.5)
            color = 1.0 - (1.0 - o) * (1.0 - l);
        else
            color = max(color, layer);
    }
    return float4(color, 1.0);
}
"#;

/// Smooths jagged edges (FXAA, the simple kind) before the lens enlarges them.
const SMOOTH_SHADER: &str = r#"
sampler2D frame : register(s0);
float4 k0 : register(c0); // a pixel (uv)
float3 at(float2 uv) { return tex2Dlod(frame, float4(uv, 0.0, 0.0)).rgb; }
float luma(float3 c) { return dot(c, float3(0.299, 0.587, 0.114)); }
float4 main(float2 uv : TEXCOORD0) : COLOR
{
    float2 t = k0.xy;
    float3 m = at(uv);
    float lNW = luma(at(uv + t * float2(-1.0, -1.0)));
    float lNE = luma(at(uv + t * float2(1.0, -1.0)));
    float lSW = luma(at(uv + t * float2(-1.0, 1.0)));
    float lSE = luma(at(uv + t * float2(1.0, 1.0)));
    float lM = luma(m);
    float lMin = min(lM, min(min(lNW, lNE), min(lSW, lSE)));
    float lMax = max(lM, max(max(lNW, lNE), max(lSW, lSE)));
    if (lMax - lMin < max(0.0312, lMax * 0.125))
        return float4(m, 1.0);
    float2 dir = float2(-((lNW + lNE) - (lSW + lSE)), (lNW + lSW) - (lNE + lSE));
    float reduce = max((lNW + lNE + lSW + lSE) * 0.03125, 1.0 / 128.0);
    float scale = 1.0 / (min(abs(dir.x), abs(dir.y)) + reduce);
    dir = clamp(dir * scale, -8.0, 8.0) * t;
    float3 a = 0.5 * (at(uv + dir * (1.0 / 3.0 - 0.5)) + at(uv + dir * (2.0 / 3.0 - 0.5)));
    float3 b = a * 0.5 + 0.25 * (at(uv - dir * 0.5) + at(uv + dir * 0.5));
    float lB = luma(b);
    return float4((lB < lMin || lB > lMax) ? a : b, 1.0);
}
"#;

const LENS_SHADER: &str = r#"
sampler2D frame : register(s0);
float4 k0 : register(c0); // aspect (height / width), projection (0 rectilinear, 1 fisheye), bend, fit
float4 k1 : register(c1); // fisheye: half its view, tan(half the view the game drew), circular; chromatic
float4 k2 : register(c2); // vignette, a pixel (uv across), texture size
float4 k3 : register(c3); // 1 / texture size, 0, 0

// Catmull-Rom from 5 bilinear taps: where the lens enlarges the picture (a fisheye's
// middle) it stays smooth, where bilinear shows each source pixel as a soft square
float3 sharp(float2 uv)
{
    float2 pos = uv * k2.zw;
    float2 tc1 = floor(pos - 0.5) + 0.5;
    float2 f = pos - tc1;
    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);
    float2 w12 = w1 + w2;
    float2 tc0 = (tc1 - 1.0) * k3.xy;
    float2 tc3 = (tc1 + 2.0) * k3.xy;
    float2 tc12 = (tc1 + w2 / w12) * k3.xy;
    float3 c = tex2Dlod(frame, float4(tc12.x, tc0.y, 0.0, 0.0)).rgb * (w12.x * w0.y)
             + tex2Dlod(frame, float4(tc0.x, tc12.y, 0.0, 0.0)).rgb * (w0.x * w12.y)
             + tex2Dlod(frame, float4(tc12, 0.0, 0.0)).rgb * (w12.x * w12.y)
             + tex2Dlod(frame, float4(tc3.x, tc12.y, 0.0, 0.0)).rgb * (w3.x * w12.y)
             + tex2Dlod(frame, float4(tc12.x, tc3.y, 0.0, 0.0)).rgb * (w12.x * w3.y);
    return max(c / (w12.x * w0.y + w0.x * w12.y + w12.x * w12.y + w3.x * w12.y + w12.x * w3.y), 0.0);
}

// where to read for a point (half widths from the middle, y the same units), and how much of it is there
float3 source(float2 p)
{
    float aspect = k0.x;
    if (k0.y < 0.5)
    {
        float2 q = p * (1.0 + k0.z * dot(p, p)) / k0.w;
        return float3(0.5 + 0.5 * q.x, 0.5 + 0.5 * q.y / aspect, 1.0);
    }
    float unit = k1.z > 0.5 ? aspect : 1.0;
    float r = length(p);
    float s = r / unit * sin(k1.x * 0.5);
    float shown = (k1.z > 0.5 ? 1.0 - smoothstep(unit - 3.0 * k2.y, unit, r) : 1.0) * (1.0 - smoothstep(0.985, 1.0, s));
    float theta = 2.0 * asin(min(s, 0.9999));
    float2 direction = r > 0.0 ? p / r : float2(0.0, 0.0);
    float2 q = direction * tan(min(theta, 1.5533)) / k1.y;
    // past what the game drew: its edge, stretched (the sampler clamps)
    return float3(0.5 + 0.5 * q.x, 0.5 + 0.5 * q.y / aspect, shown);
}
float4 main(float2 uv : TEXCOORD0) : COLOR
{
    float aspect = k0.x;
    float2 p = (uv * 2.0 - 1.0) * float2(1.0, aspect);
    float spread = k1.w * 0.012;
    float3 r = source(p * (1.0 + spread));
    float3 g = source(p);
    float3 b = source(p * (1.0 - spread));
    float3 color;
    if (k1.w > 0.0)
        color = float3(sharp(r.xy).r * r.z, sharp(g.xy).g * g.z, sharp(b.xy).b * b.z);
    else
        color = sharp(g.xy) * g.z;
    // the corners darker (as cos^4 of a wide lens's angle, eased)
    float corner = dot(p, p) / (1.0 + aspect * aspect);
    color *= lerp(1.0, saturate(1.0 - corner * corner * 1.2) * (1.0 - 0.35 * corner), k2.x);
    return float4(color, 1.0);
}
"#;

fn compile(source: &str, name: &str, target: &str) -> Result<Vec<u32>> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let name_c = std::ffi::CString::new(name)?;
        let target_c = std::ffi::CString::new(target)?;
        let result = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR(name_c.as_ptr().cast()),
            None,
            None,
            PCSTR(c"main".as_ptr().cast()),
            PCSTR(target_c.as_ptr().cast()),
            1 << 15, // D3DCOMPILE_OPTIMIZATION_LEVEL3
            0,
            &mut code,
            Some(&mut errors),
        );
        let message = errors.map(|e| {
            let bytes =
                std::slice::from_raw_parts(e.GetBufferPointer() as *const u8, e.GetBufferSize());
            String::from_utf8_lossy(bytes).trim_end_matches('\0').trim().to_owned()
        });
        if let Err(e) = result {
            bail!(
                "could not compile the {name} shader: {}",
                message.unwrap_or_else(|| e.to_string())
            );
        }
        let code = code.context("the shader compiler gave nothing")?;
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer() as *const u8, code.GetBufferSize());
        Ok(bytes
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect())
    }
}

// GPU

/// A render-target texture and its surface.
struct Target {
    texture: IDirect3DTexture9,
    surface: IDirect3DSurface9,
    width: u32,
    height: u32,
}

impl Target {
    unsafe fn new(dev: &IDirect3DDevice9, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let mut t = None;
            dev.CreateTexture(
                width.max(1),
                height.max(1),
                1,
                D3DUSAGE_RENDERTARGET as u32,
                D3DFMT_A8R8G8B8,
                D3DPOOL_DEFAULT,
                &mut t,
                std::ptr::null_mut(),
            )
            .context("could not create a lens texture")?;
            let texture = t.context("no lens texture")?;
            let surface = texture.GetSurfaceLevel(0)?;
            Ok(Self {
                texture,
                surface,
                width: width.max(1),
                height: height.max(1),
            })
        }
    }
}

struct Shaders {
    vs: IDirect3DVertexShader9,
    down: IDirect3DPixelShader9,
    dof: IDirect3DPixelShader9,
    composite: IDirect3DPixelShader9,
    lens: IDirect3DPixelShader9,
    smooth: IDirect3DPixelShader9,
}

struct DirtImage {
    path: String,
    texture: IDirect3DTexture9,
    aspect: f32,
}

struct Gpu {
    width: u32,
    height: u32,
    shaders: Shaders,
    scene: Target,
    work: [Target; 2],
    /// The picture at a quarter, a sixteenth and a 64th of its size (the glow, the lights).
    g4: Target,
    g16: Target,
    g64: Target,
    g64_system: IDirect3DSurface9,
    dirt: Option<DirtImage>,
    /// The last frame's lights (for smoothing).
    lights: Vec<Light>,
}

unsafe impl Send for Gpu {}

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);

fn gpu() -> MutexGuard<'static, Option<Gpu>> {
    GPU.lock().unwrap_or_else(|e| e.into_inner())
}

/// The device is being reset (or the lens turned off): its resources go.
pub fn on_reset(dev: &IDirect3DDevice9) {
    gpu().take();
    video::depth_release(dev, video::DEPTH_LOOK);
}

impl Gpu {
    unsafe fn new(dev: &IDirect3DDevice9, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let vs_code = compile(VERTEX_SHADER, "vertex", "vs_3_0")?;
            let ps = |src: &str, name: &str| -> Result<IDirect3DPixelShader9> {
                let code = compile(src, name, "ps_3_0")?;
                dev.CreatePixelShader(code.as_ptr())
                    .with_context(|| format!("could not create the {name} shader"))
            };
            let shaders = Shaders {
                vs: dev
                    .CreateVertexShader(vs_code.as_ptr())
                    .context("could not create the vertex shader")?,
                down: ps(DOWN_SHADER, "downsample")?,
                dof: ps(DOF_SHADER, "depth of field")?,
                composite: ps(COMPOSITE_SHADER, "flare and dirt")?,
                lens: ps(LENS_SHADER, "lens")?,
                smooth: ps(SMOOTH_SHADER, "edge smoothing")?,
            };
            let g64 = Target::new(dev, width.div_ceil(64), height.div_ceil(64))?;
            let mut system = None;
            dev.CreateOffscreenPlainSurface(
                g64.width,
                g64.height,
                D3DFMT_A8R8G8B8,
                D3DPOOL_SYSTEMMEM,
                &mut system,
                std::ptr::null_mut(),
            )
            .context("could not create the light finder's surface")?;
            log::info!("[lens] set up for {width}x{height}");
            Ok(Self {
                width,
                height,
                shaders,
                scene: Target::new(dev, width, height)?,
                work: [Target::new(dev, width, height)?, Target::new(dev, width, height)?],
                g4: Target::new(dev, width.div_ceil(4), height.div_ceil(4))?,
                g16: Target::new(dev, width.div_ceil(16), height.div_ceil(16))?,
                g64,
                g64_system: system.context("no light finder surface")?,
                dirt: None,
                lights: Vec::new(),
            })
        }
    }
}

/// A light the flare comes from.
#[derive(Clone, Copy, Debug)]
struct Light {
    /// uv
    at: [f32; 2],
    strength: f32,
    color: [f32; 3],
}

/// Draws the lens over the frame just drawn (in the back buffer).
pub unsafe fn on_present(dev: &IDirect3DDevice9) {
    let mut look = look();
    if crate::fisheye_still::running() {
        // The views of a fisheye still: only the depth of field (at the lens's focal
        // length); the still bends, fringes and darkens them itself.
        if look.dof.follow_lens && look.lens.enabled {
            look.dof.focal_length = look.lens.equivalent_focal_length();
            look.dof.follow_lens = false;
        }
        look.lens.enabled = false;
        look.flare.enabled = false;
        look.dirt.enabled = false;
    }
    if !look.draws_anything() {
        if gpu().is_some() {
            on_reset(dev);
        }
        return;
    }
    if let Err(e) = unsafe { apply(dev, &look) } {
        set_error(Some(format!("{e:#}")));
    } else {
        set_error(None);
    }
}

unsafe fn apply(dev: &IDirect3DDevice9, look: &Look) -> Result<()> {
    unsafe {
        let back = dev
            .GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO)
            .context("no back buffer")?;
        let mut desc = D3DSURFACE_DESC::default();
        back.GetDesc(&mut desc)?;
        SIZE.store((desc.Width << 16) | (desc.Height & 0xffff), Ordering::Relaxed);

        // The depth buffer, for the depth of field (from the next frame on).
        if look.dof.enabled {
            video::depth_acquire(dev, video::DEPTH_LOOK)?;
        } else {
            video::depth_release(dev, video::DEPTH_LOOK);
        }

        let mut guard = gpu();
        if guard
            .as_ref()
            .is_some_and(|g| g.width != desc.Width || g.height != desc.Height)
        {
            guard.take();
        }
        if guard.is_none() {
            *guard = Some(Gpu::new(dev, desc.Width, desc.Height)?);
        }
        let g = guard.as_mut().unwrap();

        // The dirt's image, loaded when it changes.
        if look.dirt.enabled && look.dirt.style == DirtStyle::Image {
            let path = look.dirt.image_path.trim();
            if g.dirt.as_ref().is_none_or(|d| d.path != path) {
                g.dirt = None;
                if !path.is_empty() {
                    g.dirt = Some(load_image(dev, path)?);
                }
            }
        }

        let state = dev.CreateStateBlock(D3DSBT_ALL)?;
        let old_target = dev.GetRenderTarget(0).ok();
        let old_depth = dev.GetDepthStencilSurface().ok();
        let result = draw_all(dev, g, look, &back);
        dev.SetTexture(0, None)?;
        dev.SetTexture(1, None)?;
        dev.SetTexture(2, None)?;
        dev.SetTexture(3, None)?;
        if let Some(t) = &old_target {
            dev.SetRenderTarget(0, t)?;
        }
        dev.SetDepthStencilSurface(old_depth.as_ref())?;
        state.Apply()?;
        result
    }
}

unsafe fn draw_all(
    dev: &IDirect3DDevice9,
    g: &mut Gpu,
    look: &Look,
    back: &IDirect3DSurface9,
) -> Result<()> {
    unsafe {
        let (w, h) = (g.width as f32, g.height as f32);
        dev.SetDepthStencilSurface(None)?;
        dev.StretchRect(back, std::ptr::null(), &g.scene.surface, std::ptr::null(), D3DTEXF_NONE)
            .context("could not copy the frame")?;
        // Which texture holds the picture so far: the scene, or one of the two work ones.
        let mut current: Option<usize> = None;
        macro_rules! src {
            () => {
                match current {
                    None => &g.scene,
                    Some(i) => &g.work[i],
                }
            };
        }
        let next = |current: Option<usize>| match current {
            Some(0) => 1,
            _ => 0,
        };

        // Depth of field.
        if look.dof.enabled {
            let ok = video::with_depth(|depth| -> Result<()> {
                let d = &look.dof;
                let (near, far) = crate::game::depth_range().unwrap_or((2.0, 100_000.0));
                let focus = f32::from_bits(FOCUS.load(Ordering::Relaxed)).max(1.0);
                let f = if d.follow_lens && look.lens.enabled {
                    look.lens.equivalent_focal_length()
                } else {
                    d.focal_length
                };
                // The blur's diameter on the sensor (mm) is f^2 / (N (S - f)) |1 - S / D|;
                // its radius across the picture (uv) that over 36 mm, halved. S in mm: game
                // units are inches.
                let s_mm = (focus * 25.4).max(f * 1.01);
                let scale = f * f / (d.aperture.max(0.5) * (s_mm - f)) / 72.0 * d.amount;
                let i = next(current);
                draw(
                    dev,
                    &g.work[i],
                    &g.shaders,
                    &g.shaders_dof(),
                    &[(0, &src!().texture, true), (1, depth, false)],
                    &[
                        [near, far, focus, scale],
                        [w / h, d.max_size * 0.5, d.blades as f32, d.highlights],
                        [0.0, 1.0 / w, d.quality.clamp(8, 160) as f32, 0.0],
                    ],
                )?;
                current = Some(i);
                Ok(())
            });
            if let Some(r) = ok {
                r?;
            }
        }

        // Flare and dirt.
        if look.flare.enabled || look.dirt.enabled {
            // The glow: the picture at a quarter, a sixteenth and a 64th of its size.
            for (from, to) in [(src!(), &g.g4), (&g.g4, &g.g16), (&g.g16, &g.g64)] {
                draw(
                    dev,
                    to,
                    &g.shaders,
                    &g.shaders.down,
                    &[(0, &from.texture, true)],
                    &[[1.0 / from.width as f32, 1.0 / from.height as f32, 0.0, 0.0]],
                )?;
            }
            let lights = lights_now(dev, g, look)?;
            let f = &look.flare;
            let dd = &look.dirt;
            let mut consts = vec![[0f32; 4]; 19];
            consts[0] = [w / h, lights.len() as f32, f.intensity, f.enabled as u32 as f32];
            for (k, l) in lights.iter().take(4).enumerate() {
                consts[1 + k] = [l.at[0], l.at[1], l.strength, 0.0];
                let c = if f.light_color && f.source == FlareSource::Auto {
                    l.color
                } else {
                    f.color
                };
                consts[5 + k] = [c[0], c[1], c[2], 0.0];
            }
            consts[9] = [f.glow, f.glow_size, f.rays as f32, f.ray_amount];
            consts[10] = [f.ray_length, f.ray_rotation.to_radians(), f.ray_sharpness, f.streak];
            consts[11] = [f.streak_length, f.streak_color[0], f.streak_color[1], f.streak_color[2]];
            consts[12] = [f.ghosts as f32, f.ghost_amount, f.ghost_size, f.ghost_spacing];
            consts[13] = [f.ghost_rainbow, f.halo, f.halo_radius, f.halo_rainbow];
            let style = DirtStyle::ALL.iter().position(|s| *s == dd.style).unwrap_or(0);
            consts[14] = [dd.enabled as u32 as f32, style as f32, dd.amount, dd.threshold];
            consts[15] = [dd.tint[0], dd.tint[1], dd.tint[2], dd.density];
            let has_image = g.dirt.is_some() && dd.style == DirtStyle::Image;
            consts[16] = [dd.size, dd.softness, (dd.seed % 1000) as f32, has_image as u32 as f32];
            consts[17] = [
                g.dirt.as_ref().map(|d| d.aspect).unwrap_or(1.0),
                dd.image_rotation.to_radians(),
                dd.image_scale,
                if dd.enabled { dd.flare_light } else { 0.0 },
            ];
            let blend = match dd.blend {
                DirtBlend::Add => 0.0,
                DirtBlend::Screen => 1.0,
                DirtBlend::Lighten => 2.0,
            };
            consts[18] = [dd.spread, blend, dd.flare_spread, 0.0];
            let i = next(current);
            let image = g.dirt.as_ref().map(|d| d.texture.clone());
            let mut textures: Vec<(u32, &IDirect3DTexture9, bool)> = vec![
                (0, &src!().texture, true),
                (1, &g.g16.texture, true),
                (2, &g.g64.texture, true),
            ];
            if let Some(t) = &image {
                textures.push((3, t, true));
            }
            draw(dev, &g.work[i], &g.shaders, &g.shaders.composite, &textures, &consts)?;
            current = Some(i);
        }

        // The game's jagged edges smoothed before a fisheye enlarges them.
        if look.lens_draws()
            && look.lens.projection == Projection::Fisheye
            && look.lens.smooth_edges
        {
            let i = next(current);
            draw(
                dev,
                &g.work[i],
                &g.shaders,
                &g.shaders.smooth,
                &[(0, &src!().texture, true)],
                &[[1.0 / w, 1.0 / h, 0.0, 0.0]],
            )?;
            current = Some(i);
        }

        // The lens, into the back buffer; else what's there so far back into it.
        if look.lens_draws() {
            let l = &look.lens;
            let aspect = h / w;
            let fisheye = l.projection == Projection::Fisheye;
            let bend = l.distortion.clamp(-1.0, 1.0) * 0.25;
            let a2 = aspect * aspect;
            let fit = (1.0 + bend)
                .max(1.0 + bend * a2)
                .max(1.0 + bend * (1.0 + a2))
                .max(0.05);
            let render_tan = (crate::game::camera()
                .map(|c| c.fov)
                .or_else(crate::game::fov)
                .unwrap_or(90.0)
                .clamp(1.0, 179.0)
                .to_radians()
                * 0.5)
                .tan();
            let consts = [
                [aspect, fisheye as u32 as f32, bend, fit],
                [
                    l.fisheye_fov.clamp(60.0, 220.0).to_radians() * 0.5,
                    render_tan.max(0.01),
                    l.circular as u32 as f32,
                    l.chromatic.clamp(0.0, 1.0),
                ],
                [l.vignette.clamp(0.0, 1.0), 1.0 / w, w, h],
                [1.0 / w, 1.0 / h, 0.0, 0.0],
            ];
            let target = Target {
                texture: src!().texture.clone(),
                surface: back.clone(),
                width: g.width,
                height: g.height,
            };
            draw(
                dev,
                &target,
                &g.shaders,
                &g.shaders.lens,
                &[(0, &src!().texture, true)],
                &consts,
            )?;
        } else if current.is_some() {
            dev.StretchRect(
                &src!().surface,
                std::ptr::null(),
                back,
                std::ptr::null(),
                D3DTEXF_NONE,
            )
            .context("could not copy the picture back")?;
        }
        Ok(())
    }
}

impl Gpu {
    fn shaders_dof(&self) -> IDirect3DPixelShader9 {
        self.shaders.dof.clone()
    }
}

/// The flare's lights this frame: the point, or the brightest spots found in the 64th of
/// the picture (read back), each matched to last frame's to keep it steady.
unsafe fn lights_now(dev: &IDirect3DDevice9, g: &mut Gpu, look: &Look) -> Result<Vec<Light>> {
    let f = &look.flare;
    if !f.enabled && !(look.dirt.enabled && look.dirt.flare_light > 0.0) {
        return Ok(Vec::new());
    }
    if f.source == FlareSource::Point {
        return Ok(vec![Light {
            at: f.point,
            strength: 1.0,
            color: f.color,
        }]);
    }
    unsafe {
        dev.GetRenderTargetData(&g.g64.surface, &g.g64_system)
            .context("could not read the picture for its lights")?;
        let (w, h) = (g.g64.width as usize, g.g64.height as usize);
        let mut locked = D3DLOCKED_RECT::default();
        g.g64_system
            .LockRect(&mut locked, std::ptr::null(), D3DLOCK_READONLY as u32)?;
        let mut px = vec![[0f32; 3]; w * h];
        for y in 0..h {
            let row = (locked.pBits as *const u8).add(y * locked.Pitch as usize);
            for x in 0..w {
                let p = row.add(x * 4);
                px[y * w + x] = [
                    *p.add(2) as f32 / 255.0,
                    *p.add(1) as f32 / 255.0,
                    *p as f32 / 255.0,
                ];
            }
        }
        let _ = g.g64_system.UnlockRect();
        let found = find_lights(
            &px,
            (w, h),
            f.auto_threshold,
            f.auto_separation,
            f.auto_lights.clamp(1, 4) as usize,
        );
        // Steady: each light eased from the one nearest to it last frame.
        let aspect = g.width as f32 / g.height as f32;
        let smoothed: Vec<Light> = found
            .iter()
            .map(|l| {
                let near = g.lights.iter().min_by(|a, b| {
                    distance(a.at, l.at, aspect).total_cmp(&distance(b.at, l.at, aspect))
                });
                match near {
                    Some(p) if distance(p.at, l.at, aspect) < f.auto_separation => Light {
                        at: [
                            p.at[0] * 0.5 + l.at[0] * 0.5,
                            p.at[1] * 0.5 + l.at[1] * 0.5,
                        ],
                        strength: p.strength * 0.5 + l.strength * 0.5,
                        color: l.color,
                    },
                    _ => Light {
                        strength: l.strength * 0.5,
                        ..*l
                    },
                }
            })
            .collect();
        g.lights = smoothed.clone();
        Ok(smoothed)
    }
}

fn distance(a: [f32; 2], b: [f32; 2], aspect: f32) -> f32 {
    let dx = (a[0] - b[0]) * aspect;
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}

/// The brightest spots of a small picture (RGB 0..1, top to bottom): at most `count`, each
/// brighter than `threshold` (luma) and at least `separation` (a part of the height) from
/// the others, strongest first. Their strength 0..1 above the threshold, their colour
/// normalised to its brightest channel.
fn find_lights(
    px: &[[f32; 3]],
    (w, h): (usize, usize),
    threshold: f32,
    separation: f32,
    count: usize,
) -> Vec<Light> {
    let luma = |c: [f32; 3]| 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2];
    let mut candidates: Vec<(f32, usize, usize)> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let l = luma(px[y * w + x]);
            if l < threshold {
                continue;
            }
            // A local maximum among its neighbours.
            let mut peak = true;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if (dx, dy) == (0, 0) || nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    if luma(px[ny as usize * w + nx as usize]) > l {
                        peak = false;
                    }
                }
            }
            if peak {
                candidates.push((l, x, y));
            }
        }
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let aspect = w as f32 / h.max(1) as f32;
    let mut out: Vec<Light> = Vec::new();
    for (l, x, y) in candidates {
        let at = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
        if out.iter().any(|o| distance(o.at, at, aspect) < separation) {
            continue;
        }
        let c = px[y * w + x];
        let top = c[0].max(c[1]).max(c[2]).max(1e-3);
        out.push(Light {
            at,
            strength: ((l - threshold) / (1.0 - threshold).max(0.05)).clamp(0.05, 1.0),
            color: [c[0] / top, c[1] / top, c[2] / top],
        });
        if out.len() >= count {
            break;
        }
    }
    out
}

/// Loads a PNG into a texture.
unsafe fn load_image(dev: &IDirect3DDevice9, path: &str) -> Result<DirtImage> {
    let file = std::fs::File::open(path).with_context(|| format!("could not open {path}"))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().context("not a PNG image")?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).context("could not read the image")?;
    let (w, h) = (info.width, info.height);
    let channels = info.color_type.samples();
    unsafe {
        let mut t = None;
        dev.CreateTexture(w, h, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &mut t, std::ptr::null_mut())
            .context("could not create the dirt texture")?;
        let texture = t.context("no dirt texture")?;
        let mut locked = D3DLOCKED_RECT::default();
        texture.LockRect(0, &mut locked, std::ptr::null(), 0)?;
        for y in 0..h as usize {
            let row = (locked.pBits as *mut u8).add(y * locked.Pitch as usize);
            for x in 0..w as usize {
                let p = &buf[(y * w as usize + x) * channels..];
                let (r, g, b) = match channels {
                    1 | 2 => (p[0], p[0], p[0]),
                    _ => (p[0], p[1], p[2]),
                };
                let o = row.add(x * 4);
                *o = b;
                *o.add(1) = g;
                *o.add(2) = r;
                *o.add(3) = 255;
            }
        }
        texture.UnlockRect(0)?;
        log::info!("[lens] dirt image {path} ({w}x{h})");
        Ok(DirtImage {
            path: path.to_owned(),
            texture,
            aspect: w as f32 / h.max(1) as f32,
        })
    }
}

/// One full-screen pass into `target`.
unsafe fn draw(
    dev: &IDirect3DDevice9,
    target: &Target,
    shaders: &Shaders,
    ps: &IDirect3DPixelShader9,
    textures: &[(u32, &IDirect3DTexture9, bool)],
    consts: &[[f32; 4]],
) -> Result<()> {
    unsafe {
        dev.SetRenderTarget(0, &target.surface)?;
        let vp = D3DVIEWPORT9 {
            X: 0,
            Y: 0,
            Width: target.width,
            Height: target.height,
            MinZ: 0.0,
            MaxZ: 1.0,
        };
        dev.SetViewport(&vp)?;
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
        dev.SetVertexShader(&shaders.vs)?;
        dev.SetPixelShader(ps)?;
        // Half a pixel, so texels and pixels line up (D3D9).
        let offset = [-1.0 / target.width as f32, 1.0 / target.height as f32, 0.0, 0.0];
        dev.SetVertexShaderConstantF(0, offset.as_ptr(), 1)?;
        if !consts.is_empty() {
            dev.SetPixelShaderConstantF(0, consts.as_ptr().cast(), consts.len() as u32)?;
        }
        for stage in 0..4u32 {
            dev.SetTexture(stage, None)?;
        }
        for (stage, texture, linear) in textures {
            dev.SetTexture(*stage, *texture)?;
            let filter = if *linear { D3DTEXF_LINEAR } else { D3DTEXF_POINT };
            for (state, value) in [
                (D3DSAMP_MINFILTER, filter.0 as u32),
                (D3DSAMP_MAGFILTER, filter.0 as u32),
                (D3DSAMP_MIPFILTER, D3DTEXF_NONE.0 as u32),
                (D3DSAMP_ADDRESSU, D3DTADDRESS_CLAMP.0 as u32),
                (D3DSAMP_ADDRESSV, D3DTADDRESS_CLAMP.0 as u32),
                (D3DSAMP_SRGBTEXTURE, 0),
            ] {
                dev.SetSamplerState(*stage, state, value)?;
            }
        }
        dev.SetFVF(D3DFVF_XYZ | D3DFVF_TEX1)?;
        #[rustfmt::skip]
        let quad: [f32; 20] = [
            -1.0,  1.0, 0.0, 0.0, 0.0,
             1.0,  1.0, 0.0, 1.0, 0.0,
            -1.0, -1.0, 0.0, 0.0, 1.0,
             1.0, -1.0, 0.0, 1.0, 1.0,
        ];
        dev.BeginScene()?;
        let drawn = dev.DrawPrimitiveUP(
            D3DPT_TRIANGLESTRIP,
            2,
            quad.as_ptr().cast(),
            (5 * std::mem::size_of::<f32>()) as u32,
        );
        crate::dx_hooks::end_scene_unhooked(dev);
        drawn?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focal_lengths_give_their_views() {
        // 18 mm on full frame: 90 degrees across.
        assert!((fov_of(18.0) - 90.0).abs() < 1e-3);
        assert!(fov_of(14.0) > 100.0 && fov_of(135.0) < 16.0);
    }

    #[test]
    fn the_brightest_lights_are_found_apart() {
        let (w, h) = (16usize, 9usize);
        let mut px = vec![[0.1f32; 3]; w * h];
        px[2 * w + 3] = [1.0, 1.0, 1.0];
        px[2 * w + 4] = [0.95, 0.95, 0.95]; // the same light
        px[6 * w + 12] = [0.2, 1.0, 0.3]; // a green one
        let lights = find_lights(&px, (w, h), 0.5, 0.2, 4);
        assert_eq!(lights.len(), 2);
        assert!((lights[0].at[0] - 3.5 / 16.0).abs() < 1e-6);
        assert!(lights[1].color[1] == 1.0 && lights[1].color[0] < 0.5);
    }

    #[test]
    fn a_fisheye_needs_a_wide_view() {
        let l = LensSettings {
            enabled: true,
            projection: Projection::Fisheye,
            fisheye_fov: 160.0,
            ..Default::default()
        };
        let t = fisheye_render_tan(&l, 9.0 / 16.0);
        assert!(t > 2.0, "{t}");
        assert!(l.equivalent_focal_length() < 15.0);
    }
}
