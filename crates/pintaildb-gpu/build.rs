//! Compiles the Vulkan kernels (`src/vulkan/*.wgsl`, each after `common.wgsl`) to SPIR-V in `OUT_DIR`, with naga:
//! no shader compiler is needed on any machine. It runs on every platform, so a kernel that does not compile fails
//! the macOS build too.

use std::path::Path;

/// The kernels, by file name without `.wgsl`; `src/vulkan.rs` loads them by the same names.
const KERNELS: &[&str] = &[
    "empty",
    "sum_i32",
    "group_local",
    "group_merge",
    "clear_u32",
    "group_global",
    "sum_bitpacked",
    "aggregate",
    "reduce_partials",
];

fn main() {
    let dir = Path::new("src/vulkan");
    let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    println!("cargo::rerun-if-changed=src/vulkan");
    let common = std::fs::read_to_string(dir.join("common.wgsl")).expect("src/vulkan/common.wgsl");
    for name in KERNELS {
        let path = dir.join(format!("{name}.wgsl"));
        let source = format!(
            "{common}\n{}",
            std::fs::read_to_string(&path).expect("a kernel's source")
        );
        let module = naga::front::wgsl::parse_str(&source).unwrap_or_else(|e| {
            panic!(
                "{}",
                e.emit_to_string_with_path(&source, path.to_string_lossy().as_ref())
            )
        });
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::SHADER_INT64,
        )
        .validate(&module)
        .unwrap_or_else(|e| {
            panic!(
                "{}",
                e.emit_to_string_with_path(&source, path.to_string_lossy().as_ref())
            )
        });
        let options = naga::back::spv::Options {
            lang_version: (1, 3),
            ..Default::default()
        };
        let pipeline = naga::back::spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Compute,
            entry_point: "main".to_string(),
        };
        let words = naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::write(Path::new(&out).join(format!("{name}.spv")), bytes).expect("writing SPIR-V to OUT_DIR");
    }
}
