//! Present CPU rendered pixels to a window, with as few copies as each platform allows.
//!
//! The surface hands out its native buffers directly: the caller renders in the [`Format`] the
//! platform reads (BGRA everywhere but Android and the web, which are RGBA) and honors the row
//! [`Frame::stride`], so no conversion pass ever runs.
//!
//! The buffer of a frame may hold an older one than the last shown. The surface keeps the damage of
//! the last frames, and [`Frame::redraw`] adds to that of the new one what the buffer missed.
//!
//! | Platform | How the frame is shown | Copied |
//! |---|---|---|
//! | X11 | MIT-SHM segment passed by fd | the damage, by the server |
//! | - without shared memory | `PutImage` over the socket | the damage, to the socket then by the server |
//! | Wayland | `wl_shm` buffers, `damage_buffer` | zero-copy |
//! | - `wl_surface` before v4 | the same buffers, but `damage` of the whole surface: the compositor is not told what changed | zero-copy |
//! | Win32 | DIB section, `BitBlt` | the damage |
//! | Win32 transparent, WinRT | `CompositionDrawingSurface`, `UpdateSubresource` of D3D11 | the damage, to a texture |
//! | - without GPU | the same, with WARP | the damage, to a texture |
//! | macOS | `IOSurface` as the contents of a `CALayer` | zero-copy |
//! | iOS | as macOS | zero-copy |
//! | Android | `ASurfaceControl` + `AHardwareBuffer` | zero-copy |
//! | - before Android 10 | `ANativeWindow_lock` | the damage, or more if the system asks |
//! | Linux without display server | KMS atomic flip of dumb buffers, `FB_DAMAGE_CLIPS`, paced at the refresh rate | zero-copy |
//! | - without atomic KMS | legacy page flip, or `drmModeDirtyFB` when the driver can't flip | zero-copy |
//! | Web | `putImageData`, viewing the wasm memory | the damage, to the canvas |
//! | - with threads | `putImageData` of a JavaScript array | the rows of the damage, then the damage |
//! | Redox | the mapped pixels of the Orbital window | zero-copy |
//! | - while the window resizes | a buffer of ours | everything |
//!
//! The lines that start with a dash are the fallbacks of the platform above. "Copied" is what moves
//! between the pixels you draw and those the compositor, or the screen, reads.
//!
//! ```no_run
//! # fn run(window: std::rc::Rc<winit::window::Window>) -> Result<(), pixel_surface::Error> {
//! use pixel_surface::{Alpha, Rect, Surface};
//! let mut surface = Surface::new(window, Alpha::Opaque)?;
//! surface.resize(640, 480)?;
//! let damage = [Rect::new(10, 10, 100, 100), Rect::new(500, 400, 20, 20)];
//! let Some(mut frame) = surface.begin()? else {
//!     return Ok(()); // Nothing to draw in for now, try again later.
//! };
//! let blue = frame.format().pack(0, 0, 0xff, 0xff);
//! for rect in frame.redraw(damage) {
//!     for row in frame.rows_mut(rect) {
//!         row.fill(blue);
//!     }
//! }
//! frame.present(damage)?;
//! # Ok(()) }
//! ```

#![allow(unsafe_code, reason = "This crate wraps the native windowing APIs")]
#![allow(
    clippy::missing_errors_doc,
    reason = "Every error is a failure of the platform, described by `Error`"
)]

mod damage;
mod region;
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
pub use region::Region;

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

impl Format {
    /// The pixel of this color, its channels premultiplied by `a` with [`Alpha::Premultiplied`].
    pub const fn pack(self, r: u8, g: u8, b: u8, a: u8) -> u32 {
        u32::from_ne_bytes(match self {
            Self::Bgra8 => [b, g, r, a],
            Self::Rgba8 => [r, g, b, a],
        })
    }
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
/// Renderers that cache state per buffer key it by this id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BufferId(u8);

impl BufferId {
    /// A small number, to index the state cached for each buffer.
    pub fn index(self) -> usize {
        self.0.into()
    }
}

/// What went wrong. After [`Error::Lost`], the surface must be created again; after any other error of
/// a frame, another one can be tried.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The window or display handle is of a platform this crate does not support.
    UnsupportedHandle,
    /// The surface size is larger than the platform allows, or not the one of the screen (KMS).
    InvalidSize { width: u32, height: u32 },
    /// [`Surface::begin`] was called before a successful [`Surface::resize`].
    NotSized,
    /// The requested [`Alpha`] mode is not available for this window.
    UnsupportedAlpha,
    /// The handle could not be obtained from the window.
    Handle(raw_window_handle::HandleError),
    /// The screen can't be used for now: it was given to another process, on a switch to another
    /// virtual terminal (KMS).
    ///
    /// Try again later: once it is back, presenting sets the mode again.
    Unavailable,
    /// The surface can't show anything anymore, its GPU device being lost (Windows Composition).
    ///
    /// Drop it, then create another one.
    Lost,
    /// A native call failed.
    Platform {
        call: &'static str,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl Error {
    #[cfg_attr(
        all(no_backend, not(test)),
        expect(
            dead_code,
            reason = "Only the platform backends report native failures"
        )
    )]
    pub(crate) fn platform(
        call: &'static str,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self::Platform {
            call,
            source: source.into(),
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
            Self::Unavailable => f.write_str("the screen is used by another process"),
            Self::Lost => f.write_str("the surface is lost and must be created again"),
            Self::Handle(err) => write!(f, "{err}"),
            Self::Platform { call, source } => write!(f, "{call} failed: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Handle(err) => Some(err),
            Self::Platform { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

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
    reason = "Each platform constructs some of them: `Lost` only Redox"
)]
pub(crate) enum Contents {
    /// The frame it was last presented with, as the [`DamageHistory`] tracks.
    History,
    /// Zeros: memory allocated zero-filled, never handed out before.
    Zeroed,
    /// Unknown: the surface zero-fills it.
    Lost,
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

    /// Get a buffer the compositor is done with, `None` when it kept them all for too long.
    fn acquire(&mut self) -> Result<Option<Acquired>>;

    /// Show the acquired buffer, the pixels outside `damage` being the same as the previously shown buffer.
    fn present(&mut self, index: u8, damage: Region) -> Result<()>;
}

/// The most buffers a backend allocates, enough for a compositor that holds two of them.
pub(crate) const MAX_BUFFERS: usize = 4;

/// A window that shows CPU rendered pixels.
///
/// `W` is kept alive as long as the surface, which holds raw pointers into it: it must keep its
/// display alive too, as the windows of winit do.
pub struct Surface<W> {
    backend: Box<dyn Backend>,
    history: DamageHistory,
    size: Option<(u32, u32)>,
    // Dropped after `backend`.
    window: W,
}

impl<W> fmt::Debug for Surface<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Surface")
            .field("format", &self.format())
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl<W: HasWindowHandle + HasDisplayHandle> Surface<W> {
    pub fn new(window: W, alpha: Alpha) -> Result<Self> {
        let backend = new_backend(&window, alpha)?;
        Ok(Self {
            backend,
            history: DamageHistory::default(),
            size: None,
            window,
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
            window: (),
        })
    }
}

impl<W> Surface<W> {
    /// The window given to [`Surface::new`].
    pub fn window(&self) -> &W {
        &self.window
    }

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
    /// It can be empty, as that of a minimized window: there is no frame to draw then.
    ///
    /// When the platform fails to, the surface has no size anymore: [`Surface::begin`] returns
    /// [`Error::NotSized`] until a resize succeeds.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if self.size == Some((width, height)) {
            return Ok(());
        }
        if width > i16::MAX as u32 || height > i16::MAX as u32 {
            return Err(Error::InvalidSize { width, height });
        }
        // The backend may have dropped its buffers when it fails.
        self.size = None;
        self.history.reset();
        if width > 0 && height > 0 {
            self.backend.resize(width, height)?;
        }
        self.size = Some((width, height));
        Ok(())
    }

    /// Forget the contents of the buffers: the next frame redraws everything.
    ///
    /// Call it when the shown pixels were lost outside of this crate, like an X11 expose event.
    pub fn invalidate(&mut self) {
        self.history.reset();
    }

    /// Start a frame: get a buffer to draw in.
    ///
    /// `None` when there is nothing to draw in for now: the surface is empty, or the compositor kept
    /// all the buffers for 100 ms, as it may for a hidden window. Skip the frame, and draw another
    /// one later: what changed is still to be shown, so belongs to its damage.
    pub fn begin(&mut self) -> Result<Option<Frame<'_, W>>> {
        let (width, height) = self.size.ok_or(Error::NotSized)?;
        if width == 0 || height == 0 {
            return Ok(None);
        }
        let Some(acquired) = self.backend.acquire()? else {
            return Ok(None);
        };
        let age = self.history.age(acquired.index);
        let (age, zero) = match acquired.contents {
            Contents::History => (age, age == 0),
            Contents::Zeroed => (0, false),
            Contents::Lost => (0, true),
        };
        let full = Rect::new(0, 0, width, height);
        let missed = if age > 0 {
            self.history.missed(acquired.index, full)
        } else {
            full.into()
        };
        let mut frame = Frame {
            surface: self,
            index: acquired.index,
            ptr: acquired.ptr,
            stride: acquired.stride,
            width,
            height,
            age,
            missed,
            written: false,
        };
        if zero {
            // A frame that was never presented, or lost: the promise of zeros has a cost here.
            frame.pixels_mut().fill(0);
        }
        Ok(Some(frame))
    }
}

/// A buffer being written, shown by [`Frame::present`].
///
/// Dropping it cancels the frame: once written, the contents of its buffer are forgotten. What
/// changed in it is still to be shown, so belongs to the damage of the next frame.
pub struct Frame<'a, W> {
    surface: &'a mut Surface<W>,
    index: u8,
    ptr: *mut u32,
    stride: u32,
    width: u32,
    height: u32,
    age: u8,
    missed: Region,
    /// The pixels may differ from the frame the history has for this buffer.
    written: bool,
}

impl<W> fmt::Debug for Frame<'_, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("id", &self.id())
            .field("age", &self.age)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("missed", &self.missed)
            .finish_non_exhaustive()
    }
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

    /// How many frames old the contents of this buffer are: 1 when they are the previous frame.
    ///
    /// 0 when the buffer holds no frame: it is then zero-filled, padding included, and
    /// [`Frame::missed`] is the whole surface.
    pub fn age(&self) -> u8 {
        self.age
    }

    /// What to draw for a frame where `damage` changes: it, and what this buffer missed.
    ///
    /// When presented, every pixel inside must match the new frame, those outside already do. A
    /// renderer that knows some of them are right, from [`Frame::id`] and [`Frame::age`], can skip
    /// them.
    pub fn redraw(&self, damage: impl Into<Region>) -> Region {
        let full = Rect::new(0, 0, self.width, self.height);
        self.missed.union(damage.into().intersect(full))
    }

    /// What changed since this buffer was last shown, everything when it holds no frame.
    pub fn missed(&self) -> Region {
        self.missed
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The distance between two rows, in pixels: see [`Frame::byte_stride`] for bytes.
    pub fn stride(&self) -> u32 {
        self.stride
    }

    /// The distance between two rows, in bytes: 4 times [`Frame::stride`].
    pub fn byte_stride(&self) -> u32 {
        self.stride * 4
    }

    pub fn format(&self) -> Format {
        self.surface.backend.format()
    }

    fn len(&self) -> usize {
        (self.height - 1) as usize * self.stride as usize + self.width as usize
    }

    /// All the pixels, `y * stride + x` being the index of one.
    ///
    /// Reading them can be slow on a screen without display server (KMS), whose memory may not be
    /// cached.
    pub fn pixels(&self) -> &[u32] {
        // SAFETY: the backend keeps the buffer mapped and unused by the compositor until `present`,
        // and `len` stays in the `stride * height` pixels it allocated.
        unsafe { core::slice::from_raw_parts(self.ptr, self.len()) }
    }

    /// The rows of `rect`, from top to bottom, without their padding. What is outside of the frame is
    /// left out.
    pub fn rows_mut(&mut self, rect: Rect) -> impl Iterator<Item = &mut [u32]> {
        let rect = rect.intersect(Rect::new(0, 0, self.width, self.height));
        let stride = self.stride as usize;
        self.pixels_mut()
            .chunks_mut(stride)
            .skip(rect.y as usize)
            .take(rect.height as usize)
            .map(move |row| &mut row[rect.x as usize..rect.right() as usize])
    }

    /// All the pixels, `y * stride + x` being the index of one: see [`Frame::pixels`].
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        self.written = true;
        // SAFETY: see `pixels`, the frame borrowing the surface mutably.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len()) }
    }

    /// The same memory as [`Frame::pixels`], in bytes: 4 for each pixel, in the order of
    /// [`Frame::format`], `y * byte_stride + x * 4` being the index of the first one.
    ///
    /// The last row ends with its last pixel, without the padding of the others.
    pub fn bytes(&self) -> &[u8] {
        let pixels = self.pixels();
        // SAFETY: the memory of the pixels, borrowed for as long, and any byte is a valid `u8`.
        unsafe { core::slice::from_raw_parts(pixels.as_ptr().cast(), size_of_val(pixels)) }
    }

    /// The same memory as [`Frame::pixels_mut`], in bytes: see [`Frame::bytes`].
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        let pixels = self.pixels_mut();
        // SAFETY: see `bytes`, and any 4 bytes are a valid `u32`.
        unsafe { core::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast(), size_of_val(pixels)) }
    }

    /// Show the frame, `damage` being what changed since the last one shown: [`Region::ALL`] when
    /// unknown.
    ///
    /// The buffer must then hold the whole new frame: [`Frame::redraw`] tells what to draw for that.
    /// A pixel that differs from the last frame outside of `damage` may not be shown, or flicker.
    ///
    /// A frame that fails to be shown makes the next one redraw everything.
    ///
    /// On Wayland, this commits the `wl_surface`. With KMS, it waits for the previous frame to be on
    /// screen.
    pub fn present(mut self, damage: impl Into<Region>) -> Result<()> {
        let full = Rect::new(0, 0, self.width, self.height);
        let damage = if self.surface.history.is_empty() {
            full.into()
        } else {
            damage.into().intersect(full)
        };
        if let Err(e) = self.surface.backend.present(self.index, damage) {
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
    use std::{cell::RefCell, rc::Rc};

    use super::*;

    /// Buffers handed out in turn, full of garbage when new, as native memory may be.
    struct Fake {
        buffers: Vec<Vec<u32>>,
        /// The buffer last handed out.
        index: usize,
        width: u32,
        /// Resizing to this width fails, once the previous buffers are gone.
        refused_width: u32,
        /// The damage last presented.
        presented: Rc<RefCell<Region>>,
    }

    impl Backend for Fake {
        fn format(&self) -> Format {
            Format::Bgra8
        }

        fn resize(&mut self, width: u32, height: u32) -> Result<()> {
            for buffer in &mut self.buffers {
                buffer.clear();
            }
            if width == self.refused_width {
                return Err(Error::InvalidSize { width, height });
            }
            // Padded rows, garbage in the padding too.
            for buffer in &mut self.buffers {
                buffer.resize((width as usize + 3) * height as usize, 0xdead_beef);
            }
            self.width = width;
            Ok(())
        }

        fn acquire(&mut self) -> Result<Option<Acquired>> {
            if self.buffers.is_empty() {
                return Ok(None);
            }
            self.index = (self.index + 1) % self.buffers.len();
            Ok(Some(Acquired {
                index: self.index as u8,
                ptr: self.buffers[self.index].as_mut_ptr(),
                stride: self.width + 3,
                contents: Contents::History,
            }))
        }

        fn present(&mut self, _index: u8, damage: Region) -> Result<()> {
            *self.presented.borrow_mut() = damage;
            Ok(())
        }
    }

    const FULL: Rect = Rect::new(0, 0, 4, 3);

    /// A surface of 4x3, and the damage it last presented.
    fn surface(buffers: usize) -> (Surface<()>, Rc<RefCell<Region>>) {
        let presented = Rc::default();
        let mut surface = Surface {
            backend: Box::new(Fake {
                buffers: vec![Vec::new(); buffers],
                index: 0,
                width: 0,
                refused_width: 13,
                presented: Rc::clone(&presented),
            }),
            history: DamageHistory::default(),
            size: None,
            window: (),
        };
        surface.resize(FULL.width, FULL.height).unwrap();
        (surface, presented)
    }

    fn begin(surface: &mut Surface<()>) -> Frame<'_, ()> {
        surface.begin().unwrap().expect("a buffer is free")
    }

    /// Fill `region` of the frame.
    fn fill(frame: &mut Frame<'_, ()>, region: Region, color: u32) {
        for rect in region {
            for row in frame.rows_mut(rect) {
                row.fill(color);
            }
        }
    }

    #[test]
    fn bytes_are_the_pixels() {
        let (mut surface, _) = surface(1);
        let mut frame = surface.begin().unwrap().unwrap();
        assert_eq!(frame.byte_stride(), frame.stride() * 4);
        // The last row has no padding.
        assert_eq!(frame.bytes().len(), (2 * 7 + 4) * 4);
        let (x, y) = (3, 2);
        let i = y * frame.byte_stride() as usize + x * 4;
        frame.bytes_mut()[i..i + 4].copy_from_slice(&[3, 2, 1, 4]);
        let pixel = frame.pixels()[y * frame.stride() as usize + x];
        assert_eq!(pixel, frame.format().pack(1, 2, 3, 4));
        assert_eq!(frame.bytes()[i..], [3, 2, 1, 4]);
    }

    #[test]
    fn a_new_buffer_is_zero_filled() {
        let (mut surface, _) = surface(1);
        let frame = begin(&mut surface);
        assert_eq!(frame.age(), 0);
        assert_eq!(frame.missed().rects(), [FULL], "everything");
        assert!(frame.pixels().iter().all(|&p| p == 0), "padding included");
    }

    #[test]
    fn a_presented_buffer_keeps_its_frame() {
        let (mut surface, _) = surface(1);
        let mut frame = begin(&mut surface);
        frame.pixels_mut().fill(7);
        frame.present(Region::ALL).unwrap();
        let frame = begin(&mut surface);
        assert_eq!(frame.age(), 1);
        let damage = Rect::new(1, 1, 1, 1);
        assert_eq!(frame.redraw(damage).rects(), [damage], "only the damage");
        assert!(frame.pixels().iter().all(|&p| p == 7), "not cleared");
    }

    #[test]
    fn an_invalidated_buffer_is_zero_filled() {
        let (mut surface, _) = surface(1);
        let mut frame = begin(&mut surface);
        frame.pixels_mut().fill(7);
        frame.present(Region::ALL).unwrap();
        surface.invalidate();
        let frame = begin(&mut surface);
        assert_eq!(frame.age(), 0);
        assert!(frame.pixels().iter().all(|&p| p == 0));
    }

    /// Drawing only what is asked, each buffer holds the whole frame, and small changes stay small.
    #[test]
    fn every_buffer_catches_up() {
        for buffers in 1..=MAX_BUFFERS {
            let (mut surface, presented) = surface(buffers);
            let mut expected = [0; 12];
            for n in 0..40 {
                let damage = Rect::new(n % 4, n % 3, 1, 1);
                expected[(damage.y * 4 + damage.x) as usize] = n + 1;

                let mut frame = begin(&mut surface);
                let redraw = frame.redraw(damage);
                for (i, &color) in expected.iter().enumerate() {
                    let pixel = Rect::new(i as u32 % 4, i as u32 / 4, 1, 1);
                    fill(&mut frame, redraw.intersect(pixel), color);
                }
                let shown: Vec<u32> = (0..3)
                    .flat_map(|y| &frame.pixels()[y * 7..y * 7 + 4])
                    .copied()
                    .collect();
                assert_eq!(shown, expected, "frame {n} of {buffers} buffers");
                if n as usize >= MAX_BUFFERS {
                    assert_eq!(frame.age() as usize, buffers);
                }
                frame.present(damage).unwrap();
                let first = if n == 0 { FULL } else { damage };
                assert_eq!(presented.borrow().rects(), [first]);
            }
        }
    }

    /// Two buffers, one pixel each frame: the redraw doesn't grow frame after frame.
    #[test]
    fn the_redraw_region_stays_small() {
        let (mut surface, _) = surface(2);
        for _ in 0..2 {
            begin(&mut surface).present(Region::ALL).unwrap();
        }
        for x in [0, 2, 0, 2] {
            let frame = begin(&mut surface);
            frame.present(Rect::new(x, 0, 1, 1)).unwrap();
        }
        let frame = begin(&mut surface);
        assert_eq!(
            frame.redraw(Rect::new(0, 2, 1, 1)).rects(),
            [Rect::new(2, 0, 1, 1), Rect::new(0, 2, 1, 1)],
            "the previous frame and this one"
        );
    }

    #[test]
    fn a_failed_resize_leaves_no_buffer() {
        let (mut surface, _) = surface(1);
        begin(&mut surface).present(Region::ALL).unwrap();
        assert!(surface.resize(13, 3).is_err());
        assert!(
            matches!(surface.begin(), Err(Error::NotSized)),
            "the previous buffer is gone"
        );
        surface.resize(4, 3).unwrap();
        let frame = begin(&mut surface);
        assert_eq!(frame.age(), 0, "a new buffer, even at the previous size");
        assert_eq!(frame.pixels().len(), 7 * 2 + 4);
    }

    #[test]
    fn a_dropped_frame_is_forgotten() {
        let (mut surface, _) = surface(1);
        let mut frame = begin(&mut surface);
        frame.pixels_mut().fill(7);
        frame.present(Region::ALL).unwrap();

        let mut frame = begin(&mut surface);
        frame.pixels_mut()[0] = 9;
        drop(frame);

        let frame = begin(&mut surface);
        assert_eq!(frame.age(), 0, "it doesn't hold a shown frame");
        assert_eq!(frame.missed().rects(), [FULL], "everything");
    }

    #[test]
    fn a_frame_dropped_unwritten_keeps_its_buffer() {
        let (mut surface, _) = surface(1);
        begin(&mut surface).present(Region::ALL).unwrap();
        drop(begin(&mut surface));
        assert_eq!(begin(&mut surface).age(), 1);
    }

    #[test]
    fn a_rectangle_past_the_end_covers_the_rest() {
        let rest = Rect::new(1, 1, u32::MAX, u32::MAX);
        assert_eq!(rest.intersect(FULL), Rect::new(1, 1, 3, 2));
    }

    #[test]
    fn an_empty_surface_has_no_frame() {
        let (mut surface, _) = surface(1);
        begin(&mut surface).present(Region::ALL).unwrap();
        for (width, height) in [(0, 0), (4, 0), (0, 3)] {
            surface.resize(width, height).unwrap();
            assert!(surface.begin().unwrap().is_none(), "{width}x{height}");
        }
        surface.resize(4, 3).unwrap();
        assert_eq!(begin(&mut surface).missed().rects(), [FULL]);
    }

    #[test]
    fn no_frame_without_a_free_buffer() {
        let (mut surface, _) = surface(0);
        assert!(surface.begin().unwrap().is_none());
    }

    #[test]
    fn a_platform_error_keeps_its_source() {
        use std::{error::Error as _, io};

        let error = Error::platform("open", io::Error::from(io::ErrorKind::NotFound));
        let source = error.source().and_then(|e| e.downcast_ref::<io::Error>());
        assert_eq!(source.unwrap().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn rows_are_those_of_the_rectangle() {
        let (mut surface, _) = surface(1);
        let mut frame = begin(&mut surface);
        for (y, row) in (1..).zip(frame.rows_mut(Rect::new(2, 1, 9, 9))) {
            assert_eq!(row.len(), 2, "clipped, without padding");
            row.fill(y);
        }
        let mut expected = [0; 7 * 2 + 4];
        expected[7 + 2..7 + 4].fill(1);
        expected[14 + 2..14 + 4].fill(2);
        assert_eq!(frame.pixels(), expected);
        for outside in [
            Rect::new(4, 0, 1, 1),
            Rect::new(0, 3, 1, 1),
            Rect::default(),
        ] {
            assert_eq!(frame.rows_mut(outside).count(), 0, "{outside:?}");
        }
    }

    #[test]
    fn colors_are_packed_in_memory_order() {
        let bytes = |format: Format| format.pack(1, 2, 3, 4).to_ne_bytes();
        assert_eq!(bytes(Format::Bgra8), [3, 2, 1, 4]);
        assert_eq!(bytes(Format::Rgba8), [1, 2, 3, 4]);
    }
}
