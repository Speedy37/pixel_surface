//! The frames drawn, shared by every platform: `system` has the window, and waits for what it shows.

use std::time::Duration;

use pixel_surface::{Alpha, Rect, Region, Surface};

use crate::{
    save::save,
    system::{self, Instant, System, Window},
};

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

struct Test {
    system: System,
    window: Window,
    /// Only `None` between two surfaces.
    surface: Option<Surface<Window>>,
    image: Image,
    random: Random,
    /// By how much each channel shown may be wrong.
    tolerance: u8,
    /// How many were presented.
    frames: u32,
}

impl Test {
    fn surface(&mut self) -> &mut Surface<Window> {
        self.surface.as_mut().unwrap()
    }

    /// Show the image where `damage` changed, drawing only what the surface asks for.
    async fn show(&mut self, damage: Region) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.system.pump();
            let Some(mut frame) = self.surface.as_mut().unwrap().begin().unwrap() else {
                if Instant::now() >= deadline {
                    self.stalled().await;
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
    async fn stalled(&mut self) -> ! {
        #[cfg(target_os = "android")]
        crate::capture::host::send("stalled", &[]);
        let Image { width, height, .. } = self.image;
        if let Some(shown) = system::shown(&self.window, width, height).await {
            save("stalled", width, height, &shown);
            save("stalled next", width, height, &self.image.pixels);
        }
        system::pause(Duration::from_millis(200)).await;
        self.system.pump();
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

    async fn check(&mut self, step: &str) {
        let Image { width, height, .. } = self.image;
        if let Some(shown) = self.compare(step).await {
            save(step, width, height, &shown);
            let channels = shown
                .iter()
                .flatten()
                .zip(self.image.pixels.iter().flatten());
            let worst = channels.map(|(a, b)| a.abs_diff(*b)).max();
            match worst {
                None | Some(0) => println!("{step}: ok"),
                Some(worst) => println!("{step}: ok, colors off by at most {worst}"),
            }
        } else {
            self.check_by_eye(step).await;
        }
    }

    /// Save what is needed to compare the images later.
    async fn check_by_eye(&mut self, step: &str) {
        let Image { width, height, .. } = self.image;
        save(
            &format!("{step} expected"),
            width,
            height,
            &self.image.pixels,
        );
        // The time to show the last frame.
        for _ in 0..10 {
            self.system.pump();
            system::pause(Duration::from_millis(30)).await;
        }
        #[cfg(target_os = "macos")]
        if let Some(path) = crate::save::path(step, "png") {
            crate::capture::screenshot(&self.window, width, height, &path);
        }
        println!("{step}: done, image not compared");
    }

    /// The server shows the image, soon: it may still have requests to process.
    /// Returns what it shows, `None` when that can't be known.
    async fn compare(&mut self, step: &str) -> Option<Vec<Color>> {
        let Image { width, height, .. } = self.image;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.system.pump();
            let shown = system::shown(&self.window, width, height).await?;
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
                let worst = wrong.iter().flat_map(|&i| {
                    let expected = self.image.pixels[i as usize];
                    std::iter::zip(shown[i as usize], expected).map(|(a, b)| a.abs_diff(b))
                });
                let worst = worst.max().unwrap();
                panic!(
                    "{step}: {} wrong pixels, off by at most {worst}, x {left} to {right}, y {} to {}, the first at {},{}: \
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
            system::pause(Duration::from_millis(50)).await;
        }
    }
}

#[cfg(windows)]
impl Test {
    /// Pixels of several opacities, over a window of one color.
    async fn check_blending(&mut self, backdrop: Window) {
        const BEHIND: Color = [200, 100, 40];
        let Image { width, height, .. } = self.image;

        let (behind_width, behind_height) = system::size(&backdrop);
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
            self.system.pump();
            let shown = system::shown(&self.window, width, height).await.unwrap();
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
            system::pause(Duration::from_millis(50)).await;
        }
    }
}

/// `stretched` when a surface smaller than the window fills it.
pub async fn run(system: System, window: Window, alpha: Alpha, stretched: bool) {
    let (width, height) = system::size(&window);
    let surface = Surface::new(window.clone(), alpha).unwrap();
    println!("{width}x{height}, {surface:?}");
    let mut test = Test {
        system,
        window,
        surface: Some(surface),
        image: Image::new(0, 0, [0; 3]),
        random: Random(1),
        // The GPU that stretches also mixes a trace of the next pixel, even at the same size.
        // At most 1/256 of it, across then down, and the rounding.
        // The screen of an iPhone has more colors: the capture is converted back.
        tolerance: if stretched || cfg!(target_os = "ios") {
            3
        } else {
            0
        },
        frames: 0,
    };

    test.resize(width, height);
    test.show(Region::ALL).await;
    test.check("first frame").await;

    for i in 0..200 {
        let damage = test.change();
        test.show(damage).await;
        // A later frame may cover a mistake, but a capture takes time on Wayland.
        if i < 30 || i % 20 == 0 {
            test.compare(&format!("partial frame {i}")).await;
        }
    }
    test.check("partial frames").await;

    for i in 0..20 {
        if let Some(mut frame) = test.surface().begin().unwrap() {
            frame.pixels_mut().fill(0xffff_ffff);
        }
        let damage = test.change();
        test.show(damage).await;
        if i % 4 == 0 {
            test.compare(&format!("after dropped frame {i}")).await;
        }
    }
    test.check("frames after dropped ones").await;

    for i in 0..40 {
        test.resize(width - i * 3, height - i * 2);
        test.show(Region::ALL).await;
        let damage = test.change();
        test.show(damage).await;
        if i % 8 == 0 && !stretched {
            test.compare(&format!("smaller surface {i}")).await;
        }
    }
    if stretched {
        test.check_by_eye("smaller surface").await;
    } else {
        test.check("smaller surface").await;
    }

    test.surface().resize(0, 0).unwrap();
    assert!(test.surface().begin().unwrap().is_none(), "empty surface");
    test.resize(width, height);
    test.show(Region::ALL).await;
    let damage = test.change();
    test.show(damage).await;
    test.check("back from an empty surface").await;

    for _ in 0..20 {
        test.surface = None;
        test.surface = Some(Surface::new(test.window.clone(), alpha).unwrap());
        test.resize(width, height);
        test.show(Region::ALL).await;
        let damage = test.change();
        test.show(damage).await;
    }
    test.check("new surfaces").await;

    #[cfg(windows)]
    if let Some(backdrop) = test.system.backdrop() {
        test.check_blending(backdrop).await;
    }
}
