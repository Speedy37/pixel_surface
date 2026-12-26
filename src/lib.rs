//! Present CPU rendered pixels to a window, with as few copies as each platform allows.
//!
//! The surface hands out its native buffers directly: the caller renders in the [`Format`] the
//! platform scans out (BGRA everywhere but Android, which is RGBA) and honors the row [`Frame::stride`],
//! so no conversion pass ever runs.
//!
//! The damage is given when the frame begins, because some platforms (Android, Windows Composition)
//! need it before the pixels are written. The surface keeps the damage history of its buffers and
//! returns in [`Frame::redraw`] the region that must be rendered so the buffer matches the new frame.
//!
//! | Platform | Modern path | Fallback |
//! |---|---|---|
//! | Wayland | `wl_shm` memfd buffers, `damage_buffer` | `damage` on `wl_surface` < 4 |
//! | X11 | MIT-SHM 1.2 fd segment, `shm::PutImage` | `PutImage` over the wire |
//! | Win32 | DIB section + `BitBlt` | — |
//! | WinRT | `CompositionDrawingSurface` with a D3D11 device | WARP device without GPU |
//! | macOS / iOS | `IOSurface` set as the `CALayer` contents | — |
//! | Android | `ASurfaceControl` + `AHardwareBuffer` (API 29) | `ANativeWindow_lock` |
//! | Linux without display server | KMS atomic flip of dumb buffers, `FB_DAMAGE_CLIPS` | legacy flip, `drmModeDirtyFB` |
//! | Web | `putImageData` of the damage, viewing the memory of the module | a copy with threads |
//! | Redox | the mapped pixels of the Orbital window | a copy while it resizes |
//!
//! ```no_run
//! # fn run(window: std::rc::Rc<winit::window::Window>) -> Result<(), pixel_surface::Error> {
//! use pixel_surface::{Alpha, Rect, Surface};
//! let mut surface = Surface::new(window, Alpha::Opaque)?;
//! surface.resize(640, 480)?;
//! let mut frame = surface.begin(Some(Rect::new(10, 10, 100, 100)))?;
//! let redraw = frame.redraw();
//! let stride = frame.stride();
//! let pixels = frame.pixels_mut();
//! for y in redraw.y..redraw.bottom() {
//!     pixels[(y * stride + redraw.x) as usize..(y * stride + redraw.right()) as usize].fill(0xff_00_00_ff);
//! }
//! frame.present()?;
//! # Ok(()) }
//! ```

#![allow(unsafe_code, reason = "This crate wraps the native windowing APIs")]
#![allow(
    clippy::missing_errors_doc,
    reason = "Every error is a failure of the platform, described by `Error`"
)]

mod damage;
#[cfg(all(
    any(feature = "wayland", feature = "x11"),
    unix,
    not(any(
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "redox"
    ))
))]
mod shm;

#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(all(feature = "kms", target_os = "linux"))]
mod kms;
#[cfg(target_os = "redox")]
mod orbital;
#[cfg(all(
    feature = "wayland",
    unix,
    not(any(
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "redox"
    ))
))]
mod wayland;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod web;
#[cfg(windows)]
mod win32;
#[cfg(windows)]
mod winrt;
#[cfg(all(
    feature = "x11",
    unix,
    not(any(
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "redox"
    ))
))]
mod x11;

use core::fmt;

pub use raw_window_handle;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use damage::DamageHistory;

/// The order of the color channels of a pixel in memory.
///
/// A pixel is a `u32`, so in a little endian register [`Format::Bgra8`] reads `0xAARRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Bytes `[b, g, r, a]`.
    Bgra8,
    /// Bytes `[r, g, b, a]`.
    Rgba8,
}

/// How the compositor reads the alpha channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alpha {
    /// The alpha channel is ignored: the window is opaque.
    Opaque,
    /// The color channels are premultiplied by the alpha channel, which blends the window over what
    /// is behind it.
    ///
    /// The window itself must be created transparent (a 32 bits visual on X11).
    Premultiplied,
}

/// A rectangle of pixels in the buffer, `x` and `y` being the top left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// `x + width`, or `u32::MAX` when it is larger.
    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// `y + height`, or `u32::MAX` when it is larger.
    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// The bounding box of both rectangles, an empty rectangle being ignored.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }

    /// The part of `self` inside `other`, possibly empty.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= x || bottom <= y {
            return Self::default();
        }
        Self::new(x, y, right - x, bottom - y)
    }
}

/// Identifies the contents of one of the buffers of a surface, until the next [`Surface::resize`].
///
/// Renderers that cache state per buffer key it by this id. A platform that copies the previous
/// frame into the buffer it hands out (`ANativeWindow_lock`) has a single id, whatever the number of
/// buffers it rotates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BufferId(pub u8);

#[derive(Debug)]
pub enum Error {
    /// The window or display handle is of a platform this crate does not support.
    UnsupportedHandle,
    /// The surface size is zero or larger than the platform allows.
    InvalidSize { width: u32, height: u32 },
    /// [`Surface::begin`] was called before a successful [`Surface::resize`].
    NotSized,
    /// The requested [`Alpha`] mode is not available for this window.
    UnsupportedAlpha,
    /// The handle could not be obtained from the window.
    Handle(raw_window_handle::HandleError),
    /// The screen was given to another process, on a switch to another virtual terminal (KMS).
    ///
    /// Present again once it is back, which sets the mode again.
    Lost,
    /// A native call failed.
    Platform { call: &'static str, message: String },
}

impl Error {
    #[cfg_attr(
        no_backend,
        expect(
            dead_code,
            reason = "Only the platform backends report native failures"
        )
    )]
    pub(crate) fn platform(call: &'static str, message: impl fmt::Display) -> Self {
        Self::Platform {
            call,
            message: message.to_string(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedHandle => f.write_str("unsupported window or display handle"),
            Self::InvalidSize { width, height } => {
                write!(f, "invalid surface size {width}x{height}")
            }
            Self::NotSized => f.write_str("the surface must be resized before the first frame"),
            Self::UnsupportedAlpha => f.write_str("the alpha mode is not supported by this window"),
            Self::Lost => f.write_str("the screen was given to another process"),
            Self::Handle(err) => write!(f, "{err}"),
            Self::Platform { call, message } => write!(f, "{call} failed: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<raw_window_handle::HandleError> for Error {
    fn from(err: raw_window_handle::HandleError) -> Self {
        Self::Handle(err)
    }
}

pub type Result<T, E = Error> = core::result::Result<T, E>;

/// A native buffer, ready to be written.
pub(crate) struct Acquired {
    /// The index of the buffer in the backend, `< MAX_BUFFERS`.
    pub index: u8,
    pub ptr: *mut u32,
    /// In pixels.
    pub stride: u32,
    pub contents: Contents,
}

/// What a buffer holds when the backend hands it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    dead_code,
    reason = "Each platform constructs some of them: `Previous` only Android, `Lost` only Redox"
)]
pub(crate) enum Contents {
    /// The frame it was last presented with, as the [`DamageHistory`] tracks.
    History,
    /// Zeros: memory allocated zero-filled, never handed out before.
    Zeroed,
    /// Unknown: the surface zero-fills it.
    Lost,
    /// The previous frame outside of this region, copied there by the platform
    /// (`ANativeWindow_lock`), which may have grown the damage to it.
    Previous(Rect),
}

/// The interface each platform implements.
pub(crate) trait Backend {
    fn format(&self) -> Format;

    /// The only size the buffers can have, on a screen without windows.
    fn native_size(&self) -> Option<(u32, u32)> {
        None
    }

    /// Drop the buffers of the previous size: the next [`Backend::acquire`] creates new ones.
    fn resize(&mut self, width: u32, height: u32) -> Result<()>;

    /// Get a buffer the compositor is done with. `damage` is the part the caller is going to change.
    fn acquire(&mut self, damage: Rect) -> Result<Acquired>;

    /// Show the acquired buffer, the pixels outside `damage` being the same as the previously shown buffer.
    fn present(&mut self, index: u8, damage: Rect) -> Result<()>;
}

/// The most buffers a backend allocates, enough for a compositor that holds two of them.
pub(crate) const MAX_BUFFERS: usize = 4;

/// A window that shows CPU rendered pixels.
///
/// `W` is kept alive as long as the surface, which holds raw pointers into it.
pub struct Surface<W> {
    backend: Box<dyn Backend>,
    history: DamageHistory,
    size: Option<(u32, u32)>,
    // Dropped after `backend`.
    _window: W,
}

impl<W: HasWindowHandle + HasDisplayHandle> Surface<W> {
    pub fn new(window: W, alpha: Alpha) -> Result<Self> {
        let backend = new_backend(&window, alpha)?;
        Ok(Self {
            backend,
            history: DamageHistory::default(),
            size: None,
            _window: window,
        })
    }
}

#[cfg(all(feature = "kms", target_os = "linux"))]
impl Surface<()> {
    /// A surface covering the first connected screen of a DRM device, `/dev/dri/card0` for example,
    /// without a display server. Its size is [`Surface::native_size`].
    ///
    /// The process must be allowed to set the mode: no display server runs on the device, and the
    /// process has the right to (root, or the device opened through logind or seatd). The screen
    /// gets back what it showed when the surface is dropped.
    pub fn from_drm(device: std::os::fd::OwnedFd) -> Result<Self> {
        Ok(Self {
            backend: Box::new(kms::KmsBackend::new(device)?),
            history: DamageHistory::default(),
            size: None,
            _window: (),
        })
    }
}

impl<W> Surface<W> {
    /// The size the buffers must have, for a screen without windows (KMS).
    pub fn native_size(&self) -> Option<(u32, u32)> {
        self.backend.native_size()
    }

    /// The pixel format of the buffers, fixed for the lifetime of the surface.
    pub fn format(&self) -> Format {
        self.backend.format()
    }

    /// Set the size of the buffers in physical pixels, a no-op if it did not change.
    ///
    /// When the platform fails to, the surface has no size anymore: [`Surface::begin`] returns
    /// [`Error::NotSized`] until a resize succeeds.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if self.size == Some((width, height)) {
            return Ok(());
        }
        if width == 0 || height == 0 || width > i16::MAX as u32 || height > i16::MAX as u32 {
            return Err(Error::InvalidSize { width, height });
        }
        // The backend may have dropped its buffers when it fails.
        self.size = None;
        self.history.reset();
        self.backend.resize(width, height)?;
        self.size = Some((width, height));
        Ok(())
    }

    /// Forget the contents of the buffers: the next frame redraws everything.
    ///
    /// Call it when the shown pixels were lost outside of this crate, like an X11 expose event.
    pub fn invalidate(&mut self) {
        self.history.reset();
    }

    /// Start a frame where `damage` (everything when `None`) changes.
    pub fn begin(&mut self, damage: Option<Rect>) -> Result<Frame<'_, W>> {
        let (width, height) = self.size.ok_or(Error::NotSized)?;
        let full = Rect::new(0, 0, width, height);
        let damage = damage.map_or(full, |damage| damage.intersect(full));
        let acquired = self.backend.acquire(damage)?;
        let age = self.history.age(acquired.index);
        let (age, redraw, zero) = match acquired.contents {
            Contents::History if age > 0 => (
                age,
                self.history.redraw(acquired.index, damage, full),
                false,
            ),
            Contents::Previous(redraw) if age > 0 => (age, redraw.intersect(full), false),
            Contents::Zeroed => (0, full, false),
            // A frame that was never presented, or lost: the promise of zeros has a cost here.
            Contents::History | Contents::Previous(_) | Contents::Lost => (0, full, true),
        };
        let mut frame = Frame {
            surface: self,
            index: acquired.index,
            ptr: acquired.ptr,
            stride: acquired.stride,
            width,
            height,
            age,
            redraw,
            written: false,
        };
        if zero {
            frame.pixels_mut().fill(0);
        }
        Ok(frame)
    }
}

/// A buffer being written, shown by [`Frame::present`].
///
/// Dropping it cancels the frame: once written, the contents of its buffer are forgotten. Before
/// Android 10, the platform shows it nonetheless.
pub struct Frame<'a, W> {
    surface: &'a mut Surface<W>,
    index: u8,
    ptr: *mut u32,
    stride: u32,
    width: u32,
    height: u32,
    age: u8,
    redraw: Rect,
    /// The pixels may differ from the frame the history has for this buffer.
    written: bool,
}

impl<W> Drop for Frame<'_, W> {
    fn drop(&mut self) {
        if self.written {
            self.surface.history.forget(self.index);
        }
    }
}

impl<W> Frame<'_, W> {
    pub fn id(&self) -> BufferId {
        BufferId(self.index)
    }

    /// How many frames old the contents of this buffer are: 1 when they are the previous frame, even
    /// if the platform copied it into another buffer.
    ///
    /// 0 when the buffer holds no frame: it is then zero-filled, padding included, and
    /// [`Frame::redraw`] is the whole surface.
    pub fn age(&self) -> u8 {
        self.age
    }

    /// The region to render: the damage, grown by what changed since this buffer was last shown.
    ///
    /// The pixels outside of it already hold the previous frame.
    pub fn redraw(&self) -> Rect {
        self.redraw
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The distance between two rows, in pixels.
    pub fn stride(&self) -> u32 {
        self.stride
    }

    pub fn format(&self) -> Format {
        self.surface.backend.format()
    }

    fn len(&self) -> usize {
        (self.height - 1) as usize * self.stride as usize + self.width as usize
    }

    pub fn pixels(&self) -> &[u32] {
        // SAFETY: the backend keeps the buffer mapped and unused by the compositor until `present`,
        // and `len` stays in the `stride * height` pixels it allocated.
        unsafe { core::slice::from_raw_parts(self.ptr, self.len()) }
    }

    pub fn pixels_mut(&mut self) -> &mut [u32] {
        self.written = true;
        // SAFETY: see `pixels`, the frame borrowing the surface mutably.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len()) }
    }

    /// Show the frame, [`Frame::redraw`] being the changed region.
    pub fn present(self) -> Result<()> {
        let redraw = self.redraw;
        self.present_damage(redraw)
    }

    /// Show the frame where only `damage` changed. It must cover every pixel that differs from the
    /// previous frame, and be inside [`Frame::redraw`] for the other buffers to be tracked correctly.
    pub fn present_damage(mut self, damage: Rect) -> Result<()> {
        let damage = damage.intersect(Rect::new(0, 0, self.width, self.height));
        if let Err(e) = self.surface.backend.present(self.index, damage) {
            // The caller rendered the frame as if it were shown: the next one redraws everything.
            self.surface.history.reset();
            return Err(e);
        }
        self.surface.history.presented(self.index, damage);
        self.written = false;
        Ok(())
    }
}

#[cfg_attr(
    no_window_backend,
    expect(
        unused_variables,
        unused_imports,
        reason = "The handles are unused on platforms without a backend"
    )
)]
fn new_backend(
    window: &(impl HasWindowHandle + HasDisplayHandle),
    alpha: Alpha,
) -> Result<Box<dyn Backend>> {
    use raw_window_handle::RawWindowHandle;
    let window_handle = window.window_handle()?.as_raw();
    let display_handle = window.display_handle()?.as_raw();
    match (window_handle, display_handle) {
        #[cfg(all(
            feature = "wayland",
            unix,
            not(any(
                target_os = "android",
                target_os = "macos",
                target_os = "ios",
                target_os = "redox"
            ))
        ))]
        (RawWindowHandle::Wayland(w), raw_window_handle::RawDisplayHandle::Wayland(d)) => {
            Ok(Box::new(wayland::WaylandBackend::new(w, d, alpha)?))
        }
        #[cfg(all(
            feature = "x11",
            unix,
            not(any(
                target_os = "android",
                target_os = "macos",
                target_os = "ios",
                target_os = "redox"
            ))
        ))]
        (RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_), _) => Ok(Box::new(
            x11::X11Backend::new(window_handle, display_handle, alpha)?,
        )),
        #[cfg(windows)]
        (RawWindowHandle::Win32(w), _) => match alpha {
            Alpha::Opaque => Ok(Box::new(win32::Win32Backend::new(w)?)),
            Alpha::Premultiplied => Ok(Box::new(winrt::CompositionBackend::for_hwnd(w)?)),
        },
        #[cfg(windows)]
        (RawWindowHandle::WinRt(w), _) => Ok(Box::new(winrt::CompositionBackend::for_core_window(
            w, alpha,
        )?)),
        #[cfg(target_os = "macos")]
        (RawWindowHandle::AppKit(w), _) => {
            Ok(Box::new(apple::AppleBackend::new(w.ns_view, alpha)?))
        }
        #[cfg(target_os = "ios")]
        (RawWindowHandle::UiKit(w), _) => Ok(Box::new(apple::AppleBackend::new(w.ui_view, alpha)?)),
        #[cfg(target_os = "android")]
        (RawWindowHandle::AndroidNdk(w), _) => Ok(Box::new(android::AndroidBackend::new(w, alpha))),
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        (
            RawWindowHandle::Web(_)
            | RawWindowHandle::WebCanvas(_)
            | RawWindowHandle::WebOffscreenCanvas(_),
            _,
        ) => Ok(Box::new(web::WebBackend::new(window_handle, alpha)?)),
        #[cfg(target_os = "redox")]
        (RawWindowHandle::Orbital(w), _) => Ok(Box::new(orbital::OrbitalBackend::new(w, alpha)?)),
        _ => Err(Error::UnsupportedHandle),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A single buffer, full of garbage when new, as native memory may be.
    struct Fake {
        pixels: Vec<u32>,
        width: u32,
        /// Resizing to this width fails, once the previous buffer is gone.
        refused_width: u32,
    }

    impl Backend for Fake {
        fn format(&self) -> Format {
            Format::Bgra8
        }

        fn resize(&mut self, width: u32, height: u32) -> Result<()> {
            self.pixels.clear();
            if width == self.refused_width {
                return Err(Error::InvalidSize { width, height });
            }
            // Padded rows, garbage in the padding too.
            self.pixels = vec![0xdead_beef; (width as usize + 3) * height as usize];
            self.width = width;
            Ok(())
        }

        fn acquire(&mut self, _damage: Rect) -> Result<Acquired> {
            Ok(Acquired {
                index: 0,
                ptr: self.pixels.as_mut_ptr(),
                stride: self.width + 3,
                contents: Contents::History,
            })
        }

        fn present(&mut self, _index: u8, _damage: Rect) -> Result<()> {
            Ok(())
        }
    }

    fn surface() -> Surface<()> {
        let mut surface = Surface {
            backend: Box::new(Fake {
                pixels: Vec::new(),
                width: 0,
                refused_width: 13,
            }),
            history: DamageHistory::default(),
            size: None,
            _window: (),
        };
        surface.resize(4, 3).unwrap();
        surface
    }

    #[test]
    fn a_new_buffer_is_zero_filled() {
        let mut surface = surface();
        let frame = surface.begin(Some(Rect::new(1, 1, 1, 1))).unwrap();
        assert_eq!(frame.age(), 0);
        assert_eq!(frame.redraw(), Rect::new(0, 0, 4, 3), "everything");
        assert!(frame.pixels().iter().all(|&p| p == 0), "padding included");
    }

    #[test]
    fn a_presented_buffer_keeps_its_frame() {
        let mut surface = surface();
        let mut frame = surface.begin(None).unwrap();
        frame.pixels_mut().fill(7);
        frame.present().unwrap();
        let frame = surface.begin(Some(Rect::new(1, 1, 1, 1))).unwrap();
        assert_eq!(frame.age(), 1);
        assert_eq!(frame.redraw(), Rect::new(1, 1, 1, 1), "only the damage");
        assert!(frame.pixels().iter().all(|&p| p == 7), "not cleared");
    }

    #[test]
    fn an_invalidated_buffer_is_zero_filled() {
        let mut surface = surface();
        let mut frame = surface.begin(None).unwrap();
        frame.pixels_mut().fill(7);
        frame.present().unwrap();
        surface.invalidate();
        let frame = surface.begin(Some(Rect::new(1, 1, 1, 1))).unwrap();
        assert_eq!(frame.age(), 0);
        assert!(frame.pixels().iter().all(|&p| p == 0));
    }

    #[test]
    fn a_failed_resize_leaves_no_buffer() {
        let mut surface = surface();
        surface.begin(None).unwrap().present().unwrap();
        assert!(surface.resize(13, 3).is_err());
        assert!(
            matches!(surface.begin(None), Err(Error::NotSized)),
            "the previous buffer is gone"
        );
        surface.resize(4, 3).unwrap();
        let frame = surface.begin(None).unwrap();
        assert_eq!(frame.age(), 0, "a new buffer, even at the previous size");
        assert_eq!(frame.pixels().len(), 7 * 2 + 4);
    }

    #[test]
    fn a_dropped_frame_is_forgotten() {
        let mut surface = surface();
        let mut frame = surface.begin(None).unwrap();
        frame.pixels_mut().fill(7);
        frame.present().unwrap();

        let mut frame = surface.begin(Some(Rect::new(0, 0, 1, 1))).unwrap();
        frame.pixels_mut()[0] = 9;
        drop(frame);

        let frame = surface.begin(Some(Rect::new(1, 1, 1, 1))).unwrap();
        assert_eq!(frame.age(), 0, "it doesn't hold a shown frame");
        assert_eq!(frame.redraw(), Rect::new(0, 0, 4, 3), "everything");
    }

    #[test]
    fn a_frame_dropped_unwritten_keeps_its_buffer() {
        let mut surface = surface();
        surface.begin(None).unwrap().present().unwrap();
        drop(surface.begin(None).unwrap());
        assert_eq!(surface.begin(None).unwrap().age(), 1);
    }

    #[test]
    fn a_rectangle_past_the_end_covers_the_rest() {
        let full = Rect::new(0, 0, 4, 3);
        let rest = Rect::new(1, 1, u32::MAX, u32::MAX);
        assert_eq!(rest.intersect(full), Rect::new(1, 1, 3, 2));
    }
}
