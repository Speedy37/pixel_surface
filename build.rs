//! Sets `no_window_backend` when the target has no backend for windows: a Unix other than Apple's,
//! Android and Redox without the `wayland` and `x11` features, or a platform without any (WASI).
//! `no_backend` when it doesn't have KMS either.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(no_backend, no_window_backend)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let unix = std::env::var("CARGO_CFG_TARGET_FAMILY")
        .is_ok_and(|family| family.split(',').any(|f| f == "unix"));
    let feature = |name: &str| std::env::var_os(format!("CARGO_FEATURE_{name}")).is_some();
    let window_backend = match os.as_str() {
        "windows" | "macos" | "ios" | "android" | "redox" => true,
        "unknown" if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.contains("wasm")) => {
            true
        }
        _ if unix => feature("WAYLAND") || feature("X11"),
        _ => false,
    };
    let kms = os == "linux" && feature("KMS");
    if !window_backend {
        println!("cargo::rustc-cfg=no_window_backend");
    }
    if !window_backend && !kms {
        println!("cargo::rustc-cfg=no_backend");
    }
}
