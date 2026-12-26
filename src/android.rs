//! `AHardwareBuffer`s shown by an `ASurfaceControl` child of the window (API 29), which the composer
//! may scan out as an overlay, or a copy to `ANativeWindow_lock` before API 29.
//!
//! Android has no BGRA format: the pixels are RGBA.
//!
//! The API 29 functions are looked up at runtime, as linking them would prevent loading on older
//! versions.

#![expect(
    clippy::disallowed_types,
    reason = "A single lock, shared with the composer callbacks, not worth a `parking_lot` dependency"
)]

use core::ffi::{CStr, c_char, c_int, c_void};
use std::{
    os::fd::{FromRawFd as _, IntoRawFd as _, OwnedFd},
    ptr::{NonNull, null_mut},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use ndk_sys::{
    AHardwareBuffer, AHardwareBuffer_Desc, AHardwareBuffer_Format, AHardwareBuffer_UsageFlags,
    ANativeWindow, ANativeWindow_Buffer, ANativeWindow_LegacyFormat, ARect,
};
use raw_window_handle::AndroidNdkWindowHandle;

use crate::{Acquired, Alpha, Backend, Contents, Error, Format, MAX_BUFFERS, Rect, Region, Result};

#[repr(C)]
struct ASurfaceControl {
    _unused: [u8; 0],
}
#[repr(C)]
struct ASurfaceTransaction {
    _unused: [u8; 0],
}
#[repr(C)]
struct ASurfaceTransactionStats {
    _unused: [u8; 0],
}

type OnComplete = unsafe extern "C" fn(context: *mut c_void, stats: *mut ASurfaceTransactionStats);

const TRANSPARENCY_TRANSLUCENT: i8 = 1;
const TRANSPARENCY_OPAQUE: i8 = 2;

/// The functions of `libandroid.so` from API 26 and 29.
struct Api {
    allocate: unsafe extern "C" fn(*const AHardwareBuffer_Desc, *mut *mut AHardwareBuffer) -> c_int,
    release: unsafe extern "C" fn(*mut AHardwareBuffer),
    describe: unsafe extern "C" fn(*const AHardwareBuffer, *mut AHardwareBuffer_Desc),
    lock: unsafe extern "C" fn(
        *mut AHardwareBuffer,
        u64,
        i32,
        *const ARect,
        *mut *mut c_void,
    ) -> c_int,
    unlock: unsafe extern "C" fn(*mut AHardwareBuffer, *mut i32) -> c_int,
    control_from_window:
        unsafe extern "C" fn(*mut ANativeWindow, *const c_char) -> *mut ASurfaceControl,
    control_release: unsafe extern "C" fn(*mut ASurfaceControl),
    transaction_create: unsafe extern "C" fn() -> *mut ASurfaceTransaction,
    transaction_delete: unsafe extern "C" fn(*mut ASurfaceTransaction),
    transaction_apply: unsafe extern "C" fn(*mut ASurfaceTransaction),
    set_buffer: unsafe extern "C" fn(
        *mut ASurfaceTransaction,
        *mut ASurfaceControl,
        *mut AHardwareBuffer,
        c_int,
    ),
    set_damage:
        unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, *const ARect, u32),
    set_transparency: unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, i8),
    reparent:
        unsafe extern "C" fn(*mut ASurfaceTransaction, *mut ASurfaceControl, *mut ASurfaceControl),
    set_on_complete: unsafe extern "C" fn(*mut ASurfaceTransaction, *mut c_void, OnComplete),
    previous_release_fence:
        unsafe extern "C" fn(*mut ASurfaceTransactionStats, *mut ASurfaceControl) -> c_int,
}

impl Api {
    fn load() -> Option<Self> {
        // SAFETY: libandroid is always loaded in an app, so this only gets its handle.
        let lib = unsafe { libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW) };
        if lib.is_null() {
            return None;
        }
        let sym = |name: &CStr| {
            // SAFETY: a valid handle and symbol name.
            NonNull::new(unsafe { libc::dlsym(lib, name.as_ptr()) })
        };
        macro_rules! load {
            ($name:literal) => {
                // SAFETY: the symbol has the signature of the NDK headers, the field type.
                unsafe { function(sym($name)?) }
            };
        }
        Some(Self {
            allocate: load!(c"AHardwareBuffer_allocate"),
            release: load!(c"AHardwareBuffer_release"),
            describe: load!(c"AHardwareBuffer_describe"),
            lock: load!(c"AHardwareBuffer_lock"),
            unlock: load!(c"AHardwareBuffer_unlock"),
            control_from_window: load!(c"ASurfaceControl_createFromWindow"),
            control_release: load!(c"ASurfaceControl_release"),
            transaction_create: load!(c"ASurfaceTransaction_create"),
            transaction_delete: load!(c"ASurfaceTransaction_delete"),
            transaction_apply: load!(c"ASurfaceTransaction_apply"),
            set_buffer: load!(c"ASurfaceTransaction_setBuffer"),
            set_damage: load!(c"ASurfaceTransaction_setDamageRegion"),
            set_transparency: load!(c"ASurfaceTransaction_setBufferTransparency"),
            reparent: load!(c"ASurfaceTransaction_reparent"),
            set_on_complete: load!(c"ASurfaceTransaction_setOnComplete"),
            previous_release_fence: load!(c"ASurfaceTransactionStats_getPreviousReleaseFenceFd"),
        })
    }
}

/// # Safety
///
/// `F` must be the function pointer type of the symbol.
unsafe fn function<F: Copy>(symbol: NonNull<c_void>) -> F {
    const {
        assert!(
            size_of::<F>() == size_of::<NonNull<c_void>>(),
            "a function pointer"
        );
    };
    // SAFETY: same size, and the caller guarantees the signature.
    unsafe { core::mem::transmute_copy(&symbol) }
}

/// The renderer writes the pixels, and reads them back to blend: a buffer only written could be
/// mapped uncached, and those reads be very slow.
const CPU_USAGE: u64 = AHardwareBuffer_UsageFlags::AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN.0
    | AHardwareBuffer_UsageFlags::AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN.0;

/// How long to wait for the composer to release a buffer.
const WAIT_FOR_RELEASE: Duration = Duration::from_millis(100);

enum BufferState {
    /// Usable once the fence signals.
    Free(Option<OwnedFd>),
    /// Given to the composer, until the next buffer replaces it.
    Shown,
    /// Locked by `acquire`.
    Locked,
}

#[derive(Default)]
struct Released {
    /// Bumped by `resize`, so that the callbacks of the previous buffers are ignored.
    generation: u64,
    /// `(generation, buffer, release fence)` reported by the composer.
    buffers: Vec<(u64, usize, Option<OwnedFd>)>,
}

/// The state shared with the completion callbacks, which run on a binder thread.
#[derive(Default)]
struct Shared {
    released: Mutex<Released>,
    condvar: Condvar,
}

/// What a completion callback needs, boxed as its context.
struct Completion {
    shared: Arc<Shared>,
    control: *mut ASurfaceControl,
    previous_release_fence:
        unsafe extern "C" fn(*mut ASurfaceTransactionStats, *mut ASurfaceControl) -> c_int,
    generation: u64,
    /// The buffer the transaction replaced.
    replaced: Option<usize>,
}

unsafe extern "C" fn on_complete(context: *mut c_void, stats: *mut ASurfaceTransactionStats) {
    // SAFETY: the context is the `Completion` boxed by `present`, called once.
    let completion = unsafe { Box::from_raw(context.cast::<Completion>()) };
    // SAFETY: the stats are valid during the callback and the control lives as long as the surface.
    let fence = unsafe { (completion.previous_release_fence)(stats, completion.control) };
    // SAFETY: the caller owns the returned fence, -1 for none.
    let fence = (fence >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fence) });
    if let Some(replaced) = completion.replaced {
        let mut released = completion
            .shared
            .released
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        released
            .buffers
            .push((completion.generation, replaced, fence));
        completion.shared.condvar.notify_one();
    }
}

struct ControlBackend {
    api: Api,
    control: *mut ASurfaceControl,
    buffers: Vec<(NonNull<AHardwareBuffer>, BufferState)>,
    shown: Option<usize>,
    shared: Arc<Shared>,
    generation: u64,
    format: AHardwareBuffer_Format,
    transparency: i8,
    size: (u32, u32),
}

impl ControlBackend {
    fn release_buffers(&mut self) {
        for (buffer, _) in self.buffers.drain(..) {
            // SAFETY: allocated by us; the composer keeps its own reference while it shows it.
            unsafe { (self.api.release)(buffer.as_ptr()) };
        }
        self.shown = None;
    }

    fn collect_releases(&mut self) {
        let mut released = self
            .shared
            .released
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (generation, index, fence) in released.buffers.drain(..) {
            if generation == self.generation
                && let Some((_, state @ BufferState::Shown)) = self.buffers.get_mut(index)
            {
                *state = BufferState::Free(fence);
            }
        }
    }

    fn allocate(&self) -> Result<NonNull<AHardwareBuffer>> {
        let desc = AHardwareBuffer_Desc {
            width: self.size.0,
            height: self.size.1,
            layers: 1,
            format: self.format.0,
            usage: CPU_USAGE
                | AHardwareBuffer_UsageFlags::AHARDWAREBUFFER_USAGE_COMPOSER_OVERLAY.0
                | AHardwareBuffer_UsageFlags::AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE.0,
            stride: 0,
            rfu0: 0,
            rfu1: 0,
        };
        let mut buffer = null_mut();
        // SAFETY: a valid description and out pointer.
        let status = unsafe { (self.api.allocate)(&desc, &mut buffer) };
        NonNull::new(buffer)
            .filter(|_| status == 0)
            .ok_or_else(|| Error::platform("AHardwareBuffer_allocate", format!("status {status}")))
    }
}

impl Drop for ControlBackend {
    fn drop(&mut self) {
        // SAFETY: detach our layer from the window, then release it.
        unsafe {
            let transaction = (self.api.transaction_create)();
            (self.api.reparent)(transaction, self.control, null_mut());
            (self.api.transaction_apply)(transaction);
            (self.api.transaction_delete)(transaction);
            (self.api.control_release)(self.control);
        }
        self.release_buffers();
    }
}

impl Backend for ControlBackend {
    fn format(&self) -> Format {
        Format::Rgba8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.release_buffers();
        self.generation += 1;
        self.shared
            .released
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation = self.generation;
        self.size = (width, height);
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        self.collect_releases();
        let deadline = Instant::now() + WAIT_FOR_RELEASE;
        let free = |buffers: &[(NonNull<AHardwareBuffer>, BufferState)]| {
            buffers
                .iter()
                .position(|(_, s)| !matches!(s, BufferState::Shown))
        };
        let index = match free(&self.buffers) {
            Some(index) => index,
            None if self.buffers.len() < MAX_BUFFERS => {
                self.buffers
                    .push((self.allocate()?, BufferState::Free(None)));
                self.buffers.len() - 1
            }
            None => loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                {
                    let released = self
                        .shared
                        .released
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if released.buffers.is_empty() {
                        drop(self.shared.condvar.wait_timeout(released, left));
                    }
                }
                self.collect_releases();
                if let Some(index) = free(&self.buffers) {
                    break index;
                }
            },
        };
        let buffer = self.buffers[index].0;
        let state = &mut self.buffers[index].1;
        if let BufferState::Free(fence) = core::mem::replace(state, BufferState::Locked) {
            let fence = fence.map_or(-1, OwnedFd::into_raw_fd);
            let mut ptr = null_mut();
            // The whole buffer: what will be drawn is not known yet.
            // SAFETY: the lock waits for the fence and takes it.
            let status = unsafe {
                (self.api.lock)(
                    buffer.as_ptr(),
                    CPU_USAGE,
                    fence,
                    core::ptr::null(),
                    &mut ptr,
                )
            };
            if status != 0 || ptr.is_null() {
                *state = BufferState::Free(None);
                return Err(Error::platform(
                    "AHardwareBuffer_lock",
                    format!("status {status}"),
                ));
            }
            let mut desc = core::mem::MaybeUninit::<AHardwareBuffer_Desc>::zeroed();
            // SAFETY: a valid buffer and out pointer.
            unsafe { (self.api.describe)(buffer.as_ptr(), desc.as_mut_ptr()) };
            // SAFETY: filled by `describe`.
            let stride = unsafe { desc.assume_init() }.stride;
            return Ok(Some(Acquired {
                index: index as u8,
                ptr: ptr.cast(),
                stride,
                // Not promised zero-filled when new.
                contents: Contents::History,
            }));
        }
        // Locked by a frame dropped without being presented: unlock and lock it again.
        let mut fence = -1;
        // SAFETY: the buffer is locked.
        unsafe { (self.api.unlock)(buffer.as_ptr(), &mut fence) };
        // SAFETY: the unlock returns a fence we own, -1 for none.
        *state = BufferState::Free((fence >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fence) }));
        self.acquire()
    }

    fn present(&mut self, index: u8, damage: Region) -> Result<()> {
        let index = index as usize;
        let buffer = self.buffers[index].0;
        let mut fence = -1;
        // SAFETY: locked by `acquire`, the fence signals when the CPU writes are visible.
        let status = unsafe { (self.api.unlock)(buffer.as_ptr(), &mut fence) };
        if status != 0 {
            return Err(Error::platform(
                "AHardwareBuffer_unlock",
                format!("status {status}"),
            ));
        }
        if damage.is_empty() {
            // The buffer shown has the same pixels. Android 15 rejects a transaction with an empty
            // damage, without ever calling `on_complete`.
            // SAFETY: the unlock returns a fence we own, -1 for none.
            let fence = (fence >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fence) });
            self.buffers[index].1 = BufferState::Free(fence);
            return Ok(());
        }
        self.buffers[index].1 = BufferState::Shown;
        let replaced = self.shown.replace(index);
        let completion = Box::new(Completion {
            shared: self.shared.clone(),
            control: self.control,
            previous_release_fence: self.api.previous_release_fence,
            generation: self.generation,
            replaced,
        });
        let rects: Vec<ARect> = damage
            .into_iter()
            .map(|rect| ARect {
                left: rect.x as i32,
                top: rect.y as i32,
                right: rect.right() as i32,
                bottom: rect.bottom() as i32,
            })
            .collect();
        // SAFETY: the transaction takes the fence, and calls `on_complete` once with its context.
        unsafe {
            let transaction = (self.api.transaction_create)();
            (self.api.set_buffer)(transaction, self.control, buffer.as_ptr(), fence);
            (self.api.set_damage)(
                transaction,
                self.control,
                rects.as_ptr(),
                rects.len() as u32,
            );
            (self.api.set_transparency)(transaction, self.control, self.transparency);
            (self.api.set_on_complete)(transaction, Box::into_raw(completion).cast(), on_complete);
            (self.api.transaction_apply)(transaction);
            (self.api.transaction_delete)(transaction);
        }
        Ok(())
    }
}

/// Our own pixels, copied where they changed to the buffer of `ANativeWindow_lock`: it takes the damage
/// before the buffer is written, and may grow it.
struct LockBackend {
    format: ANativeWindow_LegacyFormat,
    pixels: Vec<u32>,
    size: (u32, u32),
    /// The pixels are new, zero-filled, and not handed out yet.
    fresh: bool,
}

pub(crate) struct AndroidBackend {
    inner: Inner,
    window: NonNull<ANativeWindow>,
}

enum Inner {
    Control(ControlBackend),
    Lock(LockBackend),
}

impl AndroidBackend {
    pub fn new(window: AndroidNdkWindowHandle, alpha: Alpha) -> Self {
        let window = window.a_native_window.cast::<ANativeWindow>();
        // SAFETY: a live window, of which we keep a reference.
        unsafe { ndk_sys::ANativeWindow_acquire(window.as_ptr()) };
        let inner = match Api::load() {
            Some(api) => {
                // SAFETY: a live window and a static name.
                let control = unsafe {
                    (api.control_from_window)(window.as_ptr(), c"pixel_surface".as_ptr())
                };
                if control.is_null() {
                    Inner::Lock(LockBackend::new(alpha))
                } else {
                    let (format, transparency) = match alpha {
                        Alpha::Opaque => (
                            AHardwareBuffer_Format::AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM,
                            TRANSPARENCY_OPAQUE,
                        ),
                        Alpha::Premultiplied => (
                            AHardwareBuffer_Format::AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
                            TRANSPARENCY_TRANSLUCENT,
                        ),
                    };
                    Inner::Control(ControlBackend {
                        api,
                        control,
                        buffers: Vec::new(),
                        shown: None,
                        shared: Arc::default(),
                        generation: 0,
                        format,
                        transparency,
                        size: (0, 0),
                    })
                }
            }
            None => Inner::Lock(LockBackend::new(alpha)),
        };
        Self { inner, window }
    }
}

impl LockBackend {
    fn new(alpha: Alpha) -> Self {
        Self {
            format: match alpha {
                Alpha::Opaque => ANativeWindow_LegacyFormat::WINDOW_FORMAT_RGBX_8888,
                Alpha::Premultiplied => ANativeWindow_LegacyFormat::WINDOW_FORMAT_RGBA_8888,
            },
            pixels: Vec::new(),
            size: (0, 0),
            fresh: false,
        }
    }

    fn acquire(&mut self) -> Acquired {
        Acquired {
            index: 0,
            ptr: self.pixels.as_mut_ptr(),
            stride: self.size.0,
            contents: if core::mem::take(&mut self.fresh) {
                Contents::Zeroed
            } else {
                Contents::History
            },
        }
    }

    fn present(&self, window: NonNull<ANativeWindow>, damage: Region) -> Result<()> {
        if damage.is_empty() {
            return Ok(());
        }
        let bounds = damage.bounds();
        let mut dirty = ARect {
            left: bounds.x as i32,
            top: bounds.y as i32,
            right: bounds.right() as i32,
            bottom: bounds.bottom() as i32,
        };
        let mut buffer = core::mem::MaybeUninit::<ANativeWindow_Buffer>::zeroed();
        // SAFETY: a live window, the dirty rectangle is updated to what must be written.
        let status = unsafe {
            ndk_sys::ANativeWindow_lock(window.as_ptr(), buffer.as_mut_ptr(), &mut dirty)
        };
        if status != 0 {
            return Err(Error::platform(
                "ANativeWindow_lock",
                format!("status {status}"),
            ));
        }
        // SAFETY: filled by a successful lock.
        let buffer = unsafe { buffer.assume_init() };
        let left = dirty.left.max(0) as u32;
        let top = dirty.top.max(0) as u32;
        let dirty = Rect::new(
            left,
            top,
            (dirty.right.max(0) as u32).saturating_sub(left),
            (dirty.bottom.max(0) as u32).saturating_sub(top),
        )
        .intersect(Rect::new(0, 0, self.size.0, self.size.1))
        .intersect(Rect::new(
            0,
            0,
            buffer.width.max(0) as u32,
            buffer.height.max(0) as u32,
        ));
        let bits = buffer.bits.cast::<u32>();
        for y in dirty.y as usize..dirty.bottom() as usize {
            let start = y * self.size.0 as usize + dirty.x as usize;
            let row = &self.pixels[start..start + dirty.width as usize];
            // SAFETY: the rectangle is inside the locked buffer, of 32 bits pixels, that nothing
            // else accesses.
            unsafe {
                let dst = bits.add(y * buffer.stride as usize + dirty.x as usize);
                core::ptr::copy_nonoverlapping(row.as_ptr(), dst, row.len());
            }
        }
        // SAFETY: locked above.
        let status = unsafe { ndk_sys::ANativeWindow_unlockAndPost(window.as_ptr()) };
        if status != 0 {
            return Err(Error::platform(
                "ANativeWindow_unlockAndPost",
                format!("status {status}"),
            ));
        }
        Ok(())
    }
}

impl Drop for AndroidBackend {
    fn drop(&mut self) {
        // Release the control before the window.
        self.inner = Inner::Lock(LockBackend::new(Alpha::Opaque));
        // SAFETY: acquired in `new`.
        unsafe { ndk_sys::ANativeWindow_release(self.window.as_ptr()) };
    }
}

impl Backend for AndroidBackend {
    fn format(&self) -> Format {
        Format::Rgba8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        match &mut self.inner {
            Inner::Control(control) => control.resize(width, height),
            Inner::Lock(lock) => {
                // SAFETY: a live window.
                let status = unsafe {
                    ndk_sys::ANativeWindow_setBuffersGeometry(
                        self.window.as_ptr(),
                        width as i32,
                        height as i32,
                        lock.format.0 as i32,
                    )
                };
                if status != 0 {
                    return Err(Error::platform(
                        "ANativeWindow_setBuffersGeometry",
                        format!("status {status}"),
                    ));
                }
                lock.pixels = vec![0; width as usize * height as usize];
                lock.size = (width, height);
                lock.fresh = true;
                Ok(())
            }
        }
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        match &mut self.inner {
            Inner::Control(control) => control.acquire(),
            Inner::Lock(lock) => Ok(Some(lock.acquire())),
        }
    }

    fn present(&mut self, index: u8, damage: Region) -> Result<()> {
        match &mut self.inner {
            Inner::Control(control) => control.present(index, damage),
            Inner::Lock(lock) => lock.present(self.window, damage),
        }
    }
}
