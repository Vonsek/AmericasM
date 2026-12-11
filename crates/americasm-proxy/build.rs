//! Passes `exports.def` to the linker so the stand-in keeps the export ordinals of the real
//! `xinput1_4.dll` (some programs ask for them by number).

fn main() {
    println!("cargo:rerun-if-changed=exports.def");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        println!("cargo:rustc-cdylib-link-arg=/DEF:{dir}\\exports.def");
    }
}
