//! A DIB section copied to the window with `BitBlt`, only where it changed.
//!
//! Once GDI flushed it, `BitBlt` has copied the pixels into the DWM redirection surface (composed by
//! WARP without a GPU), so a single buffer always holds the previous frame.

use core::ptr::null_mut;

use raw_window_handle::Win32WindowHandle;
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
        SRCCOPY, SelectObject,
    },
};

use crate::{Acquired, Backend, Contents, Error, Format, Region, Result};

pub(crate) struct Win32Backend {
    hwnd: HWND,
    dc: HDC,
    /// The bitmap selected in `dc` at its creation.
    default_bitmap: HGDIOBJ,
    bitmap: HBITMAP,
    bits: *mut u32,
    width: u32,
    /// The bitmap is new, zero-filled, and not handed out yet.
    fresh: bool,
}

impl Win32Backend {
    pub fn new(window: Win32WindowHandle) -> Result<Self> {
        // SAFETY: a memory DC compatible with the screen.
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        if dc.is_null() {
            return Err(Error::platform(
                "CreateCompatibleDC",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(Self {
            hwnd: window.hwnd.get() as HWND,
            dc,
            default_bitmap: null_mut(),
            bitmap: null_mut(),
            bits: null_mut(),
            width: 0,
            fresh: false,
        })
    }

    fn release_bitmap(&mut self) {
        if !self.bitmap.is_null() {
            // SAFETY: the bitmap was created and selected by us, the default one restored first.
            unsafe {
                GdiFlush();
                SelectObject(self.dc, self.default_bitmap);
                DeleteObject(self.bitmap);
            }
            self.bitmap = null_mut();
            self.bits = null_mut();
        }
    }
}

impl Drop for Win32Backend {
    fn drop(&mut self) {
        self.release_bitmap();
        // SAFETY: created in `new`.
        unsafe { DeleteDC(self.dc) };
    }
}

impl Backend for Win32Backend {
    fn format(&self) -> Format {
        Format::Bgra8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.release_bitmap();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Top-down rows.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        // SAFETY: `info` describes a 32 bits top-down bitmap, `bits` receives its pixels.
        let bitmap =
            unsafe { CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if bitmap.is_null() || bits.is_null() {
            return Err(Error::platform(
                "CreateDIBSection",
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: selecting our bitmap, keeping the default one to restore.
        let previous = unsafe { SelectObject(self.dc, bitmap) };
        if self.default_bitmap.is_null() {
            self.default_bitmap = previous;
        }
        self.bitmap = bitmap;
        self.bits = bits.cast();
        self.width = width;
        self.fresh = true;
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        // GDI batches its calls: the pending `BitBlt` must read the pixels before they change.
        // SAFETY: no precondition.
        unsafe { GdiFlush() };
        Ok(Some(Acquired {
            index: 0,
            ptr: self.bits,
            stride: self.width,
            contents: if core::mem::take(&mut self.fresh) {
                Contents::Zeroed
            } else {
                Contents::History
            },
        }))
    }

    fn present(&mut self, _index: u8, damage: Region) -> Result<()> {
        if damage.is_empty() {
            return Ok(());
        }
        // SAFETY: the window outlives the surface, the DC is released right after the copy.
        unsafe {
            let window_dc = GetDC(self.hwnd);
            if window_dc.is_null() {
                return Err(Error::platform("GetDC", std::io::Error::last_os_error()));
            }
            let mut result = Ok(());
            for rect in damage {
                let ok = BitBlt(
                    window_dc,
                    rect.x as i32,
                    rect.y as i32,
                    rect.width as i32,
                    rect.height as i32,
                    self.dc,
                    rect.x as i32,
                    rect.y as i32,
                    SRCCOPY,
                );
                if ok == 0 {
                    result = Err(Error::platform("BitBlt", std::io::Error::last_os_error()));
                    break;
                }
            }
            ReleaseDC(self.hwnd, window_dc);
            result
        }
    }
}
