//! Gives the module a stack of 64 MiB, in place of the linker's 1 MiB: queries recurse over their plans, and WASM cannot
//! move to another stack as `pintaildb_parser::stack` does elsewhere. It also starts with 512 MiB of memory: the allocator asks
//! for more in steps of 64 KiB, and each step takes a browser up to a millisecond. What is not used takes up no real memory.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|family| family == "wasm") {
        for kind in ["bins", "cdylib"] {
            println!("cargo::rustc-link-arg-{kind}=-zstack-size={}", 64 << 20);
            println!("cargo::rustc-link-arg-{kind}=--initial-memory={}", 512 << 20);
        }
    }
}
