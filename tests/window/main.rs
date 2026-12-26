//! Draws in a real window, and compares what the display server shows to the expected image.
//!
//! Only runs when `PIXEL_SURFACE_WINDOW_TEST` tells on what, as it needs a display: `x11`, `wayland`
//! (Weston with its kiosk shell and `--debug`, for the screenshots), or on other platforms `native`
//! and, for a transparent window, `native-transparent`. On macOS, the image is only compared in CI.
//! `scripts/window-tests.sh` starts the servers.
//!
//! `scripts/android_window_test.py` runs the same script on Android, from `android.rs`,
//! `scripts/ios_window_test.py` in the iOS simulator, from `ios.rs`, and `scripts/web_window_test.py`
//! in browsers, from `tests/web`.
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
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod system;

fn main() {
    let Some(platform) = std::env::var_os("PIXEL_SURFACE_WINDOW_TEST") else {
        println!("window test skipped: PIXEL_SURFACE_WINDOW_TEST is not set");
        return;
    };
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            // On the page of the run, where the log needs an account.
            std::panic::set_hook(Box::new(|info| {
                println!("::error::{}", info.to_string().replace('\n', "%0A"));
            }));
        }
        let platform = platform.to_str().expect("a platform name");
        let event_loop = winit::event_loop::EventLoop::new().unwrap();
        system::run(platform, event_loop, false);
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    panic!("no window test for {platform:?} on this system");
}
