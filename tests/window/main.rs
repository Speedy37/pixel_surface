//! Draws in a real window, and compares what the display server shows to the expected image.
//!
//! Only runs when `PIXEL_SURFACE_WINDOW_TEST` tells on what, as it needs a display: `x11`, `wayland`
//! (Weston with its kiosk shell and `--debug`, for the screenshots), or on other platforms `native`
//! and, for a transparent window, `native-transparent`. The image is not compared on macOS.
//! `scripts/window-tests.sh` starts the servers.
//!
//! `scripts/android_window_test.py` runs the same script on Android, from `android.rs`.
//!
//! `PIXEL_SURFACE_TEST_IMAGES` is a folder where to save what was shown at each step, and what was
//! expected when it differs or can't be compared.

#![expect(clippy::print_stdout, reason = "A test without harness")]

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod capture;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod save;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod script;

fn main() {
    let Some(platform) = std::env::var_os("PIXEL_SURFACE_WINDOW_TEST") else {
        println!("window test skipped: PIXEL_SURFACE_WINDOW_TEST is not set");
        return;
    };
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        let platform = platform.to_str().expect("a platform name");
        // Windows.UI.Composition does it.
        let stretched = cfg!(windows) && platform == "native-transparent";
        let event_loop = winit::event_loop::EventLoop::new().unwrap();
        script::run(platform, event_loop, stretched);
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    panic!("no window test for {platform:?} on this system");
}
