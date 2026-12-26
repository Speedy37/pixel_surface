//! `wl_shm` buffers in memfd, as many as the compositor holds, damaged with `damage_buffer`.

use std::{
    os::fd::AsFd as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use raw_window_handle::{WaylandDisplayHandle, WaylandWindowHandle};
use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy as _, QueueHandle,
    backend::{Backend as WlBackend, ObjectId, WaylandError},
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};

use crate::{
    Acquired, Alpha, Backend, Contents, Error, Format, MAX_BUFFERS, Region, Result,
    shm::SharedMemory,
};

struct State;

struct ShmBuffer {
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    /// Set from the commit until the compositor releases the buffer.
    busy: Arc<AtomicBool>,
    memory: SharedMemory,
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

pub(crate) struct WaylandBackend {
    buffers: Vec<ShmBuffer>,
    surface: wl_surface::WlSurface,
    shm: wl_shm::WlShm,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    format: wl_shm::Format,
    size: (u32, u32),
    // Dropped last, the proxies above borrowing it.
    conn: Connection,
}

/// How long to wait for the compositor to release a buffer.
const WAIT_FOR_RELEASE: Duration = Duration::from_millis(100);

/// Read the events of the socket, waiting for some up to `timeout`.
fn read_events(conn: &Connection, timeout: Duration) -> Result<(), WaylandError> {
    let Some(guard) = conn.prepare_read() else {
        // Events are already there, to dispatch.
        return Ok(());
    };
    // `read` waits for the other threads that prepared a read, and an idle one only reads when
    // events arrive: without any, the read is canceled by dropping the guard.
    let mut fds = [PollFd::from_borrowed_fd(
        guard.connection_fd(),
        PollFlags::IN,
    )];
    let timeout = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let readable = rustix::event::poll(&mut fds, Some(&timeout)).is_ok_and(|ready| ready > 0);
    if !readable {
        return Ok(());
    }
    match guard.read() {
        // Another thread read them first.
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        result => result.map(|_| ()),
    }
}

impl WaylandBackend {
    pub fn new(
        window: WaylandWindowHandle,
        display: WaylandDisplayHandle,
        alpha: Alpha,
    ) -> Result<Self> {
        // SAFETY: the display pointer stays valid while the window, kept by the surface, lives.
        let backend = unsafe { WlBackend::from_foreign_display(display.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) =
            registry_queue_init::<State>(&conn).map_err(|e| Error::platform("wl_registry", e))?;
        let qh = queue.handle();
        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| Error::platform("wl_shm", e))?;
        // SAFETY: the surface pointer is a live `wl_surface` of this display.
        let id = unsafe {
            ObjectId::from_ptr(
                wl_surface::WlSurface::interface(),
                window.surface.as_ptr().cast(),
            )
        }
        .map_err(|e| Error::platform("wl_surface", e))?;
        let surface = wl_surface::WlSurface::from_id(&conn, id)
            .map_err(|e| Error::platform("wl_surface", e))?;
        let format = match alpha {
            Alpha::Opaque => wl_shm::Format::Xrgb8888,
            Alpha::Premultiplied => wl_shm::Format::Argb8888,
        };
        Ok(Self {
            buffers: Vec::new(),
            surface,
            shm,
            queue,
            qh,
            format,
            size: (0, 0),
            conn,
        })
    }

    /// Send the requests, those that don't fit in the socket being sent at the next flush.
    fn flush(&self) -> Result<()> {
        match self.conn.flush() {
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            result => result.map_err(|e| Error::platform("wl_display_flush", e)),
        }
    }

    /// Handle the releases sent by the compositor, waiting for an event up to `timeout`.
    fn poll_releases(&mut self, timeout: Duration) -> Result<()> {
        self.flush()?;
        read_events(&self.conn, timeout).map_err(|e| Error::platform("wl_display_read", e))?;
        self.queue
            .dispatch_pending(&mut State)
            .map_err(|e| Error::platform("wl_display_dispatch", e))?;
        Ok(())
    }

    fn create_buffer(&self) -> Result<ShmBuffer> {
        let (width, height) = self.size;
        let bytes = width as usize * height as usize * 4;
        let memory = SharedMemory::new(bytes)?;
        let pool = self
            .shm
            .create_pool(memory.fd.as_fd(), bytes as i32, &self.qh, ());
        let busy = Arc::new(AtomicBool::new(false));
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            width as i32 * 4,
            self.format,
            &self.qh,
            busy.clone(),
        );
        Ok(ShmBuffer {
            pool,
            buffer,
            busy,
            memory,
        })
    }
}

impl Backend for WaylandBackend {
    fn format(&self) -> Format {
        Format::Bgra8
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        // The size of a pool is an `i32`.
        if i32::try_from(u64::from(width) * u64::from(height) * 4).is_err() {
            return Err(Error::InvalidSize { width, height });
        }
        self.buffers.clear();
        self.size = (width, height);
        Ok(())
    }

    fn acquire(&mut self) -> Result<Option<Acquired>> {
        self.poll_releases(Duration::ZERO)?;
        let deadline = Instant::now() + WAIT_FOR_RELEASE;
        let mut contents = Contents::History;
        let index = loop {
            if let Some(index) = self
                .buffers
                .iter()
                .position(|b| !b.busy.load(Ordering::Acquire))
            {
                break index;
            }
            if self.buffers.len() < MAX_BUFFERS {
                self.buffers.push(self.create_buffer()?);
                // A new memfd reads as zeros.
                contents = Contents::Zeroed;
                break self.buffers.len() - 1;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.poll_releases(left)?;
        };
        Ok(Some(Acquired {
            index: index as u8,
            ptr: self.buffers[index].memory.as_ptr(),
            stride: self.size.0,
            contents,
        }))
    }

    fn present(&mut self, index: u8, damage: Region) -> Result<()> {
        let buffer = &self.buffers[index as usize];
        buffer.busy.store(true, Ordering::Release);
        self.surface.attach(Some(&buffer.buffer), 0, 0);
        if self.surface.version() >= 4 {
            for rect in damage {
                self.surface.damage_buffer(
                    rect.x as i32,
                    rect.y as i32,
                    rect.width as i32,
                    rect.height as i32,
                );
            }
        } else {
            // The surface coordinates depend on the buffer scale and transform, unknown here.
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
        }
        self.surface.commit();
        self.flush()
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            busy.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixStream, sync::mpsc, thread};

    use super::*;

    /// Another reader of the display, like the clipboard thread of egui, waits for events.
    #[test]
    fn reading_does_not_wait_for_an_idle_reader() {
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).expect("needs libwayland-client");
        let idle_reader = conn.prepare_read().expect("no event is pending");

        let (done, returned) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("reader".to_owned())
            .spawn({
                let conn = conn.clone();
                move || {
                    let _ = done.send(read_events(&conn, Duration::ZERO).is_ok());
                }
            })
            .unwrap();
        let result = returned.recv_timeout(Duration::from_secs(2));
        // Lets a blocked reader go, for the test to fail instead of hanging.
        drop(idle_reader);
        reader.join().unwrap();
        assert_eq!(result, Ok(true), "blocked by the other reader");
    }

    #[test]
    fn waiting_for_events_ends() {
        let (client, server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).expect("needs libwayland-client");
        let start = Instant::now();
        read_events(&conn, Duration::from_millis(20)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(20), "waited");
        drop(server);
        assert!(
            read_events(&conn, Duration::from_millis(20)).is_err(),
            "the compositor is gone"
        );
    }
}
