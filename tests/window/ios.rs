//! The window test as an app: `scripts/ios_window_test.py` builds it, runs it in the iOS simulator,
//! and sends it the captures of the screen it asks for.

#[cfg(target_os = "ios")]
macro_rules! println {
    ($($arguments:tt)*) => {
        crate::capture::host::log(&format!($($arguments)*))
    };
}

#[cfg(target_os = "ios")]
mod capture;
#[cfg(target_os = "ios")]
mod save;
#[cfg(target_os = "ios")]
mod script;
#[cfg(target_os = "ios")]
#[path = "ios_system.rs"]
mod system;

fn main() {
    #[cfg(target_os = "ios")]
    {
        let transparent = capture::host::connect();
        std::panic::set_hook(Box::new(|info| {
            capture::host::log(&info.to_string());
            capture::host::send("failed", &[]);
        }));
        system::run(transparent);
    }
}
