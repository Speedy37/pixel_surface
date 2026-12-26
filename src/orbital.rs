//! The pixels of an Orbital window (Redox), mapped from its file and shown with `fsync`.
//!
//! The renderer writes in the window itself, which keeps the previous frame. While the window
//! hasn't taken the size of the surface yet, the frame goes in a buffer of our own, copied cropped.

use std::ptr::NonNull;

use raw_window_handle::OrbitalWindowHandle;

use crate::{Acquired, Alpha, Backend, Contents, Error, Format, Region, Result};

fn redox_err(call: &'static str) -> impl FnOnce(syscall::Error) -> Error {
    move |e| Error::platform(call, e.to_string())
}

/// The pixels of the window, mapped.
struct Mapping {
    ptr: NonNull<u32>,
    /// Page aligned.
    bytes: usize,
    width: u32,
    height: u32,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped with this size, no frame borrows it anymore.
        let _ = unsafe { syscall::funmap(self.ptr.as_ptr() as usize, self.bytes) };
    }
}

pub(crate) struct OrbitalBackend {
    fd: usize,
    mapping: Option<Mapping>,
    /// The frame, while the window has another size.
    pixels: Vec<u32>,
    size: (u32, u32),
    /// The mapping holds the previous frame.
    mapped_last: bool,
}

impl OrbitalBackend {
    pub fn new(window: OrbitalWindowHandle, alpha: Alpha) -> Result<Self> {
        if alpha != Alpha::Opaque {
            return Err(Error::UnsupportedAlpha);
        }
        Ok(Self {
            // The handle is the file descriptor of the window.
            fd: window.window.as_ptr() as usize,
            mapping: None,
            pixels: Vec::new(),
            size: (0, 0),
            mapped_last: false,
        })
    }

    /// The size of the window, from its path `orbital:flags/x/y/width/height/title`.
    fn window_size(&self) -> Result<(u32, u32)> {
        let mut buf = [0; 4096];
        let len = syscall::fpath(self.fd, &mut buf).map_err(redox_err("fpath"))?;
        let path = core::str::from_utf8(&buf[..len]).map_err(|e| Error::platform("fpath", e))?;
        let mut parts = path.split('/').skip(3);
        let mut next = || parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        Ok((next(), next()))
    }

    fn map(&self, (width, height): (u32, u32)) -> Result<Mapping> {
        let bytes = (width as usize * height as usize * 4).next_multiple_of(syscall::PAGE_SIZE);
        // SAFETY: a shared mapping of the pixels of the window, unmapped on drop.
        let address = unsafe {
            syscall::fmap(
                self.fd,
                &syscall::Map {
                    offset: 0,
                    size: bytes,
                    flags: syscall::PROT_READ | syscall::PROT_WRITE | syscall::MAP_SHARED,
                    address: 0,
                },
            )
        }
        .map_err(redox_err("fmap"))?;
        Ok(Mapping {
            ptr: NonNull::new(address as *mut u32)
                .ok_or_else(|| Error::platform("fmap", "null mapping"))?,
            bytes,
            width,
            height,
        })
    }
}

impl Backend for OrbitalBackend {
    fn format(&self) -> Format {
        // Orbital colors are `0xAARRGGBB`.
        Format::Bgra8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.size = (width, height);
        self.mapped_last = false;
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        let window = self.window_size()?;
        if window == self.size {
            if self
                .mapping
                .as_ref()
                .is_none_or(|mapping| (mapping.width, mapping.height) != window)
            {
                self.mapping = Some(self.map(window)?);
                self.mapped_last = false;
            }
            let mapping = self.mapping.as_ref().expect("mapped above");
            return Ok(Some(Acquired {
                index: 0,
                ptr: mapping.ptr.as_ptr(),
                stride: window.0,
                // A new mapping, or a frame drawn in our buffer since: the window lacks frames.
                contents: if self.mapped_last {
                    Contents::History
                } else {
                    Contents::Lost
                },
            }));
        }
        // The window isn't of the new size yet.
        self.mapping = None;
        self.mapped_last = false;
        self.pixels
            .resize(self.size.0 as usize * self.size.1 as usize, 0);
        Ok(Some(Acquired {
            index: 0,
            ptr: self.pixels.as_mut_ptr(),
            stride: self.size.0,
            contents: Contents::Lost,
        }))
    }

    fn present(&mut self, _index: u8, _damage: Region) -> Result<()> {
        if self.mapping.is_some() {
            self.mapped_last = true;
        } else {
            // Copy what fits in the window, of another size.
            let (window_width, window_height) = self.window_size()?;
            let mapping = self.map((window_width, window_height))?;
            let width = self.size.0.min(window_width) as usize;
            for y in 0..self.size.1.min(window_height) as usize {
                let src = &self.pixels[y * self.size.0 as usize..][..width];
                // SAFETY: the row `y` of the window, inside the mapping.
                let dst = unsafe {
                    core::slice::from_raw_parts_mut(
                        mapping.ptr.as_ptr().add(y * window_width as usize),
                        width,
                    )
                };
                dst.copy_from_slice(src);
            }
        }
        // The whole window: the damage Orbital can take is not sent.
        syscall::fsync(self.fd).map_err(redox_err("fsync"))?;
        Ok(())
    }
}
