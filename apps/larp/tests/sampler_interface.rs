#[path = "../build_support/sampler_interface.rs"]
mod sampler_interface;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn scratch_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "larp-sampler-interface-{label}-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn generates_and_removes_water_shader_interfaces() {
    let root = scratch_dir("water");
    let replacements = [
        (
            "6871d6e4b3ac9a10.compute",
            include_str!("../../../shaders/replace/6871d6e4b3ac9a10.compute.hlsl"),
        ),
        (
            "926c46bab3b86bd6.compute",
            include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl"),
        ),
    ];
    for (name, hlsl) in replacements {
        let source = root.join(format!("{name}.hlsl"));
        let output = root.join("out.interface");
        let staged = sampler_interface::stage(&source, hlsl, &output).unwrap();
        sampler_interface::finalize_replacement(&[], staged, true).unwrap();
        let generated = std::fs::read_to_string(&output).unwrap();
        let expected = [
            "sampler 0 00000092 00c00000 14000000 00000000",
            "sampler 1 00000092 00c00000 14500000 00000000",
            "sampler 2 00000000 00c00000 18500000 00000000",
            "sampler 3 000001b6 00c00000 18500000 00000000",
            "sampler 4 00003092 00c00000 18500000 00000000 compare",
            "sampler 5 00000092 00c00000 18500000 00000000",
        ];
        assert!(generated.lines().filter(|line| !line.starts_with('#')).eq(expected));
        let remove = sampler_interface::stage(&source, "", &output).unwrap();
        sampler_interface::finalize_replacement(&[], remove, true).unwrap();
        assert!(!output.exists());
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn failed_rebuild_preserves_previous_dxil_and_interface() {
    let root = scratch_dir("failed-rebuild");
    let src_dir = root.join("src");
    let out_dir = root.join("out");
    let wide_dir = out_dir.join("heap-2097152");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&wide_dir).unwrap();

    let name = "926c46bab3b86bd6.compute";
    let hlsl = include_str!("../../../shaders/replace/926c46bab3b86bd6.compute.hlsl");
    let source = src_dir.join(format!("{name}.hlsl"));
    let out_iface = out_dir.join(format!("{name}.interface"));
    let out_std = out_dir.join(format!("{name}.dxil"));
    let out_wide = wide_dir.join(format!("{name}.dxil"));
    let part_std = out_std.with_extension("dxil.part");
    let part_wide = out_wide.with_extension("dxil.part");
    let part_iface = out_iface.with_extension("interface.part");

    // Initial successful build publishes both variants and the generated interface.
    std::fs::write(&part_std, b"old-std-dxil").unwrap();
    std::fs::write(&part_wide, b"old-wide-dxil").unwrap();
    let initial = sampler_interface::stage(&source, hlsl, &out_iface).unwrap();
    assert!(!out_iface.exists(), "staging must not publish the interface before compile finishes");
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        initial,
        true,
    )
    .unwrap();
    let original_iface = std::fs::read_to_string(&out_iface).unwrap();
    assert!(original_iface.contains("sampler 0 00000092 "));
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");

    // Case 1: sampler s0 changes (0x92 -> 0x93), one variant compiles to `.part`, the other fails.
    let edited = hlsl.replacen("0x92, 0x00c00000, 0x14000000, 0", "0x93, 0x00c00000, 0x14000000, 0", 1);
    assert_ne!(edited, hlsl);
    let staged_edit = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    std::fs::write(&part_std, b"new-std-dxil").unwrap();
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_edit,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    // Case 2: opt-in marker is removed and rebuild fails — previous interface and DXIL remain intact.
    let without_opt_in = hlsl.replace("// larp: generate sampler interface", "");
    assert_ne!(without_opt_in, hlsl);
    let staged_remove = sampler_interface::stage(&source, &without_opt_in, &out_iface).unwrap();
    std::fs::write(&part_std, b"new-std-dxil-2").unwrap();
    assert!(out_iface.exists(), "staging removal must not delete the interface before compile finishes");
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_remove,
        false,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&out_iface).unwrap(), original_iface);
    assert_eq!(std::fs::read(&out_std).unwrap(), b"old-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"old-wide-dxil");
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    // Case 3: subsequent successful rebuild publishes both new variants and the updated interface.
    let staged_ok = sampler_interface::stage(&source, &edited, &out_iface).unwrap();
    std::fs::write(&part_std, b"final-std-dxil").unwrap();
    std::fs::write(&part_wide, b"final-wide-dxil").unwrap();
    sampler_interface::finalize_replacement(
        &[(part_std.clone(), out_std.clone()), (part_wide.clone(), out_wide.clone())],
        staged_ok,
        true,
    )
    .unwrap();
    let updated_iface = std::fs::read_to_string(&out_iface).unwrap();
    assert!(updated_iface.contains("sampler 0 00000093 "));
    assert_eq!(std::fs::read(&out_std).unwrap(), b"final-std-dxil");
    assert_eq!(std::fs::read(&out_wide).unwrap(), b"final-wide-dxil");
    assert!(!part_std.exists() && !part_wide.exists() && !part_iface.exists());

    std::fs::remove_dir_all(&root).unwrap();
}
