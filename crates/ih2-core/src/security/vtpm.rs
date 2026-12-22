//! Virtual Trusted Platform Module (vTPM)
//!
//! A software TPM 2.0 in the VMM's own address space: PCR banks, NV storage,
//! key handles, and the command/response shape a guest expects.
//!
//! # What it is not
//!
//! **Not a root of trust.** A discrete TPM's value is that its shielded
//! locations are outside the reach of the software being measured. This one
//! lives in the process that runs the guest, so anything that compromises the
//! VMM can set a PCR to whatever it likes and the values mean nothing to a
//! relying party. It is measurement *bookkeeping* on behalf of a guest, which
//! is useful, and not evidence to a third party, which is what attestation
//! means. Hardware-rooted attestation needs SEV-SNP or TDX -- see
//! `super::memory_encryption`, which does not have a backend either.
//!
//! **No attestation.** There is no quote operation: nothing here signs a PCR
//! set for anyone to verify. The header said "attestation" before; it was
//! never implemented.
//!
//! **Keys are not shielded.** They are a `HashMap` in host memory. A key
//! handle here is a handle to an ordinary allocation.
//!
//! **And no guest can reach it yet.** [`VirtualTpm::execute`] speaks the TPM
//! 2.0 wire format -- Startup, Shutdown, SelfTest, GetRandom, GetCapability,
//! PCR_Read and PCR_Extend, with password sessions only -- but no device
//! model (TIS or CRB) presents it to a guest, and `VirtualTpm` has no
//! consumer outside this crate's re-exports. Windows 11 needs far more than
//! these seven commands: key creation, sessions and NV at least. So the
//! measurement log described below is one a guest *could* extend through the
//! dispatcher, not one any guest has.
//!
//! # What is real
//!
//! PCR extension is a hash chain, `new = H(old || data)`, over IronCrypto's
//! SHA-2. That is worth stating because until 2026-09-22 it was `pcr[i] ^=
//! byte` -- see [`PcrBank::extend`] for why that made every register
//! forgeable. Within the "not a root of trust" limit above, a guest's
//! measurement log now behaves like a measurement log: append-only,
//! order-dependent, and not steerable to a chosen value.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};

mod dispatch;

pub use dispatch::MAX_COMMAND_SIZE;

/// IronCrypto's HMAC_DRBG (SHA-256), seeded from the OS on first use.
///
/// Lazy so that [`VirtualTpm::new`] stays infallible: a seeding failure
/// surfaces as `TPM_RC_FAILURE` from the command that needed randomness.
struct TpmRng(Option<ic_drbg::Rng>);

impl std::fmt::Debug for TpmRng {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TpmRng")
            .field("seeded", &self.0.is_some())
            .finish()
    }
}

/// TPM 2.0 command codes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TpmCommandCode {
    /// TPM2_Startup
    Startup = 0x0000_0144,
    /// TPM2_Shutdown
    Shutdown = 0x0000_0145,
    /// TPM2_SelfTest
    SelfTest = 0x0000_0143,
    /// TPM2_GetCapability
    GetCapability = 0x0000_017A,
    /// TPM2_GetRandom
    GetRandom = 0x0000_017B,
    /// TPM2_PCR_Read
    PcrRead = 0x0000_017E,
    /// TPM2_PCR_Extend
    PcrExtend = 0x0000_0182,
    /// TPM2_PCR_Reset
    PcrReset = 0x0000_013D,
    /// TPM2_CreatePrimary
    CreatePrimary = 0x0000_0131,
    /// TPM2_Create
    Create = 0x0000_0153,
    /// TPM2_Load
    Load = 0x0000_0157,
    /// TPM2_Sign
    Sign = 0x0000_015D,
    /// TPM2_VerifySignature
    VerifySignature = 0x0000_0177,
    /// TPM2_Quote
    Quote = 0x0000_0158,
    /// TPM2_Hash
    Hash = 0x0000_017D,
    /// TPM2_NV_Read
    NvRead = 0x0000_014E,
    /// TPM2_NV_Write
    NvWrite = 0x0000_0137,
    /// TPM2_NV_DefineSpace
    NvDefineSpace = 0x0000_012A,
}

impl TpmCommandCode {
    /// Create from u32
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            0x0000_0144 => Some(Self::Startup),
            0x0000_0145 => Some(Self::Shutdown),
            0x0000_0143 => Some(Self::SelfTest),
            0x0000_017A => Some(Self::GetCapability),
            0x0000_017B => Some(Self::GetRandom),
            0x0000_017E => Some(Self::PcrRead),
            0x0000_0182 => Some(Self::PcrExtend),
            0x0000_013D => Some(Self::PcrReset),
            0x0000_0131 => Some(Self::CreatePrimary),
            0x0000_0153 => Some(Self::Create),
            0x0000_0157 => Some(Self::Load),
            0x0000_015D => Some(Self::Sign),
            0x0000_0177 => Some(Self::VerifySignature),
            0x0000_0158 => Some(Self::Quote),
            0x0000_017D => Some(Self::Hash),
            0x0000_014E => Some(Self::NvRead),
            0x0000_0137 => Some(Self::NvWrite),
            0x0000_012A => Some(Self::NvDefineSpace),
            _ => None,
        }
    }
}

/// TPM response codes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TpmResponseCode {
    /// Success
    Success = 0x0000_0000,
    /// TPM not initialized
    Initialize = 0x0000_0100,
    /// Command not supported
    CommandCode = 0x0000_0143,
    /// Bad parameter
    BadParam = 0x0000_01C4,
    /// Authorization failure
    AuthFail = 0x0000_098E,
    /// PCR index out of range: `TPM_RC_VALUE` on handle 1.
    ///
    /// Was `0x1E5`, which decodes as `TPM_RC_BINDING` on parameter 1.
    BadPcr = 0x0000_0184,
    /// NV space not found
    NvNotFound = 0x0000_018B,
    /// NV space already defined: `TPM_RC_NV_DEFINED`.
    ///
    /// Was `0x149`, which is `TPM_RC_NV_AUTHORIZATION`.
    NvDefined = 0x0000_014C,
    /// Internal error
    Failure = 0x0000_0101,
    /// The command's tag is neither `TPM_ST_NO_SESSIONS` nor `TPM_ST_SESSIONS`:
    /// `TPM_RC_BAD_TAG`.
    BadTag = 0x0000_001E,
    /// The size in the header is not the buffer's length, or the buffer is
    /// shorter than a header or longer than `TPM_PT_MAX_COMMAND_SIZE`:
    /// `TPM_RC_COMMAND_SIZE`.
    CommandSize = 0x0000_0142,
    /// The command ended before a field it must carry: `TPM_RC_INSUFFICIENT`.
    Insufficient = 0x0000_009A,
    /// Bytes left over after the last parameter, or a list longer than this
    /// TPM allows: `TPM_RC_SIZE`.
    Size = 0x0000_0095,
    /// A hash algorithm this TPM does not know, in parameter 1:
    /// `TPM_RC_HASH` + `TPM_RC_P` + `TPM_RC_1`.
    BadHash = 0x0000_01C3,
    /// A command that needs an authorization arrived without sessions:
    /// `TPM_RC_AUTH_MISSING`.
    AuthMissing = 0x0000_0125,
    /// The number of sessions does not match the command's authorized
    /// handles: `TPM_RC_AUTH_CONTEXT`.
    AuthContext = 0x0000_0145,
    /// Session 1 is not the password session, the only kind this TPM has:
    /// `TPM_RC_HANDLE` + `TPM_RC_S` + `TPM_RC_1`.
    SessionHandle = 0x0000_098B,
}

/// TPM startup type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupType {
    /// Clear - TPM state is cleared
    Clear,
    /// State - Resume from saved state
    State,
}

/// TPM state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TpmState {
    /// TPM not initialized
    Uninitialized,
    /// TPM is ready
    Ready,
    /// Self-test in progress
    SelfTesting,
    /// TPM is in failure mode
    Failure,
}

/// Hash algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HashAlgorithm {
    /// SHA-1 (160 bits)
    Sha1,
    /// SHA-256 (256 bits)
    Sha256,
    /// SHA-384 (384 bits)
    Sha384,
    /// SHA-512 (512 bits)
    Sha512,
    /// SM3 (256 bits)
    Sm3,
}

impl HashAlgorithm {
    /// Get hash output size in bytes
    pub fn output_size(&self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 | Self::Sm3 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// Get algorithm ID
    pub fn algorithm_id(&self) -> u16 {
        match self {
            Self::Sha1 => 0x0004,
            Self::Sha256 => 0x000B,
            Self::Sha384 => 0x000C,
            Self::Sha512 => 0x000D,
            Self::Sm3 => 0x0012,
        }
    }

    /// The algorithm with this `TPM_ALG_ID`, if it is one of these.
    pub fn from_algorithm_id(id: u16) -> Option<Self> {
        match id {
            0x0004 => Some(Self::Sha1),
            0x000B => Some(Self::Sha256),
            0x000C => Some(Self::Sha384),
            0x000D => Some(Self::Sha512),
            0x0012 => Some(Self::Sm3),
            _ => None,
        }
    }
}

/// PCR (Platform Configuration Register) bank
#[derive(Debug)]
pub struct PcrBank {
    /// Hash algorithm
    algorithm: HashAlgorithm,
    /// PCR values (24 PCRs)
    pcrs: Vec<Vec<u8>>,
}

impl PcrBank {
    /// Create a new PCR bank
    pub fn new(algorithm: HashAlgorithm) -> Self {
        let size = algorithm.output_size();
        let pcrs = (0..24).map(|_| vec![0u8; size]).collect();
        Self { algorithm, pcrs }
    }

    /// Get algorithm
    pub fn algorithm(&self) -> HashAlgorithm {
        self.algorithm
    }

    /// Read PCR value
    pub fn read(&self, index: usize) -> Option<&[u8]> {
        self.pcrs.get(index).map(|v| v.as_slice())
    }

    /// Extend PCR `index` with `data`: `new = H(old || data)`.
    ///
    /// # What this replaced, and why it mattered
    ///
    /// This was `pcr[i] ^= byte`, with a comment reading "Simplified: XOR for
    /// demonstration". XOR gives a measurement register none of the
    /// properties that make one worth having:
    ///
    /// * **Forgeable.** To land on any target value, extend `target ^ current`.
    ///   A hash chain cannot be steered that way without inverting the hash.
    /// * **Order-blind.** Measuring A then B equals measuring B then A, so a
    ///   boot sequence and a permutation of it are indistinguishable.
    /// * **Reversible.** Extending the same value twice returns the register
    ///   to where it started, so a measurement can be un-measured.
    ///
    /// Anything built on that -- sealing, an attestation quote, a policy that
    /// admits a guest on its PCR values -- would have been decided by a number
    /// the measured party could choose. It is a hash chain now, which is the
    /// definition in the TPM specification and the reason PCRs work.
    ///
    /// Returns `false` for an out-of-range index, and for an algorithm this
    /// build has no hash for -- see `Self::hash_chain`. The caller turns that
    /// into `TpmResponseCode::BadPcr` rather than extending with something
    /// weaker, because a measurement that silently is not one is the failure
    /// this whole function is about.
    pub fn extend(&mut self, index: usize, data: &[u8]) -> bool {
        if index >= self.pcrs.len() {
            return false;
        }
        let Some(extended) = Self::hash_chain(self.algorithm, &self.pcrs[index], data) else {
            return false;
        };
        self.pcrs[index] = extended;
        true
    }

    /// `H(old || data)` for the algorithms this build can actually compute.
    ///
    /// `None` for SHA-1 and SM3: IronCrypto supplies neither, and a PCR bank
    /// that quietly measured with a different hash than the one it advertises
    /// would be lying about what its values mean. SHA-1 is unsuitable for new
    /// measurement anyway.
    fn hash_chain(algorithm: HashAlgorithm, old: &[u8], data: &[u8]) -> Option<Vec<u8>> {
        use ic_core::traits::Digest;

        let mut input = Vec::with_capacity(old.len() + data.len());
        input.extend_from_slice(old);
        input.extend_from_slice(data);

        match algorithm {
            // A hash refused in IronCrypto's error state leaves the PCR
            // unextended, as for a bank this build cannot compute.
            HashAlgorithm::Sha256 => ic_hash::Sha256::digest(&input).ok().map(|d| d.to_vec()),
            HashAlgorithm::Sha384 => ic_hash::Sha384::digest(&input).ok().map(|d| d.to_vec()),
            HashAlgorithm::Sha512 => ic_hash::Sha512::digest(&input).ok().map(|d| d.to_vec()),
            HashAlgorithm::Sha1 | HashAlgorithm::Sm3 => None,
        }
    }

    /// Reset PCR (only PCRs 16-23 are resettable)
    pub fn reset(&mut self, index: usize) -> bool {
        if index < 16 || index >= self.pcrs.len() {
            return false;
        }
        self.pcrs[index].fill(0);
        true
    }
}

/// NV (Non-Volatile) storage index
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NvIndex(pub u32);

impl NvIndex {
    /// Create new NV index
    pub fn new(index: u32) -> Self {
        Self(index)
    }

    /// Get raw index value
    pub fn raw(&self) -> u32 {
        self.0
    }
}

/// NV storage entry
#[derive(Debug, Clone)]
pub struct NvEntry {
    /// Index
    pub index: NvIndex,
    /// Size
    pub size: u16,
    /// Attributes
    pub attributes: u32,
    /// Data
    pub data: Vec<u8>,
    /// Write count
    pub write_count: u64,
}

impl NvEntry {
    /// Create new NV entry
    pub fn new(index: NvIndex, size: u16, attributes: u32) -> Self {
        Self {
            index,
            size,
            attributes,
            data: vec![0u8; size as usize],
            write_count: 0,
        }
    }
}

/// TPM key handle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyHandle(pub u32);

impl KeyHandle {
    /// Create new handle
    pub fn new(handle: u32) -> Self {
        Self(handle)
    }

    /// Get raw handle value
    pub fn raw(&self) -> u32 {
        self.0
    }

    /// Endorsement key handle
    pub const EK: Self = Self(0x8100_0001);

    /// Storage root key handle
    pub const SRK: Self = Self(0x8100_0002);
}

/// Key type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    /// RSA key
    Rsa,
    /// ECC key
    Ecc,
    /// Symmetric key
    Symmetric,
}

/// TPM key
#[derive(Debug, Clone)]
pub struct TpmKey {
    /// Handle
    pub handle: KeyHandle,
    /// Key type
    pub key_type: KeyType,
    /// Key bits
    pub bits: u16,
    /// Public key data
    pub public: Vec<u8>,
    /// Private key data (encrypted)
    pub private: Vec<u8>,
    /// Parent handle
    pub parent: Option<KeyHandle>,
}

/// Virtual TPM device
#[derive(Debug)]
pub struct VirtualTpm {
    /// TPM state
    state: RwLock<TpmState>,
    /// PCR banks
    pcr_banks: RwLock<HashMap<HashAlgorithm, PcrBank>>,
    /// NV storage
    nv_storage: RwLock<HashMap<NvIndex, NvEntry>>,
    /// Loaded keys
    keys: RwLock<HashMap<KeyHandle, TpmKey>>,
    /// Next key handle
    next_handle: AtomicU64,
    /// Command count
    command_count: AtomicU64,
    /// Random number generator, seeded on first use; see [`Self::get_random`].
    rng: Mutex<TpmRng>,
    /// `pcrUpdateCounter`: bumped by every command that changes a PCR.
    pcr_update_counter: AtomicU32,
    /// Self-test passed
    self_test_passed: AtomicBool,
}

impl VirtualTpm {
    /// Create a new vTPM
    pub fn new() -> Self {
        let mut pcr_banks = HashMap::new();
        pcr_banks.insert(HashAlgorithm::Sha256, PcrBank::new(HashAlgorithm::Sha256));

        Self {
            state: RwLock::new(TpmState::Uninitialized),
            pcr_banks: RwLock::new(pcr_banks),
            nv_storage: RwLock::new(HashMap::new()),
            keys: RwLock::new(HashMap::new()),
            next_handle: AtomicU64::new(0x8000_0100),
            command_count: AtomicU64::new(0),
            rng: Mutex::new(TpmRng(None)),
            pcr_update_counter: AtomicU32::new(0),
            self_test_passed: AtomicBool::new(false),
        }
    }

    /// Get TPM state
    pub fn state(&self) -> TpmState {
        *self.state.read()
    }

    /// Startup TPM
    ///
    /// `TPM_RC_INITIALIZE` if it has already started: a TPM starts once per
    /// reset, and a second `TPM2_Startup` is the guest's error, not a reset.
    ///
    /// `Clear` is a TPM Reset: every PCR in every bank returns to zero and
    /// `pcrUpdateCounter` to 0. Without that, a rebooted guest would extend on
    /// top of the previous boot's measurements. The PC Client convention of
    /// starting the DRTM PCRs 17-22 at all-ones is not modelled.
    pub fn startup(&self, startup_type: StartupType) -> TpmResponseCode {
        let mut state = self.state.write();
        if *state != TpmState::Uninitialized {
            return TpmResponseCode::Initialize;
        }

        match startup_type {
            StartupType::Clear => {
                let mut banks = self.pcr_banks.write();
                for bank in banks.values_mut() {
                    *bank = PcrBank::new(bank.algorithm());
                }
                self.pcr_update_counter.store(0, Ordering::Release);
                *state = TpmState::Ready;
                self.self_test_passed.store(false, Ordering::Release);
            }
            StartupType::State => {
                *state = TpmState::Ready;
            }
        }

        TpmResponseCode::Success
    }

    /// Shutdown TPM
    pub fn shutdown(&self) -> TpmResponseCode {
        *self.state.write() = TpmState::Uninitialized;
        TpmResponseCode::Success
    }

    /// Run self-test
    pub fn self_test(&self, full_test: bool) -> TpmResponseCode {
        let state = *self.state.read();
        if state != TpmState::Ready {
            return TpmResponseCode::Initialize;
        }

        // Simulate self-test
        if full_test {
            *self.state.write() = TpmState::SelfTesting;
        }

        self.self_test_passed.store(true, Ordering::Release);
        *self.state.write() = TpmState::Ready;

        TpmResponseCode::Success
    }

    /// Check if self-test passed
    pub fn is_self_test_passed(&self) -> bool {
        self.self_test_passed.load(Ordering::Acquire)
    }

    /// Get random bytes
    ///
    /// From IronCrypto's HMAC_DRBG, seeded from the OS on first use.
    ///
    /// This was a Weyl sequence from a fixed seed: the top byte of a counter
    /// stepped by a constant, so every vTPM produced the same bytes in the
    /// same order. A guest takes `TPM2_GetRandom` output for nonces and key
    /// material, and Linux and Windows both mix it into their own pools, so
    /// that stream would have been handed to every guest as entropy.
    pub fn get_random(&self, count: usize) -> Result<Vec<u8>, TpmResponseCode> {
        if *self.state.read() != TpmState::Ready {
            return Err(TpmResponseCode::Initialize);
        }

        let mut guard = self.rng.lock();
        let rng = match &mut guard.0 {
            Some(rng) => rng,
            empty => empty.insert(ic_drbg::Rng::from_os().map_err(|_| TpmResponseCode::Failure)?),
        };
        let mut result = vec![0u8; count];
        rng.fill(&mut result)
            .map_err(|_| TpmResponseCode::Failure)?;

        self.command_count.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }

    /// `pcrUpdateCounter`: how many commands have changed a PCR since the
    /// last `Startup(Clear)`.
    pub fn pcr_update_counter(&self) -> u32 {
        self.pcr_update_counter.load(Ordering::Acquire)
    }

    /// Read PCR
    pub fn pcr_read(
        &self,
        algorithm: HashAlgorithm,
        index: usize,
    ) -> Result<Vec<u8>, TpmResponseCode> {
        if *self.state.read() != TpmState::Ready {
            return Err(TpmResponseCode::Initialize);
        }

        let banks = self.pcr_banks.read();
        let bank = banks.get(&algorithm).ok_or(TpmResponseCode::BadParam)?;
        let value = bank.read(index).ok_or(TpmResponseCode::BadPcr)?;

        self.command_count.fetch_add(1, Ordering::Relaxed);
        Ok(value.to_vec())
    }

    /// Extend PCR
    pub fn pcr_extend(
        &self,
        algorithm: HashAlgorithm,
        index: usize,
        data: &[u8],
    ) -> TpmResponseCode {
        if *self.state.read() != TpmState::Ready {
            return TpmResponseCode::Initialize;
        }

        let mut banks = self.pcr_banks.write();
        let bank = match banks.get_mut(&algorithm) {
            Some(b) => b,
            None => return TpmResponseCode::BadParam,
        };

        if !bank.extend(index, data) {
            return TpmResponseCode::BadPcr;
        }
        self.pcr_update_counter.fetch_add(1, Ordering::AcqRel);

        self.command_count.fetch_add(1, Ordering::Relaxed);
        TpmResponseCode::Success
    }

    /// Reset PCR (only PCRs 16-23)
    pub fn pcr_reset(&self, algorithm: HashAlgorithm, index: usize) -> TpmResponseCode {
        if *self.state.read() != TpmState::Ready {
            return TpmResponseCode::Initialize;
        }

        let mut banks = self.pcr_banks.write();
        let bank = match banks.get_mut(&algorithm) {
            Some(b) => b,
            None => return TpmResponseCode::BadParam,
        };

        if !bank.reset(index) {
            return TpmResponseCode::BadPcr;
        }
        self.pcr_update_counter.fetch_add(1, Ordering::AcqRel);

        self.command_count.fetch_add(1, Ordering::Relaxed);
        TpmResponseCode::Success
    }

    /// Define NV space
    pub fn nv_define_space(&self, index: NvIndex, size: u16, attributes: u32) -> TpmResponseCode {
        if *self.state.read() != TpmState::Ready {
            return TpmResponseCode::Initialize;
        }

        let mut storage = self.nv_storage.write();
        if storage.contains_key(&index) {
            return TpmResponseCode::NvDefined;
        }

        storage.insert(index, NvEntry::new(index, size, attributes));
        self.command_count.fetch_add(1, Ordering::Relaxed);
        TpmResponseCode::Success
    }

    /// Read NV
    pub fn nv_read(
        &self,
        index: NvIndex,
        offset: u16,
        size: u16,
    ) -> Result<Vec<u8>, TpmResponseCode> {
        if *self.state.read() != TpmState::Ready {
            return Err(TpmResponseCode::Initialize);
        }

        let storage = self.nv_storage.read();
        let entry = storage.get(&index).ok_or(TpmResponseCode::NvNotFound)?;

        let start = offset as usize;
        let end = start + size as usize;
        if end > entry.data.len() {
            return Err(TpmResponseCode::BadParam);
        }

        self.command_count.fetch_add(1, Ordering::Relaxed);
        Ok(entry.data[start..end].to_vec())
    }

    /// Write NV
    pub fn nv_write(&self, index: NvIndex, offset: u16, data: &[u8]) -> TpmResponseCode {
        if *self.state.read() != TpmState::Ready {
            return TpmResponseCode::Initialize;
        }

        let mut storage = self.nv_storage.write();
        let entry = match storage.get_mut(&index) {
            Some(e) => e,
            None => return TpmResponseCode::NvNotFound,
        };

        let start = offset as usize;
        let end = start + data.len();
        if end > entry.data.len() {
            return TpmResponseCode::BadParam;
        }

        entry.data[start..end].copy_from_slice(data);
        entry.write_count += 1;

        self.command_count.fetch_add(1, Ordering::Relaxed);
        TpmResponseCode::Success
    }

    /// Create a key
    pub fn create_key(
        &self,
        key_type: KeyType,
        bits: u16,
        parent: Option<KeyHandle>,
    ) -> Result<KeyHandle, TpmResponseCode> {
        if *self.state.read() != TpmState::Ready {
            return Err(TpmResponseCode::Initialize);
        }

        let handle = KeyHandle::new(self.next_handle.fetch_add(1, Ordering::Relaxed) as u32);

        let key = TpmKey {
            handle,
            key_type,
            bits,
            public: vec![0u8; (bits / 8) as usize],
            private: vec![0u8; (bits / 8) as usize],
            parent,
        };

        self.keys.write().insert(handle, key);
        self.command_count.fetch_add(1, Ordering::Relaxed);
        Ok(handle)
    }

    /// Load a key
    pub fn load_key(&self, handle: KeyHandle) -> Result<&Self, TpmResponseCode> {
        if *self.state.read() != TpmState::Ready {
            return Err(TpmResponseCode::Initialize);
        }

        if !self.keys.read().contains_key(&handle) {
            return Err(TpmResponseCode::BadParam);
        }

        self.command_count.fetch_add(1, Ordering::Relaxed);
        Ok(self)
    }

    /// Get key info
    pub fn get_key(&self, handle: KeyHandle) -> Option<TpmKey> {
        self.keys.read().get(&handle).cloned()
    }

    /// Get command count
    pub fn command_count(&self) -> u64 {
        self.command_count.load(Ordering::Relaxed)
    }

    /// Get NV entry count
    pub fn nv_count(&self) -> usize {
        self.nv_storage.read().len()
    }

    /// Get key count
    pub fn key_count(&self) -> usize {
        self.keys.read().len()
    }

    /// Hash data
    pub fn hash(&self, algorithm: HashAlgorithm, data: &[u8]) -> Result<Vec<u8>, TpmResponseCode> {
        if *self.state.read() != TpmState::Ready {
            return Err(TpmResponseCode::Initialize);
        }

        // Simplified hash (XOR folding for demonstration)
        let size = algorithm.output_size();
        let mut result = vec![0u8; size];

        for (i, &byte) in data.iter().enumerate() {
            result[i % size] ^= byte;
        }

        self.command_count.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }

    /// Add PCR bank
    pub fn add_pcr_bank(&self, algorithm: HashAlgorithm) {
        self.pcr_banks
            .write()
            .insert(algorithm, PcrBank::new(algorithm));
    }

    /// Check if PCR bank exists
    pub fn has_pcr_bank(&self, algorithm: HashAlgorithm) -> bool {
        self.pcr_banks.read().contains_key(&algorithm)
    }
}

impl Default for VirtualTpm {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_code_from_u32() {
        assert_eq!(
            TpmCommandCode::from_u32(0x0000_0144),
            Some(TpmCommandCode::Startup)
        );
        assert_eq!(
            TpmCommandCode::from_u32(0x0000_017B),
            Some(TpmCommandCode::GetRandom)
        );
        assert_eq!(TpmCommandCode::from_u32(0xFFFF_FFFF), None);
    }

    #[test]
    fn test_hash_algorithm() {
        assert_eq!(HashAlgorithm::Sha1.output_size(), 20);
        assert_eq!(HashAlgorithm::Sha256.output_size(), 32);
        assert_eq!(HashAlgorithm::Sha384.output_size(), 48);
        assert_eq!(HashAlgorithm::Sha512.output_size(), 64);

        assert_eq!(HashAlgorithm::Sha256.algorithm_id(), 0x000B);
    }

    #[test]
    fn test_vtpm_creation() {
        let tpm = VirtualTpm::new();
        assert_eq!(tpm.state(), TpmState::Uninitialized);
        assert!(!tpm.is_self_test_passed());
    }

    #[test]
    fn test_vtpm_startup_shutdown() {
        let tpm = VirtualTpm::new();

        assert_eq!(tpm.startup(StartupType::Clear), TpmResponseCode::Success);
        assert_eq!(tpm.state(), TpmState::Ready);

        assert_eq!(tpm.shutdown(), TpmResponseCode::Success);
        assert_eq!(tpm.state(), TpmState::Uninitialized);
    }

    #[test]
    fn test_vtpm_self_test() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        assert_eq!(tpm.self_test(true), TpmResponseCode::Success);
        assert!(tpm.is_self_test_passed());
    }

    #[test]
    fn test_vtpm_get_random() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        let random = tpm.get_random(32).unwrap();
        assert_eq!(random.len(), 32);

        // Should return different values
        let random2 = tpm.get_random(32).unwrap();
        assert_ne!(random, random2);
    }

    #[test]
    fn test_vtpm_get_random_not_initialized() {
        let tpm = VirtualTpm::new();
        assert!(matches!(
            tpm.get_random(32),
            Err(TpmResponseCode::Initialize)
        ));
    }

    #[test]
    fn test_pcr_read_extend() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        // Read initial PCR (all zeros)
        let pcr0 = tpm.pcr_read(HashAlgorithm::Sha256, 0).unwrap();
        assert_eq!(pcr0.len(), 32);
        assert!(pcr0.iter().all(|&b| b == 0));

        // Extend PCR
        assert_eq!(
            tpm.pcr_extend(HashAlgorithm::Sha256, 0, b"test data"),
            TpmResponseCode::Success
        );

        // Read again - should be different
        let pcr0_after = tpm.pcr_read(HashAlgorithm::Sha256, 0).unwrap();
        assert_ne!(pcr0, pcr0_after);
    }

    #[test]
    fn test_pcr_reset() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        // Can't reset PCR 0-15
        assert_eq!(
            tpm.pcr_reset(HashAlgorithm::Sha256, 0),
            TpmResponseCode::BadPcr
        );

        // Can reset PCR 16-23
        tpm.pcr_extend(HashAlgorithm::Sha256, 16, b"data");
        assert_eq!(
            tpm.pcr_reset(HashAlgorithm::Sha256, 16),
            TpmResponseCode::Success
        );

        let pcr16 = tpm.pcr_read(HashAlgorithm::Sha256, 16).unwrap();
        assert!(pcr16.iter().all(|&b| b == 0));
    }

    #[test]
    fn test_pcr_bad_index() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        assert!(matches!(
            tpm.pcr_read(HashAlgorithm::Sha256, 100),
            Err(TpmResponseCode::BadPcr)
        ));
    }

    #[test]
    fn test_nv_define_read_write() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        let index = NvIndex::new(0x0140_0001);

        // Define space
        assert_eq!(tpm.nv_define_space(index, 64, 0), TpmResponseCode::Success);

        // Can't define same index twice
        assert_eq!(
            tpm.nv_define_space(index, 64, 0),
            TpmResponseCode::NvDefined
        );

        // Write data
        assert_eq!(
            tpm.nv_write(index, 0, b"Hello, TPM!"),
            TpmResponseCode::Success
        );

        // Read data
        let data = tpm.nv_read(index, 0, 11).unwrap();
        assert_eq!(&data, b"Hello, TPM!");
    }

    #[test]
    fn test_nv_not_found() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        let index = NvIndex::new(0x0140_0001);

        assert!(matches!(
            tpm.nv_read(index, 0, 10),
            Err(TpmResponseCode::NvNotFound)
        ));
    }

    #[test]
    fn test_create_key() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        let handle = tpm.create_key(KeyType::Rsa, 2048, None).unwrap();

        let key = tpm.get_key(handle).unwrap();
        assert_eq!(key.key_type, KeyType::Rsa);
        assert_eq!(key.bits, 2048);
    }

    #[test]
    fn test_key_handle() {
        assert_eq!(KeyHandle::EK.raw(), 0x8100_0001);
        assert_eq!(KeyHandle::SRK.raw(), 0x8100_0002);
    }

    #[test]
    fn test_hash() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        let hash = tpm.hash(HashAlgorithm::Sha256, b"test data").unwrap();
        assert_eq!(hash.len(), 32);

        // Same input should give same output
        let hash2 = tpm.hash(HashAlgorithm::Sha256, b"test data").unwrap();
        assert_eq!(hash, hash2);

        // Different input should give different output
        let hash3 = tpm.hash(HashAlgorithm::Sha256, b"different").unwrap();
        assert_ne!(hash, hash3);
    }

    #[test]
    fn test_command_count() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        assert_eq!(tpm.command_count(), 0);

        tpm.get_random(16).unwrap();
        assert_eq!(tpm.command_count(), 1);

        tpm.get_random(16).unwrap();
        assert_eq!(tpm.command_count(), 2);
    }

    #[test]
    fn test_add_pcr_bank() {
        let tpm = VirtualTpm::new();

        assert!(tpm.has_pcr_bank(HashAlgorithm::Sha256));
        assert!(!tpm.has_pcr_bank(HashAlgorithm::Sha384));

        tpm.add_pcr_bank(HashAlgorithm::Sha384);
        assert!(tpm.has_pcr_bank(HashAlgorithm::Sha384));
    }

    #[test]
    fn test_nv_entry() {
        let entry = NvEntry::new(NvIndex::new(1), 64, 0x1234);
        assert_eq!(entry.size, 64);
        assert_eq!(entry.attributes, 0x1234);
        assert_eq!(entry.data.len(), 64);
        assert_eq!(entry.write_count, 0);
    }

    #[test]
    fn test_startup_state() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::State);
        assert_eq!(tpm.state(), TpmState::Ready);
    }

    #[test]
    fn test_nv_count() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        assert_eq!(tpm.nv_count(), 0);

        tpm.nv_define_space(NvIndex::new(1), 32, 0);
        assert_eq!(tpm.nv_count(), 1);

        tpm.nv_define_space(NvIndex::new(2), 32, 0);
        assert_eq!(tpm.nv_count(), 2);
    }

    #[test]
    fn test_key_count() {
        let tpm = VirtualTpm::new();
        tpm.startup(StartupType::Clear);

        assert_eq!(tpm.key_count(), 0);

        tpm.create_key(KeyType::Rsa, 2048, None).unwrap();
        assert_eq!(tpm.key_count(), 1);
    }

    /// A PCR must not be steerable to a value the measured party picks.
    ///
    /// This is the property the old XOR `extend` did not have: with it, an
    /// attacker reaching any target value only had to extend
    /// `target ^ current`. The test does exactly that and requires it to fail.
    #[test]
    fn a_pcr_cannot_be_driven_to_a_chosen_value() {
        let mut bank = PcrBank::new(HashAlgorithm::Sha256);
        let target = vec![0x42u8; 32];

        let current = bank.read(0).expect("pcr 0").to_vec();
        let forgery: Vec<u8> = current.iter().zip(&target).map(|(c, t)| c ^ t).collect();

        assert!(bank.extend(0, &forgery), "extend should succeed");
        assert_ne!(
            bank.read(0).expect("pcr 0"),
            target.as_slice(),
            "the XOR trick must not land on the target: a PCR an attacker can choose measures nothing"
        );
    }

    /// Measuring A then B must differ from measuring B then A.
    ///
    /// Order-independence was the second thing XOR gave away: a boot sequence
    /// and a permutation of it produced the same register.
    #[test]
    fn pcr_extension_depends_on_order() {
        let mut ab = PcrBank::new(HashAlgorithm::Sha256);
        ab.extend(0, b"first");
        ab.extend(0, b"second");

        let mut ba = PcrBank::new(HashAlgorithm::Sha256);
        ba.extend(0, b"second");
        ba.extend(0, b"first");

        assert_ne!(
            ab.read(0).expect("pcr 0"),
            ba.read(0).expect("pcr 0"),
            "a measurement log that does not depend on order is not a log"
        );
    }

    /// Extending the same value twice must not undo it.
    #[test]
    fn extending_twice_does_not_return_a_pcr_to_where_it_started() {
        let mut bank = PcrBank::new(HashAlgorithm::Sha256);
        let start = bank.read(0).expect("pcr 0").to_vec();
        bank.extend(0, b"measurement");
        bank.extend(0, b"measurement");
        assert_ne!(
            bank.read(0).expect("pcr 0"),
            start.as_slice(),
            "XOR was self-inverse, so a measurement could be un-measured"
        );
    }

    /// The chain is the specification's: `new = H(old || data)`, checked
    /// against a hash computed here rather than against itself.
    #[test]
    fn the_chain_is_hash_of_old_then_data() {
        use ic_core::traits::Digest;

        let mut bank = PcrBank::new(HashAlgorithm::Sha256);
        let old = bank.read(0).expect("pcr 0").to_vec();
        bank.extend(0, b"payload");

        let mut expected_input = old.clone();
        expected_input.extend_from_slice(b"payload");
        let expected = ic_hash::Sha256::digest(&expected_input).expect("SHA-256");

        assert_eq!(bank.read(0).expect("pcr 0"), expected.as_slice());
    }

    /// A bank whose hash this build cannot compute refuses to extend.
    ///
    /// Measuring with a different algorithm than the bank advertises would
    /// make its values mean something other than what a verifier assumes.
    #[test]
    fn a_bank_without_a_hash_refuses_rather_than_measuring_wrongly() {
        for algorithm in [HashAlgorithm::Sha1, HashAlgorithm::Sm3] {
            let mut bank = PcrBank::new(algorithm);
            let before = bank.read(0).expect("pcr 0").to_vec();
            assert!(
                !bank.extend(0, b"anything"),
                "{algorithm:?}: extend must refuse without a hash"
            );
            assert_eq!(
                bank.read(0).expect("pcr 0"),
                before.as_slice(),
                "{algorithm:?}: a refused extend must leave the PCR alone"
            );
        }
    }
}
