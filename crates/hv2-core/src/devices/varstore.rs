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
//!   revocation stored here cannot be rolled back by restoring. A snapshot
//!   records the region's SHA-256 and whether it was locked. A restore
//!   reports whether the store differs (a [`RestoreReport`]), puts a lock
//!   back, and is refused by a VM that has no store.
//!
//! One VM at a time: the file is locked for as long as it is open.
//!
//! An operator inspects, exports, erases and imports a store no VM has open
//! with [`inspect`], [`export`], [`erase`] and [`import`], which `hm
//! varstore` runs. None is served to an agent. See docs/VARSTORE.md.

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
    map: memmap2::MmapRaw,
    ptr: *mut u8,
}

// SAFETY: `ptr` is the start of `map`, a shared mapping of `SIZE` bytes
// owned by this value and released only when it drops. Every access through
// it is a byte copy from either side; the guest writes the same pages
// concurrently, which is the device's purpose, and nothing here assumes
// they hold still.
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}

impl Mapping {
    fn new(file: File) -> Result<Mapping> {
        // Shared and writable: a store to these pages is a store to the
        // file's. The caller has checked the file is `SIZE` bytes.
        let map = memmap2::MmapOptions::new()
            .len(SIZE as usize)
            .map_raw(&file)
            .map_err(|e| Error::Memory(format!("mapping the variable store: {e}")))?;
        let ptr = map.as_mut_ptr();
        Ok(Mapping { file, map, ptr })
    }

    /// Write the region back to the file and the file to its disk.
    fn flush(&self) -> u32 {
        if let Err(e) = self.map.flush() {
            tracing::warn!("variable store write-back failed: {e}");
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

/// Open `path`, creating it full of [`ERASED`] if it does not exist and
/// `create` is set, and lock it to this process.
fn open_file(path: &Path, create: bool) -> Result<File> {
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
    let created = if create {
        options.clone().create_new(true).open(path)
    } else {
        Err(std::io::ErrorKind::AlreadyExists.into())
    };
    let file = match created {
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
            options.open(path).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => refuse("there is no store there".into()),
                _ => refuse(format!(
                    "opening it: {e} (a variable store is open in one VM at a time)"
                )),
            })?
        }
        Err(e) => return Err(refuse(format!("creating it: {e}"))),
    };
    #[cfg(unix)]
    {
        // Advisory, as `flock`: every VM opening a store takes it.
        if let Err(e) = file.try_lock() {
            return Err(refuse(format!(
                "it is in use ({e}): a variable store is open in one VM at a time"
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

/// What a restore found of the variable store, which the snapshot does not
/// contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreReport {
    /// The store is not what it was when the snapshot was taken: written
    /// since, by the guest or by another VM. Expected rather than an error,
    /// since it is why the store is never restored, but the restored guest
    /// may hold copies of variables that are no longer true.
    pub differs: bool,
    /// The snapshot's guest had locked the store, this VM had not, and the
    /// restore locked it.
    pub relocked: bool,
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
        Self::open_with(path.into(), true)
    }

    /// [`Self::open`], refusing to create a store that is not there: for an
    /// operator's command, which must not leave a new store behind a typo.
    ///
    /// # Errors
    ///
    /// As [`Self::open`]; also no file at `path`.
    pub fn open_existing(path: impl Into<PathBuf>) -> Result<VarStore> {
        Self::open_with(path.into(), false)
    }

    fn open_with(path: PathBuf, create: bool) -> Result<VarStore> {
        let mapping = Mapping::new(open_file(&path, create)?)?;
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

    /// Lower-case hex SHA-256 of the region as the guest sees it now.
    ///
    /// # Errors
    ///
    /// IronCrypto is in its error state (a self-test failed).
    pub fn digest(&self) -> Result<String> {
        use ic_core::traits::Digest;
        let hash = ic_hash::Sha256::digest(self.mapping.bytes())
            .map_err(|e| Error::InvalidState(format!("SHA-256 of the varstore: {e}")))?;
        Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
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

    /// Lock the first half, as the guest does by writing [`LOCK_KEY`]: it is
    /// remapped read-only until the VM ends. Already locked is success.
    /// `STATUS` records the result either way.
    ///
    /// # Errors
    ///
    /// The store is not mapped yet, or the backend cannot remap it.
    pub async fn lock(&self) -> Result<()> {
        if self.locked() {
            return Ok(());
        }
        let Some(backend) = self.backend.lock().clone() else {
            self.status.store(status::LOCK_FAILED, Ordering::SeqCst);
            return Err(Error::InvalidState(format!(
                "variable store {} is not mapped, so it cannot be locked",
                self.path.display()
            )));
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
                Ok(())
            }
            Err(e) => {
                tracing::warn!("variable store {}: lock failed: {e}", self.path.display());
                self.status.store(status::LOCK_FAILED, Ordering::SeqCst);
                Err(e)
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
            (reg::LOCK, LOCK_KEY) => {
                // A failure is in STATUS, for the guest to read.
                let _ = self.lock().await;
            }
            _ => {}
        }
    }
}

// ----------------------------------------------------------------------------
// An operator's commands
// ----------------------------------------------------------------------------
//
// For a store no VM has open: each takes the same lock a VM does, so none
// runs while a guest can see the store, and none creates one. `hm varstore`
// is their command line. None is served to an agent.

/// A store file, as [`inspect`] finds it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Inspection {
    pub path: PathBuf,
    pub size: u64,
    /// Lower-case hex SHA-256 of the whole file: what a snapshot records.
    pub sha256: String,
    /// Bytes still [`ERASED`] in the first half, the one the guest locks.
    pub locked_half_erased: u64,
    /// The same in the second half, which stays writable.
    pub open_half_erased: u64,
}

impl VarStore {
    /// Make the region `contents` and the file hold it: for an operator,
    /// with no VM mapping the store.
    fn overwrite(&self, contents: &[u8]) -> Result<()> {
        if contents.len() as u64 != SIZE {
            return Err(Error::Device(format!(
                "a variable store is {SIZE} bytes, not {}",
                contents.len()
            )));
        }
        // SAFETY: `SIZE` bytes into the live mapping of `SIZE` bytes. No VM
        // maps it: this store was opened by the caller, which holds its lock.
        unsafe {
            std::ptr::copy_nonoverlapping(contents.as_ptr(), self.mapping.ptr, contents.len());
        }
        match self.mapping.flush() {
            status::OK => Ok(()),
            code => Err(Error::Device(format!(
                "variable store {}: the write did not reach the disk (status {code}); \
                 the file may hold part of it",
                self.path.display()
            ))),
        }
    }
}

/// Read the store at `path`: its digest and how much of each half is still
/// erased.
///
/// # Errors
///
/// No store there, a file that is not one, or a store a VM has open.
pub fn inspect(path: &Path) -> Result<Inspection> {
    let store = VarStore::open_existing(path)?;
    let bytes = store.mapping.bytes();
    let erased = |half: &[u8]| half.iter().filter(|b| **b == ERASED).count() as u64;
    let (locked, open) = bytes.split_at(LOCKED_SIZE as usize);
    Ok(Inspection {
        path: path.to_path_buf(),
        size: SIZE,
        sha256: store.digest()?,
        locked_half_erased: erased(locked),
        open_half_erased: erased(open),
    })
}

/// Copy the store at `path` to a new file at `to`, which on Unix only its
/// owner can read. Returns the copy's SHA-256.
///
/// # Errors
///
/// As [`inspect`]; also a file already at `to`, or one that cannot be
/// written in full.
pub fn export(path: &Path, to: &Path) -> Result<String> {
    use std::io::Write;
    let store = VarStore::open_existing(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let refuse = |e: std::io::Error| Error::Device(format!("exporting to {}: {e}", to.display()));
    let mut out = options.open(to).map_err(refuse)?;
    out.write_all(store.mapping.bytes())
        .and_then(|()| out.sync_all())
        .map_err(refuse)?;
    store.digest()
}

/// Erase the store at `path` to [`ERASED`], as a new one is made: every
/// variable a guest kept there is gone. Returns the new SHA-256.
///
/// # Errors
///
/// As [`inspect`]; also a write that does not reach the disk, which may
/// leave the store part erased.
pub fn erase(path: &Path) -> Result<String> {
    let store = VarStore::open_existing(path)?;
    store.overwrite(&vec![ERASED; SIZE as usize])?;
    store.digest()
}

/// Replace the store at `path` with the [`SIZE`]-byte file at `from`, such
/// as one [`export`] wrote. Returns the new SHA-256.
///
/// Written in place, not swapped in, so no VM can open the old file while
/// it is replaced; a write that fails part way leaves part of each.
///
/// # Errors
///
/// As [`inspect`]; also a `from` that cannot be read or is not [`SIZE`]
/// bytes, and a write that does not reach the disk.
pub fn import(path: &Path, from: &Path) -> Result<String> {
    let store = VarStore::open_existing(path)?;
    let contents = std::fs::read(from)
        .map_err(|e| Error::Device(format!("importing {}: {e}", from.display())))?;
    if contents.len() as u64 != SIZE {
        return Err(Error::Device(format!(
            "importing {}: it is {} bytes, and a variable store is {SIZE}; the store is \
             left alone",
            from.display(),
            contents.len()
        )));
    }
    store.overwrite(&contents)?;
    store.digest()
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
    fn the_digest_is_the_sha256_of_what_the_guest_sees() {
        let path = scratch("digest");
        let store = VarStore::open(&path).unwrap();
        // SHA-256 of 4 MiB of 0xFF, computed independently.
        assert_eq!(
            store.digest().unwrap(),
            "cd3517473707d59c3d915b52a3e16213cadce80d9ffb2b4371958fb7acb51a08"
        );
        // SAFETY: the mapping is live and `SIZE` bytes long; this stands in
        // for a guest store.
        unsafe { store.mapping.ptr.add(SIZE as usize - 1).write(0) };
        assert_ne!(
            store.digest().unwrap(),
            "cd3517473707d59c3d915b52a3e16213cadce80d9ffb2b4371958fb7acb51a08",
            "the last byte counts"
        );
        drop(store);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_operator_inspects_exports_erases_and_imports_a_store_no_vm_has() {
        let path = scratch("operator");
        let dir = path.parent().unwrap().to_path_buf();
        let missing = dir.join("typo.img");
        assert!(inspect(&missing)
            .unwrap_err()
            .to_string()
            .contains("no store there"));
        assert!(!missing.exists(), "an operator's command creates nothing");

        let store = VarStore::open(&path).unwrap();
        // SAFETY: the mapping is live and `SIZE` bytes long; this stands in
        // for a guest store.
        unsafe { store.mapping.ptr.add(LOCKED_SIZE as usize).write(0x42) };
        let written = store.digest().unwrap();
        let busy = inspect(&path).unwrap_err().to_string();
        assert!(busy.contains("one VM at a time"), "{busy}");
        drop(store);

        let seen = inspect(&path).unwrap();
        assert_eq!(seen.sha256, written);
        assert_eq!(seen.locked_half_erased, LOCKED_SIZE);
        assert_eq!(seen.open_half_erased, SIZE - LOCKED_SIZE - 1);

        let copy = dir.join("copy.img");
        assert_eq!(export(&path, &copy).unwrap(), written);
        assert!(export(&path, &copy).is_err(), "never over an existing file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "the owner's alone");
        }

        let erased = erase(&path).unwrap();
        assert_eq!(
            erased,
            "cd3517473707d59c3d915b52a3e16213cadce80d9ffb2b4371958fb7acb51a08"
        );
        assert_eq!(import(&path, &copy).unwrap(), written);
        assert_eq!(std::fs::read(&path).unwrap()[LOCKED_SIZE as usize], 0x42);

        let short = dir.join("short.img");
        std::fs::write(&short, b"short").unwrap();
        let refused = import(&path, &short).unwrap_err().to_string();
        assert!(refused.contains("left alone"), "{refused}");
        assert_eq!(inspect(&path).unwrap().sha256, written);
        std::fs::remove_dir_all(dir).unwrap();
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
        assert!(store.lock().await.is_err(), "and the host is told so too");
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
