//! `wl_shm` buffers in memfd, as many as the compositor holds, damaged with `damage_buffer`.

use std::{
    os::fd::AsFd as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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

/// Read the events already in the socket, if any, without blocking.
fn read_available(conn: &Connection) {
    let Some(guard) = conn.prepare_read() else {
        return;
    };
    // `read` waits for the other threads that prepared a read, and an idle one only reads when
    // events arrive: without any, the read is canceled by dropping the guard.
    let mut fds = [PollFd::from_borrowed_fd(
        guard.connection_fd(),
        PollFlags::IN,
    )];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let readable = rustix::event::poll(&mut fds, Some(&now)).is_ok_and(|ready| ready > 0);
    if readable {
        // `WouldBlock` when another thread read them first.
        let _ = guard.read();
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

    /// Handle the releases already sent by the compositor, without blocking.
    fn poll_releases(&mut self) -> Result<()> {
        self.flush()?;
        read_available(&self.conn);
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

    fn acquire(&mut self) -> Result<Acquired> {
        self.poll_releases()?;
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
            self.queue
                .blocking_dispatch(&mut State)
                .map_err(|e| Error::platform("wl_display_dispatch", e))?;
        };
        Ok(Acquired {
            index: index as u8,
            ptr: self.buffers[index].memory.as_ptr(),
            stride: self.size.0,
            contents,
        })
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
    use std::{os::unix::net::UnixStream, sync::mpsc, thread, time::Duration};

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
                    read_available(&conn);
                    let _ = done.send(());
                }
            })
            .unwrap();
        let result = returned.recv_timeout(Duration::from_secs(2));
        // Lets a blocked reader go, for the test to fail instead of hanging.
        drop(idle_reader);
        reader.join().unwrap();
        assert!(result.is_ok(), "blocked by the other reader");
    }
}
