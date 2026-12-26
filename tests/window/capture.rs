//! What the display server shows of the surface.

use winit::window::Window;

use crate::script::Color;

/// `None` where it can't be known: elsewhere than in CI, the profile of the screen may change the
/// colors, and the system may refuse to capture it.
#[cfg(target_os = "macos")]
pub fn capture(window: &Window, width: u32, height: u32) -> Option<Vec<Color>> {
    std::env::var_os("GITHUB_ACTIONS")?;
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("screenshot-{}.png", std::process::id()));
    screenshot(window, width, height, &path);
    let pixels = png(&path, width, height);
    std::fs::remove_file(&path).unwrap();
    Some(pixels)
}

/// Save the part of the screen where the surface is, at the top left of the window.
#[cfg(target_os = "macos")]
pub fn screenshot(window: &Window, width: u32, height: u32, path: &std::path::Path) {
    let scale = window.scale_factor();
    let position = window.inner_position().unwrap().to_logical::<i32>(scale);
    let size = winit::dpi::PhysicalSize::new(width, height).to_logical::<f64>(scale);
    let status = std::process::Command::new("screencapture")
        .arg("-x")
        .arg(format!(
            "-R{},{},{},{}",
            position.x,
            position.y,
            size.width.ceil(),
            size.height.ceil()
        ))
        .arg(path)
        .status()
        .expect("needs screencapture");
    assert!(status.success(), "screencapture: {status}");
}

/// The pixels of the centre of a PNG file.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn png(path: &std::path::Path, width: u32, height: u32) -> Vec<Color> {
    let output = std::process::Command::new("python3")
        .arg("-I")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/window/png.py"))
        .arg(path)
        .args([width.to_string(), height.to_string()])
        .output()
        .expect("needs python3");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "png.py: {error}");
    output.stdout.as_chunks::<3>().0.to_vec()
}

#[cfg(target_os = "linux")]
pub use linux::capture;
#[cfg(windows)]
pub use win32::capture;

/// The computer captures the screen, that the window covers.
#[cfg(any(target_os = "android", target_os = "ios"))]
#[expect(clippy::unnecessary_wraps, reason = "Not known on other systems")]
pub fn capture(_: &Window, width: u32, height: u32) -> Option<Vec<Color>> {
    host::send(&format!("capture {width} {height}"), &[]);
    let mut pixels = vec![0; width as usize * height as usize * 3];
    host::receive(&mut pixels);
    Some(pixels.as_chunks::<3>().0.to_vec())
}

/// The computer that runs the test, connected by `adb forward`, or the same one for the simulator
/// of iOS.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub mod host {
    use std::{
        io::{Read as _, Write as _},
        sync::OnceLock,
    };

    #[cfg(target_os = "ios")]
    use std::net::TcpStream as Stream;
    #[cfg(target_os = "android")]
    use std::os::unix::net::UnixStream as Stream;

    static HOST: OnceLock<Stream> = OnceLock::new();

    /// Wait for the computer, which sends the API level, and 1 for a transparent window.
    #[cfg(target_os = "android")]
    pub fn connect() -> [u8; 2] {
        use std::os::{
            android::net::SocketAddrExt as _,
            unix::net::{SocketAddr, UnixListener},
        };

        let address = SocketAddr::from_abstract_name("pixel_surface_test").unwrap();
        let (stream, _) = UnixListener::bind_addr(&address).unwrap().accept().unwrap();
        HOST.set(stream).unwrap();
        send("connected", &[]);
        let mut options = [0; 2];
        receive(&mut options);
        options
    }

    /// Connect to the script that started the app, and tell whether the window is transparent.
    #[cfg(target_os = "ios")]
    pub fn connect() -> bool {
        let option = |name| std::env::var(name).expect("started by scripts/ios_window_test.py");
        let port = option("PIXEL_SURFACE_TEST_PORT").parse::<u16>().unwrap();
        HOST.set(Stream::connect(("127.0.0.1", port)).unwrap())
            .unwrap();
        option("PIXEL_SURFACE_TEST_TRANSPARENT") == "1"
    }

    #[cfg(target_os = "ios")]
    pub fn log(text: &str) {
        for line in text.lines() {
            send(&format!("log {line}"), &[]);
        }
    }

    pub fn send(line: &str, data: &[u8]) {
        let mut stream = HOST.get().unwrap();
        stream.write_all(format!("{line}\n").as_bytes()).unwrap();
        stream.write_all(data).unwrap();
    }

    pub fn receive(data: &mut [u8]) {
        HOST.get().unwrap().read_exact(data).unwrap();
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::Command;

    use pixel_surface::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

    use super::{Color, Window, png};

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
        let pixels = png(&file.path(), width, height);
        std::fs::remove_dir_all(&dir).unwrap();
        pixels
    }
}

#[cfg(windows)]
#[expect(unsafe_code, reason = "GDI")]
mod win32 {
    use std::ptr::null_mut;

    use pixel_surface::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::{
        Foundation::{HWND, POINT},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, ClientToScreen, CreateCompatibleBitmap,
            CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits,
            ReleaseDC, SRCCOPY, SelectObject,
        },
    };

    use super::{Color, Window};

    /// Read from the screen, so composed by DWM: the DC of the window lacks what
    /// `Windows.UI.Composition` shows.
    pub fn capture(window: &Window, width: u32, height: u32) -> Option<Vec<Color>> {
        let RawWindowHandle::Win32(handle) = window.window_handle().unwrap().as_raw() else {
            return None;
        };
        let (w, h) = (width as i32, height as i32);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top row first
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![[0_u8; 4]; width as usize * height as usize];
        // SAFETY: the window lives, `pixels` holds `height` rows of `width` 32 bits pixels, and the
        // bitmap is no longer selected when read.
        let (copied, rows) = unsafe {
            let mut origin = POINT { x: 0, y: 0 };
            let found = ClientToScreen(handle.hwnd.get() as HWND, &mut origin);
            assert_ne!(found, 0, "ClientToScreen");
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, w, h);
            let default_bitmap = SelectObject(dc, bitmap);
            let copied = BitBlt(dc, 0, 0, w, h, screen, origin.x, origin.y, SRCCOPY);
            SelectObject(dc, default_bitmap);
            let rows = GetDIBits(
                dc,
                bitmap,
                0,
                height,
                pixels.as_mut_ptr().cast(),
                &mut info.clone(),
                DIB_RGB_COLORS,
            );
            DeleteObject(bitmap);
            DeleteDC(dc);
            ReleaseDC(null_mut(), screen);
            (copied, rows)
        };
        assert_ne!(copied, 0, "BitBlt from the screen");
        assert_eq!(rows, h, "GetDIBits");
        Some(pixels.iter().map(|&[b, g, r, _]| [r, g, b]).collect())
    }
}
