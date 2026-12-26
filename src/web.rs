//! A canvas updated with `putImageData`, only where the frame changed.
//!
//! The pixels are RGBA, the order of `ImageData`: no conversion runs. The `ImageData` is a view of
//! the damaged rows in the memory of the module, and `putImageData` copies its damaged columns to
//! the canvas, the only copy. With threads (`atomics`), the memory is a `SharedArrayBuffer` an
//! `ImageData` can't view: the damaged rows are copied to a JavaScript array first.

use raw_window_handle::RawWindowHandle;
use wasm_bindgen::{JsCast as _, JsValue};
use web_sys::{
    CanvasRenderingContext2d, HtmlCanvasElement, ImageData, OffscreenCanvas,
    OffscreenCanvasRenderingContext2d,
};

use crate::{Acquired, Alpha, Backend, Contents, Error, Format, Rect, Region, Result};

fn js_err(call: &'static str) -> impl FnOnce(JsValue) -> Error {
    move |e| Error::platform(call, format!("{e:?}"))
}

enum Canvas {
    Element {
        canvas: HtmlCanvasElement,
        context: CanvasRenderingContext2d,
    },
    Offscreen {
        canvas: OffscreenCanvas,
        context: OffscreenCanvasRenderingContext2d,
    },
}

/// The options of the 2D context: opaque, which lets the browser skip blending the canvas.
fn context_options() -> JsValue {
    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&options, &"alpha".into(), &false.into());
    options.into()
}

/// The context created with the canvas, or `null` when another kind of context already exists.
fn context<T: wasm_bindgen::JsCast>(context: Result<Option<js_sys::Object>, JsValue>) -> Result<T> {
    context
        .map_err(js_err("getContext"))?
        .ok_or_else(|| Error::platform("getContext", "the canvas already has another context"))?
        .dyn_into()
        .map_err(|context| {
            Error::platform("getContext", format!("{context:?} is not a 2D context"))
        })
}

pub(crate) struct WebBackend {
    canvas: Canvas,
    pixels: Vec<u32>,
    width: u32,
    /// The pixels are new, zero-filled, and not handed out yet.
    fresh: bool,
}

impl WebBackend {
    pub fn new(window: RawWindowHandle, alpha: Alpha) -> Result<Self> {
        // `putImageData` takes straight alpha.
        if alpha != Alpha::Opaque {
            return Err(Error::UnsupportedAlpha);
        }
        let canvas = match window {
            RawWindowHandle::Web(handle) => {
                let document = web_sys::window()
                    .and_then(|window| window.document())
                    .ok_or_else(|| Error::platform("document", "no document in this runtime"))?;
                let canvas: HtmlCanvasElement = document
                    .query_selector(&format!("canvas[data-raw-handle=\"{}\"]", handle.id))
                    .map_err(js_err("querySelector"))?
                    .ok_or_else(|| Error::platform("querySelector", "no canvas has this id"))?
                    .unchecked_into();
                Self::element(canvas)?
            }
            RawWindowHandle::WebCanvas(handle) => {
                // SAFETY: the handle points to a `JsValue` of the canvas, kept by the window.
                let value: &JsValue = unsafe { handle.obj.cast().as_ref() };
                Self::element(value.clone().unchecked_into())?
            }
            RawWindowHandle::WebOffscreenCanvas(handle) => {
                // SAFETY: the handle points to a `JsValue` of the canvas, kept by the window.
                let value: &JsValue = unsafe { handle.obj.cast().as_ref() };
                let canvas: OffscreenCanvas = value.clone().unchecked_into();
                let context =
                    context(canvas.get_context_with_context_options("2d", &context_options()))?;
                Canvas::Offscreen { canvas, context }
            }
            _ => return Err(Error::UnsupportedHandle),
        };
        Ok(Self {
            canvas,
            pixels: Vec::new(),
            width: 0,
            fresh: false,
        })
    }

    fn element(canvas: HtmlCanvasElement) -> Result<Canvas> {
        let context = context(canvas.get_context_with_context_options("2d", &context_options()))?;
        Ok(Canvas::Element { canvas, context })
    }

    /// The rows `y..y + height`, as an `ImageData` as wide as the buffer.
    fn rows(&self, y: u32, height: u32) -> Result<ImageData> {
        let start = (y * self.width) as usize;
        let rows = &self.pixels[start..start + (height * self.width) as usize];
        // SAFETY: `u32` to bytes, the same memory.
        let bytes =
            unsafe { core::slice::from_raw_parts(rows.as_ptr().cast::<u8>(), rows.len() * 4) };

        #[cfg(not(target_feature = "atomics"))]
        let image = ImageData::new_with_u8_clamped_array(wasm_bindgen::Clamped(bytes), self.width);

        #[cfg(target_feature = "atomics")]
        let image = {
            let array = js_sys::Uint8ClampedArray::new_with_length(bytes.len() as u32);
            array.copy_from(bytes);
            ImageData::new_with_js_u8_clamped_array(&array, self.width)
        };

        image.map_err(js_err("ImageData"))
    }

    /// Copy a rectangle of the pixels to the canvas.
    fn put(&self, rect: Rect) -> Result<()> {
        let image = self.rows(rect.y, rect.height)?;
        let (x, y) = (f64::from(rect.x), f64::from(rect.y));
        let (width, height) = (f64::from(rect.width), f64::from(rect.height));
        // The image starts at column 0 of row `rect.y`: only its damaged columns are put.
        match &self.canvas {
            Canvas::Element { context, .. } => context
                .put_image_data_with_dirty_x_and_dirty_y_and_dirty_width_and_dirty_height(
                    &image, 0.0, y, x, 0.0, width, height,
                ),
            Canvas::Offscreen { context, .. } => context
                .put_image_data_with_dirty_x_and_dirty_y_and_dirty_width_and_dirty_height(
                    &image, 0.0, y, x, 0.0, width, height,
                ),
        }
        .map_err(js_err("putImageData"))
    }
}

impl Backend for WebBackend {
    fn format(&self) -> Format {
        Format::Rgba8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        // Setting the size of a canvas clears it.
        match &self.canvas {
            Canvas::Element { canvas, .. } => {
                canvas.set_width(width);
                canvas.set_height(height);
            }
            Canvas::Offscreen { canvas, .. } => {
                canvas.set_width(width);
                canvas.set_height(height);
            }
        }
        self.pixels = vec![0; width as usize * height as usize];
        self.width = width;
        self.fresh = true;
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        Ok(Some(Acquired {
            index: 0,
            ptr: self.pixels.as_mut_ptr(),
            stride: self.width,
            contents: if core::mem::take(&mut self.fresh) {
                Contents::Zeroed
            } else {
                Contents::History
            },
        }))
    }

    fn present(&mut self, _index: u8, damage: Region) -> Result<()> {
        for rect in damage {
            self.put(rect)?;
        }
        Ok(())
    }
}
