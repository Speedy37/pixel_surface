//! The canvas of the page, as the window of the test.

use std::{
    cell::RefCell,
    future::{Ready, poll_fn, ready},
    ptr::NonNull,
    rc::Rc,
    task::Poll,
    time::Duration,
};

pub use web_time::Instant;

use pixel_surface::raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    WebCanvasWindowHandle, WebOffscreenCanvasWindowHandle, WebWindowHandle, WindowHandle,
};
use wasm_bindgen::{JsCast as _, JsValue};
use web_sys::HtmlCanvasElement;

use crate::{script::Color, test_send};

const SIZE: (u32, u32) = (400, 300);

thread_local! {
    /// The pixels of the capture, once the computer sent them.
    pub static SHOWN: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub struct Window {
    raw: RawWindowHandle,
    /// What the handle points to.
    _canvas: Rc<JsValue>,
}

impl Window {
    pub fn new(handle: &str) -> Self {
        let document = web_sys::window().unwrap().document().unwrap();
        let canvas = document.query_selector("canvas").unwrap().unwrap();
        let canvas: HtmlCanvasElement = canvas.dyn_into().unwrap();
        let canvas: Rc<JsValue> = Rc::new(if handle == "offscreen" {
            canvas.transfer_control_to_offscreen().unwrap().into()
        } else {
            canvas.into()
        });
        let pointer = NonNull::from(&*canvas).cast();
        let raw = match handle {
            "canvas" => WebCanvasWindowHandle::new(pointer).into(),
            // The `data-raw-handle` of the canvas.
            "id" => WebWindowHandle::new(1).into(),
            "offscreen" => WebOffscreenCanvasWindowHandle::new(pointer).into(),
            _ => panic!("unknown handle {handle}"),
        };
        Self {
            raw,
            _canvas: canvas,
        }
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        // SAFETY: the canvas lives as long as the window.
        Ok(unsafe { WindowHandle::borrow_raw(self.raw) })
    }
}

impl HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::web())
    }
}

pub struct System;

impl System {
    /// The browser works between two steps.
    #[expect(clippy::unused_self, reason = "Used by the other systems")]
    pub fn pump(&mut self) {}
}

pub fn size(_: &Window) -> (u32, u32) {
    SIZE
}

/// The top left of what the page shows, on the screen of the browser.
pub async fn shown(_: &Window, width: u32, height: u32) -> Option<Vec<Color>> {
    test_send("capture", &format!("{width} {height}"), &[]);
    let pixels = poll_fn(|_| SHOWN.take().map_or(Poll::Pending, Poll::Ready)).await;
    Some(pixels.as_chunks::<3>().0.to_vec())
}

/// The capture that follows takes long enough.
pub fn pause(_: Duration) -> Ready<()> {
    ready(())
}
