//! Dumb buffers shown on a screen with KMS, without a display server.
//!
//! The atomic API flips to the new buffer at the next vertical blank with the damage of the frame
//! (`FB_DAMAGE_CLIPS`), the legacy one with `drmModePageFlip`. A driver that can't flip shows a
//! single buffer, told what changed with `drmModeDirtyFB`.
//!
//! A single flip is in flight: presenting while one is waits for it, which paces the frames at the
//! refresh rate of the screen.

use std::{
    collections::HashMap,
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    ptr::NonNull,
    time::{Duration, Instant},
};

use drm::{
    ClientCapability, Device as _,
    buffer::{Buffer as _, DrmFourcc},
    control::{
        AtomicCommitFlags, ClipRect, Device as _, Event, Mode, ModeTypeFlags, PageFlipFlags,
        ResourceHandle, atomic::AtomicModeReq, connector, crtc, dumbbuffer::DumbBuffer,
        framebuffer, plane, property,
    },
};
use rustix::{
    event::{PollFd, PollFlags, Timespec},
    io::Errno,
    mm::{MapFlags, ProtFlags},
};

use crate::{Acquired, Backend, Contents, Error, Format, Region, Result};

/// Enough to render a frame while one is on screen and another waits for the vertical blank.
const BUFFERS: usize = 3;

/// `DRM_PLANE_TYPE_PRIMARY`
const PRIMARY_PLANE: u64 = 1;

struct Card(OwnedFd);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for Card {}
impl drm::control::Device for Card {}

fn drm_err(call: &'static str) -> impl FnOnce(io::Error) -> Error {
    move |e| {
        // The device was given to another process, on a switch to another virtual terminal.
        if matches!(
            e.raw_os_error(),
            Some(libc_errno::EACCES | libc_errno::EPERM)
        ) {
            Error::Unavailable
        } else {
            Error::platform(call, e)
        }
    }
}

mod libc_errno {
    pub const EPERM: i32 = rustix::io::Errno::PERM.raw_os_error();
    pub const EACCES: i32 = rustix::io::Errno::ACCESS.raw_os_error();
}

/// Wait for `fd` to have something to read, `false` when it still doesn't after `timeout`.
fn wait_readable(fd: impl AsFd, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let left = Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: left.subsec_nanos().into(),
        };
        match rustix::event::poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&left)) {
            Ok(ready) => return ready > 0,
            // A signal: wait for the time left.
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

/// A dumb buffer registered as a framebuffer, mapped in memory.
struct Frame {
    dumb: DumbBuffer,
    fb: framebuffer::Handle,
    map: NonNull<u32>,
    len: usize,
}

/// The atomic properties to show a buffer on the primary plane.
struct Atomic {
    plane: plane::Handle,
    crtc: crtc::Handle,
    mode_blob: u64,
    connector_crtc_id: property::Handle,
    crtc_active: property::Handle,
    crtc_mode_id: property::Handle,
    plane_fb_id: property::Handle,
    plane_crtc_id: property::Handle,
    plane_src: [property::Handle; 4],
    plane_crtc: [property::Handle; 4],
    plane_damage: Option<property::Handle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flip {
    Atomic,
    Legacy,
    /// The driver can't flip: a single buffer is shown, and written while it is.
    None,
}

/// Which buffers the screen uses: the shown one, and the one a flip will show.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Screen {
    shown: Option<usize>,
    queued: Option<usize>,
}

impl Screen {
    fn is_free(&self, index: usize) -> bool {
        self.shown != Some(index) && self.queued != Some(index)
    }

    fn flipped(&mut self) {
        if let Some(queued) = self.queued.take() {
            self.shown = Some(queued);
        }
    }
}

pub(crate) struct KmsBackend {
    frames: Vec<Frame>,
    screen: Screen,
    /// Set the mode with the next frame: at the first, and when the device came back.
    modeset: bool,
    flip: Flip,
    atomic: Option<Atomic>,
    connector: connector::Handle,
    crtc: crtc::Handle,
    mode: Mode,
    /// What the CRTC showed before, restored on drop.
    saved: crtc::Info,
    card: Card,
}

impl KmsBackend {
    pub fn new(device: OwnedFd) -> Result<Self> {
        let card = Card(device);
        // Fails when the process can't be master: the mode setting tells it then.
        let _ = card.acquire_master_lock();
        let resources = card
            .resource_handles()
            .map_err(drm_err("drmModeGetResources"))?;

        let connector = resources
            .connectors()
            .iter()
            .filter_map(|&handle| card.get_connector(handle, false).ok())
            .find(|info| info.state() == connector::State::Connected && !info.modes().is_empty())
            .ok_or_else(|| Error::platform("drmModeGetConnector", "no screen is connected"))?;
        let mode = *connector
            .modes()
            .iter()
            .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .unwrap_or(&connector.modes()[0]);

        // The CRTC driving the screen, or the first one that can.
        let current = connector
            .current_encoder()
            .and_then(|encoder| card.get_encoder(encoder).ok())
            .and_then(|encoder| encoder.crtc());
        let crtc = current
            .or_else(|| {
                connector
                    .encoders()
                    .iter()
                    .filter_map(|&encoder| card.get_encoder(encoder).ok())
                    .flat_map(|encoder| resources.filter_crtcs(encoder.possible_crtcs()))
                    .next()
            })
            .ok_or_else(|| Error::platform("drmModeGetEncoder", "no CRTC can drive the screen"))?;
        let saved = card.get_crtc(crtc).map_err(drm_err("drmModeGetCrtc"))?;

        let atomic = card
            .set_client_capability(ClientCapability::UniversalPlanes, true)
            .and_then(|()| card.set_client_capability(ClientCapability::Atomic, true))
            .ok()
            .and_then(|()| Atomic::new(&card, connector.handle(), crtc, mode));
        Ok(Self {
            frames: Vec::new(),
            screen: Screen::default(),
            modeset: true,
            flip: if atomic.is_some() {
                Flip::Atomic
            } else {
                Flip::Legacy
            },
            atomic,
            connector: connector.handle(),
            crtc,
            mode,
            saved,
            card,
        })
    }

    fn mode_size(&self) -> (u32, u32) {
        let (width, height) = self.mode.size();
        (u32::from(width), u32::from(height))
    }

    fn create_frame(&self) -> Result<Frame> {
        let (width, height) = self.mode_size();
        let dumb = self
            .card
            .create_dumb_buffer((width, height), DrmFourcc::Xrgb8888, 32)
            .map_err(drm_err("DRM_IOCTL_MODE_CREATE_DUMB"))?;
        let frame = (|| {
            let fb = self
                .card
                .add_framebuffer(&dumb, 24, 32)
                .map_err(drm_err("drmModeAddFB"))?;
            let map = drm_ffi::mode::dumbbuffer::map(self.card.as_fd(), dumb.handle().into(), 0, 0)
                .map_err(drm_err("DRM_IOCTL_MODE_MAP_DUMB"));
            let map = map.and_then(|map| {
                let len = dumb.pitch() as usize * height as usize;
                // SAFETY: the offset the kernel gave to map this dumb buffer.
                let ptr = unsafe {
                    rustix::mm::mmap(
                        core::ptr::null_mut(),
                        len,
                        ProtFlags::READ | ProtFlags::WRITE,
                        MapFlags::SHARED,
                        &self.card,
                        map.offset,
                    )
                }
                .map_err(|e| Error::platform("mmap", e))?;
                Ok((
                    NonNull::new(ptr.cast()).expect("mmap never returns null"),
                    len,
                ))
            });
            match map {
                Ok((map, len)) => Ok((fb, map, len)),
                Err(e) => {
                    let _ = self.card.destroy_framebuffer(fb);
                    Err(e)
                }
            }
        })();
        match frame {
            Ok((fb, map, len)) => Ok(Frame { dumb, fb, map, len }),
            Err(e) => {
                let _ = self.card.destroy_dumb_buffer(dumb);
                Err(e)
            }
        }
    }

    fn release_frames(&mut self) {
        self.wait_flip();
        for frame in self.frames.drain(..) {
            // SAFETY: mapped with this length in `create_frame`, no frame borrows it anymore.
            let _ = unsafe { rustix::mm::munmap(frame.map.as_ptr().cast(), frame.len) };
            let _ = self.card.destroy_framebuffer(frame.fb);
            let _ = self.card.destroy_dumb_buffer(frame.dumb);
        }
        self.screen = Screen::default();
        self.modeset = true;
    }

    /// Wait for the queued flip, if any, to be on screen.
    fn wait_flip(&mut self) {
        while self.screen.queued.is_some() {
            // A flip happens within a refresh: a second without one means the device is gone.
            let events = if wait_readable(&self.card, Duration::from_secs(1)) {
                match self.card.receive_events() {
                    // A signal, not a failure of the device.
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    events => events.ok(),
                }
            } else {
                None
            };
            let Some(events) = events else {
                // The flip is lost: consider it done.
                self.screen.flipped();
                return;
            };
            for event in events {
                if let Event::PageFlip(flip) = event
                    && flip.crtc == self.crtc
                {
                    self.screen.flipped();
                }
            }
        }
    }

    fn set_mode(&mut self, index: usize) -> Result<()> {
        let fb = self.frames[index].fb;
        match &self.atomic {
            Some(atomic) => {
                let mut request = atomic.show(fb, self.mode_size());
                request.add_property(
                    self.connector,
                    atomic.connector_crtc_id,
                    property::Value::CRTC(Some(self.crtc)),
                );
                request.add_property(
                    self.crtc,
                    atomic.crtc_active,
                    property::Value::Boolean(true),
                );
                request.add_property(
                    self.crtc,
                    atomic.crtc_mode_id,
                    property::Value::Blob(atomic.mode_blob),
                );
                self.card
                    .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, request)
                    .map_err(drm_err("drmModeAtomicCommit"))?;
            }
            None => self
                .card
                .set_crtc(
                    self.crtc,
                    Some(fb),
                    (0, 0),
                    &[self.connector],
                    Some(self.mode),
                )
                .map_err(drm_err("drmModeSetCrtc"))?,
        }
        self.screen = Screen {
            shown: Some(index),
            queued: None,
        };
        Ok(())
    }

    fn flip_to(&mut self, index: usize, damage: Region) -> Result<()> {
        let fb = self.frames[index].fb;
        match self.flip {
            Flip::Atomic => {
                let atomic = self.atomic.as_ref().expect("atomic flip");
                let mut request = AtomicModeReq::new();
                request.add_property(
                    atomic.plane,
                    atomic.plane_fb_id,
                    property::Value::Framebuffer(Some(fb)),
                );
                // Destroyed once committed: the commit keeps its own reference.
                let clips = match atomic.plane_damage {
                    Some(prop) => {
                        // An array of `drm_mode_rect`.
                        let mut rects: Vec<u8> = damage
                            .into_iter()
                            .flat_map(|rect| [rect.x, rect.y, rect.right(), rect.bottom()])
                            .flat_map(|edge| (edge as i32).to_ne_bytes())
                            .collect();
                        let blob =
                            drm_ffi::mode::create_property_blob(self.card.as_fd(), &mut rects)
                                .map_err(drm_err("drmModeCreatePropertyBlob"))?;
                        let blob = u64::from(blob.blob_id);
                        request.add_property(atomic.plane, prop, property::Value::Blob(blob));
                        Some(blob)
                    }
                    None => None,
                };
                let result = self.card.atomic_commit(
                    AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::PAGE_FLIP_EVENT,
                    request,
                );
                if let Some(blob) = clips {
                    let _ = self.card.destroy_property_blob(blob);
                }
                result.map_err(drm_err("drmModeAtomicCommit"))?;
                self.screen.queued = Some(index);
            }
            Flip::Legacy => {
                match self
                    .card
                    .page_flip(self.crtc, fb, PageFlipFlags::EVENT, None)
                {
                    Ok(()) => self.screen.queued = Some(index),
                    // A driver without flips: show this buffer, and keep writing it.
                    Err(e) if e.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) => {
                        self.flip = Flip::None;
                        self.set_mode(index)?;
                    }
                    Err(e) => return Err(drm_err("drmModePageFlip")(e)),
                }
            }
            Flip::None => {
                let clips: Vec<ClipRect> = damage
                    .into_iter()
                    .map(|rect| {
                        ClipRect::new(
                            rect.x as u16,
                            rect.y as u16,
                            rect.right() as u16,
                            rect.bottom() as u16,
                        )
                    })
                    .collect();
                // Drivers that scan out the buffer itself don't need it, and may not implement it.
                if let Err(e) = self.card.dirty_framebuffer(fb, &clips)
                    && e.raw_os_error() != Some(rustix::io::Errno::NOSYS.raw_os_error())
                {
                    return Err(drm_err("drmModeDirtyFB")(e));
                }
            }
        }
        Ok(())
    }
}

/// The properties of `handle`: their values, and their handles by name.
fn properties<H: ResourceHandle>(
    card: &Card,
    handle: H,
) -> Option<(
    drm::control::PropertyValueSet,
    HashMap<String, property::Info>,
)> {
    let values = card.get_properties(handle).ok()?;
    let names = values.as_hashmap(card).ok()?;
    Some((values, names))
}

impl Atomic {
    fn new(
        card: &Card,
        connector: connector::Handle,
        crtc: crtc::Handle,
        mode: Mode,
    ) -> Option<Self> {
        let resources = card.resource_handles().ok()?;
        let (_, connector_props) = properties(card, connector)?;
        let (_, crtc_props) = properties(card, crtc)?;
        // The primary plane of the CRTC, which covers it.
        let (plane, plane_props) = card
            .plane_handles()
            .ok()?
            .into_iter()
            .filter(|&plane| {
                card.get_plane(plane).is_ok_and(|info| {
                    resources
                        .filter_crtcs(info.possible_crtcs())
                        .contains(&crtc)
                })
            })
            .find_map(|plane| {
                let (values, names) = properties(card, plane)?;
                let kind = names.get("type")?.handle();
                let primary = values
                    .iter()
                    .any(|(&handle, &value)| handle == kind && value == PRIMARY_PLANE);
                primary.then_some((plane, names))
            })?;
        let get = |props: &HashMap<String, property::Info>, name: &str| {
            props.get(name).map(property::Info::handle)
        };
        let atomic = (|| {
            Some(Self {
                plane,
                crtc,
                mode_blob: 0,
                connector_crtc_id: get(&connector_props, "CRTC_ID")?,
                crtc_active: get(&crtc_props, "ACTIVE")?,
                crtc_mode_id: get(&crtc_props, "MODE_ID")?,
                plane_fb_id: get(&plane_props, "FB_ID")?,
                plane_crtc_id: get(&plane_props, "CRTC_ID")?,
                plane_src: [
                    get(&plane_props, "SRC_X")?,
                    get(&plane_props, "SRC_Y")?,
                    get(&plane_props, "SRC_W")?,
                    get(&plane_props, "SRC_H")?,
                ],
                plane_crtc: [
                    get(&plane_props, "CRTC_X")?,
                    get(&plane_props, "CRTC_Y")?,
                    get(&plane_props, "CRTC_W")?,
                    get(&plane_props, "CRTC_H")?,
                ],
                plane_damage: get(&plane_props, "FB_DAMAGE_CLIPS"),
            })
        })()?;
        let Ok(property::Value::Blob(mode_blob)) =
            card.create_property_blob(&drm_ffi::drm_mode_modeinfo::from(mode))
        else {
            return None;
        };
        Some(Self {
            mode_blob,
            ..atomic
        })
    }

    /// Show `fb` on the whole CRTC.
    fn show(&self, fb: framebuffer::Handle, (width, height): (u32, u32)) -> AtomicModeReq {
        let mut request = AtomicModeReq::new();
        request.add_property(
            self.plane,
            self.plane_fb_id,
            property::Value::Framebuffer(Some(fb)),
        );
        request.add_property(
            self.plane,
            self.plane_crtc_id,
            property::Value::CRTC(Some(self.crtc)),
        );
        // The source is in 16.16 fixed point.
        let src = [0, 0, u64::from(width) << 16, u64::from(height) << 16];
        let dst = [0, 0, u64::from(width), u64::from(height)];
        for (&prop, value) in self.plane_src.iter().zip(src) {
            request.add_property(self.plane, prop, property::Value::UnsignedRange(value));
        }
        for (&prop, value) in self.plane_crtc.iter().zip(dst) {
            request.add_property(self.plane, prop, property::Value::UnsignedRange(value));
        }
        request
    }
}

impl Drop for KmsBackend {
    fn drop(&mut self) {
        self.wait_flip();
        // Give the screen back as it was, the console for example, before destroying the buffer it
        // shows, which would turn it off.
        let _ = self.card.set_crtc(
            self.crtc,
            self.saved.framebuffer(),
            self.saved.position(),
            &[self.connector],
            self.saved.mode(),
        );
        self.release_frames();
        if let Some(atomic) = &self.atomic {
            let _ = self.card.destroy_property_blob(atomic.mode_blob);
        }
        let _ = self.card.release_master_lock();
    }
}

impl Backend for KmsBackend {
    fn format(&self) -> Format {
        Format::Bgra8
    }

    fn native_size(&self) -> Option<(u32, u32)> {
        Some(self.mode_size())
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        // The mode decides the size: scaling would be a GPU's work.
        if (width, height) != self.mode_size() {
            return Err(Error::InvalidSize { width, height });
        }
        self.release_frames();
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        let index = if self.flip == Flip::None {
            // The single buffer, shown while written.
            match self.screen.shown {
                Some(index) => index,
                None => self.free_frame()?,
            }
        } else {
            self.free_frame()?
        };
        let frame = &self.frames[index];
        Ok(Some(Acquired {
            index: index as u8,
            ptr: frame.map.as_ptr(),
            stride: frame.dumb.pitch() / 4,
            // Not promised zero-filled when new.
            contents: Contents::History,
        }))
    }

    fn present(&mut self, index: u8, damage: Region) -> Result<()> {
        let index = index as usize;
        // A single flip in flight: the kernel refuses another one.
        self.wait_flip();
        let result = if self.modeset {
            self.set_mode(index)
        } else if damage.is_empty() {
            // Nothing changed: the buffer on screen is the same.
            return Ok(());
        } else {
            self.flip_to(index, damage)
        };
        match result {
            Ok(()) => {
                self.modeset = false;
                Ok(())
            }
            Err(Error::Unavailable) => {
                // Set the mode again once the device is back.
                self.modeset = true;
                self.screen = Screen::default();
                Err(Error::Unavailable)
            }
            Err(e) => Err(e),
        }
    }
}

impl KmsBackend {
    /// A buffer neither on screen nor queued, waiting for the queued flip when all are.
    fn free_frame(&mut self) -> Result<usize> {
        loop {
            if let Some(index) = (0..self.frames.len()).find(|&i| self.screen.is_free(i)) {
                return Ok(index);
            }
            if self.frames.len() < BUFFERS {
                self.frames.push(self.create_frame()?);
                return Ok(self.frames.len() - 1);
            }
            self.wait_flip();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flip_frees_the_shown_buffer() {
        let mut screen = Screen {
            shown: Some(0),
            queued: Some(1),
        };
        assert!(!screen.is_free(0) && !screen.is_free(1), "both in use");
        assert!(screen.is_free(2), "a third one");
        screen.flipped();
        assert_eq!(
            screen,
            Screen {
                shown: Some(1),
                queued: None
            }
        );
        assert!(screen.is_free(0), "replaced");
    }

    #[test]
    fn a_flip_without_queue_keeps_the_screen() {
        let mut screen = Screen {
            shown: Some(0),
            queued: None,
        };
        screen.flipped();
        assert_eq!(screen.shown, Some(0));
    }

    unsafe extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
        fn pthread_self() -> usize;
        fn pthread_kill(thread: usize, signum: i32) -> i32;
    }

    extern "C" fn ignore(_: i32) {}

    #[test]
    fn a_signal_does_not_end_the_wait() {
        use std::{io::Write as _, os::unix::net::UnixStream, sync::mpsc, thread};

        // `SIGUSR1`, on every architecture but MIPS.
        let sigusr1 = 10;
        // SAFETY: a handler that does nothing, for a signal the tests don't use elsewhere.
        unsafe { signal(sigusr1, ignore) };
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (send_id, id) = mpsc::channel();
        let waiter = thread::Builder::new()
            .name("waiter".to_owned())
            .spawn(move || {
                // SAFETY: no precondition.
                send_id.send(unsafe { pthread_self() }).unwrap();
                wait_readable(&reader, Duration::from_secs(10))
            })
            .unwrap();
        let id = id.recv().unwrap();
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(5));
            // SAFETY: the thread is not joined yet, so its id is valid.
            unsafe { pthread_kill(id, sigusr1) };
        }
        assert!(!waiter.is_finished(), "ended by a signal");
        writer.write_all(b"flip").unwrap();
        assert!(waiter.join().unwrap(), "readable");
    }

    #[test]
    fn the_wait_times_out() {
        let (reader, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!wait_readable(&reader, Duration::from_millis(10)));
    }
}
