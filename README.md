# pixel_surface

Present CPU rendered pixels to a window, with as few copies as each platform allows, on machines
without a GPU too.

`pixel_surface` hands out the native buffers of the window: you render straight into the memory the
compositor reads, in its pixel format and at its row stride, so no conversion pass runs. You tell it
what changes, and it tells you what to redraw so that a buffer from a swap chain matches the new
frame.

```rust
use pixel_surface::{Alpha, Rect, Surface};

// An `Rc<winit::window::Window>`, or anything with the `HasWindowHandle` and `HasDisplayHandle` of
// raw-window-handle 0.6.
let mut surface = Surface::new(window.clone(), Alpha::Opaque)?;
surface.resize(width, height)?;

// Each frame: what changes, `Region::ALL` for everything.
let damage = [Rect::new(10, 10, 100, 100), Rect::new(500, 400, 20, 20)];
let Some(mut frame) = surface.begin()? else {
    return Ok(()); // nothing to draw in for now, try again later
};
let color = frame.format().pack(0x20, 0x40, 0x80, 0xff);
for rect in frame.redraw(damage) { // the damage, and what this buffer missed
    for row in frame.rows_mut(rect) { // `u32` pixels in `frame.format()`
        row.fill(color);
    }
}
frame.present(damage)?;
```

### Examples

- [bouncing](examples/bouncing.rs), `cargo run --example bouncing` — a square bouncing in a winit
  window, redrawing only where it moved.
- [kms](examples/kms.rs), `cargo run --features kms --example kms -- /dev/dri/card0` — the same on the
  whole screen, from a text console.
- [bytes](examples/bytes.rs), `cargo run --example bytes` — a gradient drawn as `&mut [u8]`, for the
  libraries that don't take `u32` pixels.

## Concepts

- **Damage.** What changed since the last frame shown, given to `Frame::present`: a `Region` of a few
  rectangles that never overlap, made from a `Rect` or a list of them. It must cover every pixel that
  changed.
- **Redraw region.** The buffer you get may be a few frames old. `Frame::redraw(damage)` adds to the
  damage what the buffer missed: once presented, every pixel inside must match the new frame, and
  those outside already do.
- **No frame.** `Surface::begin` returns `None` when there is nothing to draw in: the window is
  minimized, or the compositor kept all the buffers for 100 ms. Keep your damage for the next frame.
- **Errors.** `Error::Lost` asks for a new surface, `Error::Unavailable` to try again later. After
  any other one, trying another frame is allowed, and redraws everything if the last one was not
  shown.
- **Native format.** `Surface::format` is `Bgra8` everywhere but on Android and the web, which are
  `Rgba8`. A pixel is a `u32`: in `Bgra8`, it reads `0xAARRGGBB`.
- **Stride.** Rows can be padded (`IOSurface`, `AHardwareBuffer`, DRM dumb buffers): `Frame::rows_mut`
  gives those of a rectangle, and `y * stride + x` is the index of a pixel in `Frame::pixels_mut`.
- **Bytes.** `Frame::bytes_mut` is the same memory as `&mut [u8]`, for the libraries that want bytes,
  a row starting every `Frame::byte_stride` bytes: see the [bytes example](examples/bytes.rs).
- **Buffer id and age.** For renderers that cache state per buffer, and can redraw less: `Frame::id`
  identifies the contents of a buffer, and `Frame::age` how many frames old they are.
- **Zero-filled when new.** A buffer that holds no frame (`age() == 0`: the first frames, after a
  resize or `invalidate`) is zero-filled, padding included, and it missed everything.
  Memory the platform allocates zeroed is not cleared again.
- **Alpha.** `Alpha::Premultiplied` blends the window over what is behind it, where the platform
  supports it; `Surface::new` returns `Error::UnsupportedAlpha` otherwise.

## Platforms

| Platform | How the frame is shown | Copied | CI |
|---|---|---|---|
| X11 | MIT-SHM segment passed by fd | the damage, by the server | e2e |
| - without shared memory | `PutImage` over the socket | the damage, to the socket then by the server | e2e |
| Wayland | `wl_shm` buffers, `damage_buffer` | zero-copy | e2e |
| - `wl_surface` before v4 | the same buffers, but `damage` of the whole surface: the compositor is not told what changed | zero-copy | builds |
| Win32 | DIB section, `BitBlt` | the damage | e2e |
| Win32 transparent, WinRT | `CompositionDrawingSurface`, `UpdateSubresource` of D3D11 | the damage, to a texture | e2e, blending too |
| - without GPU | the same, with WARP | the damage, to a texture | builds |
| macOS | `IOSurface` as the contents of a `CALayer` | zero-copy | e2e |
| iOS | as macOS | zero-copy | e2e, in the simulator |
| Android | `ASurfaceControl` + `AHardwareBuffer` | zero-copy | e2e, in an emulator (Android 15) |
| - before Android 10 | `ANativeWindow_lock` | the damage, or more if the system asks | e2e, in an emulator (Android 8.1) |
| Linux without display server | KMS atomic flip of dumb buffers, `FB_DAMAGE_CLIPS`, paced at the refresh rate | zero-copy | builds |
| - without atomic KMS | legacy page flip, or `drmModeDirtyFB` when the driver can't flip | zero-copy | builds |
| Web | `putImageData`, viewing the wasm memory | the damage, to the canvas | e2e, in Chrome and Firefox |
| - with threads | `putImageData` of a JavaScript array | the rows of the damage, then the damage | not built |
| Redox | the mapped pixels of the Orbital window | zero-copy | builds |
| - while the window resizes | a buffer of ours | everything | builds |

The lines that start with a dash are the fallbacks of the platform above, chosen when the surface is
created or while it runs.

"Copied" is what moves between the pixels you draw and those the compositor, or the screen, reads. The
compositor then does its own work: on Wayland, one that uses the GPU usually uploads the damage to it.

"Builds" means checked by the compiler and clippy for that target, not run yet: reports are welcome.

"e2e" means that the CI draws in a window on that platform, and compares what the system displays to
the expected image. Blending with what is behind a transparent window is only compared on Windows.

- `scripts/window-tests.sh` runs this test under Xvfb and Weston, without showing anything.
- `cargo test --test window` runs it on Windows and macOS, with `PIXEL_SURFACE_WINDOW_TEST` set to
  `native` or `native-transparent`. On macOS, it only compares the image in the CI, as the profile of
  another screen may change the colors.
- `scripts/android_window_test.py` runs it on an Android device, or in an emulator.
- `scripts/ios_window_test.py` runs it in the iOS simulator, on a Mac.
- `scripts/web_window_test.py` runs it in Chrome and Firefox, on a canvas and an `OffscreenCanvas`.

## Platform notes

- **Transparency**: on X11 the window needs a 32 bits visual. On the web and Redox, only opaque
  surfaces are supported.
- **KMS**, with the `kms` feature: `Surface::from_drm` takes an open DRM device, `/dev/dri/card0`
  for example, and covers its first connected screen at the preferred mode, given by
  `Surface::native_size`. The process must be allowed to set the mode: run it from a text console,
  as root or with the device opened through logind or seatd. When another virtual terminal takes the
  screen, presenting returns `Error::Unavailable`; present again once it is back. The screen gets
  back what it showed when the surface is dropped.
- **macOS and iOS**: create the surface on the main thread.
- **Lost frames**: a frame that fails to present makes the next one redraw everything. One dropped
  instead of presented is canceled: its damage belongs to the next one.

## Compared to softbuffer, pixels and minifb

As of December 2026: softbuffer 0.4.8, pixels 0.17.2 and minifb 0.29.1. The next softbuffer, not
released yet, has native pixel formats, padded rows and transparent windows on some platforms.

| | pixel_surface | [softbuffer](https://crates.io/crates/softbuffer) | [pixels](https://crates.io/crates/pixels) | [minifb](https://crates.io/crates/minifb) |
|---|---|---|---|---|
| Window and events | yours (raw-window-handle) | yours (raw-window-handle) | yours (raw-window-handle) | its own window, input and loop |
| Needs a GPU | no | no | yes, wgpu (or a software Vulkan/GL driver) | no, but Metal on macOS, and OpenGL ES on Wayland when it can |
| Pixel format | the native one: BGRA, RGBA on Android and the web | `0RGB` everywhere, converted on Android and the web | RGBA, uploaded to a texture | `0RGB` |
| You write in | the native buffer | its buffer, the native one on most platforms | its `Vec`, uploaded each frame | your slice, copied each frame |
| Rows | padded as the platform wants (`stride`) | not padded: copied where the platform pads | not padded | not padded |
| Damage | several rectangles given at present, sent to the compositor | given at present, sent to the compositor, but ignored on macOS, iOS, Android and Redox | none: the whole frame is uploaded | none |
| Buffer reuse | id, age and redraw region everywhere | age, 0 on macOS, iOS and Android | n/a | n/a |
| Zero-copy on macOS / iOS | yes, `IOSurface` | no, a `CGImage` per frame | n/a (GPU) | n/a (Metal) |
| Zero-copy on Android | yes, `AHardwareBuffer` (API 29) | no, converted to RGBA | n/a (GPU) | not supported |
| Transparent windows | where the platform allows | no, alpha ignored | yes, through wgpu | some platforms |
| Frame pacing | KMS (page flips) | no | wgpu present modes | a rate limit you set |
| Scaling | no: buffers are the window size | no | yes, pixel-perfect, with shaders | yes, `Scale` and `ScaleMode` |
| Screens without display server | KMS | KMS | no | no |
| Platforms | Win32, WinRT, macOS, iOS, Android, Wayland, X11, KMS, web, Redox | same but WinRT, and says tvOS, watchOS and visionOS, which its CI doesn't build | wgpu's: desktop, mobile, web | Windows, macOS, Wayland, X11, web, Redox |

In short:

- **pixel_surface** is for software renderers that care about every frame: no conversion, no
  copy on the platforms that allow it, and only the damage redrawn and sent, on machines without
  a GPU too.
- **softbuffer** is the established crate with the same goal and a simpler API: you write `0RGB`
  pixels in a buffer and present the damage. The price is a copy or a conversion on macOS, iOS,
  Android and the web, and full redraws where it reports age 0.
- **pixels** is for when there is a GPU and you want scaling or shaders, like a pixel art game or
  an emulator: the CPU frame goes to a texture each frame.
- **minifb** is the quickest way to open a window and show a buffer, with its own input handling and
  scaling, when performance and platform reach matter less.

## Cargo features

| Feature | Default | |
|---|---|---|
| `wayland` | yes | Wayland on Linux and the BSDs |
| `wayland-dlopen` | yes | load `libwayland-client` at runtime, instead of linking it |
| `x11` | yes | X11 on Linux and the BSDs |
| `x11-dlopen` | yes | load `libxcb`, `libX11` and `libX11-xcb` at runtime, instead of linking them |
| `kms` | no | screens without display server on Linux |

Needs Rust 1.95 or later.

Without the `-dlopen` features, building needs the development files of the libraries, found with
`pkg-config` (`libwayland-dev`, `libxcb1-dev`, `libx11-dev` and `libx11-xcb-dev` on Debian and
Ubuntu). With `x11-dlopen`, `libX11` is loaded before `main`, by `tiny-xlib`, whether X11 is used
or not.

## License

MIT OR Apache-2.0
