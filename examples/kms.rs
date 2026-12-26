//! A square bouncing on the whole screen, without a display server.
//!
//! Run it from a text console (not under X11 or Wayland), as a user allowed to set the mode:
//! `cargo run -p pixel_surface --example kms -- [device] [frames]`, `/dev/dri/card0` and 600 frames by
//! default. The console comes back on exit.

#![expect(clippy::print_stdout, reason = "An example")]

#[cfg(target_os = "linux")]
use std::{fs::OpenOptions, os::fd::OwnedFd, time::Instant};

#[cfg(target_os = "linux")]
use pixel_surface::{Rect, Region, Surface};

#[cfg(target_os = "linux")]
const SQUARE: u32 = 128;

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("KMS is only on Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| "/dev/dri/card0".to_owned());
    let frames: u32 = args.next().map_or(Ok(600), |n| n.parse())?;

    let device: OwnedFd = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)?
        .into();
    let mut surface = Surface::from_drm(device)?;
    let (width, height) = surface.native_size().expect("a screen has a size");
    surface.resize(width, height)?;
    println!("{path}: {width}x{height}");

    let (mut x, mut y, mut vx, mut vy) = (0i64, 0i64, 7i64, 5i64);
    let mut previous: Option<Rect> = None;
    let start = Instant::now();
    for frame in 0..frames {
        x += vx;
        y += vy;
        if x < 0 || x + i64::from(SQUARE) > i64::from(width) {
            vx = -vx;
            x = x.clamp(0, i64::from(width.saturating_sub(SQUARE)));
        }
        if y < 0 || y + i64::from(SQUARE) > i64::from(height) {
            vy = -vy;
            y = y.clamp(0, i64::from(height.saturating_sub(SQUARE)));
        }
        let square = Rect::new(x as u32, y as u32, SQUARE, SQUARE);
        let damage = previous.map_or(Region::ALL, |previous| Region::from([previous, square]));

        let Some(mut frame_buffer) = surface.begin()? else {
            continue;
        };
        let redraw = frame_buffer.redraw(damage);
        let stride = frame_buffer.stride();
        if frame < 4 {
            println!(
                "frame {frame}: buffer {:?} age {} redraw {redraw:?}",
                frame_buffer.id(),
                frame_buffer.age()
            );
        }
        let pixels = frame_buffer.pixels_mut();
        for (rect, py) in redraw
            .into_iter()
            .flat_map(|rect| (rect.y..rect.bottom()).map(move |py| (rect, py)))
        {
            let row = &mut pixels[(py * stride) as usize..];
            for px in rect.x..rect.right() {
                let inside = square.intersect(Rect::new(px, py, 1, 1)) != Rect::default();
                // `Format::Bgra8`: `0xAARRGGBB`.
                row[px as usize] = if inside {
                    0xff_ff_ff_ff
                } else {
                    0xff_00_00_00 | ((px * 255 / width) << 16) | ((py * 255 / height) << 8) | 0x80
                };
            }
        }
        // Waits for the previous flip: paced at the refresh rate.
        frame_buffer.present(damage)?;
        previous = Some(square);
    }
    let elapsed = start.elapsed();
    println!(
        "{frames} frames in {elapsed:?}: {:.1} fps",
        f64::from(frames) / elapsed.as_secs_f64()
    );
    Ok(())
}
