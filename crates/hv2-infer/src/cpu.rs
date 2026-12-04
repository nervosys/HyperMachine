//! Which wide instructions this processor has, asked of the processor.
//!
//! `is_x86_feature_detected!` is the standard library's, and a unikernel has
//! no standard library: so this asks `cpuid` and `xgetbv` directly, the same
//! way on the host and in a guest, and the two cannot disagree about what a
//! kernel may use. `xgetbv` matters as much as `cpuid`: a processor that has
//! AVX-512 but whose operating system (or unikernel) has not enabled the
//! register state for it faults on the first instruction, and `cpuid` alone
//! would have said yes.
//!
//! Decided once and kept, since the kernels ask per row.
//!
//! On the host, `HV2_INFER_SCALAR=1` forces the narrowest path and
//! `HV2_INFER_AVX2=1` stops short of AVX-512, so paths can be compared on one
//! machine at one moment.

use core::sync::atomic::{AtomicU8, Ordering};

/// What the kernels may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features {
    /// AVX2 and FMA, with the OS saving the 256-bit state.
    pub avx2: bool,
    /// AVX-512 F and BW, with the OS saving the 512-bit and mask state.
    pub avx512: bool,
    /// AVX-512 VNNI and VL as well: a byte multiply-accumulate in one
    /// instruction.
    pub vnni: bool,
    /// F16C: half floats to single floats eight at a time, with the OS saving
    /// the 256-bit state. What the key/value cache is read through.
    pub f16c: bool,
}

/// Bit 7 says the answer is cached; bits 0-3 are the four features.
static CACHED: AtomicU8 = AtomicU8::new(0);
const KNOWN: u8 = 0x80;

/// This processor's features, as far as the kernels may use them.
pub fn features() -> Features {
    let bits = CACHED.load(Ordering::Relaxed);
    if bits & KNOWN != 0 {
        return decode(bits);
    }
    let found = limit(detect());
    // Racing detections compute the same answer, so the last store wins
    // harmlessly.
    CACHED.store(encode(found) | KNOWN, Ordering::Relaxed);
    found
}

fn encode(f: Features) -> u8 {
    u8::from(f.avx2) | u8::from(f.avx512) << 1 | u8::from(f.vnni) << 2 | u8::from(f.f16c) << 3
}

fn decode(bits: u8) -> Features {
    Features {
        avx2: bits & 1 != 0,
        avx512: bits & 2 != 0,
        vnni: bits & 4 != 0,
        f16c: bits & 8 != 0,
    }
}

/// The host's switches for comparing paths.
#[cfg(feature = "std")]
fn limit(mut f: Features) -> Features {
    if std::env::var_os("HV2_INFER_SCALAR").is_some() {
        return Features::default();
    }
    if std::env::var_os("HV2_INFER_AVX2").is_some() {
        f.avx512 = false;
        f.vnni = false;
    }
    f
}

#[cfg(not(feature = "std"))]
fn limit(f: Features) -> Features {
    f
}

#[cfg(target_arch = "x86_64")]
fn detect() -> Features {
    use core::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};

    // `cpuid` exists on every x86-64 processor, which is why it is safe.
    let max_leaf = __cpuid(0).eax;
    let leaf1 = __cpuid(1);
    let osxsave = leaf1.ecx & (1 << 27) != 0;
    let avx = leaf1.ecx & (1 << 28) != 0;
    let fma = leaf1.ecx & (1 << 12) != 0;
    let f16c = leaf1.ecx & (1 << 29) != 0;
    if !osxsave || !avx {
        return Features::default();
    }
    // SAFETY: OSXSAVE says the OS enabled `xgetbv`.
    let xcr0 = unsafe { _xgetbv(0) };
    // SSE and AVX state; then the mask register and both halves of ZMM.
    let ymm_saved = xcr0 & 0b110 == 0b110;
    let zmm_saved = xcr0 & 0b1110_0000 == 0b1110_0000;
    if !ymm_saved || max_leaf < 7 {
        return Features::default();
    }
    // Leaf 7 exists, checked just above.
    let leaf7 = __cpuid_count(7, 0);
    let avx2 = leaf7.ebx & (1 << 5) != 0 && fma;
    let avx512f = leaf7.ebx & (1 << 16) != 0;
    let avx512bw = leaf7.ebx & (1 << 30) != 0;
    let avx512vl = leaf7.ebx & (1 << 31) != 0;
    let vnni = leaf7.ecx & (1 << 11) != 0;
    let avx512 = zmm_saved && avx512f && avx512bw;
    Features {
        avx2,
        avx512,
        vnni: avx512 && avx512vl && vnni,
        f16c,
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn detect() -> Features {
    Features::default()
}

#[cfg(all(test, feature = "std", target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// The direct questions give the standard library's answers.
    #[test]
    fn detection_agrees_with_the_standard_library() {
        let f = detect();
        assert_eq!(
            f.avx2,
            is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")
        );
        assert_eq!(
            f.avx512,
            is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw")
        );
        assert_eq!(
            f.vnni,
            f.avx512
                && is_x86_feature_detected!("avx512vnni")
                && is_x86_feature_detected!("avx512vl")
        );
        assert_eq!(f.f16c, is_x86_feature_detected!("f16c"));
    }
}
