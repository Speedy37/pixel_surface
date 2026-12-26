//! The window of the tests, by winit.

use std::{
    future::{Ready, ready},
    pin::pin,
    rc::Rc,
    task::{Context, Poll, Waker},
    thread,
    time::Duration,
};

pub use std::time::Instant;

use pixel_surface::{
    Alpha,
    raw_window_handle::{HasWindowHandle as _, RawWindowHandle},
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    platform::pump_events::EventLoopExtPumpEvents as _,
    window::WindowId,
};

#[cfg(windows)]
use winit::{
    dpi::PhysicalPosition,
    window::{WindowAttributes, WindowLevel},
};

use crate::{
    capture,
    script::{self, Color},
};

pub type Window = Rc<winit::window::Window>;

struct App {
    transparent: bool,
    /// Behind the transparent window.
    #[cfg(windows)]
    backdrop: Option<Window>,
    window: Option<Window>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = winit::window::Window::default_attributes()
            .with_title("pixel_surface test")
            .with_decorations(false)
            .with_transparent(self.transparent)
            .with_inner_size(PhysicalSize::new(400, 300));
        #[cfg(windows)]
        let attributes = {
            if self.transparent {
                let backdrop = on_screen(attributes.clone().with_transparent(false), false);
                self.backdrop = Some(Rc::new(event_loop.create_window(backdrop).unwrap()));
            }
            on_screen(attributes, self.transparent)
        };
        #[cfg(target_os = "macos")]
        let attributes = {
            use winit::platform::macos::WindowAttributesExtMacOS as _;

            // The shadow comes with a lighter rim, over the outer pixels of the window.
            attributes
                .with_window_level(winit::window::WindowLevel::AlwaysOnTop)
                .with_has_shadow(false)
        };
        self.window = Some(Rc::new(event_loop.create_window(attributes).unwrap()));
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        println!("suspended: the window is gone");
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

/// The capture reads the screen: nothing may cover the window, nor its corners and borders.
#[cfg(windows)]
fn on_screen(attributes: WindowAttributes, transparent: bool) -> WindowAttributes {
    use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows as _};

    attributes
        .with_position(PhysicalPosition::new(50, 50))
        .with_window_level(WindowLevel::AlwaysOnTop)
        .with_undecorated_shadow(false)
        .with_border_color(None)
        .with_corner_preference(CornerPreference::DoNotRound)
        .with_no_redirection_bitmap(transparent)
}

pub struct System {
    event_loop: EventLoop<()>,
    app: App,
}

impl System {
    pub fn pump(&mut self) {
        let _ = self
            .event_loop
            .pump_app_events(Some(Duration::ZERO), &mut self.app);
    }

    #[cfg(windows)]
    pub fn backdrop(&self) -> Option<Window> {
        self.app.backdrop.clone()
    }
}

pub fn size(window: &Window) -> (u32, u32) {
    window.inner_size().into()
}

/// The top left of what the window shows, `None` when that can't be known.
pub fn shown(window: &Window, width: u32, height: u32) -> Ready<Option<Vec<Color>>> {
    ready(capture::capture(window, width, height))
}

pub fn pause(duration: Duration) -> Ready<()> {
    thread::sleep(duration);
    ready(())
}

/// `stretched` when a surface smaller than the window fills it.
pub fn run(platform: &str, mut event_loop: EventLoop<()>, stretched: bool) {
    let transparent = platform == "native-transparent";
    let alpha = if transparent {
        Alpha::Premultiplied
    } else {
        Alpha::Opaque
    };
    let mut app = App {
        transparent,
        #[cfg(windows)]
        backdrop: None,
        window: None,
    };
    // Until the server gave the window its size, and shows it.
    let start = Instant::now();
    while app.window.is_none() || start.elapsed() < Duration::from_millis(500) {
        let _ = event_loop.pump_app_events(Some(Duration::from_millis(10)), &mut app);
        assert!(start.elapsed() < Duration::from_secs(20), "no window");
    }
    let window = app.window.clone().unwrap();
    let is_wayland = matches!(
        window.window_handle().unwrap().as_raw(),
        RawWindowHandle::Wayland(_)
    );
    let is_x11 = matches!(
        window.window_handle().unwrap().as_raw(),
        RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
    );
    match platform {
        "wayland" => assert!(is_wayland, "not a Wayland window"),
        "x11" => assert!(is_x11, "not an X11 window"),
        "native" | "native-transparent" => {
            assert!(!is_wayland && !is_x11, "x11 or wayland must be asked for");
        }
        _ => panic!("unknown platform {platform}"),
    }

    // Only the web waits without blocking.
    let test = pin!(script::run(
        System { event_loop, app },
        window,
        alpha,
        stretched
    ));
    let done = test.poll(&mut Context::from_waker(Waker::noop()));
    assert_eq!(done, Poll::Ready(()), "the test waits for nothing");
}
