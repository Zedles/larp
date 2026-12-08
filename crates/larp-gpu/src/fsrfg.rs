//! AMD FSR frame generation: the second of [`crate::dlssfg`]'s two
//! generators, through AMD's runtime ([`crate::ffx`]), which runs the newest
//! version the card has (FSR 4's frame generation on the cards that have
//! it, else FSR 3.1's frame interpolation). It generates one frame to each
//! of the title's.
//!
//! On native Windows AMD GPUs with SDR output (`DXGI_FORMAT_R8G8B8A8_UNORM`,
//! without Streamline), AMD's FidelityFX DX12 proxy swap chain
//! (`LARP_FSR_PROXY`, default-on on native Windows AMD unless `0`/`off`/`false`,
//! opt-in via `1`/`on`/`true` elsewhere) runs the generation callback and paces
//! rendered and generated frames using its own presentation queue and GPU
//! timestamps (`frame-interpolation-swap-chain`). Separate overlay planes are
//! registered via `RegisterUiResource` (`LARP_FSR_PROXY_UI`, default-on unless
//! `0`/`off`/`false`) so optical flow sees the HUD-less scene and AMD's proxy
//! composites the premultiplied-alpha UI onto both generated and real frames.
//!
//! Otherwise (with `LARP_FSR_PROXY=0`, non-AMD/Wine by default, HDR output,
//! exposure/aspect scaling, window size mismatch, or DittoSR), it falls back to
//! manual driving (`frame-interpolation-api.md`, "Dispatch frame generation"):
//! the configuration and preparation name
//! `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY` (the generation has
//! no flags), and [`crate::dlssfg`]'s pacer shows the pictures.
//!
//! A frame of the title's is given to it by three calls, in the order FSR 4
//! requires (`frame-interpolation-ml.md`, "Call order"), all recorded at the
//! title's present on [`crate::dlssfg`]'s list, on the graphics queue
//! (no asynchronous work): the configuration; the preparation, with the
//! frame's depth, motion vectors, jitter and camera, as the title gives
//! them to its own FidelityFX upscaler; and the generation, with the
//! title's picture in and the frame before it out. The three name one
//! frame number, one more than the last frame's: any other step, or a
//! reset, starts the generation anew.
//!
//! The context is not thread-safe (`frame-interpolation-api.md`, "Thread
//! safety"): it is made, used and destroyed under [`crate::dlssfg`]'s lock
//! of its presenting side.
//!
//! DittoSR's frame generation is the same three calls on its runtime
//! ([`ffx::Library::Ditto`]), which makes a context of its own (no
//! swap chain) and answers its preparation and generation with its warp.
//! It takes FSR 3.1's preparation (`ffxDispatchDescFrameGenerationPrepare`),
//! not FSR 4's second one: the first's fields are the start of the second's,
//! so the same description is passed with the first's type, and the camera's
//! axes after them are not read.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{ID3D12CommandQueue, ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_TYPELESS, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SWAP_CHAIN_DESC1, IDXGIFactory2, IDXGISwapChain3, IDXGISwapChain4};
use windows::core::Interface;

use crate::ffx::{self, Header, OK, Resource};

/// `FfxApiCreateContextFramegenerationFlags`.
const MOTION_VECTORS_AT_OUTPUT: u32 = 1 << 1;
const MOTION_VECTORS_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;

/// `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`.
const NO_SWAP_CHAIN: u32 = 1 << 3;

/// `FFX_API_*_DESC_TYPE_FRAMEGENERATIONSWAPCHAIN_*_DX12` (`ffx_api_framegeneration_dx12.h`).
const REGISTER_UI_RESOURCE: u64 = 0x0003_0002;
const CREATE_SWAP_CHAIN: u64 = 0x0003_0006;
const WAIT_FOR_PRESENTS: u64 = 0x0003_0007;
const SWAP_CHAIN_VERSION: u64 = 0x0003_000B;

/// `FfxApiUiCompositionFlags`: premultiplied alpha (`planes.rs` uses `ONE`, `INV_SRC_ALPHA`)
/// and synchronous internal copy inside `Present()` so our UI surface stays safe to reuse.
const UI_PREMUL_ALPHA: u32 = 1 << 0;
const UI_DOUBLE_BUFFER: u32 = 1 << 1;

/// `FFX_FRAMEGENERATION_SWAPCHAIN_DX12_VERSION` (4.0.0).
const SWAP_CHAIN_HEADERS_VERSION: u32 = 4 << 22;

/// `ffxConfigureDescFrameGenerationSwapChainRegisterUiResourceDX12`.
#[repr(C)]
struct RegisterUiDesc {
    header: Header,
    ui_resource: Resource,
    flags: u32,
}

/// `ffxCreateContextDescFrameGenerationSwapChainForHwndDX12`.
#[repr(C)]
struct SwapChainDesc {
    header: Header,
    output: *mut *mut c_void,
    hwnd: HWND,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    fullscreen_desc: *const c_void,
    factory: *mut c_void,
    queue: *mut c_void,
}

/// `FFX_FRAMEGENERATION_VERSION`: the headers these descriptions are from
/// (4.0.2).
const HEADERS_VERSION: u32 = make_version(4, 0, 2);

/// `FFX_FRAMEGENERATION_MAKE_VERSION`.
const fn make_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 22) | (minor << 12) | patch
}

/// The version to name in `ffxCreateContextDescFrameGenerationVersion`
/// ([`negotiate`] of the versions the runtime offers), or why there is none.
///
/// A provider refuses a context that names a version it does not offer, with
/// `FFX_API_RETURN_ERROR_PARAMETER`: under Proton, GE-Proton's FSR 4 driver
/// shim (`amdxcffx64`) offers frame generation 4.0.1 while these headers are
/// 4.0.2, and every context was refused. 4.0.2 changed no description used
/// here (SDK 2.4.0: "refactoring and stability improvements"), so naming an
/// older offered version is safe. DittoSR answers no version query and keeps
/// our headers' version.
fn header_version(library: ffx::Library) -> Result<u32, String> {
    if library != ffx::Library::Amd {
        return Ok(HEADERS_VERSION);
    }
    let offered = ffx::versions(library, ffx::CREATE_FRAMEGENERATION);
    negotiate(offered.iter().map(|(_, name)| name.as_str()))
}

/// Of the runtime's offered versions (named like `4.0.1 *`; in any order),
/// the newest not newer than our headers: never a version it does not offer.
///
/// - The query answered nothing usable (no version, or none parses): our
///   headers' version, for providers that do not implement the query.
/// - It offers versions, none of them ours or older: no version can be named
///   that it supports, so there is no context (frame generation stays off,
///   the caller says why). Names that do not parse are left out when others
///   do: naming a version for them would be a guess.
fn negotiate<'a>(offered: impl IntoIterator<Item = &'a str>) -> Result<u32, String> {
    let parsed: Vec<u32> = offered.into_iter().filter_map(parse_version).collect();
    if parsed.is_empty() {
        return Ok(HEADERS_VERSION);
    }
    parsed.iter().copied().filter(|&v| v <= HEADERS_VERSION).max().ok_or_else(|| {
        let list: Vec<String> = parsed.iter().map(|&v| version_name(v)).collect();
        format!(
            "the runtime offers frame generation {} only, all newer than our headers' {}; no version it supports can be named",
            list.join(", "),
            version_name(HEADERS_VERSION)
        )
    })
}

/// `major.minor.patch` of a [`make_version`] value.
fn version_name(v: u32) -> String {
    format!("{}.{}.{}", v >> 22, (v >> 12) & 0x3ff, v & 0xfff)
}

/// `"4.0.1 *"` (or `"4.0.1"`) as [`make_version`] packs it: exactly three
/// numbers. `None` for anything else (`"4.0"`, `"4.0.1-rc"`, `"4.0.1*"`,
/// `"4.0.1.7"`), so no name is read as a version the runtime does not mean.
fn parse_version(name: &str) -> Option<u32> {
    let mut parts = name.split_whitespace().next()?.split('.').map(|p| p.parse::<u32>().ok());
    let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    (major < 1024 && minor < 1024 && patch < 4096).then(|| make_version(major, minor, patch))
}

#[test]
fn versions_are_named_as_the_runtime_names_them() {
    assert_eq!(HEADERS_VERSION, (4 << 22) | 2);
    assert_eq!(parse_version("4.0.1 *"), Some(make_version(4, 0, 1)));
    assert_eq!(parse_version("3.1.6"), Some(make_version(3, 1, 6)));
    assert_eq!(parse_version("?"), None);
    for odd in ["4.0", "4", "4.0.2-rc", "4.0.1-beta *", "4.0.1*", "4.0.x", "4.0.1.7", ""] {
        assert_eq!(parse_version(odd), None, "{odd:?}");
    }
    assert!(parse_version("4.0.1 *").unwrap() < HEADERS_VERSION);
}

#[test]
fn the_newest_offered_version_not_newer_than_our_headers_is_named() {
    let v = make_version;
    // GE-Proton's FSR 4 driver shim: 4.0.1 only.
    assert_eq!(negotiate(["4.0.1 *"]), Ok(v(4, 0, 1)));
    // Our headers' version offered, alone or among newer ones.
    assert_eq!(negotiate(["4.0.2 *", "4.0.1"]), Ok(HEADERS_VERSION));
    assert_eq!(negotiate(["5.0.0 *", "4.0.2", "4.0.1"]), Ok(HEADERS_VERSION));
    // In any order: the newest offered that is not newer than ours.
    assert_eq!(negotiate(["4.0.1", "4.0.2"]), Ok(HEADERS_VERSION));
    assert_eq!(negotiate(["4.0.1", "5.0.0", "4.0.0"]), Ok(v(4, 0, 1)));
    // Newer versions offered, ours not: the newest older one offered.
    assert_eq!(negotiate(["5.0.0 *", "4.0.1"]), Ok(v(4, 0, 1)));
    assert_eq!(negotiate(["5.0.0 *", "?", "3.1.6"]), Ok(v(3, 1, 6)));
    // The query answered nothing usable: our headers' version.
    assert_eq!(negotiate([] as [&str; 0]), Ok(HEADERS_VERSION));
    assert_eq!(negotiate(["?", ""]), Ok(HEADERS_VERSION));
}

#[test]
fn a_runtime_offering_only_newer_versions_gets_no_unoffered_version() {
    for offered in [&["5.0.0 *"][..], &["5.1.0 *", "5.0.0"], &["4.0.3 *", "?"]] {
        let named = negotiate(offered.iter().copied());
        assert!(named.is_err(), "{offered:?} named {named:?}, which it does not offer");
        let why = named.unwrap_err();
        assert!(why.contains(offered[0].split_whitespace().next().unwrap()) && why.contains("4.0.2"), "{why}");
    }
}

#[test]
fn a_named_version_is_always_one_the_runtime_offers() {
    let cases: &[&[&str]] = &[
        &["4.0.1 *"],
        &["4.0.2 *", "4.0.1"],
        &["5.0.0 *", "4.0.2", "4.0.1"],
        &["5.0.0 *", "4.0.1"],
        &["5.0.0 *", "?", "3.1.6"],
        &["5.0.0 *"],
        &["4.0.3 *", "?"],
        &["4.0.2-rc *"],
        &["4.0.1*"],
        &["4.0.1.7", "4.0.0"],
        &["4.0.1", "4.0.2"],
    ];
    for offered in cases {
        let parsed: Vec<u32> = offered.iter().filter_map(|n| parse_version(n)).collect();
        match negotiate(offered.iter().copied()) {
            // Nothing usable answered: the headers' fallback, and only then.
            Ok(named) if parsed.is_empty() => assert_eq!(named, HEADERS_VERSION, "{offered:?}"),
            Ok(named) => assert!(
                parsed.contains(&named),
                "{offered:?} named {}, which it does not offer",
                version_name(named)
            ),
            // Refused only when versions are offered and all are newer.
            Err(_) => assert!(!parsed.is_empty() && parsed.iter().all(|&o| o > HEADERS_VERSION), "{offered:?}"),
        }
    }
}

/// `FfxApiBackbufferTransferFunction`.
const TRANSFER_SRGB: u32 = 0;
const TRANSFER_PQ: u32 = 1;
const TRANSFER_SCRGB: u32 = 2;

/// `ffxCreateContextDescFrameGeneration`.
#[repr(C)]
struct CreateDesc {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    format: u32,
}

/// `ffxCreateContextDescFrameGenerationVersion`.
#[repr(C)]
struct CreateVersion {
    header: Header,
    version: u32,
}

/// `ffxOverrideVersion`.
#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

/// The version id `LARP_FSR_FG_VERSION` asks for (`3.1`, `4.0`, `3.1.6`: the first version
/// the runtime offers whose name holds it), if it names one the card has. `None`: the
/// runtime picks the newest, as without the switch.
fn pinned_version(library: ffx::Library) -> Option<(u64, String)> {
    static PINNED: std::sync::OnceLock<Option<(u64, String)>> = std::sync::OnceLock::new();
    PINNED
        .get_or_init(|| {
            let asked = std::env::var("LARP_FSR_FG_VERSION").ok()?.trim().to_owned();
            if asked.is_empty() || asked.eq_ignore_ascii_case("default") {
                return None;
            }
            let offered = ffx::versions(library, ffx::CREATE_FRAMEGENERATION);
            let found = offered.iter().find(|(_, name)| name.contains(asked.as_str())).cloned();
            match &found {
                Some((_, name)) => tracing::info!(asked, version = %name, "FSR frame generation: version pinned by LARP_FSR_FG_VERSION"),
                None => tracing::warn!(
                    asked,
                    offered = ?offered.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(),
                    "FSR frame generation: LARP_FSR_FG_VERSION names no version the card offers; the newest is taken"
                ),
            }
            found
        })
        .clone()
}

/// `ffxConfigureDescFrameGeneration`.
#[repr(C)]
struct Configure {
    header: Header,
    swap_chain: *mut c_void,
    present_callback: *const c_void,
    present_callback_context: *mut c_void,
    generation_callback: *const c_void,
    generation_callback_context: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: Resource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    frame: u64,
}

/// `ffxDispatchDescFrameGenerationPrepareV2`.
#[repr(C)]
struct Prepare {
    header: Header,
    frame: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    frame_ms: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov: f32,
    meters: f32,
    depth: Resource,
    vectors: Resource,
    position: [f32; 3],
    up: [f32; 3],
    right: [f32; 3],
    forward: [f32; 3],
}

/// `ffxDispatchDescFrameGeneration`.
#[repr(C)]
struct Generate {
    header: Header,
    list: *mut c_void,
    picture: Resource,
    outputs: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    frame: u64,
}

/// `FfxApiEffectMemoryUsage` and `ffxQueryDescFrameGenerationGetGPUMemoryUsage`.
#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    total: u64,
    aliasable: u64,
}

#[repr(C)]
struct MemoryQuery {
    header: Header,
    usage: *mut MemoryUsage,
}

// The headers' layouts on x64.
const _: () = {
    assert!(std::mem::size_of::<Resource>() == 48);
    assert!(std::mem::size_of::<CreateDesc>() == 40);
    assert!(std::mem::size_of::<Configure>() == 144);
    assert!(std::mem::size_of::<Prepare>() == 232);
    assert!(std::mem::size_of::<Generate>() == 312);
    assert!(std::mem::size_of::<SwapChainDesc>() == 64);
    assert!(std::mem::size_of::<RegisterUiDesc>() == 72);
};

/// The context's creation flags for these inputs and pictures; a context
/// is made again when they change.
pub(crate) fn flags(depth_inverted: bool, vectors_jittered: bool, vectors_at_output: bool, picture: DXGI_FORMAT) -> u32 {
    let mut flags = 0;
    for (on, flag) in [
        (depth_inverted, DEPTH_INVERTED),
        (vectors_jittered, MOTION_VECTORS_JITTERED),
        (vectors_at_output, MOTION_VECTORS_AT_OUTPUT),
        (transfer(picture) != TRANSFER_SRGB, HIGH_DYNAMIC_RANGE),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// The picture's transfer function, as the runtime names it.
///
/// A half-float picture is linear scRGB: the swap chain's colour space is
/// left at DXGI's default for it. A 10-bit picture is HDR10 (PQ, BT.2020)
/// while `LARP_HDR=1` has the swap chain presenting in
/// `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020` ([`crate::hdr`]), and sRGB
/// otherwise. Treating an HDR10 picture as sRGB left the context without
/// `FFX_FRAMEGENERATION_ENABLE_HIGH_DYNAMIC_RANGE` and the generation
/// blending PQ-encoded values as if they were sRGB.
fn transfer(picture: DXGI_FORMAT) -> u32 {
    if picture == DXGI_FORMAT_R16G16B16A16_FLOAT {
        TRANSFER_SCRGB
    } else if (picture == DXGI_FORMAT_R10G10B10A2_UNORM || picture == DXGI_FORMAT_R10G10B10A2_TYPELESS)
        && crate::hdr::hdr_active()
    {
        TRANSFER_PQ
    } else {
        TRANSFER_SRGB
    }
}

/// The `minMaxLuminance` the generation is given for `transfer`, in nits.
fn luminance(transfer: u32) -> [f32; 2] {
    match transfer {
        // scRGB's 1.0 is 80 nits: a range of 0 to 80 leaves its values as
        // they are in the runtime's linear colour.
        TRANSFER_SCRGB => [0.0, 80.0],
        // PQ: the display's range, as DXGI reports it to the title
        // (`crate::hdr::display_info`); HDR10's usual 0.01 to 1000 if it
        // reported none.
        TRANSFER_PQ => crate::hdr::display_info()
            .map(|[min, max, _]| [min, max])
            .filter(|[min, max]| *max > *min && *max > 0.0)
            .unwrap_or([0.01, 1000.0]),
        _ => [0.0, 0.0],
    }
}

/// A frame generation context of the runtime's.
pub(crate) struct Context {
    /// The runtime that made it.
    library: ffx::Library,
    handle: ffx::Context,
    /// The number of the next frame given to it.
    next: AtomicU64,
    /// The version the runtime runs for it, as it names it.
    pub(crate) provider: String,
    /// The card memory it took, in bytes (0: not said).
    pub(crate) memory: u64,
}

// SAFETY: the runtime's handle, used under [`crate::dlssfg`]'s lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        let Some(api) = ffx::api(self.library) else { return };
        // Every list of ours that named the context has run (as for NGX's
        // feature, `crate::dlssfg`). The SDK's shutdown configures the
        // context off first to flush its replacement swap chain's work,
        // which there is none of here.
        // SAFETY: a context the runtime made.
        let result = unsafe { (api.destroy)(&mut self.handle, std::ptr::null()) };
        if result != OK {
            tracing::warn!(result, generator = self.library.name(), "frame generation: the context could not be destroyed");
        }
    }
}

/// What one generation is given.
pub(crate) struct Frame<'a> {
    /// The swap chain the pictures are shown on.
    pub swap_chain: *mut c_void,
    /// Our copies of the frame's depth and motion vectors, in the state of
    /// a shader's read outside the pixel stage.
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    /// The title's picture, in the same state; and the generated one's
    /// texture, in the state of unordered access (unused on the proxy path,
    /// where FidelityFX supplies its own swap-chain output inside `Present()`).
    /// Each is left as it was.
    pub picture: &'a ID3D12Resource,
    pub output: Option<&'a ID3D12Resource>,
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    pub render: [u32; 2],
    /// As the title gives them to its upscaler: jitter in render pixels,
    /// the motion vectors' scale to pixels, the two plane distances in its
    /// order and the vertical field of view in radians.
    pub jitter: [f32; 2],
    pub vectors_scale: [f32; 2],
    pub planes: [f32; 2],
    pub fov: f32,
    pub frame_ms: f32,
    pub reset: bool,
    /// The camera in the world: its position and its unit axes.
    pub position: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub forward: [f32; 3],
    /// The colour without the interface (`crate::hudless`), read by the
    /// configuration; none: the input stays empty.
    pub hudless: Option<&'a ID3D12Resource>,
}

impl Context {
    /// The runtime that made it.
    pub(crate) fn library(&self) -> ffx::Library {
        self.library
    }

    /// A context for pictures of `size` and `format`, from inputs of
    /// `render` at most, with creation `flags` ([`flags`]).
    pub(crate) fn make(
        library: ffx::Library,
        size: [u32; 2],
        format: DXGI_FORMAT,
        render: [u32; 2],
        flags: u32,
    ) -> Result<Context, String> {
        let api = ffx::api(library).ok_or("no FidelityFX runtime")?;
        let named = header_version(library)?;
        if named != HEADERS_VERSION {
            tracing::info!(
                named = version_name(named),
                headers = version_name(HEADERS_VERSION),
                "FSR frame generation: the runtime's version is older than our headers; the context names the runtime's"
            );
        }
        // One creation, with the chain made anew for it: the version of the headers, the
        // pinned version if any (`LARP_FSR_FG_VERSION`), the backend.
        let create = |pin: Option<u64>| -> Result<(u32, ffx::Context), String> {
            let mut backend = ffx::backend().ok_or("no host device")?;
            let mut over = OverrideVersion { header: Header { kind: ffx::OVERRIDE_VERSION, next: &mut backend.header }, id: pin.unwrap_or(0) };
            let after: *mut Header = if pin.is_some() { &mut over.header } else { &mut backend.header };
            let mut version = CreateVersion { header: Header { kind: ffx::CREATE_FRAMEGENERATION_VERSION, next: after }, version: named };
            let mut desc = CreateDesc {
                header: Header { kind: ffx::CREATE_FRAMEGENERATION, next: &mut version.header },
                flags,
                display: size,
                max_render: render,
                format: ffx::surface_format(format),
            };
            let mut handle: ffx::Context = std::ptr::null_mut();
            // SAFETY: a chain of descriptions that live until the call returns;
            // no allocation callbacks.
            let result = unsafe { (api.create)(&mut handle, &mut desc.header, std::ptr::null()) };
            Ok((result, handle))
        };
        // AMD's runtime only: DittoSR's answers no version query.
        let pinned = if matches!(library, ffx::Library::Amd) { pinned_version(library) } else { None };
        let (mut result, mut handle) = create(pinned.as_ref().map(|(id, _)| *id))?;
        if pinned.is_some() && (result != OK || handle.is_null()) {
            // The pin refused: the runtime's own pick, as without the switch.
            tracing::warn!(result, "FSR frame generation: the pinned version was refused; made with the newest instead");
            (result, handle) = create(None)?;
        }
        if result != OK || handle.is_null() {
            return Err(format!("the context could not be made (FidelityFX {result})"));
        }
        // (DittoSR's own context answers no version query.)
        let provider = ffx::provider(library, &mut handle).unwrap_or_else(|| match library {
            ffx::Library::Amd => "?".to_owned(),
            ffx::Library::Ditto => "DittoSR".to_owned(),
        });
        let mut usage = MemoryUsage::default();
        let mut query = MemoryQuery { header: Header::new(ffx::QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE), usage: &mut usage };
        // SAFETY: a context the runtime made; it writes the usage.
        let memory = if unsafe { (api.query)(&mut handle, &mut query.header) } == OK { usage.total } else { 0 };
        Ok(Context { library, handle, next: AtomicU64::new(0), provider, memory })
    }

    fn prepare(&self, list: &ID3D12GraphicsCommandList, f: &Frame, proxy: bool) -> Result<u64, String> {
        let api = ffx::api(self.library).ok_or("no FidelityFX runtime")?;
        let frame = self.next.fetch_add(1, Relaxed);
        let rect = [0, 0, f.size[0] as i32, f.size[1] as i32];
        let mut handle = self.handle;
        let flags = if proxy { 0 } else { NO_SWAP_CHAIN };
        // On the proxy path, `proxy_generate` executes later inside `Present()`,
        // after the command list has already transitioned any single-plane
        // `hudless` copy back to `COPY_DEST`; keep `hudless` empty there to
        // preserve D3D12 resource-state validity (separate overlay planes use
        // `Proxy::register_ui` with `UI_DOUBLE_BUFFER`).
        let hudless = if proxy {
            Resource::NONE
        } else {
            f.hudless.map_or(Resource::NONE, |t| ffx::resource(t, ffx::STATE_COMPUTE_READ))
        };
        let configure = Configure {
            header: Header::new(ffx::CONFIGURE_FRAMEGENERATION), swap_chain: f.swap_chain,
            present_callback: std::ptr::null(), present_callback_context: std::ptr::null_mut(),
            generation_callback: if proxy { proxy_generate as *const c_void } else { std::ptr::null() },
            generation_callback_context: if proxy { self.handle } else { std::ptr::null_mut() },
            enabled: true, allow_async: false, hudless, flags, only_generated: false, rect, frame,
        };
        // SAFETY: a context the runtime made and a description that lives
        // until the call returns.
        let result = unsafe { (api.configure)(&mut handle, &configure.header) };
        if result != OK {
            return Err(format!("configuring returned FidelityFX {result}"));
        }
        let frame_ms = if f.frame_ms.is_finite() { f.frame_ms.clamp(0.1, 250.0) } else { 16.667 };
        let prepare = Prepare {
            header: Header::new(match self.library {
                ffx::Library::Amd => ffx::DISPATCH_FRAMEGENERATION_PREPARE_V2,
                ffx::Library::Ditto => ffx::DISPATCH_FRAMEGENERATION_PREPARE,
            }),
            frame, flags, list: list.as_raw(), render: f.render, jitter: f.jitter,
            vectors_scale: f.vectors_scale.map(|v| if v == 0.0 || !v.is_finite() { 1.0 } else { v }),
            frame_ms, reset: f.reset, near: f.planes[0], far: f.planes[1], fov: f.fov, meters: 0.0,
            depth: ffx::resource(f.depth, ffx::STATE_COMPUTE_READ),
            vectors: ffx::resource(f.vectors, ffx::STATE_COMPUTE_READ),
            position: f.position, up: f.up, right: f.right, forward: f.forward,
        };
        // SAFETY: as above; an open list of ours and live textures.
        let result = unsafe { (api.dispatch)(&mut handle, &prepare.header) };
        if result != OK {
            return Err(format!("the preparation returned FidelityFX {result}"));
        }
        Ok(frame)
    }

    /// Records the generation of the frame before `f`'s picture on `list`;
    /// Err: the call that failed and its code.
    pub(crate) fn generate(&self, list: &ID3D12GraphicsCommandList, f: &Frame) -> Result<(), String> {
        let output = f.output.ok_or("no output texture for manual frame generation")?;
        let frame = self.prepare(list, f, false)?;
        let api = ffx::api(self.library).ok_or("no FidelityFX runtime")?;
        let rect = [0, 0, f.size[0] as i32, f.size[1] as i32];
        let mut handle = self.handle;
        let mut outputs = [Resource::NONE; 4];
        outputs[0] = ffx::resource(output, ffx::STATE_UNORDERED_ACCESS);
        let transfer = transfer(f.format);
        let generate = Generate {
            header: Header::new(ffx::DISPATCH_FRAMEGENERATION),
            list: list.as_raw(),
            picture: ffx::resource(f.picture, ffx::STATE_COMPUTE_READ),
            outputs,
            count: 1,
            reset: f.reset,
            transfer,
            luminance: luminance(transfer),
            rect,
            frame,
        };
        // SAFETY: as above.
        let result = unsafe { (api.dispatch)(&mut handle, &generate.header) };
        if result != OK {
            return Err(format!("the generation returned FidelityFX {result}"));
        }
        Ok(())
    }
}

/// Frames generated and failed inside AMD's FidelityFX swap-chain callback.
static PROXY_GENERATED: AtomicU64 = AtomicU64::new(0);
static PROXY_FAILED: AtomicU64 = AtomicU64::new(0);

/// Cumulative `(generated, failed)` callback counts of [`Proxy`].
pub(crate) fn proxy_stats() -> (u64, u64) {
    (PROXY_GENERATED.load(Relaxed), PROXY_FAILED.load(Relaxed))
}

/// Called by FidelityFX's proxy swap chain during presentation.
/// The proxy owns `desc`; `Proxy::disable` and `Proxy::drop` drain the proxy
/// before the generator context `user` is destroyed.
unsafe extern "C" fn proxy_generate(desc: *mut Header, user: *mut c_void) -> u32 {
    let mut handle = user;
    let Some(api) = ffx::api(ffx::Library::Amd) else {
        PROXY_FAILED.fetch_add(1, Relaxed);
        return ffx::ERROR;
    };
    // SAFETY: `user` is a live AMD FG context handle and `desc` is owned by the runtime for this call.
    let result = unsafe { (api.dispatch)(&mut handle, desc) };
    if result == OK {
        PROXY_GENERATED.fetch_add(1, Relaxed);
    } else {
        PROXY_FAILED.fetch_add(1, Relaxed);
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| tracing::warn!(result, "FSR proxy: generation callback returned error (said once)"));
    }
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| tracing::info!(result, "FSR proxy: first generation callback completed"));
    result
}

/// Resolves `LARP_FSR_PROXY`: default-on on native Windows AMD GPUs, default-off
/// on non-AMD GPUs and Wine/Proton (keeps Windows NVIDIA stable untouched), with
/// explicit `1`/`on`/`true`/`yes` and `0`/`off`/`false`/`no` overrides.
fn parse_proxy_setting(setting: Option<&str>, is_amd: bool, on_wine: bool) -> bool {
    match setting.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => is_amd && !on_wine,
    }
}

fn proxy_enabled(is_amd: bool, on_wine: bool) -> bool {
    static SETTING: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let setting = SETTING.get_or_init(|| std::env::var("LARP_FSR_PROXY").ok());
    parse_proxy_setting(setting.as_deref(), is_amd, on_wine)
}

/// Whether `LARP_FSR_PROXY_UI` uses AMD's separate UI composition pass when the
/// title presents separate overlay planes (on unless `0`/`off`/`false`/`no`).
pub(crate) fn proxy_ui_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_FSR_PROXY_UI")
            .ok()
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

/// Picks a DX12 swap-chain provider version (`4.0.x` on RDNA 4, else newest).
fn pick_swap_chain_version(offered: &[(u64, String)]) -> Option<(u64, &str)> {
    offered
        .iter()
        .find(|(_, n)| n == "4.0.0" || n.starts_with("4.0."))
        .or_else(|| offered.first())
        .map(|(id, name)| (*id, name.as_str()))
}

#[derive(PartialEq, Eq)]
struct ProxyKey {
    size: [u32; 2],
    render: [u32; 2],
    format: DXGI_FORMAT,
    flags: u32,
}

/// AMD FidelityFX DX12 frame-interpolation proxy swap chain wrapper.
///
/// Must be dropped BEFORE the associated [`IDXGISwapChain3`] inside `Presenter`,
/// and `handle` is drained & destroyed in [`Drop`] BEFORE `generator` drops.
pub(crate) struct Proxy {
    handle: ffx::Context,
    swap_chain: *mut c_void,
    generator: Option<(ProxyKey, Context)>,
    armed: bool,
    ui_registered: bool,
}

// SAFETY: accessed only under the host presenter lock; callbacks are drained
// via `WAIT_FOR_PRESENTS` before replacement or destruction.
unsafe impl Send for Proxy {}

impl Proxy {
    pub(crate) fn create(
        is_amd: bool,
        factory: &IDXGIFactory2,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
    ) -> Option<(IDXGISwapChain3, Self)> {
        if !proxy_enabled(is_amd, crate::host::on_wine())
            || crate::slfg::ready()
            || desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM
        {
            return None;
        }
        let api = ffx::api(ffx::Library::Amd)?;
        let offered = ffx::versions(ffx::Library::Amd, CREATE_SWAP_CHAIN);
        let (_, picked_name) = match pick_swap_chain_version(&offered) {
            Some(found) => found,
            None => {
                tracing::info!("FSR proxy: FidelityFX runtime offers no DX12 swap-chain provider; using manual pacer");
                return None;
            }
        };
        let mut version = CreateVersion { header: Header::new(SWAP_CHAIN_VERSION), version: SWAP_CHAIN_HEADERS_VERSION };
        let mut output = std::ptr::null_mut();
        let mut request = SwapChainDesc {
            header: Header { kind: CREATE_SWAP_CHAIN, next: &mut version.header },
            output: &mut output, hwnd, desc, fullscreen_desc: std::ptr::null(),
            factory: factory.as_raw(), queue: queue.as_raw(),
        };
        let mut proxy = Self { handle: std::ptr::null_mut(), swap_chain: std::ptr::null_mut(), generator: None, armed: false, ui_registered: false };
        // SAFETY: `request` and its linked descriptors remain live across creation.
        let result = unsafe { (api.create)(&mut proxy.handle, &mut request.header, std::ptr::null()) };
        if result != OK || output.is_null() || proxy.handle.is_null() {
            tracing::warn!(result, picked = picked_name, "FSR proxy: could not create swap chain; falling back to manual pacer");
            return None;
        }
        // SAFETY: FidelityFX returns an owned COM reference to `IDXGISwapChain4`.
        let raw_chain = unsafe { IDXGISwapChain4::from_raw(output) };
        let Ok(chain) = raw_chain.cast::<IDXGISwapChain3>() else {
            drop(proxy);
            drop(raw_chain);
            return None;
        };
        proxy.swap_chain = chain.as_raw();
        let running = ffx::provider(ffx::Library::Amd, &mut proxy.handle).unwrap_or_else(|| picked_name.to_owned());
        let names: Vec<&str> = offered.iter().map(|(_, n)| n.as_str()).collect();
        tracing::info!(
            provider = %running,
            offered = ?names,
            "FSR proxy: AMD FidelityFX swap chain enabled (set LARP_FSR_PROXY=0 for manual pacer)"
        );
        Some((chain, proxy))
    }

    pub(crate) fn needs_generator(&self, size: [u32; 2], render: [u32; 2], format: DXGI_FORMAT, flags: u32) -> bool {
        let key = ProxyKey { size, render, format, flags };
        self.generator.as_ref().is_none_or(|(current, _)| *current != key)
    }

    /// Caller must wait on any in-flight `PREPARE_V2` command list before replacing.
    pub(crate) fn ensure_generator(
        &mut self,
        size: [u32; 2],
        render: [u32; 2],
        format: DXGI_FORMAT,
        flags: u32,
        swap_chain: *mut c_void,
    ) -> Result<Option<(String, u64)>, String> {
        let key = ProxyKey { size, render, format, flags };
        if self.generator.as_ref().is_some_and(|(current, _)| *current == key) {
            return Ok(None);
        }
        self.disable(swap_chain);
        let context = Context::make(ffx::Library::Amd, size, format, render, flags)?;
        let info = (context.provider.clone(), context.memory);
        self.generator = Some((key, context));
        Ok(Some(info))
    }

    pub(crate) fn prepare(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        f: &Frame,
        flags: u32,
    ) -> Result<(), String> {
        let _ = self.ensure_generator(f.size, f.render, f.format, flags, f.swap_chain)?;
        self.swap_chain = f.swap_chain;
        let (_, context) = self.generator.as_ref().expect("created above");
        context.prepare(list, f, true)?;
        self.armed = true;
        Ok(())
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.armed
    }

    /// Registers (or clears) a backbuffer-sized premultiplied-alpha UI surface
    /// in `PIXEL_SHADER_RESOURCE` (`UI_PREMUL_ALPHA | UI_DOUBLE_BUFFER`).
    pub(crate) fn register_ui(&mut self, ui: Option<&ID3D12Resource>) -> bool {
        if ui.is_none() && !self.ui_registered {
            return true;
        }
        let Some(api) = ffx::api(ffx::Library::Amd).filter(|_| !self.handle.is_null()) else {
            self.ui_registered = false;
            return ui.is_none();
        };
        let (ui_resource, flags) = match ui {
            Some(tex) => (ffx::resource(tex, ffx::STATE_PIXEL_READ), UI_PREMUL_ALPHA | UI_DOUBLE_BUFFER),
            None => (Resource::NONE, 0),
        };
        let desc = RegisterUiDesc { header: Header::new(REGISTER_UI_RESOURCE), ui_resource, flags };
        // SAFETY: live proxy context; `UI_DOUBLE_BUFFER` copies `ui_resource` inside `Present()`.
        let result = unsafe { (api.configure)(&mut self.handle, &desc.header) };
        if result == OK {
            self.ui_registered = ui.is_some();
            if ui.is_some() {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::info!("FSR proxy: separate premultiplied UI composition active (LARP_FSR_PROXY_UI=0 to blend on backbuffer)");
                });
            }
            true
        } else {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(result, "FSR proxy: RegisterUiResource failed; blending UI onto backbuffer (said once)");
            });
            self.ui_registered = false;
            false
        }
    }

    pub(crate) fn disable(&mut self, swap_chain: *mut c_void) {
        self.register_ui(None);
        if !self.armed {
            return;
        }
        let Some(api) = ffx::api(ffx::Library::Amd) else {
            self.armed = false;
            return;
        };
        if let Some((_, generator)) = self.generator.as_ref()
            && !swap_chain.is_null()
        {
            let config = Configure {
                header: Header::new(ffx::CONFIGURE_FRAMEGENERATION), swap_chain,
                present_callback: std::ptr::null(), present_callback_context: std::ptr::null_mut(),
                generation_callback: std::ptr::null(), generation_callback_context: std::ptr::null_mut(),
                enabled: false, allow_async: false, hudless: Resource::NONE, flags: 0,
                only_generated: false, rect: [0; 4], frame: generator.next.fetch_add(1, Relaxed),
            };
            let mut gen_handle = generator.handle;
            // SAFETY: live generator context and proxy swap chain; detaches callback first.
            unsafe { (api.configure)(&mut gen_handle, &config.header) };
        }
        if !self.handle.is_null() {
            // SAFETY: drains any pending interpolated presentation on the proxy thread.
            unsafe { (api.dispatch)(&mut self.handle, &mut Header::new(WAIT_FOR_PRESENTS)) };
        }
        self.armed = false;
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.disable(self.swap_chain);
        if let Some(api) = ffx::api(ffx::Library::Amd).filter(|_| !self.handle.is_null()) {
            // Drain and destroy the proxy swap-chain context BEFORE `self.generator` drops.
            // SAFETY: `self.handle` is a live swap-chain context; callbacks were detached above.
            unsafe {
                (api.dispatch)(&mut self.handle, &mut Header::new(WAIT_FOR_PRESENTS));
                (api.destroy)(&mut self.handle, std::ptr::null());
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_proxy_setting, pick_swap_chain_version};

    #[test]
    fn pick_swap_chain_version_prefers_4_0_and_falls_back_to_newest() {
        let both = vec![(1, "4.0.1".to_owned()), (2, "4.0.0".to_owned()), (3, "3.1.7".to_owned())];
        assert_eq!(pick_swap_chain_version(&both), Some((1, "4.0.1")));
        let rdna3 = vec![(9, "3.1.7".to_owned()), (10, "3.1.6".to_owned())];
        assert_eq!(pick_swap_chain_version(&rdna3), Some((9, "3.1.7")));
        assert_eq!(pick_swap_chain_version(&[]), None);
    }

    #[test]
    fn proxy_setting_defaults_to_native_amd_and_honors_overrides() {
        assert!(parse_proxy_setting(None, true, false));
        assert!(!parse_proxy_setting(None, false, false));
        assert!(!parse_proxy_setting(None, true, true));
        assert!(!parse_proxy_setting(None, false, true));
        for off in ["0", " 0 ", "off", "OFF", "false", "no"] {
            assert!(!parse_proxy_setting(Some(off), true, false), "off={off}");
        }
        for on in ["1", " 1 ", "on", "ON", "true", "yes"] {
            assert!(parse_proxy_setting(Some(on), false, false), "on={on}");
            assert!(parse_proxy_setting(Some(on), true, true), "on={on}");
        }
        assert!(parse_proxy_setting(Some(""), true, false));
        assert!(!parse_proxy_setting(Some(""), false, false));
    }
}
