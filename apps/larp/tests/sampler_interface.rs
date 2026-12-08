#[path = "../build_support/sampler_interface.rs"]
mod sampler_interface;

#[test]
fn generates_and_removes_water_shader_interfaces() {
    let root = std::env::temp_dir().join(format!(
        "larp-sampler-interface-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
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
        sampler_interface::update(&source, hlsl, &output).unwrap();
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
        sampler_interface::update(&source, "", &output).unwrap();
        assert!(!output.exists());
    }
    std::fs::remove_dir_all(&root).unwrap();
}
