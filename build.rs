//! Sets `no_backend` when the target has no backend: a Unix other than Apple's and Android without the
//! `wayland` and `x11` features, or a platform without any.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(no_backend)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let unix =
        std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "unix"));
    let has_backend = match os.as_str() {
        "windows" | "macos" | "ios" | "android" => true,
        _ if unix => {
            std::env::var_os("CARGO_FEATURE_WAYLAND").is_some()
                || std::env::var_os("CARGO_FEATURE_X11").is_some()
        }
        _ => false,
    };
    if !has_backend {
        println!("cargo::rustc-cfg=no_backend");
    }
}
