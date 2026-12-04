//! Shared-memory buffer allocation and ownership.

use std::{
    error::Error,
    fs::File,
    io,
    os::fd::{AsFd, AsRawFd, FromRawFd},
};

use wayland_client::{
    Dispatch, QueueHandle,
    protocol::{wl_buffer, wl_shm},
};

use crate::state::State;

/// A shared-memory mapping owned by one `ShmBuffer`.
///
/// `Drop` unmaps the region. The mapping stays valid while the backing file
/// descriptor remains open in `ShmBuffer`.
pub(crate) struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    /// Maps `len` bytes of `file` read/write and shared with the compositor.
    fn new(file: &File, len: usize) -> Result<Self, Box<dyn Error>> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };

        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }

        Ok(Self { ptr, len })
    }

    /// Mutable view of the mapped pixels.
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

/// Creates an anonymous, sized memory file.
///
/// `memfd_create` has no filesystem name, so there is nothing to unlink, no
/// dependency on `/tmp`, and nothing left behind if the process dies.
fn create_memfd(len: u64) -> io::Result<File> {
    let fd = unsafe { libc::memfd_create(c"hyprrust-shm".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(len)?;
    Ok(file)
}

/// One Wayland shared-memory buffer and everything that keeps it valid.
///
/// The `wl_buffer` proxy is destroyed during shutdown. The file and mapping
/// are dropped with this struct after the proxy is destroyed.
pub(crate) struct ShmBuffer {
    pub(crate) proxy: wl_buffer::WlBuffer,
    pub(crate) _file: File,
    pub(crate) mapping: Mapping,
    pub(crate) width: u32,
    pub(crate) height: u32,
}
/// Allocates one shared-memory buffer at `width` x `height`.
///
/// The flow is:
/// 1. Create and size an anonymous memory file.
/// 2. `mmap` it read/write so the client can draw pixels.
/// 3. Give the file descriptor to `wl_shm`, create one ARGB8888 buffer, and
///    destroy the pool.
///
/// The returned `ShmBuffer` owns the proxy, file, and mapping.
pub(crate) fn create_shm_buffer<D>(
    shm: &wl_shm::WlShm,
    width: u32,
    height: u32,
    qh: &QueueHandle<State>,
    user_data: D,
) -> Result<ShmBuffer, Box<dyn Error>>
where
    D: Send + Sync + 'static,
    State: Dispatch<wl_buffer::WlBuffer, D>,
{
    // Keep dimensions within the range expected by the fixed bar layout and
    // the 32-bit offset arithmetic in `fill_rect`.
    let width = width.clamp(1, 4096);
    let height = height.clamp(1, 4096);

    let stride = width
        .checked_mul(4)
        .ok_or_else(|| io::Error::other("Stride overflow"))?;

    let size = stride
        .checked_mul(height)
        .ok_or_else(|| io::Error::other("Buffer size overflow"))?;

    let size_i32 = i32::try_from(size)?;

    let file = create_memfd(u64::from(size))?;
    let mapping = Mapping::new(&file, size as usize)?;

    let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());

    let proxy = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        wl_shm::Format::Argb8888,
        qh,
        user_data,
    );

    pool.destroy();

    Ok(ShmBuffer {
        proxy,
        _file: file,
        mapping,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, SeekFrom};

    use super::*;

    #[test]
    fn memfd_is_sized_mapped_and_shared_with_the_file() {
        let mut file = create_memfd(4096).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 4096);

        let mut mapping = Mapping::new(&file, 4096).unwrap();
        mapping.bytes_mut()[..4].copy_from_slice(&[1, 2, 3, 4]);
        mapping.bytes_mut()[4095] = 9;

        let mut head = [0u8; 4];
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut head).unwrap();
        assert_eq!(head, [1, 2, 3, 4]);

        file.seek(SeekFrom::Start(4095)).unwrap();
        let mut tail = [0u8; 1];
        file.read_exact(&mut tail).unwrap();
        assert_eq!(tail, [9]);
    }
}
