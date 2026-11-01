//! Memory shared with the display server, which maps the file of the buffer too.

use std::{os::fd::OwnedFd, ptr::NonNull};

use rustix::mm::{MapFlags, ProtFlags};

use crate::{Error, Result};

pub(crate) struct SharedMemory {
    /// The file the server maps.
    pub fd: OwnedFd,
    map: NonNull<u32>,
    bytes: usize,
}

impl SharedMemory {
    pub fn new(bytes: usize) -> Result<Self> {
        Self::map(create_file()?, bytes)
    }

    fn map(fd: OwnedFd, bytes: usize) -> Result<Self> {
        rustix::fs::ftruncate(&fd, bytes as u64).map_err(|e| Error::platform("ftruncate", e))?;
        // SAFETY: a fresh shared mapping of the whole file.
        let map = unsafe {
            rustix::mm::mmap(
                core::ptr::null_mut(),
                bytes,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(|e| Error::platform("mmap", e))?;
        Ok(Self {
            fd,
            map: NonNull::new(map.cast()).expect("mmap never returns null"),
            bytes,
        })
    }

    pub fn as_ptr(&self) -> *mut u32 {
        self.map.as_ptr()
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        // SAFETY: the mapping was created with this length, and no frame borrows it anymore.
        let _ = unsafe { rustix::mm::munmap(self.map.as_ptr().cast(), self.bytes) };
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn create_file() -> Result<OwnedFd> {
    rustix::fs::memfd_create(c"pixel_surface", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|e| Error::platform("memfd_create", e))
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn create_file() -> Result<OwnedFd> {
    posix_shm_file()
}

/// A POSIX shared memory object, unlinked once open: only the file descriptor keeps it.
#[cfg(any(test, not(any(target_os = "linux", target_os = "freebsd"))))]
fn posix_shm_file() -> Result<OwnedFd> {
    use std::sync::atomic::{AtomicU32, Ordering};

    use rustix::{fs::Mode, io::Errno, shm::OFlags};

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    loop {
        // Unique in this process, and between processes by the pid.
        let name = format!(
            "/pixel_surface-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        // `CLOEXEC` is implied by `shm_open`.
        match rustix::shm::open(
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => {
                let _ = rustix::shm::unlink(name.as_str());
                return Ok(fd);
            }
            // Left by a crashed process of the same pid.
            Err(Errno::EXIST) => {}
            Err(e) => return Err(Error::platform("shm_open", e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server sees what we write: another mapping of the file has it.
    fn shared(fd: OwnedFd) {
        let memory = SharedMemory::map(fd, 4096).unwrap();
        // SAFETY: inside the mapping.
        unsafe { memory.as_ptr().add(10).write(0x1234_5678) };
        let other = SharedMemory::map(memory.fd.try_clone().unwrap(), 4096).unwrap();
        // SAFETY: inside the mapping.
        assert_eq!(unsafe { other.as_ptr().add(10).read() }, 0x1234_5678);
    }

    #[test]
    fn file_is_shared() {
        shared(create_file().unwrap());
    }

    #[test]
    fn posix_file_is_shared() {
        shared(posix_shm_file().unwrap());
    }
}
