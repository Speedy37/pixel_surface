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

#[cfg(windows)]
use winit::{
    dpi::PhysicalPosition,
    window::{WindowAttributes, WindowLevel},
};

use crate::{capture, save::save};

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

struct App {
    transparent: bool,
    /// Behind the transparent window.
    #[cfg(windows)]
    backdrop: Option<Rc<Window>>,
    window: Option<Rc<Window>>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let attributes = Window::default_attributes()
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

struct Test {
    event_loop: EventLoop<()>,
    app: App,
    window: Rc<Window>,
    /// Only `None` between two surfaces.
    surface: Option<Surface<Rc<Window>>>,
    image: Image,
    random: Random,
    /// By how much each channel shown may be wrong.
    tolerance: u8,
    /// How many were presented.
    frames: u32,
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
                if Instant::now() >= deadline {
                    self.stalled();
                }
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
            self.frames += 1;
            return frame.present(damage).unwrap();
        }
    }

    /// No buffer is ever free: tell if the last frame is shown, as `image` has the next one, and if
    /// the capture unblocks the system.
    fn stalled(&mut self) -> ! {
        #[cfg(target_os = "android")]
        capture::host::send("stalled", &[]);
        let Image { width, height, .. } = self.image;
        if let Some(shown) = capture::capture(&self.window, width, height) {
            save("stalled", width, height, &shown);
            save("stalled next", width, height, &self.image.pixels);
        }
        thread::sleep(Duration::from_millis(200));
        self.pump();
        let freed = self.surface().begin().unwrap().is_some();
        panic!(
            "no buffer is ever free after {} frames, free after a capture: {freed}",
            self.frames
        );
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

    fn check(&mut self, step: &str) {
        let Image { width, height, .. } = self.image;
        if let Some(shown) = self.compare(step) {
            save(step, width, height, &shown);
            println!("{step}: ok");
        } else {
            self.check_by_eye(step);
        }
    }

    /// Save what is needed to compare the images later.
    fn check_by_eye(&mut self, step: &str) {
        let Image { width, height, .. } = self.image;
        save(
            &format!("{step} expected"),
            width,
            height,
            &self.image.pixels,
        );
        // The time to show the last frame.
        for _ in 0..10 {
            self.pump();
            thread::sleep(Duration::from_millis(30));
        }
        #[cfg(target_os = "macos")]
        if let Some(path) = crate::save::path(step, "png") {
            capture::screenshot(&self.window, width, height, &path);
        }
        println!("{step}: done, image not compared");
    }

    /// The server shows the image, soon: it may still have requests to process.
    /// Returns what it shows, `None` when that can't be known.
    fn compare(&mut self, step: &str) -> Option<Vec<Color>> {
        let Image { width, height, .. } = self.image;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.pump();
            let shown = capture::capture(&self.window, width, height)?;
            assert_eq!(shown.len(), self.image.pixels.len(), "size of the capture");
            let wrong: Vec<u32> = (0..)
                .zip(shown.iter().zip(&self.image.pixels))
                .filter(|(_, (shown, expected))| {
                    let mut channels = shown.iter().zip(*expected);
                    channels.any(|(shown, expected)| shown.abs_diff(*expected) > self.tolerance)
                })
                .map(|(i, _)| i)
                .collect();
            let Some(&first) = wrong.first() else {
                return Some(shown);
            };
            if Instant::now() >= deadline {
                save(&format!("{step} wrong"), width, height, &shown);
                save(
                    &format!("{step} expected"),
                    width,
                    height,
                    &self.image.pixels,
                );
                let left = wrong.iter().map(|i| i % width).min().unwrap();
                let right = wrong.iter().map(|i| i % width).max().unwrap();
                panic!(
                    "{step}: {} wrong pixels, x {left} to {right}, y {} to {}, the first at {},{}: \
                     {:?} instead of {:?}",
                    wrong.len(),
                    first / width,
                    wrong[wrong.len() - 1] / width,
                    first % width,
                    first / width,
                    shown[first as usize],
                    self.image.pixels[first as usize],
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(windows)]
impl Test {
    /// Pixels of several opacities, over a window of one color.
    fn check_blending(&mut self, backdrop: Rc<Window>) {
        const BEHIND: Color = [200, 100, 40];
        let Image { width, height, .. } = self.image;

        let PhysicalSize {
            width: behind_width,
            height: behind_height,
        } = backdrop.inner_size();
        let mut behind = Surface::new(backdrop, Alpha::Opaque).unwrap();
        behind.resize(behind_width, behind_height).unwrap();
        let mut frame = behind.begin().unwrap().unwrap();
        let [r, g, b] = BEHIND;
        let color = frame.format().pack(r, g, b, 0xff);
        frame.pixels_mut().fill(color);
        frame.present(Region::ALL).unwrap();

        // Columns of increasing opacity, up to opaque, of a color that changes with the rows.
        let pixel = |x: u32, y: u32| {
            let a = x * 8 / width * 255 / 7;
            let premultiplied = |channel: u32| (channel * a / 255) as u8;
            let row = y * 4 / height;
            let color = [255 - row * 80, row * 80, 130].map(premultiplied);
            (color, a as u8)
        };
        let mut frame = self.surface().begin().unwrap().unwrap();
        let format = frame.format();
        for (y, row) in (0..).zip(frame.rows_mut(Rect::new(0, 0, width, height))) {
            for (x, shown) in (0..).zip(row) {
                let ([r, g, b], a) = pixel(x, y);
                *shown = format.pack(r, g, b, a);
            }
        }
        frame.present(Region::ALL).unwrap();

        let expected: Vec<Color> = (0..width * height)
            .map(|i| {
                let (color, a) = pixel(i % width, i / width);
                let through = |channel: usize| {
                    let behind = u32::from(BEHIND[channel]) * (255 - u32::from(a));
                    (u32::from(color[channel]) + (behind + 127) / 255) as u8
                };
                [through(0), through(1), through(2)]
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.pump();
            let shown = capture::capture(&self.window, width, height).unwrap();
            // DWM may round otherwise.
            let wrong = (0..)
                .zip(shown.iter().zip(&expected))
                .find(|(_, (a, b))| a.iter().zip(b.iter()).any(|(a, b)| a.abs_diff(*b) > 2));
            let Some((i, (first, wanted))) = wrong else {
                save("blending", width, height, &shown);
                println!("blending: ok");
                return;
            };
            if Instant::now() >= deadline {
                save("blending wrong", width, height, &shown);
                save("blending expected", width, height, &expected);
                panic!(
                    "blending: {first:?} instead of {wanted:?} at {},{}",
                    i % width,
                    i / width
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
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

    let PhysicalSize { width, height } = window.inner_size();
    let surface = Surface::new(window.clone(), alpha).unwrap();
    println!("{width}x{height}, {surface:?}");
    let mut test = Test {
        event_loop,
        app,
        window,
        surface: Some(surface),
        image: Image::new(0, 0, [0; 3]),
        random: Random(1),
        // The GPU that stretches also mixes a trace of the next pixel, even at the same size.
        // At most 1/256 of it, across then down, and the rounding.
        tolerance: if stretched { 3 } else { 0 },
        frames: 0,
    };

    test.resize(width, height);
    test.show(Region::ALL);
    test.check("first frame");

    for i in 0..200 {
        let damage = test.change();
        test.show(damage);
        // A later frame may cover a mistake, but a capture takes time on Wayland.
        if i < 30 || i % 20 == 0 {
            test.compare(&format!("partial frame {i}"));
        }
    }
    test.check("partial frames");

    for i in 0..20 {
        if let Some(mut frame) = test.surface().begin().unwrap() {
            frame.pixels_mut().fill(0xffff_ffff);
        }
        let damage = test.change();
        test.show(damage);
        if i % 4 == 0 {
            test.compare(&format!("after dropped frame {i}"));
        }
    }
    test.check("frames after dropped ones");

    for i in 0..40 {
        test.resize(width - i * 3, height - i * 2);
        test.show(Region::ALL);
        let damage = test.change();
        test.show(damage);
        if i % 8 == 0 && !stretched {
            test.compare(&format!("smaller surface {i}"));
        }
    }
    if stretched {
        test.check_by_eye("smaller surface");
    } else {
        test.check("smaller surface");
    }

    test.surface().resize(0, 0).unwrap();
    assert!(test.surface().begin().unwrap().is_none(), "empty surface");
    test.resize(width, height);
    test.show(Region::ALL);
    let damage = test.change();
    test.show(damage);
    test.check("back from an empty surface");

    for _ in 0..20 {
        test.surface = None;
        test.surface = Some(Surface::new(test.window.clone(), alpha).unwrap());
        test.resize(width, height);
        test.show(Region::ALL);
        let damage = test.change();
        test.show(damage);
    }
    test.check("new surfaces");

    #[cfg(windows)]
    if let Some(backdrop) = test.app.backdrop.clone() {
        test.check_blending(backdrop);
    }
}
