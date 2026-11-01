//! One MIT-SHM segment passed by fd, copied to the window by the server with `shm::PutImage`, or
//! `PutImage` over the wire when the server is remote.
//!
//! The server copies the pixels while it processes the request, so the segment is free again once a
//! following `GetInputFocus` gets its reply: a single buffer always holds the previous frame.

use std::{mem::ManuallyDrop, os::fd::OwnedFd, ptr::NonNull};

use as_raw_xcb_connection::AsRawXcbConnection as _;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use rustix::mm::{MapFlags, ProtFlags};
use x11rb::{
    connection::{Connection as _, RequestConnection as _, SequenceNumber},
    cookie::Cookie,
    protocol::{
        shm::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _, ImageOrder},
    },
    xcb_ffi::XCBConnection,
};

use crate::{Acquired, Alpha, Backend, Error, Format, Rect, Result};

struct Segment {
    id: shm::Seg,
    map: NonNull<u32>,
    bytes: usize,
    _fd: OwnedFd,
}

enum Pixels {
    Shm(Option<Segment>),
    /// Our own copy, sent in `PutImage` requests.
    Wire(Vec<u32>),
}

pub(crate) struct X11Backend {
    pixels: Pixels,
    /// The server has MIT-SHM 1.2, so a segment is tried at each size.
    shm: bool,
    /// The `GetInputFocus` sent after the last `shm::PutImage`.
    pending: Option<SequenceNumber>,
    window: xproto::Window,
    gc: xproto::Gcontext,
    depth: u8,
    size: (u32, u32),
    /// Rows of a damaged rectangle, packed for `PutImage`.
    scratch: Vec<u8>,
    conn: XCBConnection,
}

fn x11_err(call: &'static str) -> impl FnOnce(x11rb::errors::ReplyError) -> Error {
    move |e| Error::platform(call, e)
}

fn conn_err(call: &'static str) -> impl FnOnce(x11rb::errors::ConnectionError) -> Error {
    move |e| Error::platform(call, e)
}

impl X11Backend {
    pub fn new(window: RawWindowHandle, display: RawDisplayHandle, alpha: Alpha) -> Result<Self> {
        let window = match window {
            RawWindowHandle::Xcb(w) => w.window.get(),
            RawWindowHandle::Xlib(w) => w.window as u32,
            _ => return Err(Error::UnsupportedHandle),
        };
        let raw_conn = match display {
            RawDisplayHandle::Xcb(d) => d.connection.map(|c| c.as_ptr()),
            RawDisplayHandle::Xlib(d) => d.display.map(|display| {
                // SAFETY: the display pointer is a live Xlib display, kept by the window.
                let display = unsafe { tiny_xlib::Display::from_ptr(display.as_ptr()) };
                display.as_raw_xcb_connection().cast()
            }),
            _ => return Err(Error::UnsupportedHandle),
        };
        let conn = match raw_conn {
            // SAFETY: a live connection that the window owns, so we must not close it.
            Some(raw) => unsafe { XCBConnection::from_raw_xcb_connection(raw, false) }
                .map_err(|e| Error::platform("xcb_connection", e))?,
            None => {
                XCBConnection::connect(None)
                    .map_err(|e| Error::platform("xcb_connect", e))?
                    .0
            }
        };

        let geometry = conn
            .get_geometry(window)
            .map_err(conn_err("GetGeometry"))?
            .reply()
            .map_err(x11_err("GetGeometry"))?;
        let depth = geometry.depth;
        if alpha == Alpha::Premultiplied && depth != 32 {
            return Err(Error::UnsupportedAlpha);
        }
        let setup = conn.setup();
        let native = if cfg!(target_endian = "little") {
            ImageOrder::LSB_FIRST
        } else {
            ImageOrder::MSB_FIRST
        };
        let format_ok = setup
            .pixmap_formats
            .iter()
            .any(|f| f.depth == depth && f.bits_per_pixel == 32);
        let visual_id = conn
            .get_window_attributes(window)
            .map_err(conn_err("GetWindowAttributes"))?
            .reply()
            .map_err(x11_err("GetWindowAttributes"))?
            .visual;
        // Red in the high byte: the bytes are `[b, g, r, x]` in memory.
        let masks_ok = setup
            .roots
            .iter()
            .flat_map(|screen| &screen.allowed_depths)
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == visual_id)
            .is_some_and(|visual| {
                (visual.red_mask, visual.green_mask, visual.blue_mask) == (0xff_0000, 0xff00, 0xff)
            });
        if !format_ok || !masks_ok || setup.image_byte_order != native || depth < 24 {
            return Err(Error::platform(
                "X11 visual",
                format!("visual 0x{visual_id:x} of depth {depth} does not use 32 bits BGRX pixels"),
            ));
        }

        let gc = conn
            .generate_id()
            .map_err(|e| Error::platform("xcb_generate_id", e))?;
        conn.create_gc(
            gc,
            window,
            &xproto::CreateGCAux::new().graphics_exposures(0),
        )
        .map_err(conn_err("CreateGC"))?
        .check()
        .map_err(x11_err("CreateGC"))?;

        let shm = conn
            .extension_information(shm::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
            && conn
                .shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2));

        Ok(Self {
            pixels: if shm {
                Pixels::Shm(None)
            } else {
                Pixels::Wire(Vec::new())
            },
            shm,
            pending: None,
            window,
            gc,
            depth,
            size: (0, 0),
            scratch: Vec::new(),
            conn,
        })
    }

    fn create_segment(&self) -> Result<Segment> {
        let bytes = self.size.0 as usize * self.size.1 as usize * 4;
        let fd = rustix::fs::memfd_create(c"pixel_surface", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(|e| Error::platform("memfd_create", e))?;
        rustix::fs::ftruncate(&fd, bytes as u64).map_err(|e| Error::platform("ftruncate", e))?;
        // SAFETY: a fresh shared mapping of the whole file.
        let map = unsafe {
            rustix::mm::mmap(
                core::ptr::null_mut(),
                bytes,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(|e| Error::platform("mmap", e))?;
        let segment = Segment {
            id: 0,
            map: NonNull::new(map.cast()).expect("mmap never returns null"),
            bytes,
            _fd: fd,
        };
        let id = self
            .conn
            .generate_id()
            .map_err(|e| Error::platform("xcb_generate_id", e))?;
        let fd = segment
            ._fd
            .try_clone()
            .map_err(|e| Error::platform("dup", e))?;
        self.conn
            .shm_attach_fd(id, fd, false)
            .map_err(conn_err("shm::AttachFd"))?
            .check()
            .map_err(x11_err("shm::AttachFd"))?;
        Ok(Segment { id, ..segment })
    }

    fn release_segment(&mut self) {
        self.wait();
        if let Pixels::Shm(Some(segment)) = &mut self.pixels {
            let _ = self.conn.shm_detach(segment.id);
            // SAFETY: the server is done with it and no frame borrows it.
            let _ = unsafe { rustix::mm::munmap(segment.map.as_ptr().cast(), segment.bytes) };
        }
        if let Pixels::Shm(segment) = &mut self.pixels {
            *segment = None;
        }
    }

    /// Wait for the server to be done with the segment.
    fn wait(&mut self) {
        if let Some(sequence) = self.pending.take() {
            let _ = Cookie::<_, xproto::GetInputFocusReply>::new(&self.conn, sequence).reply();
        }
    }

    fn put_wire(&mut self, damage: Rect) -> Result<()> {
        let Pixels::Wire(pixels) = &self.pixels else {
            unreachable!("only called on the wire fallback")
        };
        let header = 24;
        let row_bytes = damage.width as usize * 4;
        let rows_per_request = ((self.conn.maximum_request_bytes() - header) / row_bytes).max(1);
        let stride = self.size.0 as usize;
        let mut y = damage.y;
        while y < damage.bottom() {
            let rows = (damage.bottom() - y).min(rows_per_request as u32);
            self.scratch.clear();
            for row in y..y + rows {
                let start = row as usize * stride + damage.x as usize;
                let row = &pixels[start..start + damage.width as usize];
                self.scratch
                    .extend(row.iter().flat_map(|p| p.to_ne_bytes()));
            }
            self.conn
                .put_image(
                    xproto::ImageFormat::Z_PIXMAP,
                    self.window,
                    self.gc,
                    damage.width as u16,
                    rows as u16,
                    damage.x as i16,
                    y as i16,
                    0,
                    self.depth,
                    &self.scratch,
                )
                .map_err(conn_err("PutImage"))?
                .ignore_error();
            y += rows;
        }
        Ok(())
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        self.release_segment();
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.flush();
    }
}

impl Backend for X11Backend {
    fn format(&self) -> Format {
        Format::Bgra8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.release_segment();
        self.size = (width, height);
        // A segment that failed is tried again: the failure may have been temporary.
        self.pixels = if self.shm {
            Pixels::Shm(None)
        } else {
            Pixels::Wire(vec![0; width as usize * height as usize])
        };
        Ok(())
    }

    fn acquire(&mut self, _damage: Rect) -> Result<Acquired> {
        self.wait();
        if matches!(self.pixels, Pixels::Shm(None)) {
            match self.create_segment() {
                Ok(segment) => self.pixels = Pixels::Shm(Some(segment)),
                // A remote server can't map our memory: over the wire until the next resize.
                Err(_) => {
                    self.pixels =
                        Pixels::Wire(vec![0; self.size.0 as usize * self.size.1 as usize]);
                }
            }
        }
        let ptr = match &mut self.pixels {
            Pixels::Shm(segment) => segment.as_ref().expect("created above").map.as_ptr(),
            Pixels::Wire(pixels) => pixels.as_mut_ptr(),
        };
        Ok(Acquired {
            index: 0,
            ptr,
            stride: self.size.0,
            redraw: None,
        })
    }

    fn present(&mut self, _index: u8, damage: Rect) -> Result<()> {
        if damage.is_empty() {
            return Ok(());
        }
        match &self.pixels {
            Pixels::Shm(segment) => {
                let segment = segment.as_ref().expect("acquired before present");
                let (width, height) = self.size;
                self.conn
                    .shm_put_image(
                        self.window,
                        self.gc,
                        width as u16,
                        height as u16,
                        damage.x as u16,
                        damage.y as u16,
                        damage.width as u16,
                        damage.height as u16,
                        damage.x as i16,
                        damage.y as i16,
                        self.depth,
                        xproto::ImageFormat::Z_PIXMAP.into(),
                        false,
                        segment.id,
                        0,
                    )
                    .map_err(conn_err("shm::PutImage"))?
                    .ignore_error();
                // Not dropped, which would discard the reply that `wait` reads.
                let cookie = ManuallyDrop::new(
                    self.conn
                        .get_input_focus()
                        .map_err(conn_err("GetInputFocus"))?,
                );
                self.pending = Some(cookie.sequence_number());
            }
            Pixels::Wire(_) => self.put_wire(damage)?,
        }
        self.conn.flush().map_err(conn_err("xcb_flush"))
    }
}
