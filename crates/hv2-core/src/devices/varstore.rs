//! A persistent variable store: a file the guest sees as memory, kept across
//! VM restarts, and a control page to make its writes durable and to lock
//! half of it.
//!
//! Made for a guest's own boot firmware (IronOS's IronBoot keeps its Secure
//! Boot variables here), and agreed with it as follows:
//!
//! - **The region** is [`SIZE`] bytes of guest-physical memory at
//!   [`DEFAULT_BASE`], mapped as ordinary memory, so the guest reads and
//!   writes it without exits. Behind it is a host file of the same size,
//!   shared rather than copied: a guest store is a store to the file's
//!   pages. A new file is created full of `0xFF`, erased flash. The layout
//!   inside belongs to the guest.
//! - **The control page** is one page of MMIO at [`DEFAULT_CONTROL`], aligned
//!   32-bit accesses only:
//!
//!   | Offset | Register | |
//!   |---|---|---|
//!   | `0x00` | `FLUSH` | write 1: the region reaches the disk before the write completes |
//!   | `0x04` | `STATUS` | 0 when the last flush or lock succeeded, else why not |
//!   | `0x08` | `FLUSHES` | durable flushes since the VM started |
//!   | `0x0C` | `LOCK` | write [`LOCK_KEY`]: the first [`LOCKED_SIZE`] bytes become read-only |
//!   | `0x10` | `LOCKED` | 1 once locked |
//!   | `0x14` | `DROPPED` | guest writes to the locked half, discarded |
//!
//! - **Locking** lasts until the VM ends. A guest reset here ends the VM,
//!   and the next one maps the file writable again: firmware writes its
//!   variables, locks them, and hands over to a kernel that can then only
//!   reach the unlocked half. The hypervisor enforces it: the locked half
//!   is remapped read-only, so a write exits, and is counted and dropped.
//!   On WHPX the write must be a plain `mov` to be decoded; any other form
//!   stops the VM rather than being let through.
//! - **The guest is told where** by a kernel command-line token,
//!   `hv2.varstore=<base>,<size>,<control>` in hex, and, under PVH, by
//!   reserved entries in its memory map.
//! - **Snapshots** never contain the region: they save RAM, and this is not
//!   RAM. Restoring one leaves the file as it is, so a counter or a
//!   revocation stored here cannot be rolled back by restoring.
//!
//! One VM at a time: the file is locked for as long as it is open.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use crate::device::{Device, DeviceType};
use crate::hypervisor::{HostRegion, HypervisorBackend};
use crate::{Error, Result};

/// The region's size.
pub const SIZE: u64 = 4 << 20;
/// The part [`LOCK`](reg::LOCK) makes read-only: the first half.
pub const LOCKED_SIZE: u64 = 2 << 20;
/// The control page's size.
pub const CONTROL_SIZE: u64 = 0x1000;
/// Where the region goes: in the hole below 4 GiB, clear of the PCI and
/// virtio windows (`0xD000_0000`-`0xDFFF_FFFF`) and the APICs.
pub const DEFAULT_BASE: u64 = 0xFE00_0000;
/// Where the control page goes: right after the region.
pub const DEFAULT_CONTROL: u64 = DEFAULT_BASE + SIZE;
/// What [`LOCK`](reg::LOCK) must be written with: "LOCK".
pub const LOCK_KEY: u32 = 0x4C4F_434B;
/// What a new file holds: erased flash.
pub const ERASED: u8 = 0xFF;

/// The control page's registers.
pub mod reg {
    /// Write 1 to flush the region to the file's disk.
    pub const FLUSH: u64 = 0x00;
    /// The last flush's or lock's result: [`super::status`].
    pub const STATUS: u64 = 0x04;
    /// Durable flushes since the VM started.
    pub const FLUSHES: u64 = 0x08;
    /// Write [`super::LOCK_KEY`] to lock the first half.
    pub const LOCK: u64 = 0x0C;
    /// 1 once locked.
    pub const LOCKED: u64 = 0x10;
    /// Writes to the locked half, dropped.
    pub const DROPPED: u64 = 0x14;
}

/// Values of [`reg::STATUS`].
pub mod status {
    /// The last flush or lock succeeded.
    pub const OK: u32 = 0;
    /// The region's pages could not be written back to the file.
    pub const WRITEBACK_FAILED: u32 = 1;
    /// The file's data could not be made durable on its disk.
    pub const SYNC_FAILED: u32 = 2;
    /// The locked half could not be remapped read-only; it is not locked.
    pub const LOCK_FAILED: u32 = 3;
}

/// The token that tells the guest where the store is.
#[must_use]
pub fn cmdline_token(base: u64, control: u64) -> String {
    format!("hv2.varstore={base:#x},{SIZE:#x},{control:#x}")
}

/// The file, mapped shared into this process.
struct Mapping {
    file: File,
    ptr: *mut u8,
    #[cfg(windows)]
    section: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: `ptr` is a shared mapping of `SIZE` bytes owned by this value and
// released only in Drop. Every access through it is a volatile-free byte
// copy from either side; the guest writes the same pages concurrently, which
// is the device's purpose, and nothing here assumes they hold still.
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}

impl Mapping {
    #[cfg(unix)]
    fn new(file: File) -> Result<Mapping> {
        use std::os::fd::AsRawFd;
        // SAFETY: a shared mapping of the whole file, which is `SIZE` bytes
        // (checked by the caller); the result is checked.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SIZE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::Memory(format!(
                "mapping the variable store: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Mapping {
            file,
            ptr: ptr.cast(),
        })
    }

    #[cfg(windows)]
    fn new(file: File) -> Result<Mapping> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE, PAGE_READWRITE,
        };
        // SAFETY: a read-write section over the whole file, which is `SIZE`
        // bytes, and one view of all of it; each result is checked.
        unsafe {
            let section = CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                0,
                std::ptr::null(),
            );
            if section.is_null() {
                return Err(Error::Memory(format!(
                    "mapping the variable store: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let view = MapViewOfFile(section, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, SIZE as usize);
            if view.Value.is_null() {
                let e = std::io::Error::last_os_error();
                windows_sys::Win32::Foundation::CloseHandle(section);
                return Err(Error::Memory(format!("mapping the variable store: {e}")));
            }
            Ok(Mapping {
                file,
                ptr: view.Value.cast(),
                section,
            })
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn new(_file: File) -> Result<Mapping> {
        Err(Error::NotSupported(
            "a variable store needs a Unix or Windows host".into(),
        ))
    }

    /// Write the region back to the file and the file to its disk.
    fn flush(&self) -> u32 {
        #[cfg(unix)]
        // SAFETY: the whole mapping, which is live.
        let written = unsafe { libc::msync(self.ptr.cast(), SIZE as usize, libc::MS_SYNC) == 0 };
        #[cfg(windows)]
        // SAFETY: the whole view, which is live.
        let written = unsafe {
            windows_sys::Win32::System::Memory::FlushViewOfFile(self.ptr.cast(), SIZE as usize) != 0
        };
        #[cfg(not(any(unix, windows)))]
        let written = false;
        if !written {
            tracing::warn!(
                "variable store write-back failed: {}",
                std::io::Error::last_os_error()
            );
            return status::WRITEBACK_FAILED;
        }
        match self.file.sync_data() {
            Ok(()) => status::OK,
            Err(e) => {
                tracing::warn!("variable store sync failed: {e}");
                status::SYNC_FAILED
            }
        }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `SIZE` bytes, mapped for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, SIZE as usize) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`, released once.
        unsafe {
            #[cfg(unix)]
            libc::munmap(self.ptr.cast(), SIZE as usize);
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::Memory::{
                    UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS,
                };
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr.cast(),
                });
                windows_sys::Win32::Foundation::CloseHandle(self.section);
            }
        }
    }
}

/// Open `path`, creating it full of [`ERASED`] if it does not exist, and
/// lock it to this process.
fn open_file(path: &Path) -> Result<File> {
    let refuse = |what: String| Error::Device(format!("variable store {}: {what}", path.display()));
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        // No sharing: a second VM, or anything else, cannot open it while
        // this one has it.
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = match options.clone().create_new(true).open(path) {
        Ok(file) => {
            use std::io::Write;
            let mut writer = &file;
            writer
                .write_all(&vec![ERASED; SIZE as usize])
                .and_then(|()| file.sync_all())
                .map_err(|e| refuse(format!("creating it: {e}")))?;
            file
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            options.open(path).map_err(|e| {
                refuse(format!(
                    "opening it: {e} (a variable store is open in one VM at a time)"
                ))
            })?
        }
        Err(e) => return Err(refuse(format!("creating it: {e}"))),
    };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: a valid descriptor, owned by `file`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(refuse(format!(
                "it is in use ({}): a variable store is open in one VM at a time",
                std::io::Error::last_os_error()
            )));
        }
    }
    let len = file.metadata().map_err(|e| refuse(e.to_string()))?.len();
    if len != SIZE {
        return Err(refuse(format!(
            "it is {len} bytes, not {SIZE}; it was not made by this device, and is left alone"
        )));
    }
    Ok(file)
}

/// A variable store: its file, where the guest sees it, and its registers.
pub struct VarStore {
    path: PathBuf,
    mapping: Arc<Mapping>,
    base: u64,
    control: u64,
    status: AtomicU32,
    flushes: AtomicU32,
    locked: AtomicBool,
    dropped: AtomicU32,
    backend: parking_lot::Mutex<Option<Arc<dyn HypervisorBackend>>>,
}

impl std::fmt::Debug for VarStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VarStore")
            .field("path", &self.path)
            .field("base", &format_args!("{:#x}", self.base))
            .field("control", &format_args!("{:#x}", self.control))
            .field("locked", &self.locked())
            .finish_non_exhaustive()
    }
}

impl VarStore {
    /// Open the store at `path`, creating it erased if there is none, to be
    /// seen at [`DEFAULT_BASE`] with its control page at
    /// [`DEFAULT_CONTROL`].
    ///
    /// # Errors
    ///
    /// The file cannot be created or opened, is in use by another VM, is not
    /// [`SIZE`] bytes, or cannot be mapped.
    pub fn open(path: impl Into<PathBuf>) -> Result<VarStore> {
        let path = path.into();
        let mapping = Mapping::new(open_file(&path)?)?;
        Ok(VarStore {
            path,
            mapping: Arc::new(mapping),
            base: DEFAULT_BASE,
            control: DEFAULT_CONTROL,
            status: AtomicU32::new(status::OK),
            flushes: AtomicU32::new(0),
            locked: AtomicBool::new(false),
            dropped: AtomicU32::new(0),
            backend: parking_lot::Mutex::new(None),
        })
    }

    /// The file behind the store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the region starts in guest-physical memory.
    #[must_use]
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Where the control page is.
    #[must_use]
    pub fn control(&self) -> u64 {
        self.control
    }

    /// Whether the first half is locked.
    #[must_use]
    pub fn locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    /// Durable flushes since the VM started.
    #[must_use]
    pub fn flushes(&self) -> u32 {
        self.flushes.load(Ordering::SeqCst)
    }

    /// Writes to the locked half that were dropped. An 8-byte store counts
    /// twice: it reaches the device as two 4-byte ones.
    #[must_use]
    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::SeqCst)
    }

    /// The last flush's or lock's result.
    #[must_use]
    pub fn status(&self) -> u32 {
        self.status.load(Ordering::SeqCst)
    }

    /// A copy of the region as the guest sees it now.
    #[must_use]
    pub fn contents(&self) -> Vec<u8> {
        self.mapping.bytes().to_vec()
    }

    /// The token that tells the guest where the store is.
    #[must_use]
    pub fn cmdline_token(&self) -> String {
        cmdline_token(self.base, self.control)
    }

    /// Show the guest the region, writable, through `backend`, which then
    /// keeps the mapping alive for as long as it maps it. Call once, after
    /// `create_vm` and before the first run.
    ///
    /// The region is mapped as two halves so that locking can remap the
    /// first alone: KVM cannot change part of a memory slot.
    ///
    /// # Errors
    ///
    /// The backend cannot map host memory into the guest.
    pub async fn map(&self, backend: Arc<dyn HypervisorBackend>) -> Result<()> {
        let host = self.mapping.ptr as u64;
        for (offset, len) in [(0, LOCKED_SIZE), (LOCKED_SIZE, SIZE - LOCKED_SIZE)] {
            backend
                .map_host_region(HostRegion {
                    gpa: self.base + offset,
                    host_addr: host + offset,
                    len,
                    writable: true,
                    owner: self.mapping.clone(),
                })
                .await?;
        }
        *self.backend.lock() = Some(backend);
        Ok(())
    }

    fn flush(&self) {
        let result = self.mapping.flush();
        self.status.store(result, Ordering::SeqCst);
        if result == status::OK {
            self.flushes.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn lock(&self) {
        if self.locked() {
            return;
        }
        let Some(backend) = self.backend.lock().clone() else {
            self.status.store(status::LOCK_FAILED, Ordering::SeqCst);
            return;
        };
        let remapped = backend
            .map_host_region(HostRegion {
                gpa: self.base,
                host_addr: self.mapping.ptr as u64,
                len: LOCKED_SIZE,
                writable: false,
                owner: self.mapping.clone(),
            })
            .await;
        match remapped {
            Ok(()) => {
                self.locked.store(true, Ordering::SeqCst);
                self.status.store(status::OK, Ordering::SeqCst);
                tracing::info!("variable store {}: first half locked", self.path.display());
            }
            Err(e) => {
                tracing::warn!("variable store {}: lock failed: {e}", self.path.display());
                self.status.store(status::LOCK_FAILED, Ordering::SeqCst);
            }
        }
    }

    fn read_register(&self, offset: u64) -> u32 {
        match offset {
            reg::STATUS => self.status(),
            reg::FLUSHES => self.flushes(),
            reg::LOCKED => u32::from(self.locked()),
            reg::DROPPED => self.dropped(),
            _ => 0,
        }
    }

    async fn write_register(&self, offset: u64, value: u32) {
        match (offset, value) {
            (reg::FLUSH, 1) => self.flush(),
            (reg::LOCK, LOCK_KEY) => self.lock().await,
            _ => {}
        }
    }
}

/// The control page, as a device.
pub struct VarStoreControl(pub Arc<VarStore>);

/// The locked half, as a device: once it is read-only to the guest, its
/// writes exit here, and are counted and dropped. Reads only arrive while
/// the half is being remapped, and are answered from the file.
pub struct VarStoreLockedHalf(pub Arc<VarStore>);

/// The name the control page is registered under.
pub const CONTROL_DEVICE: &str = "varstore";
/// The name the locked half is registered under.
pub const LOCKED_DEVICE: &str = "varstore locked half";

fn aligned_word(offset: u64, len: usize) -> bool {
    len == 4 && offset.is_multiple_of(4)
}

#[async_trait::async_trait]
impl Device for VarStoreControl {
    fn device_type(&self) -> DeviceType {
        DeviceType::Disk
    }

    fn name(&self) -> &str {
        CONTROL_DEVICE
    }

    async fn init(&mut self) -> Result<()> {
        Ok(())
    }

    async fn read(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        let value = if aligned_word(offset, data.len()) {
            self.0.read_register(offset)
        } else {
            0
        };
        let n = data.len().min(4);
        data[..n].copy_from_slice(&value.to_le_bytes()[..n]);
        Ok(())
    }

    async fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        if aligned_word(offset, data.len()) {
            let value = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            self.0.write_register(offset, value).await;
        }
        Ok(())
    }

    async fn reset(&mut self) -> Result<()> {
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl Device for VarStoreLockedHalf {
    fn device_type(&self) -> DeviceType {
        DeviceType::Disk
    }

    fn name(&self) -> &str {
        LOCKED_DEVICE
    }

    async fn init(&mut self) -> Result<()> {
        Ok(())
    }

    async fn read(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        let bytes = self.0.mapping.bytes();
        let start = (offset as usize).min(bytes.len());
        let end = (start + data.len()).min(bytes.len());
        data[..end - start].copy_from_slice(&bytes[start..end]);
        Ok(())
    }

    async fn write(&mut self, _offset: u64, _data: &[u8]) -> Result<()> {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn reset(&mut self) -> Result<()> {
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hv2-varstore-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("varstore.img")
    }

    #[test]
    fn a_new_store_is_erased_flash_and_names_itself_on_the_command_line() {
        let path = scratch("new");
        let store = VarStore::open(&path).unwrap();
        assert!(store.contents().iter().all(|b| *b == ERASED));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), SIZE);
        assert_eq!(
            store.cmdline_token(),
            "hv2.varstore=0xfe000000,0x400000,0xfe400000"
        );
        drop(store);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_file_of_another_size_is_refused_and_left_alone() {
        let path = scratch("size");
        std::fs::write(&path, b"not a store").unwrap();
        let error = VarStore::open(&path).unwrap_err().to_string();
        assert!(error.contains("not 4194304"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"not a store");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_store_is_open_in_one_vm_at_a_time() {
        let path = scratch("once");
        let first = VarStore::open(&path).unwrap();
        let error = VarStore::open(&path).unwrap_err().to_string();
        assert!(error.contains("one VM at a time"), "{error}");
        drop(first);
        VarStore::open(&path).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn a_flush_is_counted_and_reaches_the_file() {
        let path = scratch("flush");
        let store = Arc::new(VarStore::open(&path).unwrap());
        // SAFETY: the mapping is live and `SIZE` bytes long; this stands in
        // for a guest store.
        unsafe { store.mapping.ptr.add(5).write(0x42) };
        let mut control = VarStoreControl(store.clone());
        control
            .write(reg::FLUSH, &1u32.to_le_bytes())
            .await
            .unwrap();
        let mut word = [0u8; 4];
        control.read(reg::FLUSHES, &mut word).await.unwrap();
        assert_eq!(u32::from_le_bytes(word), 1);
        control.read(reg::STATUS, &mut word).await.unwrap();
        assert_eq!(u32::from_le_bytes(word), status::OK);

        // Not 1, unaligned, or not four bytes: ignored.
        control
            .write(reg::FLUSH, &2u32.to_le_bytes())
            .await
            .unwrap();
        control
            .write(reg::FLUSH + 1, &1u32.to_le_bytes())
            .await
            .unwrap();
        control.write(reg::FLUSH, &[1]).await.unwrap();
        assert_eq!(store.flushes(), 1);
        // Read once the store is closed: on Windows nothing else may open
        // the file while it is in use.
        drop((control, store));
        assert_eq!(std::fs::read(&path).unwrap()[5], 0x42);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn a_lock_with_the_wrong_key_or_no_backend_does_not_lock() {
        let path = scratch("lock");
        let store = Arc::new(VarStore::open(&path).unwrap());
        let mut control = VarStoreControl(store.clone());
        control
            .write(reg::LOCK, &0x1234u32.to_le_bytes())
            .await
            .unwrap();
        assert!(!store.locked());
        assert_eq!(store.status(), status::OK, "a wrong key is ignored");
        control
            .write(reg::LOCK, &LOCK_KEY.to_le_bytes())
            .await
            .unwrap();
        assert!(!store.locked(), "never mapped, so nothing to remap");
        assert_eq!(store.status(), status::LOCK_FAILED);
        drop((control, store));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn writes_reaching_the_locked_half_are_counted_and_change_nothing() {
        let path = scratch("drop");
        let store = Arc::new(VarStore::open(&path).unwrap());
        let mut half = VarStoreLockedHalf(store.clone());
        half.write(16, &0u32.to_le_bytes()).await.unwrap();
        half.write(20, &0u32.to_le_bytes()).await.unwrap();
        assert_eq!(store.dropped(), 2);
        let mut word = [0u8; 4];
        half.read(16, &mut word).await.unwrap();
        assert_eq!(word, [ERASED; 4]);
        drop((half, store));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
