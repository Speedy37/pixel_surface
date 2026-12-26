//! A gradient drawn as bytes, `&mut [u8]`, for the libraries that don't take `u32` pixels:
//! `cargo run --example bytes`.

use std::rc::Rc;

use pixel_surface::{Alpha, Format, Region, Surface};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    window::{Window, WindowId},
};

/// Draws in bytes, 4 for each pixel, a row starting every `stride` bytes.
///
/// The last row ends with its last pixel, without the padding of the others.
fn draw(bytes: &mut [u8], width: usize, height: usize, stride: usize, format: Format) {
    for (y, row) in bytes.chunks_mut(stride).enumerate() {
        // Without the padding.
        let (pixels, _) = row[..width * 4].as_chunks_mut::<4>();
        for (x, pixel) in pixels.iter_mut().enumerate() {
            let (r, g) = ((x * 255 / width) as u8, (y * 255 / height) as u8);
            // In the order of the memory, the same on any CPU.
            *pixel = match format {
                Format::Bgra8 => [128, g, r, 255],
                Format::Rgba8 => [r, g, 128, 255],
            };
        }
    }
}

#[derive(Default)]
struct App {
    state: Option<(Rc<Window>, Surface<Rc<Window>>)>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = Window::default_attributes().with_title("pixel_surface bytes");
        let window = Rc::new(event_loop.create_window(attributes).unwrap());
        let surface = Surface::new(window.clone(), Alpha::Opaque).unwrap();
        self.state = Some((window, surface));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some((window, surface)) = &mut self.state else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => window.request_redraw(),
            WindowEvent::RedrawRequested => {
                // It can come before the first `Resized`.
                let size = window.inner_size();
                surface.resize(size.width, size.height).unwrap();
                let Some(mut frame) = surface.begin().unwrap() else {
                    // Without a size, the next resize starts again.
                    if size.width > 0 && size.height > 0 {
                        window.request_redraw();
                    }
                    return;
                };
                let (width, height) = (frame.width() as usize, frame.height() as usize);
                let (stride, format) = (frame.stride() as usize * 4, frame.format());
                // The same memory, not a copy. The rows of `rows_mut` can be cast too, to only draw
                // what changes.
                let bytes: &mut [u8] = bytemuck::cast_slice_mut(frame.pixels_mut());
                draw(bytes, width, height, stride, format);
                frame.present(Region::ALL).unwrap();
            }
            _ => {}
        }
    }
}

fn main() {
    let event_loop = EventLoop::new().unwrap();
    event_loop.run_app(&mut App::default()).unwrap();
}
