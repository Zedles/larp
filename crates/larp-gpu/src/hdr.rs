//! HDR10 presentation (`LARP_HDR=1`): queries the host display's HDR luminance
//! via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode` and configures
//! the swap chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! No HDR10 static metadata is sent: the title supplies no mastering-display or
//! content-light values, and the host display's capabilities are not a
//! substitute for them.
//!
//! Ported from Darner (`host/hdr.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3,
};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

/// What the menu asked for: 0 nothing yet, 1 off, 2 on. The environment is
/// read once when nothing asked (`LARP_HDR`), then the menu's choice has the
/// last word.
static HDR_ASKED: AtomicU8 = AtomicU8::new(0);

/// Whether HDR10 output was opted in via `LARP_HDR=1` or the menu's HDR10
/// entry.
pub fn hdr_enabled() -> bool {
    match HDR_ASKED.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            static ON: OnceLock<bool> = OnceLock::new();
            let on = *ON.get_or_init(|| {
                std::env::var("LARP_HDR").is_ok_and(|v| asked_on(&v))
                    || std::env::var("DARNER_HDR").is_ok_and(|v| asked_on(&v))
            });
            HDR_ASKED.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// The menu's HDR10 entry (`Target::HdrOutput`): on or off for the next
/// start; the swap chain's colour space is chosen when it is made.
pub fn ask_hdr(on: bool) {
    HDR_ASKED.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

/// Whether the menu asked for HDR10; `None` when nothing did.
pub fn hdr_asked() -> Option<bool> {
    match HDR_ASKED.load(Ordering::Relaxed) {
        2 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// Whether a `LARP_HDR` value asks for HDR10: `1`, the spaces around it
/// left out (a cmd line's `set LARP_HDR=1 && ...` leaves `1 `, which kept
/// HDR off with nothing said), as `LARP_HDR_PAPER_WHITE` is read.
fn asked_on(value: &str) -> bool {
    value.trim() == "1"
}

#[cfg(test)]
mod tests {
    use super::asked_on;

    #[test]
    fn hdr_is_asked_for_by_1_with_spaces_around_it() {
        // `set LARP_HDR=1 && larp.exe ...` in cmd leaves `1 `.
        for v in ["1", "1 ", " 1", "\t1\r\n"] {
            assert!(asked_on(v), "{v:?} asks for HDR");
        }
        for v in ["", "0", " 0 ", "10", "on"] {
            assert!(!asked_on(v), "{v:?} does not");
        }
    }
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// The paper white in nits, as bits; 0 means "nothing set yet".
static PAPER_WHITE: AtomicU32 = AtomicU32::new(0);

fn asked_paper_white() -> f32 {
    std::env::var("LARP_HDR_PAPER_WHITE")
        .or_else(|_| std::env::var("DARNER_HDR_PAPER_WHITE"))
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(203.0)
        .clamp(80.0, 1000.0)
}

/// SDR UI paper white brightness in nits on an HDR10 output
/// (`LARP_HDR_PAPER_WHITE`, 80..=1000, default 203 as BT.2408 writes it).
/// The F10 menu sets it live through [`ask_paper_white`].
pub fn paper_white() -> f32 {
    let bits = PAPER_WHITE.load(Ordering::Relaxed);
    if bits == 0 {
        let nits = asked_paper_white();
        PAPER_WHITE.store(nits.to_bits(), Ordering::Relaxed);
        nits
    } else {
        f32::from_bits(bits)
    }
}

/// The menu's paper-white entry (`Target::HdrPaperWhite`): live, the plane
/// compositor reads it every present.
pub fn ask_paper_white(nits: f32) {
    if nits.is_finite() {
        PAPER_WHITE.store(nits.clamp(80.0, 1000.0).to_bits(), Ordering::Relaxed);
    }
}

/// Whether the menu set a paper white; `None` when nothing did.
pub fn paper_white_asked() -> Option<f32> {
    match PAPER_WHITE.load(Ordering::Relaxed) {
        0 => None,
        bits => Some(f32::from_bits(bits)),
    }
}

fn output_name(desc: &DXGI_OUTPUT_DESC1) -> String {
    let end = desc
        .DeviceName
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(desc.DeviceName.len());
    String::from_utf16_lossy(&desc.DeviceName[..end])
}

/// Host output HDR should follow. Adapter 0 is the integrated GPU on a
/// Ryzen desktop, so the first output is often the 400-nit panel and the
/// dedicated card's display is never read.
fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        let mut best: Option<DXGI_OUTPUT_DESC1> = None;
        let mut adapter_index = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            let mut output_index = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                if let Ok(desc) = output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) {
                    let hdr = desc.ColorSpace == pq;
                    let replace = match &best {
                        None => true,
                        Some(cur) => {
                            let cur_hdr = cur.ColorSpace == pq;
                            (hdr && !cur_hdr)
                                || (hdr == cur_hdr && desc.MaxLuminance > cur.MaxLuminance)
                        }
                    };
                    if replace {
                        best = Some(desc);
                    }
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
        best
    }
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `LARP_HDR=1` and the Windows display is in HDR mode.
pub fn display_info() -> Option<[f32; 3]> {
    static INFO: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        let Some(d) = output_desc() else {
            tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
            return None;
        };
        tracing::info!(
            device = %output_name(&d),
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            "HDR display output queried via DXGI"
        );
        if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            tracing::warn!(
                color_space = d.ColorSpace.0,
                "HDR: Windows display is not in HDR mode; falling back to SDR"
            );
            return None;
        }
        let override_max = std::env::var("LARP_HDR_MAX_NITS")
            .or_else(|_| std::env::var("DARNER_HDR_MAX_NITS"))
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map(|n| n.clamp(200.0, 10_000.0));
        let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() {
            d.MinLuminance
        } else {
            0.001
        };
        let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() {
            d.MaxLuminance
        } else {
            1000.0
        };
        let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
            d.MaxFullFrameLuminance
        } else {
            max
        };
        if let Some(m) = override_max {
            max = m;
            max_full = max_full.min(m);
        }
        Some([min, max, max_full])
    })
}

/// Configures the swap chain color space for HDR10 when `LARP_HDR=1` is active
/// and the back buffer is 10-bit (`DXGI_FORMAT_R10G10B10A2_UNORM`).
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT) {
    let want_hdr = display_info().is_some() && format == DXGI_FORMAT_R10G10B10A2_UNORM;
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    HDR_ACTIVE.store(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    }
}
