//! Writes the images to `PIXEL_SURFACE_TEST_IMAGES`, a folder, for people to look at. On Android,
//! iOS and the web, the computer that runs the test does.

#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
use std::{env, fs, path::PathBuf};

use crate::script::Color;

/// The path of an image, when they are asked for.
#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
pub fn path(name: &str, extension: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(env::var_os("PIXEL_SURFACE_TEST_IMAGES")?);
    fs::create_dir_all(&dir).unwrap();
    Some(dir.join(format!("{}.{extension}", name.replace(' ', "-"))))
}

/// As BMP, which needs no compression.
pub fn save(name: &str, width: u32, height: u32, pixels: &[Color]) {
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    let Some(path) = path(name, "bmp") else {
        return;
    };
    const HEADERS: u32 = 14 + 40;
    let size = HEADERS + width * height * 4;
    let mut file = Vec::with_capacity(size as usize);
    file.extend(b"BM");
    for value in [size, 0, HEADERS, 40, width, height.wrapping_neg()] {
        file.extend(value.to_le_bytes()); // a negative height: top row first
    }
    file.extend([1, 0, 32, 0]); // planes, bits per pixel
    file.extend([0; 24]);
    file.extend(pixels.iter().flat_map(|&[r, g, b]| [b, g, r, 0xff]));
    #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
    fs::write(path, file).unwrap();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    crate::capture::host::send(
        &format!("save {}.bmp {size}", name.replace(' ', "-")),
        &file,
    );
    #[cfg(target_family = "wasm")]
    crate::test_send("save", &format!("{}.bmp", name.replace(' ', "-")), &file);
}
