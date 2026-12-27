//! Gives the module a stack of 64 MiB, in place of the linker's 1 MiB: queries recurse over their plans, and WASM cannot
//! move to another stack as `pintaildb_parser::stack` does elsewhere.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|family| family == "wasm") {
        println!("cargo::rustc-link-arg-bins=-zstack-size={}", 64 << 20);
        println!("cargo::rustc-link-arg-cdylib=-zstack-size={}", 64 << 20);
    }
}
