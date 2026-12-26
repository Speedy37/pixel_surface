//! `IOSurface` buffers set as the contents of a `CALayer`: the window server composes them without
//! any copy. A buffer is reused once the window server is done with it (`IOSurfaceIsInUse`).
//!
//! `IOSurface` contents are documented on macOS; iOS supports them since iOS 11 without documenting
//! it, which `CAMetalLayer` would replace if that changed.

use core::ffi::c_void;
use core::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::{MainThreadMarker, msg_send, rc::Retained, runtime::AnyObject};
use objc2_core_foundation::{
    CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_quartz_core::{CALayer, CATransaction, kCAGravityTopLeft};

use crate::{Acquired, Alpha, Backend, Contents, Error, Format, MAX_BUFFERS, Region, Result};

/// `'BGRA'`
const PIXEL_FORMAT_BGRA: i32 = i32::from_be_bytes(*b"BGRA");

/// How long to wait for the window server to release a buffer.
const WAIT_FOR_RELEASE: Duration = Duration::from_millis(100);

struct Buffer {
    surface: CFRetained<IOSurfaceRef>,
    locked: bool,
    /// The frame at which it was last shown, 0 for never.
    shown_at: u64,
}

impl Buffer {
    fn unlock(&mut self) {
        if self.locked {
            // SAFETY: locked by `acquire`, the seed pointer may be null.
            unsafe {
                self.surface
                    .unlock(IOSurfaceLockOptions::empty(), core::ptr::null_mut())
            };
            self.locked = false;
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.unlock();
    }
}

pub(crate) struct AppleBackend {
    buffers: Vec<Buffer>,
    /// The buffer that is the contents of the layer.
    shown: Option<usize>,
    /// The frames shown.
    frame: u64,
    size: (u32, u32),
    layer: Retained<CALayer>,
    root: Retained<CALayer>,
}

impl AppleBackend {
    /// `view` is an `NSView` or a `UIView`.
    pub fn new(view: NonNull<c_void>, alpha: Alpha) -> Result<Self> {
        if MainThreadMarker::new().is_none() {
            return Err(Error::platform(
                "CALayer",
                "the surface must be created on the main thread",
            ));
        }
        // SAFETY: the handle is a live view, kept by the window.
        let view: &AnyObject = unsafe { view.cast().as_ref() };
        #[cfg(target_os = "macos")]
        // SAFETY: `-[NSView setWantsLayer:]` makes the view layer backed.
        let () = unsafe { msg_send![view, setWantsLayer: true] };
        // SAFETY: `-[NSView layer]` and `-[UIView layer]` return the backing layer.
        let root: Option<Retained<CALayer>> = unsafe { msg_send![view, layer] };
        let root = root.ok_or_else(|| Error::platform("CALayer", "the view has no layer"))?;

        // A sublayer, as the contents of a layer managed by the view are brittle.
        let layer = CALayer::new();
        layer.setAnchorPoint(CGPoint::new(0.0, 0.0));
        layer.setGeometryFlipped(true);
        // SAFETY: a constant string.
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });
        layer.setOpaque(alpha == Alpha::Opaque);
        root.addSublayer(&layer);
        Ok(Self {
            buffers: Vec::new(),
            shown: None,
            frame: 0,
            size: (0, 0),
            layer,
            root,
        })
    }

    fn create_buffer(&self) -> Result<Buffer> {
        let (width, height) = self.size;
        let row = IOSurfaceRef::align_property(
            // SAFETY: a constant string.
            unsafe { kIOSurfaceBytesPerRow },
            width as usize * 4,
        );
        // SAFETY: constant strings.
        let keys: [&CFString; 5] = unsafe {
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ]
        };
        let values = [
            CFNumber::new_i32(width as i32),
            CFNumber::new_i32(height as i32),
            CFNumber::new_i32(4),
            CFNumber::new_isize(row as isize),
            CFNumber::new_i32(PIXEL_FORMAT_BGRA),
        ];
        let values: Vec<&CFType> = values.iter().map(|v| v.as_ref()).collect();
        let keys: Vec<&CFType> = keys.iter().map(|k| k.as_ref()).collect();
        let properties = CFDictionary::<CFType, CFType>::from_slices(&keys, &values);
        // SAFETY: the properties describe a single plane BGRA surface.
        let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }
            .ok_or_else(|| Error::platform("IOSurfaceCreate", "returned null"))?;
        Ok(Buffer {
            surface,
            locked: false,
            shown_at: 0,
        })
    }
}

impl Drop for AppleBackend {
    fn drop(&mut self) {
        self.layer.removeFromSuperlayer();
    }
}

impl Backend for AppleBackend {
    fn format(&self) -> Format {
        Format::Bgra8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.buffers.clear();
        self.shown = None;
        self.size = (width, height);
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        let free = |buffers: &[Buffer], shown| {
            (0..buffers.len()).find(|&i| Some(i) != shown && !buffers[i].surface.is_in_use())
        };
        let index = match free(&self.buffers, self.shown) {
            Some(index) => index,
            None if self.buffers.len() < MAX_BUFFERS => {
                self.buffers.push(self.create_buffer()?);
                self.buffers.len() - 1
            }
            None => {
                // The window server holds a buffer for less than a refresh, but may keep them longer
                // when the window is hidden: then, the least recently shown is overwritten.
                let start = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_micros(500));
                    if let Some(index) = free(&self.buffers, self.shown) {
                        break index;
                    }
                    if start.elapsed() > WAIT_FOR_RELEASE {
                        break (0..self.buffers.len())
                            .filter(|&i| Some(i) != self.shown)
                            .min_by_key(|&i| self.buffers[i].shown_at)
                            .expect("MAX_BUFFERS > 1");
                    }
                }
            }
        };
        let buffer = &mut self.buffers[index];
        if !buffer.locked {
            // SAFETY: the seed pointer may be null.
            let status = unsafe {
                buffer
                    .surface
                    .lock(IOSurfaceLockOptions::empty(), core::ptr::null_mut())
            };
            if status != 0 {
                return Err(Error::platform("IOSurfaceLock", format!("status {status}")));
            }
            buffer.locked = true;
        }
        Ok(Some(Acquired {
            index: index as u8,
            ptr: buffer.surface.base_address().as_ptr().cast(),
            stride: (buffer.surface.bytes_per_row() / 4) as u32,
            // Not promised zero-filled when new.
            contents: Contents::History,
        }))
    }

    fn present(&mut self, index: u8, _damage: Region) -> Result<()> {
        let buffer = &mut self.buffers[index as usize];
        buffer.unlock();
        let contents: &AnyObject = buffer.surface.as_ref();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        // Fit the view at each frame: its bounds may change without the size in pixels, so without a
        // resize.
        self.layer.setContentsScale(self.root.contentsScale());
        self.layer
            .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), self.root.bounds().size));
        // SAFETY: an `IOSurface` is a valid layer contents.
        unsafe { self.layer.setContents(Some(contents)) };
        CATransaction::commit();
        self.frame += 1;
        buffer.shown_at = self.frame;
        self.shown = Some(index as usize);
        Ok(())
    }
}
