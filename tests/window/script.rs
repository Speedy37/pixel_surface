use std::{
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use pixel_surface::{
    Alpha, Rect, Region, Surface,
    raw_window_handle::{HasWindowHandle as _, RawWindowHandle},
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    platform::pump_events::EventLoopExtPumpEvents as _,
    window::{Window, WindowId},
};

use crate::capture;

pub type Color = [u8; 3];

/// The frame the window must show.
struct Image {
    width: u32,
    height: u32,
    pixels: Vec<Color>,
}

impl Image {
    fn new(width: u32, height: u32, color: Color) -> Self {
        Self {
            width,
            height,
            pixels: vec![color; width as usize * height as usize],
        }
    }

    fn row(&self, rect: Rect, y: u32) -> &[Color] {
        let start = (y * self.width + rect.x) as usize;
        &self.pixels[start..start + rect.width as usize]
    }

    fn fill(&mut self, rect: Rect, color: Color) {
        for y in rect.y..rect.bottom() {
            let start = (y * self.width + rect.x) as usize;
            self.pixels[start..start + rect.width as usize].fill(color);
        }
    }
}

struct Random(u32);

impl Random {
    fn below(&mut self, max: u32) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 16) % max
    }

    fn color(&mut self) -> Color {
        [(); 3].map(|()| self.below(256) as u8)
    }

    fn rect(&mut self, width: u32, height: u32) -> Rect {
        let (x, y) = (self.below(width), self.below(height));
        Rect::new(x, y, 1 + self.below(60), 1 + self.below(60))
            .intersect(Rect::new(0, 0, width, height))
    }
}

#[derive(Default)]
struct App {
    window: Option<Rc<Window>>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = Window::default_attributes()
            .with_title("pixel_surface test")
            .with_decorations(false)
            .with_inner_size(PhysicalSize::new(400, 300));
        self.window = Some(Rc::new(event_loop.create_window(attributes).unwrap()));
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

struct Test {
    event_loop: EventLoop<()>,
    app: App,
    window: Rc<Window>,
    /// Only `None` between two surfaces.
    surface: Option<Surface<Rc<Window>>>,
    image: Image,
    random: Random,
}

impl Test {
    fn surface(&mut self) -> &mut Surface<Rc<Window>> {
        self.surface.as_mut().unwrap()
    }

    fn pump(&mut self) {
        let _ = self
            .event_loop
            .pump_app_events(Some(Duration::ZERO), &mut self.app);
    }

    /// Show the image where `damage` changed, drawing only what the surface asks for.
    fn show(&mut self, damage: Region) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.pump();
            let Some(mut frame) = self.surface.as_mut().unwrap().begin().unwrap() else {
                assert!(Instant::now() < deadline, "no buffer is ever free");
                continue;
            };
            let format = frame.format();
            for rect in frame.redraw(damage) {
                for (y, row) in (rect.y..).zip(frame.rows_mut(rect)) {
                    for (pixel, [r, g, b]) in row.iter_mut().zip(self.image.row(rect, y)) {
                        *pixel = format.pack(*r, *g, *b, 0xff);
                    }
                }
            }
            return frame.present(damage).unwrap();
        }
    }

    /// Change a few rectangles of the image.
    fn change(&mut self) -> Region {
        let rects: Vec<Rect> = (0..self.random.below(12))
            .map(|_| self.random.rect(self.image.width, self.image.height))
            .collect();
        for &rect in &rects {
            let color = self.random.color();
            self.image.fill(rect, color);
        }
        Region::from(&rects)
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.surface().resize(width, height).unwrap();
        self.image = Image::new(width, height, self.random.color());
    }

    /// The server shows the image, soon: it may still have requests to process.
    fn check(&mut self, step: &str) {
        let Image { width, height, .. } = self.image;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.pump();
            let Some(shown) = capture::capture(&self.window, width, height) else {
                println!("{step}: done, image not compared");
                return;
            };
            assert_eq!(shown.len(), self.image.pixels.len(), "size of the capture");
            let mut wrong = (0..)
                .zip(shown.iter().zip(&self.image.pixels))
                .filter(|(_, (shown, expected))| shown != expected);
            let Some((i, (shown, expected))) = wrong.next() else {
                println!("{step}: ok");
                return;
            };
            assert!(
                Instant::now() < deadline,
                "{step}: {} wrong pixels, the first at {},{}: {shown:?} instead of {expected:?}",
                1 + wrong.count(),
                i % width,
                i / width,
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

pub fn run(platform: &str) {
    let mut event_loop = EventLoop::new().unwrap();
    let mut app = App::default();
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
        "native" => assert!(!is_wayland && !is_x11, "x11 or wayland must be asked for"),
        _ => panic!("unknown platform {platform}"),
    }

    let PhysicalSize { width, height } = window.inner_size();
    let surface = Surface::new(window.clone(), Alpha::Opaque).unwrap();
    println!("{width}x{height}, {surface:?}");
    let mut test = Test {
        event_loop,
        app,
        window,
        surface: Some(surface),
        image: Image::new(0, 0, [0; 3]),
        random: Random(1),
    };

    test.resize(width, height);
    test.show(Region::ALL);
    test.check("first frame");

    for _ in 0..200 {
        let damage = test.change();
        test.show(damage);
    }
    test.check("partial frames");

    for _ in 0..20 {
        if let Some(mut frame) = test.surface().begin().unwrap() {
            frame.pixels_mut().fill(0xffff_ffff);
        }
        let damage = test.change();
        test.show(damage);
    }
    test.check("frames after dropped ones");

    for i in 0..40 {
        test.resize(width - i * 3, height - i * 2);
        test.show(Region::ALL);
        let damage = test.change();
        test.show(damage);
    }
    test.check("smaller surface");

    test.surface().resize(0, 0).unwrap();
    assert!(test.surface().begin().unwrap().is_none(), "empty surface");
    test.resize(width, height);
    test.show(Region::ALL);
    let damage = test.change();
    test.show(damage);
    test.check("back from an empty surface");

    for _ in 0..20 {
        test.surface = None;
        test.surface = Some(Surface::new(test.window.clone(), Alpha::Opaque).unwrap());
        test.resize(width, height);
        test.show(Region::ALL);
        let damage = test.change();
        test.show(damage);
    }
    test.check("new surfaces");
}
