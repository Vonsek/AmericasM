//! Stateless `OpenBulk` / bounded `ReadBulk` and non-blocking `AsyncBulkQueue` worker
//! (zero render-thread I/O blocking per `performance design guidelines` §4.1).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use crate::VfsError;
use crate::mount::{AssetCategory, MountTable};

/// Maximum single `read_bulk` transfer size (4 MiB).
pub const MAX_READ_BULK_BYTES: usize = 4 * 1024 * 1024;

/// Maximum pending jobs buffered in [`AsyncBulkQueue`] before immediate backpressure (`QueueFull`).
pub const MAX_ASYNC_BULK_QUEUE_DEPTH: usize = 256;

/// Stateless bulk handle returned by [`MountTable::open_bulk`] (no mutable seek cursor!).
///
/// Holds an immutable shared `Arc<File>` opened once so subsequent [`read_bulk`] calls perform
/// stateless positional OS reads (`seek_read` / `read_at`) with zero `CreateFile`/`CloseHandle`
/// syscalls and zero lock contention across streaming threads.
#[derive(Clone, Debug)]
pub struct BulkHandle {
    pub virtual_path: String,
    pub category: AssetCategory,
    pub blake3_hex: String,
    pub size_bytes: u64,
    pub disk_path: PathBuf,
    cached_file: Option<Arc<File>>,
}

impl PartialEq for BulkHandle {
    fn eq(&self, other: &Self) -> bool {
        self.virtual_path == other.virtual_path
            && self.category == other.category
            && self.blake3_hex == other.blake3_hex
            && self.size_bytes == other.size_bytes
            && self.disk_path == other.disk_path
    }
}

impl Eq for BulkHandle {}

impl MountTable {
    /// Opens a stateless [`BulkHandle`] for a mounted virtual stream path, caching an immutable
    /// read-only OS file handle for fast positional [`read_bulk`] reads.
    ///
    /// On Windows, opens with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` so an open
    /// handle never triggers `ERROR_SHARING_VIOLATION` during cache replacement or cleanup.
    pub fn open_bulk(&self, virtual_path: &str) -> Result<BulkHandle, VfsError> {
        let entry = self.resolve(virtual_path)?;
        let cached_file = open_shared_read_only(&entry.cached_disk_path)
            .ok()
            .map(Arc::new);
        Ok(BulkHandle {
            virtual_path: entry.virtual_path,
            category: entry.category,
            blake3_hex: entry.blake3_hex,
            size_bytes: entry.size_bytes,
            disk_path: entry.cached_disk_path,
            cached_file,
        })
    }
}

fn open_shared_read_only(path: &std::path::Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (0x1) | FILE_SHARE_WRITE (0x2) | FILE_SHARE_DELETE (0x4)
        opts.share_mode(0x7);
    }
    opts.open(path)
}

/// Performs a stateless positional read at `offset` into `dst` (bounded by [`MAX_READ_BULK_BYTES`]).
/// Uses lock-free positional OS I/O (`FileExt::seek_read` on Windows / `FileExt::read_at` on Unix)
/// against the cached handle so repeated streaming reads pay zero open/close syscall overhead.
pub fn read_bulk(handle: &BulkHandle, offset: u64, dst: &mut [u8]) -> Result<usize, VfsError> {
    if dst.len() > MAX_READ_BULK_BYTES {
        return Err(VfsError::ReadTooLarge {
            requested: dst.len(),
            max: MAX_READ_BULK_BYTES,
        });
    }
    if offset >= handle.size_bytes || dst.is_empty() {
        return Ok(0);
    }

    #[cfg(windows)]
    if let Some(file) = &handle.cached_file {
        use std::os::windows::fs::FileExt;
        let max_avail = (handle.size_bytes - offset).min(dst.len() as u64) as usize;
        let mut total = 0usize;
        while total < max_avail {
            match file.seek_read(&mut dst[total..max_avail], offset + total as u64)? {
                0 => break,
                n => total += n,
            }
        }
        return Ok(total);
    }

    #[cfg(unix)]
    if let Some(file) = &handle.cached_file {
        use std::os::unix::fs::FileExt;
        let max_avail = (handle.size_bytes - offset).min(dst.len() as u64) as usize;
        let mut total = 0usize;
        while total < max_avail {
            match file.read_at(&mut dst[total..max_avail], offset + total as u64)? {
                0 => break,
                n => total += n,
            }
        }
        return Ok(total);
    }

    let mut file = File::open(&handle.disk_path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut total = 0usize;
    while total < dst.len() {
        match file.read(&mut dst[total..])? {
            0 => break,
            n => total += n,
        }
    }
    Ok(total)
}

/// Non-blocking completion token returned by [`AsyncBulkQueue::submit_read`].
///
/// The game/render thread checks `is_ready()` / `try_take()` without ever blocking!
pub struct BulkReadToken {
    ready: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<Vec<u8>, VfsError>>>>,
}

impl BulkReadToken {
    /// Lock-free readiness check (`Acquire` atomic load — ~1 ns on the render thread!).
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Non-blocking take: returns `None` if the background I/O worker hasn't finished yet.
    pub fn try_take(&self) -> Option<Result<Vec<u8>, VfsError>> {
        if !self.is_ready() {
            return None;
        }
        self.result.lock().expect("bulk token lock").take()
    }
}

struct ReadJob {
    handle: BulkHandle,
    offset: u64,
    len: usize,
    ready: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<Vec<u8>, VfsError>>>>,
}

/// Background I/O worker thread executing stateless `read_bulk` jobs without blocking game ticks.
pub struct AsyncBulkQueue {
    tx: Option<mpsc::SyncSender<ReadJob>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Default for AsyncBulkQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncBulkQueue {
    pub fn new() -> Self {
        Self::with_capacity(MAX_ASYNC_BULK_QUEUE_DEPTH)
    }

    /// Creates a bounded async bulk I/O queue with explicit `capacity` (clamped to `>= 1`).
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<ReadJob>(cap);
        let worker = thread::Builder::new()
            .name("americasm-vfs-bulk-io".to_owned())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let res = if job.len > MAX_READ_BULK_BYTES {
                        Err(VfsError::ReadTooLarge {
                            requested: job.len,
                            max: MAX_READ_BULK_BYTES,
                        })
                    } else {
                        let mut buf = vec![0u8; job.len];
                        match read_bulk(&job.handle, job.offset, &mut buf) {
                            Ok(n) => {
                                buf.truncate(n);
                                Ok(buf)
                            }
                            Err(e) => Err(e),
                        }
                    };
                    *job.result.lock().expect("bulk token lock") = Some(res);
                    job.ready.store(true, Ordering::Release);
                }
            })
            .expect("spawn americasm-vfs-bulk-io worker");
        Self {
            tx: Some(tx),
            worker: Some(worker),
        }
    }

    /// Submits an async positional `ReadBulk` job and immediately returns a non-blocking token.
    ///
    /// Returns an immediately-ready `Err(VfsError::QueueFull { .. })` token when the bounded
    /// queue is saturated so game ticks never block and memory never grows unbounded.
    pub fn submit_read(&self, handle: BulkHandle, offset: u64, len: usize) -> BulkReadToken {
        let ready = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let job = ReadJob {
            handle,
            offset,
            len,
            ready: ready.clone(),
            result: result.clone(),
        };
        if let Some(tx) = &self.tx {
            match tx.try_send(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    *result.lock().expect("bulk token lock") = Some(Err(VfsError::QueueFull {
                        max: MAX_ASYNC_BULK_QUEUE_DEPTH,
                    }));
                    ready.store(true, Ordering::Release);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    *result.lock().expect("bulk token lock") = Some(Err(VfsError::Io(
                        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "VFS worker stopped"),
                    )));
                    ready.store(true, Ordering::Release);
                }
            }
        }
        BulkReadToken { ready, result }
    }
}

impl Drop for AsyncBulkQueue {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
