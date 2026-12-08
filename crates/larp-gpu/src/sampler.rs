//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use windows::Win32::Graphics::Direct3D12::*;

/// Parses `LARP_ANISO_16`: explicit truthy (`1`, `true`, `on`, case-insensitive
/// trimmed) returns `Ok(true)`; explicit falsy (`0`, `false`, `off`, blank, or
/// unset) returns `Ok(false)`; any other value returns `Err(trimmed)` so the
/// caller can warn once and fall back to default (`false`).
fn parse_aniso_16(value: Option<&str>) -> Result<bool, &str> {
    let v = value.unwrap_or("").trim();
    if v.is_empty()
        || v == "0"
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("off")
    {
        Ok(false)
    } else if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on") {
        Ok(true)
    } else {
        Err(v)
    }
}

fn resolve_aniso_16(value: Option<&std::ffi::OsStr>, on_invalid: impl FnOnce(&str)) -> bool {
    let Some(raw) = value else {
        return false;
    };
    match raw.to_str() {
        Some(s) => parse_aniso_16(Some(s)).unwrap_or_else(|bad| {
            on_invalid(bad);
            false
        }),
        None => {
            on_invalid(&raw.to_string_lossy());
            false
        }
    }
}

fn latch_aniso_16(
    cell: &std::sync::OnceLock<bool>,
    value: Option<&std::ffi::OsStr>,
    on_invalid: impl FnOnce(&str),
) -> bool {
    *cell.get_or_init(|| resolve_aniso_16(value, on_invalid))
}

/// Whether opt-in 16x anisotropic sampler promotion (`LARP_ANISO_16=1`) is
/// enabled for this run (default `false`).
///
/// Latched once per process run via `OnceLock<bool>` so NVIDIA static sampler
/// priming (`pipeline::samplers::prime`), static root-signature promotion
/// (`pipeline::host`), and dynamic sampler translation (`sampler::console`)
/// agree by construction for the entire run regardless of NGX initialization
/// order or live F10 upscaler toggles.
pub(crate) fn aniso_16_active() -> bool {
    static ACTIVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    latch_aniso_16(&ACTIVE, std::env::var_os("LARP_ANISO_16").as_deref(), |bad| {
        tracing::warn!(
            "LARP_ANISO_16=\"{bad}\" is not recognized (expected 1/true/on or 0/false/off): \
             leaving 16x anisotropic promotion off"
        );
    })
}

/// Whether a D3D12 filter code uses anisotropic filtering (standard,
/// comparison, minimum, or maximum reduction; point or linear mip).
pub(crate) fn is_anisotropic_filter(filter: u32) -> bool {
    filter & !0x181 == 0x54
}

/// Returns `s` with `max_anisotropy` promoted to a `16x` floor when
/// `promote_aniso_16` is set and `s` uses anisotropic filtering; point and
/// bilinear samplers keep their decoded value unchanged.
pub(crate) fn promote_static_sampler(
    s: &larp_shader::emit::StaticSampler,
    promote_aniso_16: bool,
) -> larp_shader::emit::StaticSampler {
    let mut out = *s;
    if promote_aniso_16 && is_anisotropic_filter(out.filter) {
        out.max_anisotropy = out.max_anisotropy.max(16).clamp(1, 16);
    }
    out
}

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    /// `aniso_point_mip`: whether the host supports anisotropic filtering
    /// with point mips ([`aniso_point_mip`]).
    fn host(&self, aniso_point_mip: bool, promote_aniso_16: bool) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        let aniso = self.mag >= 2 || self.min >= 2;
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            // Anisotropic with point mips where the host supports it
            // (`D3D12_OPTIONS19::AnisoFilterWithPointMipSupported`); else
            // with linear mips (`0x55`), the nearest legal filter.
            0x54 | u32::from(self.mip == 2 || !aniso_point_mip)
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        let min_lod = finite_lod(self.min_lod, 0.0);
        // Without a mip filter the console clamps sampling to `min_lod`.
        let max_lod = if self.mip == 0 {
            min_lod
        } else {
            finite_lod(self.max_lod, min_lod).max(min_lod)
        };
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: address_mode(self.address[0]),
            AddressV: address_mode(self.address[1]),
            AddressW: address_mode(self.address[2]),
            MipLODBias: if self.bias.is_nan() {
                0.0
            } else {
                self.bias
                    .clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX)
            },
            MaxAnisotropy: if aniso {
                if promote_aniso_16 {
                    self.anisotropy.max(16).clamp(1, 16)
                } else {
                    self.anisotropy.clamp(1, 16)
                }
            } else {
                1
            },
            ComparisonFunc: if reduction == 1 {
                comparison_func(self.compare)
            } else {
                D3D12_COMPARISON_FUNC_NEVER
            },
            BorderColor: self.border,
            MinLOD: min_lod,
            MaxLOD: max_lod,
        }
    }
}

/// Whether `device` filters anisotropically with point mips
/// (`D3D12_OPTIONS19`, optional): queried once for the host device. Older
/// runtimes do not know the query, which means no.
pub(crate) fn aniso_point_mip(device: &ID3D12Device) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
        // SAFETY: the feature query writes the structure of the given size.
        // Older runtimes may not recognize OPTIONS19; that means no support.
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS19,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
        }
        .is_ok()
            && options.AnisoFilterWithPointMipSupported.as_bool()
    })
}

/// Maps a console address mode (`1..=5`) to host D3D12, falling back to `CLAMP`.
fn address_mode(mode: u32) -> D3D12_TEXTURE_ADDRESS_MODE {
    match mode {
        1..=5 => D3D12_TEXTURE_ADDRESS_MODE(mode as i32),
        _ => D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
    }
}

/// Maps a console comparison function (`1..=8`) to host D3D12, falling back to `NEVER`.
fn comparison_func(func: u32) -> D3D12_COMPARISON_FUNC {
    match func {
        1..=8 => D3D12_COMPARISON_FUNC(func as i32),
        _ => D3D12_COMPARISON_FUNC_NEVER,
    }
}

/// Sanitizes an LOD bound for D3D12, substituting `fallback` for `NaN` and clamping infinities.
fn finite_lod(value: f32, fallback: f32) -> f32 {
    if value.is_nan() {
        fallback
    } else {
        value.clamp(-D3D12_FLOAT32_MAX, D3D12_FLOAT32_MAX)
    }
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
/// `aniso_point_mip`: as [`aniso_point_mip`] says.
fn console_with_aniso_16(
    words: &[u32; 27],
    aniso_point_mip: bool,
    promote_aniso_16: bool,
) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias: f(11),
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host(aniso_point_mip, promote_aniso_16)
}

/// `aniso_point_mip`: as [`aniso_point_mip`] says.
pub(crate) fn console(words: &[u32; 27], aniso_point_mip: bool) -> D3D12_SAMPLER_DESC {
    console_with_aniso_16(words, aniso_point_mip, aniso_16_active())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use larp_shader::emit::StaticSampler;

    use super::*;

    #[test]
    fn aniso_16_floor_promotes_anisotropic_samplers_only() {
        let mut w = [0u32; 27];
        w[1] = 3;
        w[2] = 3;
        w[3] = 2;
        w[13] = 4;
        assert_eq!(console_with_aniso_16(&w, true, true).MaxAnisotropy, 16);
        assert_eq!(console_with_aniso_16(&w, true, false).MaxAnisotropy, 4);

        w[1] = 1;
        w[2] = 1;
        assert_eq!(console_with_aniso_16(&w, true, true).MaxAnisotropy, 1);
    }

    #[test]
    fn aniso_16_env_defaults_off_and_rejects_unknown_values_strictly() {
        for off in [None, Some(""), Some("  \t "), Some("0"), Some(" 0 "), Some("false"), Some("FALSE"), Some("off"), Some(" Off ")] {
            assert_eq!(parse_aniso_16(off), Ok(false), "{off:?}");
        }
        for on in [Some("1"), Some(" 1 "), Some("true"), Some("TRUE"), Some("on"), Some(" On ")] {
            assert_eq!(parse_aniso_16(on), Ok(true), "{on:?}");
        }
        for (raw, expected_trimmed) in [
            ("maybe", "maybe"),
            (" maybe ", "maybe"),
            ("yes", "yes"),
            ("no", "no"),
            ("2", "2"),
            ("auto", "auto"),
        ] {
            assert_eq!(parse_aniso_16(Some(raw)), Err(expected_trimmed), "{raw:?}");
        }
    }

    #[test]
    fn console_descriptions_decode() {
        let mut w = [0u32; 27];
        w[1] = 1; // bilinear magnification
        w[2] = 0; // point minification
        w[3] = 2; // linear mips
        w[6..9].copy_from_slice(&[3, 3, 3]);
        w[10] = 1000.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!(d.Filter.0, 0x5, "min point, mag and mip linear");
        assert_eq!(d.AddressW, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
        assert_eq!(d.MaxLOD, 1000.0);
        // A less-or-equal test makes a comparison sampler; never does not.
        w[16] = 4;
        assert_eq!(console(&w, true).Filter.0, 0x85);
        assert_eq!(
            console(&w, true).ComparisonFunc,
            D3D12_COMPARISON_FUNC_LESS_EQUAL
        );
        w[16] = 1;
        assert_eq!(console(&w, true).Filter.0, 0x5);
    }

    #[test]
    fn anisotropic_samplers_keep_point_mips_where_the_host_can() {
        let mut w = [0u32; 27];
        w[1] = 3; // anisotropic bilinear magnification
        w[2] = 3; // and minification
        w[13] = 8;
        for (mip, supported, filter) in [
            (1, true, 0x54),
            (1, false, 0x55),
            (2, true, 0x55),
            (2, false, 0x55),
            (0, true, 0x54),
        ] {
            w[3] = mip;
            let d = console(&w, supported);
            assert_eq!(
                d.Filter.0, filter,
                "mip filter {mip}, point-mip support {supported}"
            );
            assert_eq!(d.MaxAnisotropy, 8);
        }
        w[3] = 1;
        w[16] = 4; // less or equal: a comparison sampler
        assert_eq!(console(&w, true).Filter.0, 0xd4);
        assert_eq!(console(&w, false).Filter.0, 0xd5);
        w[16] = 0;
        w[5] = 2; // maximum reduction
        assert_eq!(console(&w, true).Filter.0, 0x1d4);
        assert_eq!(console(&w, false).Filter.0, 0x1d5);
        w[5] = 1; // minimum reduction
        assert_eq!(console(&w, true).Filter.0, 0x154);
        assert_eq!(console(&w, false).Filter.0, 0x155);
    }

    #[test]
    fn the_host_takes_its_anisotropic_samplers() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU here");
            return;
        };
        let supported = aniso_point_mip(&host.device);
        let mut w = [0u32; 27];
        (w[1], w[2], w[3], w[13]) = (3, 3, 1, 16);
        let desc = console(&w, supported);
        assert_eq!(desc.Filter.0, if supported { 0x54 } else { 0x55 });
        let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: plain creation; the slot is the heap's first.
        unsafe {
            let heap: ID3D12DescriptorHeap = host.device.CreateDescriptorHeap(&heap_desc).unwrap();
            host.device
                .CreateSampler(&desc, heap.GetCPUDescriptorHandleForHeapStart());
            assert!(
                host.device.GetDeviceRemovedReason().is_ok(),
                "point-mip support {supported}"
            );
        }
    }

    #[test]
    fn aniso_16_latch_fixes_decision_once_per_run_and_warns_at_most_once() {
        // Default OFF latches false even if later calls see "1".
        let off_cell = std::sync::OnceLock::new();
        let mut warnings = Vec::new();
        assert!(!latch_aniso_16(&off_cell, None, |b| warnings.push(b.to_owned())));
        assert!(!latch_aniso_16(&off_cell, Some(OsStr::new("1")), |b| warnings.push(b.to_owned())));
        assert!(warnings.is_empty());

        // Opt-in ON latches true even if later calls see "0".
        let on_cell = std::sync::OnceLock::new();
        assert!(latch_aniso_16(&on_cell, Some(OsStr::new("1")), |b| warnings.push(b.to_owned())));
        assert!(latch_aniso_16(&on_cell, Some(OsStr::new("0")), |b| warnings.push(b.to_owned())));
        assert!(warnings.is_empty());

        // Unknown value warns exactly once and latches false for the whole run.
        let bad_cell = std::sync::OnceLock::new();
        assert!(!latch_aniso_16(&bad_cell, Some(OsStr::new(" maybe ")), |b| warnings.push(b.to_owned())));
        assert!(!latch_aniso_16(&bad_cell, Some(OsStr::new("still-bad")), |b| warnings.push(b.to_owned())));
        assert!(!latch_aniso_16(&bad_cell, Some(OsStr::new("1")), |b| warnings.push(b.to_owned())));
        assert_eq!(warnings, vec!["maybe".to_owned()]);
    }

    #[test]
    fn promote_static_sampler_promotes_anisotropic_filters_only() {
        for (mag, min) in [(0u32, 0u32), (1, 0), (0, 1), (1, 1)] {
            for mip in [0u32, 1, 2] {
                for reduction in [0u32, 1, 2] {
                    let w0 = (reduction << 29) | (2 << 9);
                    let w2 = (mip << 26) | (min << 22) | (mag << 20);
                    let mut s = StaticSampler::from_words([w0, 0, w2, 0]);
                    assert!(!is_anisotropic_filter(s.filter), "filter={:#x}", s.filter);
                    assert_eq!(promote_static_sampler(&s, false).max_anisotropy, 4);
                    assert_eq!(promote_static_sampler(&s, true).max_anisotropy, 4);

                    if reduction == 0 {
                        s.filter = (s.filter & !(3 << 7)) | (1 << 7);
                        assert!(!is_anisotropic_filter(s.filter), "cmp filter={:#x}", s.filter);
                        assert_eq!(promote_static_sampler(&s, true).max_anisotropy, 4);
                    }
                }
            }
        }

        for log2_aniso in 0u32..=4 {
            let decoded = 1u32 << log2_aniso;
            for mip in [1u32, 2] {
                for reduction in [0u32, 1, 2] {
                    let w0 = (reduction << 29) | (log2_aniso << 9);
                    let w2 = (mip << 26) | 0x00F0_0000;
                    let mut s = StaticSampler::from_words([w0, 0x00FF_F000, w2, 0]);
                    assert!(is_anisotropic_filter(s.filter), "filter={:#x}", s.filter);
                    assert_eq!(promote_static_sampler(&s, false).max_anisotropy, decoded);
                    assert_eq!(promote_static_sampler(&s, true).max_anisotropy, 16);

                    if reduction == 0 {
                        s.filter = (s.filter & !(3 << 7)) | (1 << 7);
                        assert!(is_anisotropic_filter(s.filter), "cmp filter={:#x}", s.filter);
                        assert_eq!(promote_static_sampler(&s, false).max_anisotropy, decoded);
                        assert_eq!(promote_static_sampler(&s, true).max_anisotropy, 16);
                    }
                }
            }
        }
    }

    #[test]
    fn mip_none_clamps_to_min_lod_and_inverted_lod_range_clamps() {
        let mut w = [0u32; 27];
        w[3] = 0; // mip none
        w[9] = 3.0f32.to_bits();
        w[10] = 8.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (3.0, 3.0));

        w[9] = f32::NAN.to_bits();
        w[10] = 8.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (0.0, 0.0));

        w[9] = f32::INFINITY.to_bits();
        w[10] = 8.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (D3D12_FLOAT32_MAX, D3D12_FLOAT32_MAX));

        w[3] = 2; // linear mips
        w[9] = 4.0f32.to_bits();
        w[10] = 1.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (4.0, 4.0));

        w[9] = f32::NAN.to_bits();
        w[10] = f32::INFINITY.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (0.0, D3D12_FLOAT32_MAX));

        w[9] = 2.5f32.to_bits();
        w[10] = f32::NAN.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (2.5, 2.5));

        w[9] = f32::NEG_INFINITY.to_bits();
        w[10] = f32::NEG_INFINITY.to_bits();
        let d = console(&w, true);
        assert_eq!(
            (d.MinLOD, d.MaxLOD),
            (-D3D12_FLOAT32_MAX, -D3D12_FLOAT32_MAX)
        );
    }

    #[test]
    fn bias_address_and_comparison_stay_in_host_bounds() {
        let mut w = [0u32; 27];
        w[6..9].copy_from_slice(&[0, 6, 3]);
        w[11] = 24.0f32.to_bits();
        w[16] = 99;
        let d = console(&w, true);
        assert_eq!(d.MipLODBias, D3D12_MIP_LOD_BIAS_MAX);
        assert_eq!(
            [d.AddressU, d.AddressV, d.AddressW],
            [D3D12_TEXTURE_ADDRESS_MODE_CLAMP; 3]
        );
        assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);

        w[11] = (-24.0f32).to_bits();
        w[5] = 1; // minimum reduction
        w[16] = 4; // less-or-equal, ignored when reduction != 1
        let d = console(&w, true);
        assert_eq!(d.MipLODBias, D3D12_MIP_LOD_BIAS_MIN);
        assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);

        w[11] = f32::NAN.to_bits();
        w[5] = 0; // plain mode, reduction == 1 from compare == 4
        w[6..9].copy_from_slice(&[1, 4, 5]);
        w[16] = 4;
        let d = console(&w, true);
        assert_eq!(d.MipLODBias, 0.0);
        assert_eq!(
            [d.AddressU, d.AddressV, d.AddressW],
            [
                D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                D3D12_TEXTURE_ADDRESS_MODE_BORDER,
                D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
            ]
        );
        assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_LESS_EQUAL);
    }

    #[test]
    fn comparison_func_rejects_out_of_range_values() {
        assert_eq!(comparison_func(0), D3D12_COMPARISON_FUNC_NEVER);
        assert_eq!(comparison_func(1), D3D12_COMPARISON_FUNC_NEVER);
        assert_eq!(comparison_func(2), D3D12_COMPARISON_FUNC_LESS);
        assert_eq!(comparison_func(7), D3D12_COMPARISON_FUNC_GREATER_EQUAL);
        assert_eq!(comparison_func(8), D3D12_COMPARISON_FUNC_ALWAYS);
        assert_eq!(comparison_func(9), D3D12_COMPARISON_FUNC_NEVER);
        assert_eq!(comparison_func(u32::MAX), D3D12_COMPARISON_FUNC_NEVER);

        let mut w = [0u32; 27];
        for invalid in [0u32, 9, 10, u32::MAX] {
            w[16] = invalid;
            let d = console(&w, true);
            assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);
            assert_eq!((d.Filter.0 >> 7) & 3, 0, "compare={invalid} must not set comparison reduction");
        }
    }
}
