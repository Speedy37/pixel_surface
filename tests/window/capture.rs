//! What the display server shows of the surface.

use winit::window::Window;

use crate::script::Color;

/// `None` where it can't be known.
#[cfg(not(target_os = "linux"))]
pub fn capture(_: &Window, _: u32, _: u32) -> Option<Vec<Color>> {
    None
}

#[cfg(target_os = "linux")]
pub use linux::capture;

#[cfg(target_os = "linux")]
mod linux {
    use std::process::Command;

    use pixel_surface::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

    use super::{Color, Window};

    pub fn capture(window: &Window, width: u32, height: u32) -> Option<Vec<Color>> {
        let pixels = match window.window_handle().unwrap().as_raw() {
            RawWindowHandle::Xlib(handle) => x11(handle.window as u32, width, height),
            RawWindowHandle::Xcb(handle) => x11(handle.window.get(), width, height),
            RawWindowHandle::Wayland(_) => weston(width, height),
            _ => return None,
        };
        Some(pixels)
    }

    fn x11(window: u32, width: u32, height: u32) -> Vec<Color> {
        let (conn, _) = x11rb::connect(None).unwrap();
        let image = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                window,
                0,
                0,
                width as u16,
                height as u16,
                u32::MAX,
            )
            .unwrap()
            .reply()
            .unwrap();
        // The surface only accepts windows of BGRX pixels.
        let (pixels, _) = image.data.as_chunks::<4>();
        pixels.iter().map(|&[b, g, r, _]| [r, g, b]).collect()
    }

    /// The kiosk shell centers the window in the output, on black.
    fn weston(width: u32, height: u32) -> Vec<Color> {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("screenshot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let status = Command::new("weston-screenshooter")
            .current_dir(&dir)
            .env("XDG_PICTURES_DIR", &dir)
            .status()
            .expect("needs weston-screenshooter");
        assert!(status.success(), "weston-screenshooter: {status}");
        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        let output = Command::new("python3")
            .arg("-I")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/window/png.py"))
            .arg(file.path())
            .args([width.to_string(), height.to_string()])
            .output()
            .expect("needs python3");
        std::fs::remove_dir_all(&dir).unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "png.py: {error}");
        output.stdout.as_chunks::<3>().0.to_vec()
    }
}
