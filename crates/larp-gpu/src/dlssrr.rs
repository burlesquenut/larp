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

/// Returns `true` when an indirect compute dispatch should be skipped because
/// `LARP_DLSS_RR_RT_BLEND < 1.0` is active.
pub(crate) fn skip_rt_post_blur(hash: &str) -> bool {
    let Some(cap) = rt_blend_cap() else {
        return false;
    };
    if !matches!(hash, "dce085c07b9414b6" | "6fad2980c2774c90") {
        return false;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Relaxed) {
        tracing::info!(
            cap,
            "DLSS-RR: bypassing opaque RT reflection disocclusion blur (dce085c07b9414b6, 6fad2980c2774c90); opaque temporal history capped at {cap:.2}"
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
        format!("Active this run: DLSS-RR (preset {p}, {rt}, {hit}).")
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

/// Records a 6-MRT + depth G-buffer bind from `draw.rs::set_targets`.
pub(crate) fn note_mrt(targets: &[usize], depth: usize) {
    if targets.len() != 6 || depth == 0 {
        return;
    }
    let (rt0, rt1, rt2, vectors) = (targets[0], targets[1], targets[2], targets[4]);
    if rt0 == 0 || rt1 == 0 || rt2 == 0 || vectors == 0 {
        return;
    }
    let entry = GbufEntry { vectors, depth, rt0, rt1, rt2 };
    let mut ring = GBUF_RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = ring.iter_mut().find(|e| e.vectors == vectors && e.depth == depth) {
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

#[derive(Clone)]
struct HitEntry {
    vectors: usize,
    depth: usize,
    snap: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HitEntry {}
unsafe impl Sync for HitEntry {}

static HIT_POOL: Mutex<Option<HitSnapPool>> = Mutex::new(None);
static HIT_RING: Mutex<Vec<HitEntry>> = Mutex::new(Vec::new());
static HIT_NEXT: AtomicU32 = AtomicU32::new(0);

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

/// Snapshots the top-left `(W/2) x (H/2)` specular ray hit-distance subrect of
/// `hit_src` (`Srv s1+16` of `71883e40620a567a`) before the title aliases it.
/// Uses `CopyTextureRegion` + enhanced barriers on `hit_src` so the currently
/// bound compute pipeline, root signature, and descriptor heaps stay intact.
pub(crate) fn snapshot_hit_distance(list: &HostList, vectors: usize, depth: usize, hit_src: usize) {
    if !hit_distance_wanted() || vectors == 0 || depth == 0 || hit_src == 0 {
        return;
    }
    let Some(texture) = crate::resource::host_resource(hit_src as This) else { return };
    let Some(host_texture) = crate::resource::host_copy(hit_src as This) else { return };
    let Some(layout) = list.layout_now(&host_texture) else { return };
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
        return;
    }
    let half_size = [(desc.Width as u32) / 2, desc.Height / 2];
    let Some(host) = crate::host::host() else { return };
    let Some(snap) = hit_snap_texture(&host.device, half_size) else { return };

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

    let mut ring = HIT_RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = ring.iter_mut().find(|e| e.vectors == vectors && e.depth == depth) {
        existing.snap = snap;
    } else {
        if ring.len() >= 8 {
            ring.remove(0);
        }
        ring.push(HitEntry { vectors, depth, snap });
    }

    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Relaxed) {
        tracing::info!(
            half_size = format_args!("{}x{}", half_size[0], half_size[1]),
            "DLSS-RR: captured first RT reflection SpecularHitDistance snapshot"
        );
    }
}

fn take_hit_snap(vectors: This, depth: This) -> Option<ID3D12Resource> {
    if !hit_distance_wanted() {
        return None;
    }
    let (v, d) = (vectors as usize, depth as usize);
    let mut ring = HIT_RING.lock().unwrap_or_else(|e| e.into_inner());
    let pos = ring.iter().rposition(|e| e.vectors == v && e.depth == d)?;
    Some(ring.remove(pos).snap)
}

/// Resting state of our unpacked textures between dispatches (ready for NGX to read).
const REST_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// 8 views per dispatch (t0..t3 SRVs + u0..u3 UAVs) x 16 ring slots = 128 descriptors.
const VIEWS_PER_PASS: u32 = 8;
const RING_SLOTS: u32 = 16;
const TOTAL_VIEWS: u32 = VIEWS_PER_PASS * RING_SLOTS;

const UNPACK_HLSL: &str = r#"
cbuffer Params : register(b0) {
    uint Width;
    uint Height;
    uint HasHit;
};

Texture2D<float4> gRT0     : register(t0);
Texture2D<float4> gRT1     : register(t1);
Texture2D<float4> gRT2     : register(t2);
Texture2D<float4> gHitSnap : register(t3);

RWTexture2D<float4> gDiffuseAlbedo       : register(u0);
RWTexture2D<float4> gSpecularAlbedo      : register(u1);
RWTexture2D<float4> gNormalRoughness     : register(u2);
RWTexture2D<float>  gSpecularHitDistance : register(u3);

float srgb_to_linear(float c) {
    return (c <= 0.04045f) ? (c / 12.92f) : pow(max((c + 0.055f) / 1.055f, 0.0f), 2.4f);
}

[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= Width || dtid.y >= Height) {
        return;
    }
    int3 p = int3(dtid.xy, 0);
    float4 rt0 = gRT0.Load(p);
    float4 rt1 = gRT1.Load(p);
    float4 rt2 = gRT2.Load(p);

    // Diffuse albedo (sRGB -> linear).
    float3 diffuse = float3(
        srgb_to_linear(rt0.x),
        srgb_to_linear(rt0.y),
        srgb_to_linear(rt0.z)
    );

    // Specular albedo / F0: inverse of o = sqrt(1 - sqrt(1 - F0)).
    float3 u = 1.0f - rt2.xyz * rt2.xyz;
    float3 spec = saturate(1.0f - u * u);

    // Roughness = 1 - smoothness (RT1.x).
    float roughness = saturate(1.0f - rt1.x);

    // 24-bit 12:12 Signed Octahedral World-Space Normal (RT1.yzw).
    uint b0 = (uint)(rt1.y * 255.0f + 0.5f);
    uint b1 = (uint)(rt1.z * 255.0f + 0.5f);
    uint b2 = (uint)(rt1.w * 255.0f + 0.5f);
    uint packed24 = b0 | (b1 << 8u) | (b2 << 16u);
    float qx = (float)(packed24 & 0xfffu) * (2.0f / 4095.0f) - 1.0f;
    float qy = (float)((packed24 >> 12u) & 0xfffu) * (2.0f / 4095.0f) - 1.0f;
    float qz = (1.0f - abs(qx)) - abs(qy);
    float qt = saturate(-qz);
    qx += (qx >= 0.0f) ? -qt : qt;
    qy += (qy >= 0.0f) ? -qt : qt;
    float3 n = float3(qx, qy, qz);
    float len2 = dot(n, n);
    n = (len2 > 1e-8f) ? (n * rsqrt(len2)) : float3(0.0f, 0.0f, 1.0f);

    float hit_d = 0.0f;
    if (HasHit != 0u && roughness < 0.85f) {
        float raw_hit = gHitSnap.Load(int3(dtid.xy >> 1u, 0)).x;
        if (isfinite(raw_hit)) {
            hit_d = clamp(abs(raw_hit), 0.0f, 10000.0f);
        }
    }

    gDiffuseAlbedo[dtid.xy]       = float4(diffuse, 1.0f);
    gSpecularAlbedo[dtid.xy]      = float4(spec, 1.0f);
    gNormalRoughness[dtid.xy]     = float4(n, roughness);
    gSpecularHitDistance[dtid.xy] = hit_d;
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
                NumDescriptors: 4,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            },
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                NumDescriptors: 4,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 4,
            },
        ];
        let params = [
            crate::host::root_param_constants(0, 3),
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
            })
        })();
        match made {
            Ok(t) => {
                let arc = Arc::new(t);
                *slot = Some(arc.clone());
                tracing::info!(
                    size = format_args!("{}x{}", size[0], size[1]),
                    "DLSS-RR: unpacked G-buffer + SpecularHitDistance textures created (3x RGBA16F + 1x R16F)"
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
    _hold: Arc<UnpackTargets>,
}

/// Unpacks the title's G-buffer (`RT0..RT2`) and optional `SpecularHitDistance`
/// snapshot on `list`, immediately before DLSS-RR evaluation.
pub(crate) fn unpack(
    list: &HostList,
    state: &mut crate::draw::State,
    vectors: This,
    depth: This,
    render: [u32; 2],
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
    let (Some(rt0), Some(rt1), Some(rt2)) = (
        crate::dlss::input_resource(list, t_rt0),
        crate::dlss::input_resource(list, t_rt1),
        crate::dlss::input_resource(list, t_rt2),
    ) else {
        return None;
    };
    let host = crate::host::host()?;
    let pass = pass(&host.device)?;
    let targets = pass.targets(&host.device, render)?;
    let hit_snap = take_hit_snap(vectors, depth);
    let has_hit = hit_snap.is_some();

    let slot = (pass.next.fetch_add(1, Relaxed) % RING_SLOTS) * VIEWS_PER_PASS;
    let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pass.cpu + ((slot + at) * pass.step) as usize };
    let srv_unorm = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let srv_rgba16f = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let uav_rgba16f = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
    };
    let uav_r16f = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R16_FLOAT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
    };
    let l = &list.list;
    crate::cardzones::own(list, "layer: DLSS-RR G-buffer unpack");
    let constants = [render[0], render[1], u32::from(has_hit)];
    // SAFETY: an open host list; live title G-buffer textures in SHADER_RESOURCE,
    // `hit_snap` (or dummy `diffuse`) in REST_STATE, and unpacked targets transitioned
    // around Dispatch.
    unsafe {
        host.device.CreateShaderResourceView(rt0, Some(&srv_unorm), cpu(0));
        host.device.CreateShaderResourceView(rt1, Some(&srv_unorm), cpu(1));
        host.device.CreateShaderResourceView(rt2, Some(&srv_unorm), cpu(2));
        let hit_srv_res = hit_snap.as_ref().unwrap_or(&targets.diffuse);
        host.device.CreateShaderResourceView(hit_srv_res, Some(&srv_rgba16f), cpu(3));
        host.device.CreateUnorderedAccessView(&targets.diffuse, None::<&ID3D12Resource>, Some(&uav_rgba16f), cpu(4));
        host.device.CreateUnorderedAccessView(&targets.specular, None::<&ID3D12Resource>, Some(&uav_rgba16f), cpu(5));
        host.device.CreateUnorderedAccessView(
            &targets.normal_roughness,
            None::<&ID3D12Resource>,
            Some(&uav_rgba16f),
            cpu(6),
        );
        host.device.CreateUnorderedAccessView(&targets.hit_distance, None::<&ID3D12Resource>, Some(&uav_r16f), cpu(7));
        l.ResourceBarrier(&[
            transition(&targets.diffuse, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.specular, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.normal_roughness, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            transition(&targets.hit_distance, REST_STATE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
        l.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        l.SetComputeRootSignature(&pass.root);
        l.SetPipelineState(&pass.pipeline);
        l.SetComputeRoot32BitConstants(0, 3, constants.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: pass.gpu + u64::from(slot * pass.step) });
        l.Dispatch(render[0].div_ceil(8), render[1].div_ceil(8), 1);
        l.ResourceBarrier(&[
            transition(&targets.diffuse, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.specular, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.normal_roughness, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
            transition(&targets.hit_distance, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, REST_STATE),
        ]);
    }
    if let Some(snap) = hit_snap {
        list.keep(&snap);
    }
    list.hold(Box::new(targets.clone()));
    state.after_foreign(list);
    if UNPACKED_COUNT.fetch_add(1, Relaxed) == 0 {
        tracing::info!(
            render = format_args!("{}x{}", render[0], render[1]),
            has_hit_distance = has_hit,
            "DLSS-RR: first G-buffer unpack pass recorded"
        );
    }
    if has_hit {
        static HIT_BOUND: AtomicBool = AtomicBool::new(false);
        if !HIT_BOUND.swap(true, Relaxed) {
            tracing::info!(
                render = format_args!("{}x{}", render[0], render[1]),
                "DLSS-RR: first SpecularHitDistance bound to NGX"
            );
        }
    }
    Some(Unpacked {
        diffuse: targets.diffuse.as_raw(),
        specular: targets.specular.as_raw(),
        normal_roughness: targets.normal_roughness.as_raw(),
        hit_distance: has_hit.then(|| targets.hit_distance.as_raw()),
        _hold: targets,
    })
}
