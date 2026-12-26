//! A square bouncing over a gradient, redrawing only where it moved.
//!
//! `cargo run -p pixel_surface --example bouncing -- [frames]` exits after `frames` frames when given.

#![expect(clippy::print_stdout, reason = "An example")]

use std::{rc::Rc, time::Instant};

use pixel_surface::{Alpha, Rect, Region, Surface};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    window::{Window, WindowId},
};

const SQUARE: u32 = 64;

struct App {
    state: Option<(Rc<Window>, Surface<Rc<Window>>)>,
    position: (f32, f32),
    velocity: (f32, f32),
    previous: Option<Rect>,
    frames: u32,
    max_frames: Option<u32>,
    start: Instant,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window = Rc::new(
            event_loop
                .create_window(Window::default_attributes().with_title("pixel_surface"))
                .unwrap(),
        );
        let mut surface = Surface::new(window.clone(), Alpha::Opaque).unwrap();
        // A redraw can come before the first `Resized`.
        let size = window.inner_size();
        surface.resize(size.width, size.height).unwrap();
        self.state = Some((window, surface));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some((window, surface)) = &mut self.state else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                surface.resize(size.width, size.height).unwrap();
                self.previous = None;
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let size = window.inner_size();
                let (width, height) = (size.width.max(1) as f32, size.height.max(1) as f32);
                let (x, y) = &mut self.position;
                let (vx, vy) = &mut self.velocity;
                *x += *vx;
                *y += *vy;
                if *x < 0.0 || *x + SQUARE as f32 > width {
                    *vx = -*vx;
                    *x = x.clamp(0.0, (width - SQUARE as f32).max(0.0));
                }
                if *y < 0.0 || *y + SQUARE as f32 > height {
                    *vy = -*vy;
                    *y = y.clamp(0.0, (height - SQUARE as f32).max(0.0));
                }
                let square = Rect::new(*x as u32, *y as u32, SQUARE, SQUARE);
                let damage = self
                    .previous
                    .map_or(Region::ALL, |previous| Region::from([previous, square]));

                let Some(mut frame) = surface.begin().unwrap() else {
                    // Without a size, the next resize starts again.
                    if size.width > 0 && size.height > 0 {
                        window.request_redraw();
                    }
                    return;
                };
                let format = frame.format();
                let redraw = frame.redraw(damage);
                let stride = frame.stride();
                if self.frames < 5 {
                    println!(
                        "frame {}: buffer {:?} age {} redraw {redraw:?} stride {stride}",
                        self.frames,
                        frame.id(),
                        frame.age()
                    );
                }
                let frame_width = frame.width();
                let frame_height = frame.height();
                for rect in redraw {
                    for (py, row) in (rect.y..).zip(frame.rows_mut(rect)) {
                        for (px, pixel) in (rect.x..).zip(row) {
                            *pixel = if square.intersect(Rect::new(px, py, 1, 1)).is_empty() {
                                let r = (px * 255 / frame_width) as u8;
                                let g = (py * 255 / frame_height) as u8;
                                format.pack(r, g, 128, 255)
                            } else {
                                format.pack(255, 255, 255, 255)
                            };
                        }
                    }
                }
                frame.present(damage).unwrap();
                self.previous = Some(square);

                self.frames += 1;
                if self.max_frames.is_some_and(|max| self.frames >= max) {
                    println!("{} frames in {:?}", self.frames, self.start.elapsed());
                    event_loop.exit();
                }
                window.request_redraw();
            }
            _ => {}
        }
    }
}

fn main() {
    let event_loop = EventLoop::new().unwrap();
    let mut app = App {
        state: None,
        position: (10.0, 10.0),
        velocity: (3.0, 2.0),
        previous: None,
        frames: 0,
        max_frames: std::env::args().nth(1).map(|n| n.parse().unwrap()),
        start: Instant::now(),
    };
    event_loop.run_app(&mut app).unwrap();
}
