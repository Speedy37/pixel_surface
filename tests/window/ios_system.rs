//! The window of the test on iOS, where the event loop can't be left: the test goes on at each of
//! its turns.

use std::{
    future::poll_fn,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
    time::Duration,
};

pub use std::time::Instant;

use pixel_surface::Alpha;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::ios::WindowAttributesExtIOS as _,
    window::WindowId,
};

use crate::{
    capture,
    script::{self, Color},
};

pub type Window = Rc<winit::window::Window>;

pub struct System;

impl System {
    /// The event loop runs while the test waits.
    #[expect(
        clippy::unused_self,
        clippy::needless_pass_by_ref_mut,
        reason = "Used by the other systems"
    )]
    pub fn pump(&mut self) {}
}

struct App {
    transparent: bool,
    start: Instant,
    test: Option<Pin<Box<dyn Future<Output = ()>>>>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Poll);
        if self.test.is_some() {
            return;
        }
        let attributes = winit::window::Window::default_attributes()
            .with_transparent(self.transparent)
            .with_prefers_status_bar_hidden(true)
            .with_prefers_home_indicator_hidden(true);
        let window: Window = Rc::new(event_loop.create_window(attributes).unwrap());
        println!(
            "screen {:?}, scale {}",
            window.outer_size(),
            window.scale_factor()
        );
        let alpha = if self.transparent {
            Alpha::Premultiplied
        } else {
            Alpha::Opaque
        };
        self.test = Some(Box::pin(script::run(System, window, alpha, false)));
        self.start = Instant::now();
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        println!("suspended: another app is in front");
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

    fn about_to_wait(&mut self, _: &ActiveEventLoop) {
        // The time to replace the launch screen.
        if self.start.elapsed() < Duration::from_secs(1) {
            return;
        }
        let Some(test) = &mut self.test else {
            return;
        };
        let mut context = Context::from_waker(Waker::noop());
        if test.as_mut().poll(&mut context).is_ready() {
            self.test = None;
            // The script then stops the app: nothing else ends it.
            capture::host::send("passed", &[]);
        }
    }
}

/// The top left of the screen: less to capture, without the round corners nor the home indicator.
pub fn size(_: &Window) -> (u32, u32) {
    (400, 300)
}

/// The top left of what the window shows, once the event loop had the time to show it.
pub async fn shown(window: &Window, width: u32, height: u32) -> Option<Vec<Color>> {
    pause(Duration::from_millis(30)).await;
    capture::capture(window, width, height)
}

pub async fn pause(duration: Duration) {
    let end = Instant::now() + duration;
    let mut turns = 0;
    poll_fn(|_| {
        turns += 1;
        if turns > 2 && Instant::now() >= end {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

pub fn run(transparent: bool) {
    let mut app = App {
        transparent,
        start: Instant::now(),
        test: None,
    };
    EventLoop::new().unwrap().run_app(&mut app).unwrap();
}
