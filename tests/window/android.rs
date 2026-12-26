//! The window test as an app: `scripts/android_window_test.py` builds it, runs it on a device, and
//! sends it the captures of the screen it asks for.

#![cfg_attr(
    target_os = "android",
    expect(clippy::print_stdout, reason = "android-activity sends it to the log")
)]

#[cfg(target_os = "android")]
mod capture;
#[cfg(target_os = "android")]
mod save;
#[cfg(target_os = "android")]
mod script;
#[cfg(target_os = "android")]
mod system;

#[cfg(target_os = "android")]
mod app {
    use winit::{
        event_loop::EventLoop,
        platform::android::{EventLoopBuilderExtAndroid as _, activity::AndroidApp},
    };

    use crate::{capture::host, system};

    #[expect(unsafe_code, reason = "The entry point called by android-activity")]
    #[unsafe(no_mangle)]
    extern "Rust" fn android_main(app: AndroidApp) {
        let [api_level, transparent] = host::connect();
        let log = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log(info);
            host::send("failed", &[]);
        }));
        let event_loop = EventLoop::builder().with_android_app(app).build().unwrap();
        let platform = if transparent == 0 {
            "native"
        } else {
            "native-transparent"
        };
        // Before API 29, the buffers of the window itself are used.
        system::run(platform, event_loop, api_level < 29);
        host::send("passed", &[]);
    }
}
