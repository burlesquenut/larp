//! NVIDIA DLSS Ray Reconstruction (DLSS-RR / `nvngx_dlssd.dll`) G-buffer
//! capture, `SpecularHitDistance` snapshot, and unpack pass (`LARP_DLSS_RR=1`,
//! off by default).
//!
//! The title's FidelityFX upscaler dispatch (`ffxDispatch`) only supplies
//! colour, depth, motion vectors, exposure and output. DLSS-RR additionally
//! uses Diffuse Albedo, Specular Albedo, World Normals, Roughness, the camera's
//! WorldToView / ViewToClip matrices, and optional `DLSSD.SpecularHitDistance`.
//!
//! On this title every full opaque G-buffer MRT draw binds 6 targets + depth:
//!   RT0 (`R8G8B8A8_TYPELESS`): `.rgb` sRGB diffuse albedo, `.a` material id
//!   RT1 (`R8G8B8A8_UNORM`):    `.x` smoothness (`1 - roughness`), `.yzw` 24-bit 12:12 octahedral world normal
//!   RT2 (`R8G8B8A8_UNORM`):    `.rgb` double-sqrt-compressed specular reflectance (`o = sqrt(1 - sqrt(1 - F0))`)
//!   RT3 (`R8G8B8A8_UNORM`):    cavity / AO / shading flags
//!   RT4 (`R16G16_FLOAT`):      motion vectors (identical resource to `ffxDispatch` `vectors`)
//!   RT5 (`R8G8B8A8_UNORM`):    subsurface / cloth
//!   Depth (`R32G8X24_TYPELESS`): hardware depth (identical resource to `ffxDispatch` `depth`)
//!
//! Additionally, when `CS_TemporalResolve2_Opaque_FrameStatistics` (`71883e40620a567a`)
//! runs, `Srv s1+16` holds the half-resolution (`(W/2) x (H/2)` in top-left quadrant)
//! signed world-space specular ray hit distance produced by `SpatialFilter_Std` /
//! `SpatialFilter` before that texture is aliased later in the frame. [`snapshot_hit_distance`]
//! copies that half-resolution subrect into a persistent 4-slot ring, and [`unpack`]
//! upsamples and sanitizes it into a full-resolution `R16_FLOAT` guide buffer for
//! `DLSSD.SpecularHitDistance`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::host::{HostList, transition};
use crate::object::This;

/// `NVSDK_NGX_Feature_RayReconstruction`.
pub(crate) const NGX_FEATURE_RAY_RECONSTRUCTION: i32 = 13;

/// Default DLSS-RR 2nd-gen Transformer preset: F (6) in DLSS 4.5 (`310.9+`).
const DEFAULT_PRESET: u32 = 6;

static ASKED_ON: AtomicBool = AtomicBool::new(false);
static ASKED_PRESET: AtomicU32 = AtomicU32::new(DEFAULT_PRESET);
static ASKED_HIT_DIST: AtomicBool = AtomicBool::new(true);
static ASKED_RT_BLEND: AtomicU32 = AtomicU32::new(u32::MAX);
static ASKED_SHADOW_BYPASS: AtomicBool = AtomicBool::new(false);
static RR_READY: AtomicBool = AtomicBool::new(false);
static RR_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_EVAL_HIT: AtomicBool = AtomicBool::new(false);

fn env_wanted() -> Option<bool> {
    static ENV: OnceLock<Option<bool>> = OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("LARP_DLSS_RR").ok().and_then(|v| {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => Some(true),
                "0" | "off" | "false" | "no" => Some(false),
                _ => None,
            }
        })
    })
}

fn env_hit_distance() -> Option<bool> {
    static ENV: OnceLock<Option<bool>> = OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("LARP_DLSS_RR_HIT_DIST").ok().and_then(|v| {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => Some(true),
                "0" | "off" | "false" | "no" => Some(false),
                _ => None,
            }
        })
    })
}

fn env_preset() -> Option<u32> {
    static ENV: OnceLock<Option<u32>> = OnceLock::new();
    *ENV.get_or_init(|| {
        let v = std::env::var("LARP_DLSS_RR_PRESET").ok()?;
        let v = v.trim();
        match v.parse::<u32>() {
            Ok(n) if (1..=15).contains(&n) => Some(n),
            _ => match v.to_ascii_uppercase().as_bytes() {
                [c @ b'A'..=b'O'] => Some(u32::from(c - b'A') + 1),
                _ => None,
            },
        }
    })
}

fn env_rt_blend_cap() -> Option<Option<f32>> {
    static ENV: OnceLock<Option<Option<f32>>> = OnceLock::new();
    *ENV.get_or_init(|| {
        if std::env::var("LARP_DLSS_RR_RAW_RT")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
        {
            return Some(None);
        }
        let v = std::env::var("LARP_DLSS_RR_RT_BLEND").ok()?;
        let cap = v.trim().parse::<f32>().ok()?;
        if !cap.is_finite() || cap >= 0.999 {
            Some(None)
        } else {
            Some(Some(cap.clamp(0.0, 0.99)))
        }
    })
}

fn env_shadow_bypass() -> Option<bool> {
    static ENV: OnceLock<Option<bool>> = OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("LARP_DLSS_RR_SHADOW_DENOISER").ok().and_then(|v| {
            match v.trim().to_ascii_lowercase().as_str() {
                "0" | "off" | "bypass" | "raw" | "false" | "no" => Some(true),
                "1" | "on" | "stock" | "true" | "yes" => Some(false),
                _ => None,
            }
        })
    })
}

/// Configures whether DLSS Ray Reconstruction is requested for this run
/// (called by `larp_hle::settings::load` before `dlss::init`).
pub fn ask(on: bool) {
    ASKED_ON.store(on, Relaxed);
    sync_shader_rt_cap();
}

/// Configures the requested DLSS-RR model preset (1 = A .. 6 = F).
pub fn ask_preset(p: u32) {
    let p = if (1..=15).contains(&p) { p } else { DEFAULT_PRESET };
    ASKED_PRESET.store(p, Relaxed);
}

/// Configures whether `DLSSD.SpecularHitDistance` capture is enabled (takes effect live).
pub fn ask_hit_distance(on: bool) {
    ASKED_HIT_DIST.store(on, Relaxed);
}

/// Configures the opaque RT reflection temporal blend cap (`None` or `>= 1.0` = stock denoiser).
pub fn ask_rt_blend_cap(cap: Option<f32>) {
    let bits = match cap {
        Some(c) if c.is_finite() && c < 0.999 => c.clamp(0.0, 0.99).to_bits(),
        _ => u32::MAX,
    };
    ASKED_RT_BLEND.store(bits, Relaxed);
    sync_shader_rt_cap();
}

/// Configures whether `DenoiseShadowMaskLDSPacked` (`0ea6fac38d096770`) is
/// bypassed so DLSS-RR receives unblurred checkerboard shadow rays (live).
pub fn ask_shadow_bypass(bypass: bool) {
    ASKED_SHADOW_BYPASS.store(bypass, Relaxed);
}

fn sync_shader_rt_cap() {
    let cap = if wanted() { rt_blend_cap() } else { None };
    larp_shader::emit::set_rt_temporal_blend_cap(cap);
}

/// Opt-in switch: `LARP_DLSS_RR=1` or `dlss_rr = on` in `settings.ini`. Strictly OFF by default.
pub fn wanted() -> bool {
    env_wanted().unwrap_or_else(|| ASKED_ON.load(Relaxed))
}

/// Phase 3 `DLSSD.SpecularHitDistance` guide capture (`LARP_DLSS_RR_HIT_DIST` or
/// `dlss_rr_hit_distance`, default ON when DLSS-RR is enabled).
pub(crate) fn hit_distance_wanted() -> bool {
    wanted() && env_hit_distance().unwrap_or_else(|| ASKED_HIT_DIST.load(Relaxed))
}

/// Optional opaque RT reflection history cap (`LARP_DLSS_RR_RT_BLEND` or `dlss_rr_rt_denoiser`,
/// default `1.0` = keep stock virtual-hit-reprojected denoiser).
pub(crate) fn rt_blend_cap() -> Option<f32> {
    if !wanted() {
        return None;
    }
    if let Some(cap) = env_rt_blend_cap() {
        return cap;
    }
    let bits = ASKED_RT_BLEND.load(Relaxed);
    if bits == u32::MAX { None } else { Some(f32::from_bits(bits)) }
}

/// Returns `true` only if `LARP_DLSS_RR_SKIP_HOLEFILL=1` is explicitly set for debugging.
///
/// DXIL disassembly of `dce085c07b9414b6` and `6fad2980c2774c90` confirmed that they are
/// NOT temporal blurs: `dce085c07b9414b6` is the single-frame bilateral hole-fill for the
/// 3-of-4 untraced 0.25-spp checkerboard pixels on disoccluded/1-sample tiles, and
/// `6fad2980c2774c90` is a 1x1 NaN/Inf clamp + R9G9B9E5 writeback into the reflection
/// lighting texture. Skipping them in `raw`/`blend` left 0,0,0 / NaN flickering black dots
/// on reflections and starved DLSS-RR Preset F of 75% of ray samples during camera motion.
pub(crate) fn skip_rt_post_blur(hash: &str) -> bool {
    if !matches!(hash, "dce085c07b9414b6" | "6fad2980c2774c90") || rt_blend_cap().is_none() {
        return false;
    }
    static SKIP: OnceLock<bool> = OnceLock::new();
    *SKIP.get_or_init(|| std::env::var("LARP_DLSS_RR_SKIP_HOLEFILL").as_deref() == Ok("1"))
}

/// Opt-in bypass of `DenoiseShadowMaskLDSPacked` (`0ea6fac38d096770`),
/// controlled live by `dlss_rr_shadow_denoiser` or `LARP_DLSS_RR_SHADOW_DENOISER`.
pub(crate) fn shadow_bypass_wanted() -> bool {
    wanted() && env_shadow_bypass().unwrap_or_else(|| ASKED_SHADOW_BYPASS.load(Relaxed))
}

/// Returns `true` when an indirect compute dispatch should be skipped because
/// the user enabled the DLSS-RR sun/local shadow spatial denoiser bypass.
/// `0ea6fac38d096770` only performs an in-place 3x3 spatial blur over the
/// already-packed raw shadow mask atlas written by `TraceShadowRays_*`.
pub(crate) fn skip_shadow_denoiser(hash: &str) -> bool {
    if hash != "0ea6fac38d096770" || !shadow_bypass_wanted() {
        return false;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Relaxed) {
        tracing::info!(
            "DLSS-RR: bypassing spatial shadow mask denoiser (0ea6fac38d096770 DenoiseShadowMaskLDSPacked)"
        );
    }
    true
}

/// Requested DLSS-RR render preset (`LARP_DLSS_RR_PRESET` or `dlss_rr_preset`), else F (6).
pub(crate) fn preset() -> u32 {
    env_preset().unwrap_or_else(|| ASKED_PRESET.load(Relaxed))
}

pub(crate) fn preset_name(p: u32) -> String {
    match p {
        1..=15 => char::from(b'A' + (p - 1) as u8).to_string(),
        n => n.to_string(),
    }
}

/// Notes whether NGX reported `SuperSamplingDenoising` available at init.
pub(crate) fn note_ready(available: bool) {
    RR_READY.store(available, Relaxed);
    if !available {
        RR_ACTIVE.store(false, Relaxed);
        LAST_EVAL_HIT.store(false, Relaxed);
    }
}

/// Notes whether the latest upscaler dispatch evaluated DLSS-RR (and with hit distance).
pub(crate) fn note_eval(is_rr: bool, has_hit: bool) {
    RR_ACTIVE.store(is_rr, Relaxed);
    LAST_EVAL_HIT.store(is_rr && has_hit, Relaxed);
}

/// Whether DLSS Ray Reconstruction is actively denoising frames right now.
pub fn is_active() -> bool {
    RR_ACTIVE.load(Relaxed)
}

/// Short active denoiser label for the F9 performance panel (`Denoiser` row).
pub fn active_denoiser_label() -> String {
    if !crate::dlss::upscaler_allows_dlss() {
        return "Game (stock)".to_owned();
    }
    if RR_ACTIVE.load(Relaxed) {
        let p = preset_name(preset());
        match rt_blend_cap() {
            Some(c) if c <= 0.0 => format!("DLSS-RR ({p}, raw)"),
            Some(c) => format!("DLSS-RR ({p}, {c:.2})"),
            None if hit_distance_wanted() => format!("DLSS-RR ({p})"),
            None => format!("DLSS-RR ({p}, no hit)"),
        }
    } else if RR_READY.load(Relaxed) {
        format!("DLSS-RR ({}, ready)", preset_name(preset()))
    } else {
        "Game (stock)".to_owned()
    }
}

/// Human-readable status line for the F10 settings menu.
pub fn status() -> String {
    if RR_ACTIVE.load(Relaxed) {
        let p = preset_name(preset());
        let rt = match rt_blend_cap() {
            Some(c) if c <= 0.0 => "raw RT".to_owned(),
            Some(c) => format!("blend {c:.2}"),
            None => "stock RT".to_owned(),
        };
        let hit = if LAST_EVAL_HIT.load(Relaxed) {
            "hit-dist on"
        } else if hit_distance_wanted() {
            "hit-dist waiting"
        } else {
            "hit-dist off"
        };
        let shadow = if shadow_bypass_wanted() { ", shadow bypass" } else { "" };
        format!("Active this run: DLSS-RR (preset {p}, {rt}, {hit}{shadow}).")
    } else if RR_READY.load(Relaxed) {
        format!(
            "Ready this run: DLSS-RR (preset {}); activates on first 3D frame.",
            preset_name(preset())
        )
    } else if wanted() {
        "Unavailable this run (needs RTX GPU + nvngx_dlssd.dll); using Game denoiser.".to_owned()
    } else {
        "Off this run (using Game denoiser).".to_owned()
    }
}

/// Optional diagnostic override: transpose WorldToView/ViewToClip matrices (`LARP_DLSS_RR_TRANSPOSE=1`).
pub(crate) fn transpose_matrices() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_DLSS_RR_TRANSPOSE").as_deref() == Ok("1"))
}

pub(crate) fn transpose(m: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    [
        [m[0][0], m[1][0], m[2][0], m[3][0]],
        [m[0][1], m[1][1], m[2][1], m[3][1]],
        [m[0][2], m[1][2], m[2][2], m[3][2]],
        [m[0][3], m[1][3], m[2][3], m[3][3]],
    ]
}

#[derive(Clone, Copy)]
struct GbufEntry {
    vectors: usize,
    depth: usize,
    rt0: usize,
    rt1: usize,
    rt2: usize,
}

static GBUF_RING: Mutex<Vec<GbufEntry>> = Mutex::new(Vec::new());

/// Records a primary 6-MRT + depth G-buffer bind from `draw.rs::set_targets`.
///
/// The primary opaque G-buffer binds `[RT0, RT1, RT2, RT3, vectors (RG16F), RT5]`.
/// Secondary cloth/decal MRT draws bind RGBA8 in slot 4 (`s_gb_c0`) and are ignored
/// so they never displace the primary `(vectors, depth)` entry.
pub(crate) fn note_mrt(targets: &[usize], depth: usize) {
    if targets.len() != 6 || depth == 0 {
        return;
    }
    let (rt0, rt1, rt2, slot4) = (targets[0], targets[1], targets[2], targets[4]);
    if rt0 == 0 || rt1 == 0 || rt2 == 0 || slot4 == 0 {
        return;
    }
    let fmt4 = crate::resource::host_resource(slot4 as This)
        .map(|r| unsafe { r.GetDesc().Format });
    if matches!(
        fmt4,
        Some(DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_TYPELESS | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)
    ) {
        return;
    }
    let mut ring = GBUF_RING.lock().unwrap_or_else(|e| e.into_inner());
    let entry = GbufEntry { vectors: slot4, depth, rt0, rt1, rt2 };
    if let Some(existing) = ring.iter_mut().find(|e| e.vectors == slot4 && e.depth == depth) {
        *existing = entry;
    } else {
        if ring.len() >= 8 {
            ring.remove(0);
        }
        ring.push(entry);
    }
}

fn lookup_gbuffer(vectors: This, depth: This) -> Option<[This; 3]> {
    let (v, d) = (vectors as usize, depth as usize);
    let ring = GBUF_RING.lock().unwrap_or_else(|e| e.into_inner());
    ring.iter()
        .rev()
        .find(|e| e.vectors == v && e.depth == d)
        .map(|e| [e.rt0 as This, e.rt1 as This, e.rt2 as This])
}

struct HitSnapPool {
    half_size: [u32; 2],
    textures: [ID3D12Resource; 4],
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HitSnapPool {}
unsafe impl Sync for HitSnapPool {}

struct RtNrSnapPool {
    size: [u32; 2],
    format: DXGI_FORMAT,
    textures: [ID3D12Resource; 4],
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for RtNrSnapPool {}
unsafe impl Sync for RtNrSnapPool {}

#[derive(Clone)]
struct HitEntry {
    vectors: usize,
    depth: usize,
    snap: Option<ID3D12Resource>,
    rt_nr: Option<(ID3D12Resource, DXGI_FORMAT, [u32; 2])>,
    gpu_cam: Option<crate::dlssfg::GpuCameraOverride>,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HitEntry {}
unsafe impl Sync for HitEntry {}

static HIT_POOL: Mutex<Option<HitSnapPool>> = Mutex::new(None);
static RT_NR_POOL: Mutex<Option<RtNrSnapPool>> = Mutex::new(None);
static HIT_RING: Mutex<Vec<HitEntry>> = Mutex::new(Vec::new());
static HIT_NEXT: AtomicU32 = AtomicU32::new(0);
static RT_NR_NEXT: AtomicU32 = AtomicU32::new(0);

fn rt_nr_wanted() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    *ENV.get_or_init(|| {
        !std::env::var("LARP_DLSS_RR_RT_NR")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

fn decode_gpu_camera_buffers(
    rbuf: &[u8; 52],
    prev_vp_buf: Option<&[u8; 64]>,
) -> Option<crate::dlssfg::GpuCameraOverride> {
    let f_at = |b: &[u8], off: usize| -> f64 {
        f64::from(f32::from_le_bytes(b[off..off + 4].try_into().unwrap_or_default()))
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let norm = |a: [f64; 3]| dot(a, a).sqrt();
    // Exact byte layout proven from `SpatialFilter_Std` (`63381c3250b287fa.ll`
    // L387-484, 797-832, 1302-1313) and `CS_TemporalResolve2_Opaque_FrameStatistics`:
    //   ray.x (%401) = ndc_x * b16 + ndc_y * b20 + b24
    //   ray.y (%400) = ndc_x * b28 + ndc_y * b32 + b36
    //   ray.z (%399) = ndc_x * b40 + ndc_y * b44 + b48
    //   ray(ndc_x, ndc_y) = ndc_x * Vx + ndc_y * Vy + Vz
    let vx = [f_at(rbuf, 16), f_at(rbuf, 28), f_at(rbuf, 40)];
    let vy = [f_at(rbuf, 20), f_at(rbuf, 32), f_at(rbuf, 44)];
    let vz = [f_at(rbuf, 24), f_at(rbuf, 36), f_at(rbuf, 48)];
    if !vx.iter().chain(&vy).chain(&vz).all(|v| v.is_finite()) {
        return None;
    }
    let inv_sx = norm(vx);
    let inv_sy = norm(vy);
    let norm_vz = norm(vz);
    if !(0.05..6.0).contains(&inv_sx)
        || !(0.05..6.0).contains(&inv_sy)
        || !(0.90..1.10).contains(&norm_vz)
    {
        return None;
    }
    let right0 = [vx[0] / inv_sx, vx[1] / inv_sx, vx[2] / inv_sx];
    let up0 = [vy[0] / inv_sy, vy[1] / inv_sy, vy[2] / inv_sy];
    if dot(right0, up0).abs() > 0.02 {
        return None;
    }
    // Orthonormalize `(right, up, fwd)` in f64 (strips sub-pixel jitter from `vz`).
    let mut fwd = cross(right0, up0);
    let fwd_len = norm(fwd);
    if fwd_len < 0.98 {
        return None;
    }
    fwd = [fwd[0] / fwd_len, fwd[1] / fwd_len, fwd[2] / fwd_len];
    if dot(fwd, vz) < 0.0 {
        fwd = [-fwd[0], -fwd[1], -fwd[2]];
    }
    if (dot(fwd, vz) / norm_vz) < 0.995 {
        return None;
    }
    let mut up = cross(fwd, right0);
    let up_len = norm(up);
    if up_len < 0.98 {
        return None;
    }
    up = [up[0] / up_len, up[1] / up_len, up[2] / up_len];
    if dot(up, up0) < 0.0 {
        up = [-up[0], -up[1], -up[2]];
    }
    let mut right = cross(up, fwd);
    let r_len = norm(right);
    if r_len < 0.98 {
        return None;
    }
    right = [right[0] / r_len, right[1] / r_len, right[2] / r_len];
    if dot(right, right0) < 0.0 {
        right = [-right[0], -right[1], -right[2]];
    }
    let back = [-fwd[0], -fwd[1], -fwd[2]];

    // Extract exact per-frame GPU camera displacement `d = curr_cam_pos - prev_cam_pos`
    // from `Cbv s1+152` bytes `416..480` (`M_prev`, the row-vector `curr_cam_rel -> prev_clip`
    // matrix proven in `71883e40620a567a.ll` L4084-4107, 4314-4341, 4881-4925):
    //   prev_clip = [q.x, q.y, q.z, 1] * M_prev = (q + d) * A_prev
    //   => d.x * [m00, m01, m03] + d.y * [m10, m11, m13] + d.z * [m20, m21, m23] = [m30, m31, m33]
    // Solving the 3x3 system cancels sub-pixel jitter and RH/LH sign algebraically.
    let mut delta_pos = None;
    if let Some(pbuf) = prev_vp_buf {
        let mut m = [[0.0f64; 4]; 4];
        for r in 0..4 {
            for c in 0..4 {
                m[r][c] = f_at(pbuf, (r * 4 + c) * 4);
            }
        }
        if m.iter().flatten().all(|v| v.is_finite()) {
            let c0 = [m[0][0], m[0][1], m[0][3]];
            let c1 = [m[1][0], m[1][1], m[1][3]];
            let c2 = [m[2][0], m[2][1], m[2][3]];
            let rhs = [m[3][0], m[3][1], m[3][3]];
            let det = dot(c0, cross(c1, c2));
            if det.abs() > 1e-6 {
                let d = [
                    dot(rhs, cross(c1, c2)) / det,
                    dot(c0, cross(rhs, c2)) / det,
                    dot(c0, cross(c1, rhs)) / det,
                ];
                if d.iter().all(|v| v.is_finite()) && norm(d) < 50.0 {
                    delta_pos = Some(d);
                }
            }
        }
    }

    Some(crate::dlssfg::GpuCameraOverride {
        right,
        up,
        back,
        inv_sx,
        inv_sy,
        delta_pos,
    })
}

fn parse_gpu_camera(
    ray_buf: Option<(u64, u64)>,
    cam_cbv: Option<(u64, u64)>,
) -> Option<crate::dlssfg::GpuCameraOverride> {
    static USE_CPU_CAM: OnceLock<bool> = OnceLock::new();
    if *USE_CPU_CAM.get_or_init(|| std::env::var("LARP_DLSS_RR_CPU_CAM").as_deref() == Ok("1")) {
        return None;
    }
    let (r_addr, r_len) = ray_buf?;
    if r_len < 52 || !crate::texture::committed(r_addr as *const u8, 52) {
        return None;
    }
    let mut rbuf = [0u8; 52];
    crate::host::read_into(r_addr as *const u8, &mut rbuf);
    let mut pbuf = [0u8; 64];
    let has_pbuf = cam_cbv.is_some_and(|(c_addr, c_len)| {
        let p_addr = c_addr.saturating_add(416);
        if c_len >= 480 && crate::texture::committed(p_addr as *const u8, 64) {
            crate::host::read_into(p_addr as *const u8, &mut pbuf);
            true
        } else {
            false
        }
    });
    decode_gpu_camera_buffers(&rbuf, has_pbuf.then_some(&pbuf))
}

fn make_texture(
    device: &ID3D12Device,
    size: [u32; 2],
    format: DXGI_FORMAT,
    uav: bool,
) -> windows::core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain committed texture creation.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, REST_STATE, None, &mut made)?;
    }
    let tex = made.ok_or_else(windows::core::Error::empty)?;
    crate::hostmem::committed(crate::hostmem::Pool::Sharpen, &heap, &tex);
    Ok(tex)
}

fn hit_snap_texture(device: &ID3D12Device, half_size: [u32; 2]) -> Option<ID3D12Resource> {
    let mut slot = HIT_POOL.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_none_or(|p| p.half_size != half_size) {
        let made = (|| -> windows::core::Result<[ID3D12Resource; 4]> {
            Ok([
                make_texture(device, half_size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
                make_texture(device, half_size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
                make_texture(device, half_size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
                make_texture(device, half_size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
            ])
        })();
        match made {
            Ok(textures) => {
                *slot = Some(HitSnapPool { half_size, textures });
            }
            Err(e) => {
                static WARNED: AtomicBool = AtomicBool::new(false);
                if !WARNED.swap(true, Relaxed) {
                    tracing::warn!("DLSS-RR: SpecularHitDistance snapshot allocation failed ({e})");
                }
                return None;
            }
        }
    }
    let idx = (HIT_NEXT.fetch_add(1, Relaxed) % 4) as usize;
    Some(slot.as_ref()?.textures[idx].clone())
}

fn rt_nr_srv_format(fmt: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match fmt {
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_TYPELESS => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_TYPELESS => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        _ => None,
    }
}

fn rt_nr_snap_texture(
    device: &ID3D12Device,
    size: [u32; 2],
    format: DXGI_FORMAT,
) -> Option<ID3D12Resource> {
    let mut slot = RT_NR_POOL.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_none_or(|p| p.size != size || p.format != format) {
        let made = (|| -> windows::core::Result<[ID3D12Resource; 4]> {
            Ok([
                make_texture(device, size, format, false)?,
                make_texture(device, size, format, false)?,
                make_texture(device, size, format, false)?,
                make_texture(device, size, format, false)?,
            ])
        })();
        match made {
            Ok(textures) => {
                *slot = Some(RtNrSnapPool { size, format, textures });
            }
            Err(e) => {
                static WARNED: AtomicBool = AtomicBool::new(false);
                if !WARNED.swap(true, Relaxed) {
                    tracing::warn!("DLSS-RR: RT normal/roughness snapshot allocation failed ({e})");
                }
                return None;
            }
        }
    }
    let idx = (RT_NR_NEXT.fetch_add(1, Relaxed) % 4) as usize;
    Some(slot.as_ref()?.textures[idx].clone())
}

/// Snapshots the top-left `(W/2) x (H/2)` specular ray hit-distance subrect of
/// `hit_src` (`Srv s1+16` of `71883e40620a567a`), the post-clearcoat/puddle/decal
/// RT normal+roughness buffer `rt_nr_src` (`Srv s1+88` of `71883e40620a567a`),
/// and the command-list-exact GPU camera basis/position from `Srv s1+8` and `Cbv s1+152`.
pub(crate) fn snapshot_hit_distance(
    list: &HostList,
    vectors: usize,
    depth: usize,
    hit_src: usize,
    rt_nr_src: usize,
    ray_buf: Option<(u64, u64)>,
    cam_cbv: Option<(u64, u64)>,
) {
    if !wanted() || vectors == 0 || depth == 0 {
        return;
    }
    let gpu_cam = parse_gpu_camera(ray_buf, cam_cbv);
    let rt_nr = (|| -> Option<(ID3D12Resource, DXGI_FORMAT, [u32; 2])> {
        if !rt_nr_wanted() || rt_nr_src == 0 {
            return None;
        }
        let texture = crate::resource::host_resource(rt_nr_src as This)?;
        let host_texture = crate::resource::host_copy(rt_nr_src as This)?;
        let layout = list.layout_now(&host_texture)?;
        // SAFETY: live D3D12 texture resource.
        let desc = unsafe { texture.GetDesc() };
        let srv_fmt = rt_nr_srv_format(desc.Format)?;
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.DepthOrArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
            || desc.Width < 2
            || desc.Height < 2
        {
            return None;
        }
        let size = [desc.Width as u32, desc.Height];
        let host = crate::host::host()?;
        let snap = rt_nr_snap_texture(&host.device, size, desc.Format)?;
        let [to, back] = crate::barriers::around(
            texture,
            crate::barriers::WHOLE,
            layout,
            crate::barriers::ACCESS_COPY_SOURCE,
        );
        // SAFETY: `snap` and `texture` are live and kept alive on `list` below.
        unsafe {
            list.list.ResourceBarrier(&[transition(&snap, REST_STATE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
            list.list.CopyResource(&snap, texture);
            crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
            list.list.ResourceBarrier(&[transition(&snap, D3D12_RESOURCE_STATE_COPY_DEST, REST_STATE)]);
        }
        list.keep(&snap);
        list.hold(Box::new(host_texture));
        Some((snap, srv_fmt, size))
    })();
    let snap = (|| -> Option<ID3D12Resource> {
        if !hit_distance_wanted() || hit_src == 0 {
            return None;
        }
        let texture = crate::resource::host_resource(hit_src as This)?;
        let host_texture = crate::resource::host_copy(hit_src as This)?;
        let layout = list.layout_now(&host_texture)?;
        // SAFETY: a live D3D12 texture resource.
        let desc = unsafe { texture.GetDesc() };
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT
            || desc.DepthOrArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
            || desc.Width < 2
            || desc.Height < 2
        {
            return None;
        }
        let half_size = [(desc.Width as u32) / 2, desc.Height / 2];
        let host = crate::host::host()?;
        let snap = hit_snap_texture(&host.device, half_size)?;

        let [to, back] = crate::barriers::around(
            texture,
            crate::barriers::WHOLE,
            layout,
            crate::barriers::ACCESS_COPY_SOURCE,
        );
        let src_box = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: half_size[0],
            bottom: half_size[1],
            back: 1,
        };
        // SAFETY: `snap` and `texture` are live for the duration of this scope and kept
        // alive on `list` below; `transmute_copy` populates `ManuallyDrop` without extra Drop.
        unsafe {
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&snap),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.list.ResourceBarrier(&[transition(&snap, REST_STATE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
            list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, Some(&src_box));
            crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
            list.list.ResourceBarrier(&[transition(&snap, D3D12_RESOURCE_STATE_COPY_DEST, REST_STATE)]);
        }
        list.keep(&snap);
        list.hold(Box::new(host_texture));

        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Relaxed) {
            tracing::info!(
                half_size = format_args!("{}x{}", half_size[0], half_size[1]),
                gpu_camera = gpu_cam.is_some(),
                rt_nr = rt_nr.is_some(),
                "DLSS-RR: captured first RT reflection SpecularHitDistance + RT G-buffer + GPU camera snapshot"
            );
        }
        Some(snap)
    })();

    if snap.is_none() && rt_nr.is_none() && gpu_cam.is_none() {
        return;
    }
    let mut ring = HIT_RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = ring.iter_mut().find(|e| e.vectors == vectors && e.depth == depth) {
        existing.snap = snap;
        existing.rt_nr = rt_nr;
        existing.gpu_cam = gpu_cam;
    } else {
        if ring.len() >= 8 {
            ring.remove(0);
        }
        ring.push(HitEntry { vectors, depth, snap, rt_nr, gpu_cam });
    }
}

fn take_hit_entry(
    vectors: This,
    depth: This,
) -> (
    Option<ID3D12Resource>,
    Option<(ID3D12Resource, DXGI_FORMAT, [u32; 2])>,
    Option<crate::dlssfg::GpuCameraOverride>,
) {
    let (v, d) = (vectors as usize, depth as usize);
    let mut ring = HIT_RING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pos) = ring.iter().rposition(|e| e.vectors == v && e.depth == d) else {
        return (None, None, None);
    };
    let entry = ring.remove(pos);
    let snap = if hit_distance_wanted() { entry.snap } else { None };
    let rt_nr = if rt_nr_wanted() { entry.rt_nr } else { None };
    (snap, rt_nr, entry.gpu_cam)
}

struct PreTransPool {
    size: [u32; 2],
    textures: [ID3D12Resource; 4],
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for PreTransPool {}
unsafe impl Sync for PreTransPool {}

#[derive(Clone)]
struct PreTransEntry {
    color: usize,
    depth: usize,
    snap: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for PreTransEntry {}
unsafe impl Sync for PreTransEntry {}

static PRE_TRANS_POOL: Mutex<Option<PreTransPool>> = Mutex::new(None);
static PRE_TRANS_RING: Mutex<Vec<PreTransEntry>> = Mutex::new(Vec::new());
static PRE_TRANS_NEXT: AtomicU32 = AtomicU32::new(0);

fn transparency_wanted() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env_ok = *ENV.get_or_init(|| {
        !std::env::var("LARP_DLSS_RR_TRANSPARENCY")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    });
    env_ok && wanted()
}

fn pre_trans_texture(device: &ID3D12Device, size: [u32; 2]) -> Option<ID3D12Resource> {
    let mut slot = PRE_TRANS_POOL.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_none_or(|p| p.size != size) {
        let made = (|| -> windows::core::Result<[ID3D12Resource; 4]> {
            Ok([
                make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
                make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
                make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
                make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, false)?,
            ])
        })();
        match made {
            Ok(textures) => {
                *slot = Some(PreTransPool { size, textures });
            }
            Err(e) => {
                static WARNED: AtomicBool = AtomicBool::new(false);
                if !WARNED.swap(true, Relaxed) {
                    tracing::warn!("DLSS-RR: ColorBeforeTransparency snapshot allocation failed ({e})");
                }
                return None;
            }
        }
    }
    let idx = (PRE_TRANS_NEXT.fetch_add(1, Relaxed) % 4) as usize;
    Some(slot.as_ref()?.textures[idx].clone())
}

/// Snapshots the HDR scene colour target immediately before the first
/// single-target forward/transparent draw (glass doors, windows, particles)
/// bound with the G-buffer's depth target, for `DLSSD.ColorBeforeTransparency`
/// and `DLSS.Input.Bias.Current.Color.Mask`.
pub(crate) fn snapshot_before_transparency(list: &HostList, color: usize, depth: usize) {
    if !transparency_wanted() || color == 0 || depth == 0 {
        return;
    }
    {
        let gbuf = GBUF_RING.lock().unwrap_or_else(|e| e.into_inner());
        if !gbuf.iter().any(|e| e.depth == depth) {
            return;
        }
    }
    {
        let ring = PRE_TRANS_RING.lock().unwrap_or_else(|e| e.into_inner());
        if ring.iter().any(|e| e.color == color && e.depth == depth) {
            return;
        }
    }
    let Some(texture) = crate::resource::host_resource(color as This) else { return };
    let Some(depth_tex) = crate::resource::host_resource(depth as This) else { return };
    let Some(host_texture) = crate::resource::host_copy(color as This) else { return };
    let Some(layout) = list.layout_now(&host_texture) else { return };
    // SAFETY: live D3D12 texture resources.
    let (desc, ddesc) = unsafe { (texture.GetDesc(), depth_tex.GetDesc()) };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT
        || desc.DepthOrArraySize != 1
        || desc.MipLevels != 1
        || desc.SampleDesc.Count != 1
        || desc.Width != ddesc.Width
        || desc.Height != ddesc.Height
        || desc.Width == 0
        || desc.Height == 0
    {
        return;
    }
    let size = [desc.Width as u32, desc.Height];
    let Some(host) = crate::host::host() else { return };
    let Some(snap) = pre_trans_texture(&host.device, size) else { return };
    let [to, back] = crate::barriers::around(
        texture,
        crate::barriers::WHOLE,
        layout,
        crate::barriers::ACCESS_COPY_SOURCE,
    );
    // SAFETY: `snap` and `texture` are live and kept alive on `list` below.
    unsafe {
        list.list.ResourceBarrier(&[transition(&snap, REST_STATE, D3D12_RESOURCE_STATE_COPY_DEST)]);
        crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
        list.list.CopyResource(&snap, texture);
        crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
        list.list.ResourceBarrier(&[transition(&snap, D3D12_RESOURCE_STATE_COPY_DEST, REST_STATE)]);
    }
    list.keep(&snap);
    list.hold(Box::new(host_texture));

    let mut ring = PRE_TRANS_RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = ring.iter_mut().find(|e| e.color == color && e.depth == depth) {
        existing.snap = snap;
    } else {
        if ring.len() >= 8 {
            ring.remove(0);
        }
        ring.push(PreTransEntry { color, depth, snap });
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Relaxed) {
        tracing::info!(
            size = format_args!("{}x{}", size[0], size[1]),
            "DLSS-RR: captured first pre-transparency HDR colour snapshot (DLSSD.ColorBeforeTransparency)"
        );
    }
}

fn take_before_transparency(color: This, depth: This) -> Option<ID3D12Resource> {
    if !transparency_wanted() {
        return None;
    }
    let (c, d) = (color as usize, depth as usize);
    let mut ring = PRE_TRANS_RING.lock().unwrap_or_else(|e| e.into_inner());
    let pos = ring.iter().rposition(|e| e.color == c && e.depth == d)?;
    Some(ring.remove(pos).snap)
}

/// Resting state of our unpacked textures between dispatches (ready for NGX to read).
const REST_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATES(
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0,
);

/// 15 views per dispatch (t0..t8 SRVs + u0..u5 UAVs) x 16 ring slots = 240 descriptors.
const VIEWS_PER_PASS: u32 = 15;
const RING_SLOTS: u32 = 16;
const TOTAL_VIEWS: u32 = VIEWS_PER_PASS * RING_SLOTS;

/// GPU-anchored parallax-delta `MotionVectorsReflection` / `GBuffer.SpecularMvec`
/// (ON by default when `SpecularHitDistance` is enabled; set `LARP_DLSS_RR_SPEC_MV=0`
/// to disable). Backed by the 1:1 GPU-synced camera basis & per-frame displacement
/// (`Srv s1+8` + `Cbv s1+152`) and gated by `flat_w` so flat floors/doors/windows
/// receive parallax-exact reflection motion vectors for faster DLSS-RR convergence
/// during movement while curved convex edges fall back smoothly to surface MVs.
fn spec_mv_wanted() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env_ok = *ENV.get_or_init(|| {
        !std::env::var("LARP_DLSS_RR_SPEC_MV")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    });
    env_ok && hit_distance_wanted()
}

fn guide_filter_wanted() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    *ENV.get_or_init(|| {
        !std::env::var("LARP_DLSS_RR_GUIDE_FILTER")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

fn env_brdf_wanted() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    *ENV.get_or_init(|| {
        !std::env::var("LARP_DLSS_RR_ENV_BRDF")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

static PREV_VIEW: Mutex<Option<crate::dlssfg::ViewFrame>> = Mutex::new(None);
static GPU_CAM_ORIGIN: Mutex<Option<[f64; 3]>> = Mutex::new(None);

fn depth_srv_format(fmt: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match fmt {
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS => {
            Some(DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS)
        }
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_FLOAT => Some(DXGI_FORMAT_R32_FLOAT),
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_R24_UNORM_X8_TYPELESS => {
            Some(DXGI_FORMAT_R24_UNORM_X8_TYPELESS)
        }
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_UNORM => Some(DXGI_FORMAT_R16_UNORM),
        _ => None,
    }
}

fn mv_srv_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt {
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R32G32_TYPELESS => DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32G32B32A32_TYPELESS => DXGI_FORMAT_R32G32B32A32_FLOAT,
        other => other,
    }
}

const UNPACK_HLSL: &str = r#"
cbuffer Params : register(b0) {
    uint Width;
    uint Height;
    // bit 0: HasHit, bit 1: HasSpecMv, bit 2: HasCamera, bit 3: DepthInverted,
    // bit 4: HasDepth, bit 5: GuideFilter, bit 6: UseEnvBrdf, bit 7: HasPreTrans,
    // bit 8: HasRtNormRough (post-clearcoat/puddle/decal RT G-buffer from Srv s1+88)
    uint Flags;
    float _pad0;
    float2 MvScale;
    float2 InvMvScale;
    float NearP;
    float FarP;
    float InvSx;     // 1.0 / to_clip[0][0]
    float InvSy;     // 1.0 / to_clip[1][1]
    float3 CamRight; // world-space camera +X axis (row 0 of to_world)
    float _pad1;
    float3 CamUp;    // world-space camera +Y axis (row 1 of to_world)
    float _pad2;
    float3 CamBack;  // world-space camera +Z axis (row 2 of to_world, pointing behind eye)
    float _pad3;
    float4 PrevM0;   // rows 0..3 of current-camera-relative -> previous unjittered clip
    float4 PrevM1;
    float4 PrevM2;
    float4 PrevM3;
};

Texture2D<float4> gRT0           : register(t0);
Texture2D<float4> gRT1           : register(t1);
Texture2D<float4> gRT2           : register(t2);
Texture2D<float4> gHitSnap       : register(t3);
Texture2D<float>  gDepth         : register(t4);
Texture2D<float2> gMotionVectors : register(t5);
Texture2D<float4> gColor         : register(t6);
Texture2D<float4> gPreTrans      : register(t7);
Texture2D<float4> gRtNormRough   : register(t8);

RWTexture2D<float4> gDiffuseAlbedo       : register(u0);
RWTexture2D<float4> gSpecularAlbedo      : register(u1);
RWTexture2D<float4> gNormalRoughness     : register(u2);
RWTexture2D<float>  gSpecularHitDistance : register(u3);
RWTexture2D<float2> gSpecularMvec        : register(u4);
RWTexture2D<float>  gReactiveMask        : register(u5);

float srgb_to_linear(float c) {
    return (c <= 0.04045f) ? (c / 12.92f) : pow(max((c + 0.055f) / 1.055f, 0.0f), 2.4f);
}

// 24-bit 12:12 Signed Octahedral World-Space Normal (RT1.yzw or gRtNormRough.xyz).
float3 decode_oct24_xyz(float3 v) {
    uint b0 = (uint)(v.x * 255.0f + 0.5f);
    uint b1 = (uint)(v.y * 255.0f + 0.5f);
    uint b2 = (uint)(v.z * 255.0f + 0.5f);
    uint packed24 = b0 | (b1 << 8u) | (b2 << 16u);
    float qx = (float)(packed24 & 0xfffu) * (2.0f / 4095.0f) - 1.0f;
    float qy = (float)((packed24 >> 12u) & 0xfffu) * (2.0f / 4095.0f) - 1.0f;
    float qz = (1.0f - abs(qx)) - abs(qy);
    float qt = saturate(-qz);
    qx += (qx >= 0.0f) ? -qt : qt;
    qy += (qy >= 0.0f) ? -qt : qt;
    float3 n = float3(qx, qy, qz);
    float len2 = dot(n, n);
    return (len2 > 1e-8f) ? (n * rsqrt(len2)) : float3(0.0f, 0.0f, 1.0f);
}

void load_normal_roughness(int2 coord, bool use_rt_nr, out float3 n_res, out float r_res) {
    if (use_rt_nr) {
        float4 nr = gRtNormRough.Load(int3(coord, 0));
        if ((nr.x + nr.y + nr.z + nr.w) > 0.0f) {
            n_res = decode_oct24_xyz(nr.xyz);
            r_res = saturate(nr.w);
            return;
        }
    }
    float4 rt1 = gRT1.Load(int3(coord, 0));
    n_res = decode_oct24_xyz(rt1.yzw);
    r_res = saturate(1.0f - rt1.x);
}

// Lazarov / Karis / NVIDIA DLSS-RR pre-integrated EnvBRDF specular albedo,
// with the title's own F90 specular micro-occlusion (saturate(16.5 * sum(f0)))
// so low-F0 matte/crevice surfaces do not receive bright grazing Fresnel spikes.
float3 env_brdf_approx(float3 f0, float roughness, float ndotv) {
    float4 c0 = float4(-1.0f, -0.0275f, -0.572f, 0.022f);
    float4 c1 = float4( 1.0f,  0.0425f,  1.04f, -0.04f);
    float4 r = roughness * c0 + c1;
    float a004 = min(r.x * r.x, exp2(-9.28f * ndotv)) * r.x + r.y;
    float2 ab = float2(-1.04f, 1.04f) * a004 + r.zw;
    float micro_occ = saturate(16.5f * (f0.x + f0.y + f0.z));
    return saturate(f0 * ab.x + ab.y * micro_occ);
}

[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= Width || dtid.y >= Height) {
        return;
    }
    int3 p = int3(dtid.xy, 0);
    float4 rt0 = gRT0.Load(p);
    float4 rt2 = gRT2.Load(p);

    // Diffuse albedo (sRGB -> linear). Title already bakes (1 - metallic) into RT0.
    float3 diffuse = float3(
        srgb_to_linear(rt0.x),
        srgb_to_linear(rt0.y),
        srgb_to_linear(rt0.z)
    );

    // Specular F0 reflectance: inverse of o = sqrt(1 - sqrt(1 - F0)).
    float3 u = 1.0f - rt2.xyz * rt2.xyz;
    float3 f0 = saturate(1.0f - u * u);

    float ndc_x = ((float(dtid.x) + 0.5f) / float(Width)) * 2.0f - 1.0f;
    float ndc_y = 1.0f - ((float(dtid.y) + 0.5f) / float(Height)) * 2.0f;
    float3 ray_unnorm = (ndc_x * InvSx) * CamRight + (ndc_y * InvSy) * CamUp - CamBack;
    float3 ray_dir = normalize(ray_unnorm);

    float d_hw = ((Flags & 16u) != 0u) ? gDepth.Load(p) : 0.0f;
    float rz = ((Flags & 8u) != 0u) ? d_hw : (1.0f - d_hw);
    bool valid_depth = ((Flags & 16u) != 0u) && ((Flags & 4u) != 0u) && (rz > 1e-6f) && isfinite(rz);
    bool use_rt_nr = ((Flags & 256u) != 0u) && valid_depth;

    // Prefer post-clearcoat / post-wetness / post-decal RT normal & roughness
    // (`Srv s1+88` of `71883e40620a567a`) on opaque pixels so car clearcoat,
    // wet puddles, and floor polish decals match the exact traced RT surface.
    float3 n;
    float roughness;
    load_normal_roughness(int2(dtid.xy), use_rt_nr, n, roughness);

    float z_lin = valid_depth ? ((NearP * FarP) / (NearP + rz * (FarP - NearP))) : 0.0f;
    float3 pos_c = z_lin * ray_unnorm;
    float inv_w2 = 2.0f / float(Width);
    float inv_h2 = 2.0f / float(Height);

    // Plane-aware 3x3 Toksvig normal & roughness stabilization for grazing-angle
    // surfaces (e.g. polished floors, car panels, doors viewed from an angle).
    // Uses 3D plane-normal offset `abs(dot(n, pos_q - pos_c))` instead of raw
    // `abs(zq - z_lin)` so steep grazing angles (`75-89 deg`, where `dz` per pixel
    // grows as `tan(theta)`) stay 100% connected across the surface while true
    // depth/silhouette edges remain razor-sharp.
    float3 n_out = n;
    float3 n_macro = n;
    float r_out = roughness;
    float flat_w = 1.0f;
    float toksvig_var = 0.0f;
    if ((Flags & 32u) != 0u && valid_depth) {
        float plane_eps = max(z_lin * 0.015f, 0.025f);
        float3 n_sum = n * 2.0f;
        float r_sum = roughness * 2.0f;
        float w_sum = 2.0f;
        int2 max_xy = int2(int(Width) - 1, int(Height) - 1);
        [unroll]
        for (int dy = -1; dy <= 1; ++dy) {
            [unroll]
            for (int dx = -1; dx <= 1; ++dx) {
                if (dx == 0 && dy == 0) {
                    continue;
                }
                int2 q = clamp(int2(dtid.xy) + int2(dx, dy), int2(0, 0), max_xy);
                float dq = gDepth.Load(int3(q, 0));
                float rzq = ((Flags & 8u) != 0u) ? dq : (1.0f - dq);
                if (rzq > 1e-6f && isfinite(rzq)) {
                    float zq = (NearP * FarP) / (NearP + rzq * (FarP - NearP));
                    float q_ndc_x = (float(q.x) + 0.5f) * inv_w2 - 1.0f;
                    float q_ndc_y = 1.0f - (float(q.y) + 0.5f) * inv_h2;
                    float3 pos_q = zq * ((q_ndc_x * InvSx) * CamRight + (q_ndc_y * InvSy) * CamUp - CamBack);
                    float dp = abs(dot(n, pos_q - pos_c));
                    if (dp < plane_eps) {
                        float3 nq;
                        float rq;
                        load_normal_roughness(q, (Flags & 256u) != 0u, nq, rq);
                        float ndot = dot(n, nq);
                        if (ndot > 0.72f) {
                            float wz = 1.0f - (dp / plane_eps);
                            float wn = saturate((ndot - 0.72f) / 0.28f);
                            float ws = (dx == 0 || dy == 0) ? 1.0f : 0.707f;
                            float w = wz * wn * ws;
                            n_sum += nq * w;
                            r_sum += rq * w;
                            w_sum += w;
                        }
                    }
                }
            }
        }
        float3 n_avg = n_sum / w_sum;
        float n_len = length(n_avg);
        float3 n_filt = (n_len > 1e-4f) ? (n_avg / n_len) : n;
        float r_filt = r_sum / w_sum;
        float toksvig = saturate((1.0f - n_len) / max(n_len, 0.25f));
        float toksvig_excess = max(toksvig - 0.01f, 0.0f);
        float r_toksvig = sqrt(saturate(r_filt * r_filt + toksvig_excess * 0.15f));
        float ndotv_filt = saturate(dot(n_filt, -ray_dir));
        float grazing = saturate((0.85f - ndotv_filt) / 0.55f);
        float alias_w = saturate(toksvig * 14.0f);
        float filt_w = saturate(max(grazing * 0.96f, alias_w * 0.85f));
        n_macro = n_filt;
        toksvig_var = toksvig;
        n_out = normalize(lerp(n, n_filt, filt_w));
        r_out = lerp(roughness, r_toksvig, filt_w);
        flat_w = saturate((n_len - 0.92f) / 0.07f);
    }

    // Jitter-stable grazing Fresnel EnvBRDF specular albedo: evaluated with the
    // plane-filtered 3x3 macro normal `n_macro` down to `ndotv = 0.03` (~88.3 deg)
    // so DLSS-RR's demodulation albedo matches the title's steep grazing Fresnel
    // reflections instead of seeing un-demodulated bright highlights at oblique angles.
    float3 spec = f0;
    if ((Flags & 64u) != 0u && (Flags & 4u) != 0u && max(f0.x, max(f0.y, f0.z)) > 1e-4f) {
        float ndotv = max(saturate(dot(n_macro, -ray_dir)), 0.03f);
        float3 env_spec = env_brdf_approx(f0, r_out, ndotv);
        float fresnel_keep = saturate((0.82f - r_out) / 0.25f);
        spec = lerp(f0, env_spec, fresnel_keep);
    }

    // Plane-aware harmonic-mean bilateral 5x5 SpecularHitDistance fill (capped at 64m):
    // - Uses 3D plane-normal offset `abs(dot(n_macro, pos_q - pos_c))` so oblique/grazing
    //   car panels, wet asphalt, and polished floors keep full 5x5 neighbor support.
    // - Emitted on mirrors, car paint, puddles, and polished floors (`r_out < 0.48`,
    //   fade `0.36..0.48`); rough painted doors/walls (`r_out >= 0.48`) hold a steady
    //   64m guide so wide-cone stochastic bounce rays never trigger disocclusion shimmer.
    float hit_d = 64.0f;
    if ((Flags & 1u) != 0u && r_out < 0.48f) {
        int2 half_max = int2(max(int(Width >> 1u) - 1, 0), max(int(Height >> 1u) - 1, 0));
        int2 full_max = int2(int(Width) - 1, int(Height) - 1);
        int2 hc = clamp(int2(dtid.xy >> 1u), int2(0, 0), half_max);
        float plane_eps = valid_depth ? max(z_lin * 0.04f, 0.08f) : 1e9f;
        float inv_d_sum = 0.0f;
        float w_total = 0.0f;
        [unroll]
        for (int dy = -2; dy <= 2; ++dy) {
            [unroll]
            for (int dx = -2; dx <= 2; ++dx) {
                int2 q = clamp(hc + int2(dx, dy), int2(0, 0), half_max);
                float raw_hit = gHitSnap.Load(int3(q, 0)).x;
                if (isfinite(raw_hit)) {
                    float d = abs(raw_hit);
                    if (d > 0.001f) {
                        float d_clamped = clamp(d, 0.12f, 64.0f);
                        float w = (dx == 0 && dy == 0) ? 3.0f : (1.0f / (1.0f + 0.5f * float(dx * dx + dy * dy)));
                        if (valid_depth && (dx != 0 || dy != 0)) {
                            int2 fq = clamp(q * 2, int2(0, 0), full_max);
                            float dq = gDepth.Load(int3(fq, 0));
                            float rzq = ((Flags & 8u) != 0u) ? dq : (1.0f - dq);
                            if (rzq > 1e-6f && isfinite(rzq)) {
                                float zq = (NearP * FarP) / (NearP + rzq * (FarP - NearP));
                                float fq_ndc_x = (float(fq.x) + 0.5f) * inv_w2 - 1.0f;
                                float fq_ndc_y = 1.0f - (float(fq.y) + 0.5f) * inv_h2;
                                float3 pos_q = zq * ((fq_ndc_x * InvSx) * CamRight + (fq_ndc_y * InvSy) * CamUp - CamBack);
                                float dp = abs(dot(n_macro, pos_q - pos_c));
                                float wz = saturate(1.0f - dp / plane_eps);
                                float3 nq;
                                float rq;
                                load_normal_roughness(fq, (Flags & 256u) != 0u, nq, rq);
                                float wn = saturate((dot(n_macro, nq) - 0.5f) / 0.5f);
                                w *= (0.05f + 0.95f * wz * wn);
                            } else {
                                w *= 0.05f;
                            }
                        }
                        inv_d_sum += w / d_clamped;
                        w_total += w;
                    }
                }
            }
        }
        if (w_total > 0.0f && inv_d_sum > 1e-6f) {
            float h_dist = clamp(w_total / inv_d_sum, 0.12f, 64.0f);
            float gloss_w = saturate((0.48f - r_out) / 0.12f);
            hit_d = lerp(64.0f, h_dist, gloss_w);
        }
    }

    // Per-pixel transparency reactive mask from pre-transparency vs post-transparency
    // HDR scene colour (0.0 on opaque pixels; ramps cleanly on glass/alpha reflections).
    float react = 0.0f;
    if ((Flags & 128u) != 0u) {
        float3 c_after = gColor.Load(p).rgb;
        float3 c_before = gPreTrans.Load(p).rgb;
        float3 diff = abs(c_after - c_before);
        float peak_diff = max(diff.x, max(diff.y, diff.z));
        float peak_col = max(
            max(c_after.x, max(c_after.y, c_after.z)),
            max(c_before.x, max(c_before.y, c_before.z))
        );
        react = saturate((peak_diff / (peak_col + 0.05f) - 0.03f) * 1.6f);
    }

    // GPU-anchored parallax-delta SpecularMvec (`MotionVectorsReflection` / `GBuffer.SpecularMvec`):
    // adds ONLY `(prev_virt_px - prev_surf_px)` onto the GPU's frame-exact `surf_mv_px`.
    // Sub-pixel jitter and `curr_px` cancel identically, pure camera rotation yields zero
    // parallax delta (100% immune to CPU camera-thread lag during mouse turns), and camera
    // translation shifts cleanly by virtual reflection depth (`z_lin + hit_d`).
    float2 surf_mv_raw = gMotionVectors.Load(p);
    float2 spec_mv_raw = surf_mv_raw;
    if ((Flags & 2u) != 0u && valid_depth && hit_d > 0.001f && r_out < 0.55f) {
        float3 rel_pos = z_lin * ray_unnorm;
        float4 prev_surf_clip = rel_pos.x * PrevM0 + rel_pos.y * PrevM1 + rel_pos.z * PrevM2 + PrevM3;
        float4 prev_virt_clip;
        bool is_sky = (hit_d >= 9000.0f);
        if (is_sky) {
            prev_virt_clip = ray_dir.x * PrevM0 + ray_dir.y * PrevM1 + ray_dir.z * PrevM2;
        } else {
            float3 rel_virt = rel_pos + ray_dir * hit_d;
            prev_virt_clip = rel_virt.x * PrevM0 + rel_virt.y * PrevM1 + rel_virt.z * PrevM2 + PrevM3;
        }
        if (prev_surf_clip.w > 1e-4f && prev_virt_clip.w > 1e-4f) {
            float2 prev_surf_ndc = prev_surf_clip.xy / prev_surf_clip.w;
            float2 prev_surf_px = float2(
                (prev_surf_ndc.x * 0.5f + 0.5f) * float(Width),
                (0.5f - prev_surf_ndc.y * 0.5f) * float(Height)
            );
            float2 prev_virt_ndc = prev_virt_clip.xy / prev_virt_clip.w;
            float2 prev_virt_px = float2(
                (prev_virt_ndc.x * 0.5f + 0.5f) * float(Width),
                (0.5f - prev_virt_ndc.y * 0.5f) * float(Height)
            );
            float2 surf_mv_px = surf_mv_raw * MvScale;
            float2 parallax_px = prev_virt_px - prev_surf_px;
            float max_delta = float(Width) * 0.35f;
            if (all(isfinite(parallax_px)) && dot(parallax_px, parallax_px) <= max_delta * max_delta) {
                float spec_w = saturate((0.55f - r_out) / 0.25f) * flat_w;
                float2 out_mv_px = surf_mv_px + parallax_px * spec_w;
                spec_mv_raw = out_mv_px * InvMvScale;
            }
        }
    }

    gDiffuseAlbedo[dtid.xy]       = float4(diffuse, 1.0f);
    gSpecularAlbedo[dtid.xy]      = float4(spec, 1.0f);
    gNormalRoughness[dtid.xy]     = float4(n_out, r_out);
    gSpecularHitDistance[dtid.xy] = hit_d;
    gSpecularMvec[dtid.xy]        = spec_mv_raw;
    gReactiveMask[dtid.xy]        = react;
}
"#;

static GIVEN_UP: OnceLock<String> = OnceLock::new();
static UNPACKED_COUNT: AtomicU64 = AtomicU64::new(0);

fn give_up(why: String) {
    if GIVEN_UP.set(why.clone()).is_ok() {
        tracing::warn!("DLSS-RR: G-buffer unpack pass given up for the run; falling back to DLSS-SR: {why}");
    }
}

struct UnpackTargets {
    size: [u32; 2],
    diffuse: ID3D12Resource,
    specular: ID3D12Resource,
    normal_roughness: ID3D12Resource,
    hit_distance: ID3D12Resource,
    spec_mvec: ID3D12Resource,
    reactive_mask: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for UnpackTargets {}
unsafe impl Sync for UnpackTargets {}

struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    targets: Mutex<Option<Arc<UnpackTargets>>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| Pass::new(device).map_err(|e| give_up(format!("init failed ({e})"))).ok())
        .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        use windows::core::s;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let ranges = [
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 9,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            },
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                NumDescriptors: 6,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 9,
            },
        ];
        let params = [
            crate::host::root_param_constants(0, 40),
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: ranges.len() as u32,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 0,
            pStaticSamplers: std::ptr::null(),
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let code = crate::host::compile(UNPACK_HLSL, s!("main"), s!("cs_5_1"))?;
        // SAFETY: live descriptors, bytecode, and device.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let pipeline: ID3D12PipelineState = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: TOTAL_VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                pipeline,
                targets: Mutex::new(None),
            })
        }
    }

    fn targets(&self, device: &ID3D12Device, size: [u32; 2]) -> Option<Arc<UnpackTargets>> {
        let mut slot = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = slot.as_ref().filter(|t| t.size == size) {
            return Some(t.clone());
        }
        let made = (|| -> windows::core::Result<UnpackTargets> {
            Ok(UnpackTargets {
                size,
                diffuse: make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, true)?,
                specular: make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, true)?,
                normal_roughness: make_texture(device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, true)?,
                hit_distance: make_texture(device, size, DXGI_FORMAT_R16_FLOAT, true)?,
                spec_mvec: make_texture(device, size, DXGI_FORMAT_R16G16_FLOAT, true)?,
                reactive_mask: make_texture(device, size, DXGI_FORMAT_R8_UNORM, true)?,
            })
        })();
        match made {
            Ok(t) => {
                let arc = Arc::new(t);
                *slot = Some(arc.clone());
                tracing::info!(
                    size = format_args!("{}x{}", size[0], size[1]),
                    "DLSS-RR: unpacked G-buffer + SpecularHitDistance + SpecularMvec + ReactiveMask textures created"
                );
                Some(arc)
            }
            Err(e) => {
                give_up(format!("unpacked G-buffer allocation {}x{} ({e})", size[0], size[1]));
                None
            }
        }
    }
}

/// Unpacked G-buffer resources ready for NGX `NVSDK_NGX_Feature_RayReconstruction`.
pub(crate) struct Unpacked {
    pub diffuse: *mut c_void,
    pub specular: *mut c_void,
    pub normal_roughness: *mut c_void,
    pub hit_distance: Option<*mut c_void>,
    pub spec_mvec: Option<*mut c_void>,
    pub before_transparency: Option<*mut c_void>,
    pub reactive_mask: Option<*mut c_void>,
    _hold_pre_trans: Option<ID3D12Resource>,
    _hold: Arc<UnpackTargets>,
}

/// Unpacks the title's G-buffer (`RT0..RT2`), bilateral `SpecularHitDistance`,
/// pre-transparency reactive mask, and optional analytic `SpecularMvec`
/// on `list`, immediately before DLSS-RR evaluation.
pub(crate) fn unpack(
    list: &HostList,
    state: &mut crate::draw::State,
    color: This,
    vectors: This,
    depth: This,
    render: [u32; 2],
    mv_scale: [f32; 2],
    reset: bool,
    view: &mut crate::dlssfg::ViewFrame,
) -> Option<Unpacked> {
    if GIVEN_UP.get().is_some() || render[0] == 0 || render[1] == 0 {
        return None;
    }
    let Some([t_rt0, t_rt1, t_rt2]) = lookup_gbuffer(vectors, depth) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!("DLSS-RR: waiting for 6-MRT G-buffer matching (vectors, depth); using DLSS-SR meanwhile");
        }
        return None;
    };
    let (Some(rt0), Some(rt1), Some(rt2), Some(depth_res), Some(mv_res), Some(color_res)) = (
        crate::dlss::input_resource(list, t_rt0),
        crate::dlss::input_resource(list, t_rt1),
        crate::dlss::input_resource(list, t_rt2),
        crate::resource::host_resource(depth),
        crate::resource::host_resource(vectors),
        crate::resource::host_resource(color),
    ) else {
        return None;
    };
    let host = crate::host::host()?;
    let pass = pass(&host.device)?;
    let targets = pass.targets(&host.device, render)?;
    let (hit_snap, rt_nr_snap, gpu_cam) = take_hit_entry(vectors, depth);
    if let Some(gc) = &gpu_cam {
        let cpu_pos = view.cam_pos();
        let (origin, used_gpu_pos) = {
            let mut slot = GPU_CAM_ORIGIN.lock().unwrap_or_else(|e| e.into_inner());
            if reset {
                *slot = None;
            }
            if let Some(d) = gc.delta_pos {
                let d_len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                if d_len > 0.005 {
                    static DELTA_LOGGED: AtomicBool = AtomicBool::new(false);
                    if !DELTA_LOGGED.swap(true, Relaxed) {
                        tracing::info!(
                            delta_m = format_args!("{d_len:.4}"),
                            "DLSS-RR: tracking live per-frame GPU camera displacement from Cbv s1+152"
                        );
                    }
                }
                let next = match *slot {
                    Some(prev) => {
                        let cand = [prev[0] + d[0], prev[1] + d[1], prev[2] + d[2]];
                        let dx = cand[0] - cpu_pos[0];
                        let dy = cand[1] - cpu_pos[1];
                        let dz = cand[2] - cpu_pos[2];
                        if dx * dx + dy * dy + dz * dz <= 225.0 {
                            cand
                        } else {
                            cpu_pos
                        }
                    }
                    None => cpu_pos,
                };
                *slot = Some(next);
                (next, true)
            } else {
                *slot = Some(cpu_pos);
                (cpu_pos, false)
            }
        };
        let (synced, align_min) = view.with_gpu_camera_origin(gc, origin);
        *view = synced;
        static GPU_CAM_BOUND: AtomicBool = AtomicBool::new(false);
        if !GPU_CAM_BOUND.swap(true, Relaxed) {
            tracing::info!(
                has_gpu_pos = used_gpu_pos,
                align_min = format_args!("{align_min:.5}"),
                "DLSS-RR: synchronized WorldToView/ViewToClip with command-list GPU camera buffer"
            );
        }
    } else if reset {
        *GPU_CAM_ORIGIN.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    let has_hit = hit_snap.is_some();
    let has_rt_nr = rt_nr_snap.as_ref().is_some_and(|(_, _, sz)| *sz == render);
    let pre_trans = take_before_transparency(color, depth);
    let has_pre_trans = pre_trans.is_some()
        && unsafe { color_res.GetDesc().Format == DXGI_FORMAT_R16G16B16A16_FLOAT };
    let has_camera = view.inv_sx.is_finite()
        && view.inv_sy.is_finite()
        && view.near.is_finite()
        && view.far.is_finite()
        && view.far > view.near
        && view.cam_right.iter().chain(&view.cam_up).chain(&view.cam_back).all(|v| v.is_finite());

    let prev_view = {
        let mut slot = PREV_VIEW.lock().unwrap_or_else(|e| e.into_inner());
        let prev = if reset { None } else { *slot };
        *slot = has_camera.then_some(*view);
        prev
    };
    let depth_fmt = depth_srv_format(unsafe { depth_res.GetDesc().Format });
    let mv_fmt = mv_srv_format(unsafe { mv_res.GetDesc().Format });
    let sx = if mv_scale[0].is_finite() && mv_scale[0] != 0.0 { mv_scale[0] } else { 1.0 };
    let sy = if mv_scale[1].is_finite() && mv_scale[1] != 0.0 { mv_scale[1] } else { 1.0 };
    let prev_m = prev_view.map(|pv| view.cam_rel_to_prev_clip(&pv));
    let has_spec_mv = spec_mv_wanted()
        && has_hit
        && has_camera
        && depth_fmt.is_some()
        && prev_m.as_ref().is_some_and(|m| m.iter().flatten().all(|v| v.is_finite()));
    let pm = prev_m.unwrap_or([[0.0; 4]; 4]);

    let slot = (pass.next.fetch_add(1, Relaxed) % RING_SLOTS) * VIEWS_PER_PASS;
    let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pass.cpu + ((slot + at) * pass.step) as usize };
    let srv_desc = |format: DXGI_FORMAT| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let srv_unorm = srv_desc(DXGI_FORMAT_R8G8B8A8_UNORM);
    let srv_rgba16f = srv_desc(DXGI_FORMAT_R16G16B16A16_FLOAT);
    let srv_depth = srv_desc(depth_fmt.unwrap_or(DXGI_FORMAT_R8G8B8A8_UNORM));
    let srv_mv = srv_desc(mv_fmt);
    let uav_desc = |format: DXGI_FORMAT| D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
    };
    let uav_rgba16f = uav_desc(DXGI_FORMAT_R16G16B16A16_FLOAT);
    let uav_r16f = uav_desc(DXGI_FORMAT_R16_FLOAT);
    let uav_rg16f = uav_desc(DXGI_FORMAT_R16G16_FLOAT);
    let uav_r8 = uav_desc(DXGI_FORMAT_R8_UNORM);
    let l = &list.list;
    crate::cardzones::own(list, "layer: DLSS-RR G-buffer unpack");
    let flags = u32::from(has_hit)
        | (u32::from(has_spec_mv) << 1)
        | (u32::from(has_camera) << 2)
        | (u32::from(view.depth_inverted) << 3)
        | (u32::from(depth_fmt.is_some()) << 4)
        | (u32::from(guide_filter_wanted()) << 5)
        | (u32::from(env_brdf_wanted()) << 6)
        | (u32::from(has_pre_trans) << 7)
        | (u32::from(has_rt_nr) << 8);
    let constants: [u32; 40] = [
        render[0],
        render[1],
        flags,
        0,
        sx.to_bits(),
        sy.to_bits(),
        (1.0f32 / sx).to_bits(),
        (1.0f32 / sy).to_bits(),
        view.near.to_bits(),
        view.far.to_bits(),
        view.inv_sx.to_bits(),
        view.inv_sy.to_bits(),
        view.cam_right[0].to_bits(),
        view.cam_right[1].to_bits(),
        view.cam_right[2].to_bits(),
        0,
        view.cam_up[0].to_bits(),
        view.cam_up[1].to_bits(),
        view.cam_up[2].to_bits(),
        0,
        view.cam_back[0].to_bits(),
        view.cam_back[1].to_bits(),
        view.cam_back[2].to_bits(),
        0,
        pm[0][0].to_bits(), pm[0][1].to_bits(), pm[0][2].to_bits(), pm[0][3].to_bits(),
        pm[1][0].to_bits(), pm[1][1].to_bits(), pm[1][2].to_bits(), pm[1][3].to_bits(),
        pm[2][0].to_bits(), pm[2][1].to_bits(), pm[2][2].to_bits(), pm[2][3].to_bits(),
        pm[3][0].to_bits(), pm[3][1].to_bits(), pm[3][2].to_bits(), pm[3][3].to_bits(),
    ];
    // SAFETY: an open host list; live title G-buffer, depth, and MV textures in
    // SHADER_RESOURCE, `hit_snap` (or `rt2`) in SRV state, and unpacked targets
    // transitioned around Dispatch.
    unsafe {
        host.device.CreateShaderResourceView(rt0, Some(&srv_unorm), cpu(0));
        host.device.CreateShaderResourceView(rt1, Some(&srv_unorm), cpu(1));
        host.device.CreateShaderResourceView(rt2, Some(&srv_unorm), cpu(2));
        if let Some(snap) = hit_snap.as_ref() {
            host.device.CreateShaderResourceView(snap, Some(&srv_rgba16f), cpu(3));
        } else {
            host.device.CreateShaderResourceView(rt2, Some(&srv_unorm), cpu(3));
        }
        let depth_srv_res = if depth_fmt.is_some() { depth_res } else { rt2 };
        host.device.CreateShaderResourceView(depth_srv_res, Some(&srv_depth), cpu(4));
        host.device.CreateShaderResourceView(mv_res, Some(&srv_mv), cpu(5));
        if has_pre_trans {
            host.device.CreateShaderResourceView(color_res, Some(&srv_rgba16f), cpu(6));
            if let Some(pt) = pre_trans.as_ref() {
                host.device.CreateShaderResourceView(pt, Some(&srv_rgba16f), cpu(7));
            }
        } else {
            host.device.CreateShaderResourceView(rt2, Some(&srv_unorm), cpu(6));
            host.device.CreateShaderResourceView(rt2, Some(&srv_unorm), cpu(7));
        }
        if has_rt_nr
            && let Some((ref nr_tex, nr_fmt, _)) = rt_nr_snap
        {
            let srv_nr = srv_desc(nr_fmt);
            host.device.CreateShaderResourceView(nr_tex, Some(&srv_nr), cpu(8));
        } else {
            host.device.CreateShaderResourceView(rt1, Some(&srv_unorm), cpu(8));
        }
        host.device.CreateUnorderedAccessView(&targets.diffuse, None::<&ID3D12Resource>, Some(&uav_rgba16f), cpu(9));
        host.device.CreateUnorderedAccessView(&targets.specular, None::<&ID3D12Resource>, Some(&uav_rgba16f), cpu(10));
        host.device.CreateUnorderedAccessView(
            &targets.normal_roughness,
            None::<&ID3D12Resource>,
            Some(&uav_rgba16f),
            cpu(11),
        );
        host.device.CreateUnorderedAccessView(&targets.hit_distance, None::<&ID3D12Resource>, Some(&uav_r16f), cpu(12));
        host.device.CreateUnorderedAccessView(&targets.spec_mvec, None::<&ID3D12Resource>, Some(&uav_rg16f), cpu(13));
        host.device.CreateUnorderedAccessView(&targets.reactive_mask, None::<&ID3D12Resource>, Some(&uav_r8), cpu(14));
        l.ResourceBarrier(&[
            transition(&targets.diffuse, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.specular, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.normal_roughness, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.hit_distance, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.spec_mvec, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.reactive_mask, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
        l.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        l.SetComputeRootSignature(&pass.root);
        l.SetPipelineState(&pass.pipeline);
        l.SetComputeRoot32BitConstants(0, constants.len() as u32, constants.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pass.gpu + u64::from(slot * pass.step) });
        l.Dispatch(render[0].div_ceil(8), render[1].div_ceil(8), 1);
        l.ResourceBarrier(&[
            transition(&targets.diffuse, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.specular, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.normal_roughness, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.hit_distance, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.spec_mvec, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.reactive_mask, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
        ]);
    }
    if let Some(snap) = hit_snap {
        list.keep(&snap);
    }
    if let Some((nr_tex, _, _)) = rt_nr_snap {
        list.keep(&nr_tex);
    }
    let before_transparency = if has_pre_trans {
        pre_trans.as_ref().map(|pt| {
            list.keep(pt);
            pt.as_raw()
        })
    } else {
        None
    };
    list.hold(Box::new(targets.clone()));
    state.after_foreign(list);
    if UNPACKED_COUNT.fetch_add(1, Relaxed) == 0 {
        tracing::info!(
            render = format_args!("{}x{}", render[0], render[1]),
            has_hit_distance = has_hit,
            has_rt_nr,
            has_spec_mvec = has_spec_mv,
            has_pre_trans,
            has_env_brdf = has_camera,
            "DLSS-RR: first G-buffer unpack pass recorded"
        );
    }
    if has_hit {
        static HIT_BOUND: AtomicBool = AtomicBool::new(false);
        if !HIT_BOUND.swap(true, Relaxed) {
            tracing::info!(
                render = format_args!("{}x{}", render[0], render[1]),
                "DLSS-RR: first bilateral SpecularHitDistance bound to NGX"
            );
        }
    }
    if has_spec_mv {
        static SMV_BOUND: AtomicBool = AtomicBool::new(false);
        if !SMV_BOUND.swap(true, Relaxed) {
            tracing::info!(
                render = format_args!("{}x{}", render[0], render[1]),
                "DLSS-RR: first analytic SpecularMvec bound to NGX"
            );
        }
    }
    if before_transparency.is_some() {
        static PT_BOUND: AtomicBool = AtomicBool::new(false);
        if !PT_BOUND.swap(true, Relaxed) {
            tracing::info!(
                render = format_args!("{}x{}", render[0], render[1]),
                "DLSS-RR: first ColorBeforeTransparency + ReactiveMask bound to NGX"
            );
        }
    }
    let use_reactive = std::env::var("LARP_DLSS_RR_REACTIVE").as_deref() == Ok("1");
    Some(Unpacked {
        diffuse: targets.diffuse.as_raw(),
        specular: targets.specular.as_raw(),
        normal_roughness: targets.normal_roughness.as_raw(),
        hit_distance: has_hit.then(|| targets.hit_distance.as_raw()),
        spec_mvec: has_spec_mv.then(|| targets.spec_mvec.as_raw()),
        before_transparency,
        reactive_mask: (has_pre_trans && use_reactive).then(|| targets.reactive_mask.as_raw()),
        _hold_pre_trans: pre_trans,
        _hold: targets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_hlsl_compiles_as_cs_5_1() {
        use windows::core::s;
        let bytecode = crate::host::compile(UNPACK_HLSL, s!("main"), s!("cs_5_1"))
            .expect("DLSS-RR UNPACK_HLSL failed to compile with D3DCompile");
        assert!(!bytecode.is_empty());
    }

    #[test]
    fn decode_gpu_camera_preserves_xyz_axes_and_extracts_delta_pos() {
        // Construct a non-trivial rotated current camera (yaw = 32 deg, pitch = -14 deg)
        // and a rotated + orbited previous camera with sub-pixel projection jitter.
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let basis = |yaw_deg: f64, pitch_deg: f64| {
            let yaw = yaw_deg.to_radians();
            let pitch = pitch_deg.to_radians();
            let right = [yaw.cos(), 0.0, -yaw.sin()];
            let fwd = [yaw.sin() * pitch.cos(), pitch.sin(), yaw.cos() * pitch.cos()];
            let up = [
                fwd[1] * right[2] - fwd[2] * right[1],
                fwd[2] * right[0] - fwd[0] * right[2],
                fwd[0] * right[1] - fwd[1] * right[0],
            ];
            let back = [-fwd[0], -fwd[1], -fwd[2]];
            (right, up, fwd, back)
        };
        let (right, up, fwd, back) = basis(32.0, -14.0);
        let (pright, pup, pfwd, _) = basis(27.5, -12.0);
        let inv_sx = 0.888_888_9f64;
        let inv_sy = 0.500_000_0f64;
        let sx = 1.0 / inv_sx;
        let sy = 1.0 / inv_sy;
        let delta = [0.34f64, -0.07, -0.21]; // curr_cam_pos - prev_cam_pos (third-person orbit)
        let (jx, jy) = (0.0012f64, -0.0018f64); // sub-pixel projection jitter

        // Pack Srv s1+8 matching SpatialFilter_Std (`63381c3250b287fa.ll` L387-484):
        //   ray.x = ndc_x * b16 + ndc_y * b20 + b24
        //   ray.y = ndc_x * b28 + ndc_y * b32 + b36
        //   ray.z = ndc_x * b40 + ndc_y * b44 + b48
        let mut rbuf = [0u8; 52];
        let put_f32 = |buf: &mut [u8], off: usize, v: f64| {
            buf[off..off + 4].copy_from_slice(&(v as f32).to_le_bytes());
        };
        put_f32(&mut rbuf, 16, right[0] * inv_sx);
        put_f32(&mut rbuf, 20, up[0] * inv_sy);
        put_f32(&mut rbuf, 24, fwd[0]);
        put_f32(&mut rbuf, 28, right[1] * inv_sx);
        put_f32(&mut rbuf, 32, up[1] * inv_sy);
        put_f32(&mut rbuf, 36, fwd[1]);
        put_f32(&mut rbuf, 40, right[2] * inv_sx);
        put_f32(&mut rbuf, 44, up[2] * inv_sy);
        put_f32(&mut rbuf, 48, fwd[2]);

        // Pack Cbv s1+152 bytes 416..480: row-vector `curr_cam_rel -> prev_clip` with jitter:
        //   prev_clip = [(q + delta) . pright * sx + (q + delta) . pfwd * jx,
        //                (q + delta) . pup    * sy + (q + delta) . pfwd * jy,
        //                z_clip,
        //                (q + delta) . pfwd]
        let row_for = |v: [f64; 3]| -> [f64; 4] {
            let vx = dot(v, pright);
            let vy = dot(v, pup);
            let vz = dot(v, pfwd);
            [vx * sx + vz * jx, vy * sy + vz * jy, 0.0, vz]
        };
        let m_prev = [
            row_for([1.0, 0.0, 0.0]),
            row_for([0.0, 1.0, 0.0]),
            row_for([0.0, 0.0, 1.0]),
            row_for(delta),
        ];
        let mut pbuf = [0u8; 64];
        for r in 0..4 {
            for c in 0..4 {
                put_f32(&mut pbuf, (r * 4 + c) * 4, m_prev[r][c]);
            }
        }
        let gpu = decode_gpu_camera_buffers(&rbuf, Some(&pbuf)).expect("GPU cam + delta decode");
        assert!(dot(gpu.right, right) > 0.99999, "right mismatch: {:?} vs {:?}", gpu.right, right);
        assert!(dot(gpu.up, up) > 0.99999, "up mismatch: {:?} vs {:?}", gpu.up, up);
        assert!(dot(gpu.back, back) > 0.99999, "back mismatch: {:?} vs {:?}", gpu.back, back);
        assert!((gpu.inv_sx - inv_sx).abs() < 1e-5);
        assert!((gpu.inv_sy - inv_sy).abs() < 1e-5);
        let d = gpu.delta_pos.expect("expected exact GPU delta_pos");
        for i in 0..3 {
            assert!((d[i] - delta[i]).abs() < 1e-4, "delta[{i}] mismatch: {} vs {}", d[i], delta[i]);
        }
    }
}
