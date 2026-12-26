//! Measures the frames of a window, with everything damaged or only a part of it:
//! `cargo run --release --example damage -- [frames per second]`, as fast as possible by default.
//!
//! Presenting can go on after `present` returns, in the display server. On X11 with shared memory,
//! the next `begin` waits for it. Elsewhere it's not measured: look at the CPU time of the server,
//! with paced frames.

#![expect(clippy::print_stdout, reason = "Prints its measures")]

use std::{
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use pixel_surface::{Alpha, Rect, Region, Surface};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    window::{Window, WindowId},
};

const WARM_UP: usize = 20;
const FRAMES: usize = 300;
const MAX_TIME: Duration = Duration::from_secs(4);

fn cases(width: u32, height: u32) -> Vec<(&'static str, Region)> {
    // Eight rectangles, on a diagonal.
    let spread: Vec<Rect> = (0..8)
        .map(|i| Rect::new(i * width / 8, i * height / 8, width / 32, height / 32))
        .collect();
    vec![
        ("everything", Region::ALL),
        ("half", Rect::new(0, 0, width, height / 2).into()),
        (
            "1/16",
            Rect::new(width / 4, height / 4, width / 4, height / 4).into(),
        ),
        ("8 x 1/1024", Region::from(&spread)),
        (
            "32x32 pixels",
            Rect::new(width / 2, height / 2, 32, 32).into(),
        ),
    ]
}

#[derive(Default)]
struct Measures {
    begin: Vec<Duration>,
    draw: Vec<Duration>,
    present: Vec<Duration>,
    total: Vec<Duration>,
}

fn median(times: &mut [Duration]) -> f64 {
    times.sort_unstable();
    times
        .get(times.len() / 2)
        .map_or(f64::NAN, |time| time.as_secs_f64() * 1e6)
}

/// Frames in a row, at least `pause` apart.
fn measure(surface: &mut Surface<Rc<Window>>, damage: Region, pause: Duration) -> Measures {
    let mut measures = Measures::default();
    let first = Instant::now();
    for i in 0..WARM_UP + FRAMES {
        let next = first + pause * i as u32;
        thread::sleep(next.saturating_duration_since(Instant::now()));
        let start = Instant::now();
        let Some(mut frame) = surface.begin().unwrap() else {
            continue;
        };
        let begun = Instant::now();
        for rect in frame.redraw(damage) {
            for row in frame.rows_mut(rect) {
                row.fill(0xff00_0000 | (i as u32 * 0x0001_0305));
            }
        }
        let drawn = Instant::now();
        frame.present(damage).unwrap();
        let presented = Instant::now();
        if i >= WARM_UP {
            measures.begin.push(begun - start);
            measures.draw.push(drawn - begun);
            measures.present.push(presented - drawn);
            measures.total.push(presented - start);
        }
        if first.elapsed() > MAX_TIME {
            break;
        }
    }
    measures
}

struct App {
    pause: Duration,
    shown: Option<(Rc<Window>, Instant)>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = Window::default_attributes()
            .with_title("pixel_surface damage")
            .with_inner_size(PhysicalSize::new(1920, 1080));
        let window = Rc::new(event_loop.create_window(attributes).unwrap());
        self.shown = Some((window, Instant::now()));
        event_loop.set_control_flow(ControlFlow::Poll);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if event == WindowEvent::CloseRequested {
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Let the window reach its size first.
        let Some((window, _)) = self
            .shown
            .take_if(|(_, since)| since.elapsed() > Duration::from_millis(500))
        else {
            return;
        };
        let PhysicalSize { width, height } = window.inner_size();
        let mut surface = Surface::new(window, Alpha::Opaque).unwrap();
        surface.resize(width, height).unwrap();
        println!("{width}x{height}, medians in microseconds");
        println!(
            "{:<14}{:>10}{:>10}{:>10}{:>10}{:>8}",
            "damage", "begin", "draw", "present", "total", "frames"
        );
        for (name, damage) in cases(width, height) {
            let mut measures = measure(&mut surface, damage, self.pause);
            println!(
                "{name:<14}{:>10.1}{:>10.1}{:>10.1}{:>10.1}{:>8}",
                median(&mut measures.begin),
                median(&mut measures.draw),
                median(&mut measures.present),
                median(&mut measures.total),
                measures.total.len(),
            );
        }
        event_loop.exit();
    }
}

fn main() {
    let pause = std::env::args().nth(1).map_or(Duration::ZERO, |fps| {
        Duration::from_secs_f64(1.0 / fps.parse::<f64>().expect("frames per second"))
    });
    let mut app = App { pause, shown: None };
    EventLoop::new().unwrap().run_app(&mut app).unwrap();
}
