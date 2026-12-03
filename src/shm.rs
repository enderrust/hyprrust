//! Shared-memory buffers backing the layer surfaces.

use std::{
    error::Error,
    fs::{self, File, OpenOptions},
    io::{self},
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
    process,
    time::{SystemTime, UNIX_EPOCH},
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
    pub(crate) ptr: *mut libc::c_void,
    pub(crate) len: usize,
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

/// RAII guard that removes the temporary shm file when it goes out of scope.
///
/// The file is unlinked as soon as the compositor has the pool descriptor.
/// The open `File` and `Mapping` keep the memory alive afterwards.
pub(crate) struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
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
/// 1. Create and size a temporary file.
/// 2. `mmap` it read/write so the client can draw pixels.
/// 3. Give the file descriptor to `wl_shm`, create one ARGB8888 buffer, and
///    destroy the pool.
/// 4. Unlink the temporary name; the open file and mapping keep it alive.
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

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();

    let path = std::env::temp_dir().join(format!("hyprrust-{}-{nonce}.shm", process::id()));

    let temp_path = TempPath(path.clone());

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;

    file.set_len(size as u64)?;

    let mapping = Mapping::new(&file, size as usize)?;

    let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());
    drop(temp_path);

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
