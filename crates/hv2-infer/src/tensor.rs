//! The arithmetic: dequantise a row of weights and dot it with a vector.
//!
//! This is the whole of what a forward pass costs. Everything else in a
//! transformer — the norms, the softmax, the rotations — is linear in the width
//! of the model; the matrix-vector products are linear in its *parameters*, and
//! a 1.2-billion-parameter model in `Q8_0` is 1.3 GB of weights read per token.
//!
//! That number is why this file exists in the shape it does. `shared_weights`
//! measured a guest streaming a region at 1.38 cycles per byte warm, and the
//! arithmetic here is the same loop: read a weight, multiply by an activation,
//! accumulate. The measurement was taken before there were any weights, as the
//! floor a model would stand on. This is the model standing on it.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

use crate::gguf::{Gguf, Quant, TensorInfo};
use crate::math;

/// Threads someone else owns, which the matrix products may run on.
///
/// Without `std` there are no threads to have: a unikernel that wants more
/// than one processor starts them itself and hands them over through
/// [`set_workers`]. With `std`, rayon is the default and this replaces it,
/// which is how a host can try a different pool against the same kernels.
pub trait Workers: Sync {
    /// Run `task(0)` to `task(count - 1)`, each exactly once and in any order
    /// or in parallel, and return once every one has returned.
    fn run(&self, count: usize, task: &(dyn Fn(usize) + Sync));
}

/// The installed pool, as a leaked box holding the reference (a `dyn`
/// reference is two words, too wide for one atomic).
static WORKERS: AtomicPtr<&'static dyn Workers> = AtomicPtr::new(core::ptr::null_mut());

/// Run the matrix products on `workers` from now on.
///
/// Meant to be called once, at start-up; a second call replaces the first and
/// leaks two words.
pub fn set_workers(workers: &'static dyn Workers) {
    WORKERS.store(Box::into_raw(Box::new(workers)), Ordering::Release);
}

fn workers() -> Option<&'static dyn Workers> {
    let installed = WORKERS.load(Ordering::Acquire);
    // SAFETY: non-null only as a box leaked by `set_workers`, never freed.
    (!installed.is_null()).then(|| unsafe { *installed })
}

/// Run `f` over `out` in chunks of `chunk`, giving each its index: on the
/// installed [`Workers`] if there are any, otherwise across rayon's threads on
/// the host and one after another without `std`.
fn for_each_chunk<F>(out: &mut [f32], chunk: usize, f: F)
where
    F: Fn(usize, &mut [f32]) + Sync + Send,
{
    for_each_chunk_on(workers(), out, chunk, f);
}

/// [`for_each_chunk`] with the pool named rather than looked up.
fn for_each_chunk_on<F>(workers: Option<&dyn Workers>, out: &mut [f32], chunk: usize, f: F)
where
    F: Fn(usize, &mut [f32]) + Sync + Send,
{
    if let Some(workers) = workers {
        let len = out.len();
        // An address rather than a pointer, so the closure is `Sync`.
        let base = out.as_mut_ptr() as usize;
        workers.run(len.div_ceil(chunk), &|index| {
            let start = index * chunk;
            let end = (start + chunk).min(len);
            // SAFETY: `index` is handed out once per run, so the ranges are
            // disjoint and inside `out`, which the caller holds mutably until
            // `run` returns.
            let slots = unsafe {
                core::slice::from_raw_parts_mut((base as *mut f32).add(start), end - start)
            };
            f(index, slots);
        });
        return;
    }
    #[cfg(feature = "std")]
    {
        use rayon::prelude::*;
        out.par_chunks_mut(chunk)
            .enumerate()
            .for_each(|(index, slots)| f(index, slots));
    }
    #[cfg(not(feature = "std"))]
    for (index, slots) in out.chunks_mut(chunk).enumerate() {
        f(index, slots);
    }
}

/// Elements in one `Q8_0` block, and the bytes that hold them.
const Q8_BLOCK: usize = 32;
const Q8_BYTES: usize = 34;

/// Rows of a matrix given to one thread at a time.
///
/// One row was the obvious unit and the wrong one. A row is a couple of
/// kilobytes read and a couple of thousand multiply-accumulates, and the
/// embedding table has 128,256 of them — so a pass handed rayon a hundred
/// thousand tasks each too small to pay for being one, and the cost of handing
/// them out grew with the number of threads competing to take one.
///
/// That is what the knee was. Reading the same bytes with no arithmetic at all
/// does not knee: `examples/bandwidth` reaches 18.7 GiB/s on a *single* thread
/// and stays flat through twenty-four, while a forward pass peaked at 7 and got
/// worse as threads were added. The machine was never the limit; the
/// granularity was.
const ROWS_PER_TASK: usize = 64;

/// A tensor, as bytes inside the model's mapping plus what they mean.
///
/// Borrowed rather than owned, so a fleet of sessions over one model shares one
/// mapping and the weights are never copied — which is the property this whole
/// project measured before it had a model to apply it to.
pub struct Tensor<'a> {
    pub bytes: &'a [u8],
    pub quant: Quant,
    /// Length of one row: the fastest-varying dimension.
    pub row: usize,
    /// How many rows.
    pub rows: usize,
}

impl<'a> Tensor<'a> {
    /// Find `name` in `model`.
    pub fn find(model: &'a Gguf, name: &str) -> Result<Self, crate::gguf::Error> {
        let info: &TensorInfo = model.tensor(name)?;
        Ok(Self {
            bytes: model.bytes(info)?,
            quant: info.quant,
            row: info.row(),
            rows: info.rows(),
        })
    }

    /// Dequantise row `r` into `out`, which must be `self.row` long.
    pub fn row_into(&self, r: usize, out: &mut [f32]) {
        let start = self.quant.size_of(r * self.row);
        let len = self.quant.size_of(self.row);
        dequant(self.quant, &self.bytes[start..start + len], out);
    }

    /// `out[r] = row_r · x`, for every row.
    ///
    /// The rows are independent, which is the only parallelism a matrix-vector
    /// product has and all it needs: 24 threads against 1.3 GB per token is the
    /// difference between a second and a tenth of one.
    pub fn matvec(&self, x: &[f32], out: &mut [f32]) {
        debug_assert_eq!(x.len(), self.row);
        debug_assert_eq!(out.len(), self.rows);

        let row_bytes = self.quant.size_of(self.row);
        let quant = self.quant;

        // Quantised once for the whole matrix, not once per row: the
        // activations are the same vector for every row, and quantising them
        // 128,256 times would cost more than the product.
        let quantised = self.quantise_maybe(x);
        for_each_chunk(out, ROWS_PER_TASK, |chunk, slots| {
            let first = chunk * ROWS_PER_TASK;
            for (offset, slot) in slots.iter_mut().enumerate() {
                let r = first + offset;
                let row = &self.bytes[r * row_bytes..(r + 1) * row_bytes];
                *slot = match &quantised {
                    Some(q) => dot_q8_0_quantised(row, q),
                    None => dot(quant, row, x),
                };
            }
        });
    }

    /// The activations in integer form, when that is wanted and possible.
    ///
    /// `Q8_0` only: the integer product needs both sides in the same shape, and
    /// a float tensor has no block scale to multiply back in.
    fn quantise_maybe(&self, x: &[f32]) -> Option<QuantAct> {
        if !quantised_activations()
            || self.quant != Quant::Q8_0
            || !self.row.is_multiple_of(Q8_BLOCK)
        {
            return None;
        }
        let mut q = QuantAct::new();
        q.fill(x);
        Some(q)
    }

    /// `out[r * lanes + b] = row_r · x[b]`, for every row and every lane.
    ///
    /// This is the reason batching is worth anything. A matrix-vector product
    /// reads 1.25 GiB of weights to produce one token for one agent; this reads
    /// each row *once* and uses it for every lane, so eight agents cost one
    /// pass over the weights rather than eight. The arithmetic is eight times
    /// as much and the memory traffic is unchanged, which is the right trade on
    /// any machine where the weights do not fit in cache — that is, on every
    /// machine.
    ///
    /// The output is row-major (`rows × lanes`) rather than lane-major, because
    /// that is what lets the rows be handed to separate threads as contiguous
    /// slices. [`to_lanes`] turns it back the other way round, which costs a
    /// transpose of `rows × lanes` floats against a read of the whole matrix.
    ///
    /// `x` is lane-major: lane `b`'s activations are `x[b * row..][..row]`.
    pub fn matmul(&self, x: &[f32], lanes: usize, out: &mut [f32]) {
        debug_assert_eq!(x.len(), self.row * lanes);
        debug_assert_eq!(out.len(), self.rows * lanes);
        if lanes == 1 {
            // The same work, and it keeps the one-agent path off the wider one
            // while that is still the path everything else uses.
            return self.matvec(x, out);
        }

        let row_bytes = self.quant.size_of(self.row);
        let quant = self.quant;
        let width = self.row;
        // One quantisation per lane, shared by every row — the same reasoning
        // as the single-lane case, multiplied by the batch.
        let quantised: Option<Vec<QuantAct>> =
            if quantised_activations() && quant == Quant::Q8_0 && width.is_multiple_of(Q8_BLOCK) {
                Some(
                    (0..lanes)
                        .map(|b| {
                            let mut q = QuantAct::new();
                            q.fill(&x[b * width..(b + 1) * width]);
                            q
                        })
                        .collect(),
                )
            } else {
                None
            };

        for_each_chunk(out, lanes * ROWS_PER_TASK, |chunk, slots| {
            let first = chunk * ROWS_PER_TASK;
            for (offset, cells) in slots.chunks_mut(lanes).enumerate() {
                let r = first + offset;
                let row = &self.bytes[r * row_bytes..(r + 1) * row_bytes];
                for (b, cell) in cells.iter_mut().enumerate() {
                    *cell = match &quantised {
                        Some(all) => dot_q8_0_quantised(row, &all[b]),
                        None => dot(quant, row, &x[b * width..(b + 1) * width]),
                    };
                }
            }
        });
    }
}

// Which wide kernels this processor allows is [`crate::cpu::features`]: asked
// of the processor directly, once, so that a unikernel with no standard
// library decides the same way as the host. `HV2_INFER_SCALAR=1` and
// `HV2_INFER_AVX2=1` force the narrower paths on the host, which is how two
// paths are compared on one machine at one moment.

/// Whether to quantise the activations and do the product in integers.
///
/// **Off**, and the reason is a measurement that did not come out.
///
/// Quantising the activations is what unlocks `vpdpbusd`, which multiplies and
/// accumulates four bytes in one instruction and is the shape a `Q8_0` product
/// actually is. It is implemented here, scalar and 512-bit, and two things
/// about it are settled:
///
/// - **It does not change what the model says.** Thirty-two tokens of prose
///   came back identical token for token against the float path, and
///   `examples/batched`'s four answers survive. That was checked before any of
///   the wide code was written, because it is the question that decides whether
///   the speed would be worth having.
/// - **The wide kernel is right.** It agrees with the scalar integer one to
///   within rounding, which the tests check.
///
/// What is *not* settled is whether it is faster, and the honest reason is that
/// this host could not answer. The Windows side of it sat at 97% CPU while the
/// comparisons ran, and the same configuration measured 40.8, 54.3 and 58.9 ms
/// per token in three consecutive attempts — the difference between the two
/// paths is smaller than that. A default that changes what the model computes
/// needs a demonstrated benefit and there is not one yet, so the float path
/// ships and this waits for a quiet machine.
///
/// Pairing was tried and was not enough. Running the two paths *interleaved*
/// — float, integer, float, integer — so that whatever the host is doing hits
/// both equally is the right repair for a noisy machine, and six such pairs
/// came out at a mean difference of −1.2%, standard deviation 16 ms, three of
/// six signs each way. The float column alone drifted 45% over the same six
/// runs. The effect being looked for is smaller than that by more than an order
/// of magnitude.
///
/// So the bar is now a number rather than an adjective: the host's drift has to
/// be well under a percent across the run. `HV2_INFER_QUANT_ACT=1` turns it on,
/// which is how it should be re-measured when there is such a machine.
///
/// [`set_quantised_activations`] decides it in code (a unikernel has no
/// environment); until it is called the host reads the variable once.
pub fn quantised_activations() -> bool {
    match QUANT_ACT.load(Ordering::Relaxed) {
        ON => true,
        OFF => false,
        _ => {
            let on = from_environment();
            QUANT_ACT.store(if on { ON } else { OFF }, Ordering::Relaxed);
            on
        }
    }
}

/// Turn the integer products on or off for every tensor from now on.
pub fn set_quantised_activations(on: bool) {
    QUANT_ACT.store(if on { ON } else { OFF }, Ordering::Relaxed);
}

static QUANT_ACT: AtomicU8 = AtomicU8::new(UNSET);
const UNSET: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;

#[cfg(feature = "std")]
fn from_environment() -> bool {
    matches!(
        std::env::var("HV2_INFER_QUANT_ACT").ok().as_deref(),
        Some("1") | Some("true")
    )
}

#[cfg(not(feature = "std"))]
fn from_environment() -> bool {
    false
}

/// Turn a `rows × lanes` result into `lanes × rows`.
///
/// Small: a transpose of the *output* of a matrix product, which is the model's
/// width rather than its parameters. Even for the output head — 128,256 rows by
/// eight lanes, four megabytes — it is a rounding error against the 268 MB of
/// weights the product just read.
pub fn to_lanes(rowmajor: &[f32], rows: usize, lanes: usize, out: &mut [f32]) {
    debug_assert_eq!(rowmajor.len(), rows * lanes);
    debug_assert_eq!(out.len(), rows * lanes);
    for r in 0..rows {
        for b in 0..lanes {
            out[b * rows + r] = rowmajor[r * lanes + b];
        }
    }
}

/// Activations quantised into the same shape the weights are in.
///
/// A `Q8_0` product multiplies two numbers that are each a small integer times
/// a per-block scale. The weights arrive that way; the activations do not, so
/// every product so far has widened the weights to floats and done the work in
/// floating point. Quantising the activations instead makes the inner loop an
/// *integer* multiply-accumulate, which is what `avx512_vnni` does four at a
/// time in one instruction.
///
/// It is not free and not exact: an activation vector is squeezed into 8 bits
/// per element, which changes what the model computes. Whether that matters is
/// a question about answers rather than about speed, and it is checked by
/// asking the model things with known answers — see `examples/batched`.
pub struct QuantAct {
    /// One scale per 32-element block.
    scales: Vec<f32>,
    /// The sum of the quantised values in each block.
    ///
    /// Kept because the fast integer instruction wants one operand unsigned:
    /// adding 128 to every weight makes it so, and `sum(w + 128) * x` is
    /// `sum(w * x) + 128 * sum(x)`, so the correction needs this and is exact.
    sums: Vec<i32>,
    /// Thirty-two signed bytes per block.
    values: Vec<i8>,
}

impl QuantAct {
    /// An empty one, to be filled by [`QuantAct::fill`].
    pub fn new() -> Self {
        Self {
            scales: Vec::new(),
            sums: Vec::new(),
            values: Vec::new(),
        }
    }

    /// Quantise `x`, reusing whatever this already allocated.
    ///
    /// Symmetric and per block: the largest magnitude in each thirty-two
    /// elements maps to 127, which is the same scheme the weights use and
    /// therefore the one that loses least when the two are multiplied.
    pub fn fill(&mut self, x: &[f32]) {
        let blocks = x.len() / Q8_BLOCK;
        self.scales.clear();
        self.sums.clear();
        self.values.clear();
        self.scales.reserve(blocks);
        self.sums.reserve(blocks);
        self.values.reserve(blocks * Q8_BLOCK);

        let (blocks_of_x, _) = x.as_chunks::<Q8_BLOCK>();
        for block in blocks_of_x {
            let peak = block.iter().fold(0.0f32, |a, v| a.max(v.abs()));
            // A block of exact zeros has no scale to speak of; anything
            // non-zero divided by 127 is one.
            let scale = if peak > 0.0 { peak / 127.0 } else { 1.0 };
            let inverse = 1.0 / scale;
            let mut sum = 0i32;
            for value in block {
                let q = math::round(value * inverse).clamp(-127.0, 127.0) as i8;
                sum += i32::from(q);
                self.values.push(q);
            }
            self.scales.push(scale);
            self.sums.push(sum);
        }
    }
}

impl Default for QuantAct {
    fn default() -> Self {
        Self::new()
    }
}

/// One `Q8_0` row dotted with quantised activations, in integers.
///
/// The scalar spelling. It exists to answer the question that has to come
/// first — whether squeezing the activations to 8 bits changes what the model
/// says — without also introducing hand-written SIMD in the same step. If the
/// answers survive this, the same arithmetic is worth writing wide.
fn dot_q8_0_quant(row: &[u8], x: &QuantAct) -> f32 {
    let mut total = 0.0f32;
    for (block, (&scale, values)) in row.as_chunks::<Q8_BYTES>().0.iter().zip(
        x.scales
            .iter()
            .zip(x.values.as_chunks::<Q8_BLOCK>().0.iter()),
    ) {
        let weight_scale = f32::from(half::f16::from_le_bytes([block[0], block[1]]));
        let mut acc = 0i32;
        for (w, q) in block[2..].iter().zip(values) {
            acc += i32::from(*w as i8) * i32::from(*q);
        }
        total += weight_scale * scale * acc as f32;
    }
    total
}

/// One `Q8_0` row dotted with quantised activations, in one instruction per
/// thirty-two weights.
///
/// `vpdpbusd` multiplies four bytes and accumulates them into a 32-bit lane, so
/// a whole `Q8_0` block is one instruction over eight lanes. It wants its first
/// operand *unsigned*, and the weights are signed — flipping the top bit adds
/// 128 to every one of them, and `sum((w + 128) * q)` is
/// `sum(w * q) + 128 * sum(q)`, so the correction is exact and needs only the
/// block sum that [`QuantAct`] already keeps.
///
/// The scales differ per block, so the products cannot simply be accumulated
/// as integers. What is accumulated instead is the *scaled* eight-lane result,
/// which keeps the one horizontal reduction at the end rather than per block —
/// and that reduction, done per block, is what would have made this no faster
/// than the float path it replaces.
///
/// # Safety
///
/// The caller must have established AVX-512 VNNI, VL and BW.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512vnni,avx512vl,avx512bw,avx512f")]
unsafe fn dot_q8_0_vnni(row: &[u8], x: &QuantAct) -> f32 {
    use core::arch::x86_64::*;

    let mut acc = _mm512_setzero_ps();
    let mut correction = 0.0f32;
    let flip = _mm512_set1_epi8(-128i8);
    let blocks = row.len() / Q8_BYTES;

    // Two blocks at a time, because a 512-bit register holds sixty-four bytes
    // and a block is thirty-two. They cannot be loaded as one: a `Q8_0` block
    // is its scale followed by its data, so two consecutive blocks' *weights*
    // have two bytes of scale between them. Two 256-bit loads and an insert is
    // what stitches them, and it is still far fewer instructions than widening
    // every weight to a float.
    let mut pair = 0;
    while pair + 1 < blocks {
        let a = pair * Q8_BYTES;
        let b = (pair + 1) * Q8_BYTES;
        let wa = _mm256_loadu_si256(row.as_ptr().add(a + 2) as *const __m256i);
        let wb = _mm256_loadu_si256(row.as_ptr().add(b + 2) as *const __m256i);
        let w = _mm512_inserti32x8(_mm512_castsi256_si512(wa), wb, 1);
        let unsigned = _mm512_xor_si512(w, flip);

        let qa = _mm256_loadu_si256(x.values.as_ptr().add(pair * Q8_BLOCK) as *const __m256i);
        let qb = _mm256_loadu_si256(x.values.as_ptr().add((pair + 1) * Q8_BLOCK) as *const __m256i);
        let q = _mm512_inserti32x8(_mm512_castsi256_si512(qa), qb, 1);

        let dots = _mm512_dpbusd_epi32(_mm512_setzero_si512(), unsigned, q);

        // The two blocks have different scales and their results sit in the two
        // halves of the register, so the scale vector is built to match rather
        // than the results being reduced apart.
        let sa = f32::from(half::f16::from_le_bytes([row[a], row[a + 1]])) * x.scales[pair];
        let sb = f32::from(half::f16::from_le_bytes([row[b], row[b + 1]])) * x.scales[pair + 1];
        let scales = _mm512_insertf32x8(
            _mm512_castps256_ps512(_mm256_set1_ps(sa)),
            _mm256_set1_ps(sb),
            1,
        );
        acc = _mm512_fmadd_ps(_mm512_cvtepi32_ps(dots), scales, acc);
        correction += sa * x.sums[pair] as f32 + sb * x.sums[pair + 1] as f32;
        pair += 2;
    }

    let mut total = _mm512_reduce_add_ps(acc);

    // An odd last block, if the row has one.
    for index in pair..blocks {
        let at = index * Q8_BYTES;
        let scale = f32::from(half::f16::from_le_bytes([row[at], row[at + 1]])) * x.scales[index];
        let mut dot = 0i32;
        for (w, q) in row[at + 2..at + Q8_BYTES]
            .iter()
            .zip(&x.values[index * Q8_BLOCK..(index + 1) * Q8_BLOCK])
        {
            dot += i32::from(*w as i8) * i32::from(*q);
        }
        total += scale * dot as f32;
    }

    total - 128.0 * correction
}

/// The integer product, wide where the CPU allows and scalar otherwise.
fn dot_q8_0_quantised(row: &[u8], x: &QuantAct) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if crate::cpu::features().vnni {
        // SAFETY: `VNNI` is exactly the check for the instructions used.
        return unsafe { dot_q8_0_vnni(row, x) };
    }
    dot_q8_0_quant(row, x)
}

/// One row of any of the three kinds, dotted with `x`.
fn dot(quant: Quant, row: &[u8], x: &[f32]) -> f32 {
    match quant {
        Quant::Q8_0 => dot_q8_0(row, x),
        Quant::F32 => row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(x)
            .map(|(w, a)| f32::from_le_bytes(*w) * a)
            .sum(),
        Quant::F16 => row
            .as_chunks::<2>()
            .0
            .iter()
            .zip(x)
            .map(|(w, a)| f32::from(half::f16::from_le_bytes(*w)) * a)
            .sum(),
    }
}

/// One `Q8_0` row dotted with `x`.
///
/// Dispatched at runtime rather than at build time. Compiling the whole crate
/// with `-C target-cpu=native` is worth 1.29x on this host — 268 ms per forward
/// pass against 347, back to back at the same thread count — and produces a
/// binary that dies with an illegal instruction on an older machine. Detecting
/// once and calling the wide version keeps both.
fn dot_q8_0(row: &[u8], x: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if crate::cpu::features().avx512 {
        // SAFETY: `WIDER` is exactly the check that AVX-512F and BW are present.
        return unsafe { dot_q8_0_wider(row, x) };
    }
    #[cfg(target_arch = "x86_64")]
    if crate::cpu::features().avx2 {
        // SAFETY: `WIDE` is exactly the check that AVX2 and FMA are present.
        return unsafe { dot_q8_0_wide(row, x) };
    }
    dot_q8_0_scalar(row, x)
}

/// The same product, sixteen lanes at a time.
///
/// A `Q8_0` block is thirty-two weights, so it is exactly two of these
/// registers — which is the tidiest the arithmetic gets, and the reason this is
/// worth writing separately rather than letting the compiler widen the other
/// one.
///
/// What this deliberately is *not* is a VNNI kernel. `avx512_vnni` multiplies
/// and accumulates bytes in a single instruction and is the obvious shape for a
/// quantised product — but it wants both operands as integers, and the
/// activations here are floats. Using it means quantising the activation vector
/// too, which is a change to what the model computes and belongs behind its own
/// measurement of whether the answers survive it.
///
/// # Safety
///
/// The caller must have established that AVX-512F and AVX-512BW are available.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn dot_q8_0_wider(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;

    let mut total = _mm512_setzero_ps();
    let blocks = row.len() / Q8_BYTES;

    for block in 0..blocks {
        let at = block * Q8_BYTES;
        let scale = f32::from(half::f16::from_le_bytes([row[at], row[at + 1]]));
        let quants = row.as_ptr().add(at + 2);
        let activations = x.as_ptr().add(block * Q8_BLOCK);

        // Two halves of sixteen.
        let mut sum = _mm512_setzero_ps();
        for half in 0..2 {
            let sixteen = _mm_loadu_si128(quants.add(half * 16) as *const __m128i);
            let widened = _mm512_cvtepi32_ps(_mm512_cvtepi8_epi32(sixteen));
            let a = _mm512_loadu_ps(activations.add(half * 16));
            sum = _mm512_fmadd_ps(widened, a, sum);
        }
        total = _mm512_fmadd_ps(sum, _mm512_set1_ps(scale), total);
    }

    _mm512_reduce_add_ps(total)
}

/// The same product, eight lanes at a time.
///
/// A block's thirty-two bytes are widened to floats in four groups of eight,
/// multiplied by their activations and summed into a vector accumulator; the
/// block's shared scale is applied once at the end of the block rather than per
/// weight, which is the whole reason `Q8_0` is cheap.
///
/// # Safety
///
/// The caller must have established that AVX2 and FMA are available.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q8_0_wide(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;

    let mut total = _mm256_setzero_ps();
    let blocks = row.len() / Q8_BYTES;

    for block in 0..blocks {
        let at = block * Q8_BYTES;
        let scale = f32::from(half::f16::from_le_bytes([row[at], row[at + 1]]));
        let quants = row.as_ptr().add(at + 2);
        let activations = x.as_ptr().add(block * Q8_BLOCK);

        // Four groups of eight, which is what one AVX2 register holds.
        let mut sum = _mm256_setzero_ps();
        for group in 0..4 {
            let eight = _mm_loadl_epi64(quants.add(group * 8) as *const __m128i);
            let widened = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(eight));
            let a = _mm256_loadu_ps(activations.add(group * 8));
            sum = _mm256_fmadd_ps(widened, a, sum);
        }
        total = _mm256_fmadd_ps(sum, _mm256_set1_ps(scale), total);
    }

    // Horizontal sum: fold the eight lanes down to one.
    let high = _mm256_extractf128_ps(total, 1);
    let low = _mm256_castps256_ps128(total);
    let four = _mm_add_ps(low, high);
    let two = _mm_add_ps(four, _mm_movehl_ps(four, four));
    let one = _mm_add_ss(two, _mm_shuffle_ps(two, two, 0x55));
    _mm_cvtss_f32(one)
}

/// One `Q8_0` row dotted with `x`, one weight at a time.
///
/// A block is a 16-bit scale and thirty-two signed bytes. The scale comes out
/// of the inner loop — every weight in a block shares it — so the loop is a
/// multiply-accumulate over thirty-two bytes and one float multiply per block,
/// which is why `Q8_0` costs about what reading the bytes costs.
///
/// Kept as the definition of what the wide version must agree with, and used on
/// anything that is not an x86-64 with AVX2.
fn dot_q8_0_scalar(row: &[u8], x: &[f32]) -> f32 {
    let mut sum = 0.0f32;
    for (block, chunk) in row.as_chunks::<Q8_BYTES>().0.iter().zip(x.chunks(Q8_BLOCK)) {
        let scale = f32::from(half::f16::from_le_bytes([block[0], block[1]]));
        let mut acc = 0.0f32;
        for (q, a) in block[2..].iter().zip(chunk) {
            acc += f32::from(*q as i8) * a;
        }
        sum += scale * acc;
    }
    sum
}

/// Dequantise `bytes` into `out`.
/// Append `src` to `dst` as IEEE half floats, rounded to nearest.
///
/// How a key or a value goes into a conversation's cache: half the bytes of a
/// float, so half the memory an agent's conversation costs, and half what
/// attention has to read. Once per token per layer, so the plain conversion.
pub fn narrow(src: &[f32], dst: &mut Vec<u16>) {
    dst.extend(src.iter().map(|x| half::f16::from_f32(*x).to_bits()));
}

/// Half floats to floats, `src.len() == dst.len()`.
///
/// How the cache is read: every position of a head, every token, so it is the
/// one conversion that has to be wide -- sixteen at a time with AVX-512, eight
/// with F16C, one at a time otherwise.
///
/// # Panics
///
/// If the lengths differ.
pub fn widen(src: &[u16], dst: &mut [f32]) {
    assert_eq!(src.len(), dst.len(), "one float per half");
    #[cfg(target_arch = "x86_64")]
    {
        let f = crate::cpu::features();
        if f.avx512 {
            // SAFETY: AVX-512F was detected, with its register state saved.
            unsafe { widen_sixteen(src, dst) };
            return;
        }
        if f.f16c {
            // SAFETY: F16C and the AVX state it needs were detected.
            unsafe { widen_eight(src, dst) };
            return;
        }
    }
    widen_one(src, dst);
}

fn widen_one(src: &[u16], dst: &mut [f32]) {
    for (out, half) in dst.iter_mut().zip(src) {
        *out = half::f16::from_bits(*half).to_f32();
    }
}

/// [`widen`], sixteen at a time.
///
/// # Safety
///
/// The caller must have established that AVX-512F is available, and that the
/// slices are the same length.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn widen_sixteen(src: &[u16], dst: &mut [f32]) {
    use core::arch::x86_64::*;
    let whole = src.len() / 16 * 16;
    let mut i = 0;
    while i < whole {
        let halves = _mm256_loadu_si256(src.as_ptr().add(i) as *const __m256i);
        _mm512_storeu_ps(dst.as_mut_ptr().add(i), _mm512_cvtph_ps(halves));
        i += 16;
    }
    widen_one(&src[whole..], &mut dst[whole..]);
}

/// [`widen`], eight at a time.
///
/// # Safety
///
/// The caller must have established that F16C and AVX are available, and
/// that the slices are the same length.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx,f16c")]
unsafe fn widen_eight(src: &[u16], dst: &mut [f32]) {
    use core::arch::x86_64::*;
    let whole = src.len() / 8 * 8;
    let mut i = 0;
    while i < whole {
        let halves = _mm_loadu_si128(src.as_ptr().add(i) as *const __m128i);
        _mm256_storeu_ps(dst.as_mut_ptr().add(i), _mm256_cvtph_ps(halves));
        i += 8;
    }
    widen_one(&src[whole..], &mut dst[whole..]);
}

pub fn dequant(quant: Quant, bytes: &[u8], out: &mut [f32]) {
    match quant {
        Quant::F32 => {
            for (slot, w) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *slot = f32::from_le_bytes(*w);
            }
        }
        Quant::F16 => {
            for (slot, w) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *slot = f32::from(half::f16::from_le_bytes(*w));
            }
        }
        Quant::Q8_0 => {
            for (block, slots) in bytes
                .as_chunks::<Q8_BYTES>()
                .0
                .iter()
                .zip(out.chunks_mut(Q8_BLOCK))
            {
                let scale = f32::from(half::f16::from_le_bytes([block[0], block[1]]));
                for (slot, q) in slots.iter_mut().zip(&block[2..]) {
                    *slot = scale * f32::from(*q as i8);
                }
            }
        }
    }
}

/// Root-mean-square normalisation, scaled by a learned weight.
///
/// No mean subtraction and no bias — that is the whole difference from layer
/// normalisation, and it is why it is two lines.
pub fn rms_norm(x: &[f32], weight: &[f32], epsilon: f32, out: &mut [f32]) {
    let mean_square = x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32;
    let scale = 1.0 / math::sqrt(mean_square + epsilon);
    for ((slot, v), w) in out.iter_mut().zip(x).zip(weight) {
        *slot = v * scale * w;
    }
}

/// The sigmoid-weighted linear unit: `x * sigmoid(x)`.
pub fn silu(x: f32) -> f32 {
    x / (1.0 + math::exp(-x))
}

/// Softmax in place, shifted by the maximum so that `exp` cannot overflow.
///
/// The shift is not defensive decoration. Attention logits over a long context
/// reach the tens, `exp(89)` is already infinity in `f32`, and a single
/// infinity turns the whole distribution into a NaN — which reads downstream as
/// a model that has simply stopped saying anything sensible.
pub fn softmax(values: &mut [f32]) {
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut total = 0.0;
    for v in values.iter_mut() {
        *v = math::exp(*v - max);
        total += *v;
    }
    for v in values.iter_mut() {
        *v /= total;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every half float widens to the same float on every path this
    /// processor has, tails included, and narrowing a float that is exactly
    /// a half gives that half back.
    #[test]
    fn every_half_widens_alike_on_every_path() {
        let all: Vec<u16> = (0..=u16::MAX).collect();
        let mut reference = vec![0f32; all.len()];
        widen_one(&all, &mut reference);
        let same = |a: f32, b: f32| a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
        // Lengths that leave a tail for both wide paths.
        for len in [all.len(), all.len() - 5, 13, 1, 0] {
            let mut got = vec![0f32; len];
            widen(&all[..len], &mut got);
            for (i, (a, b)) in got.iter().zip(&reference).enumerate() {
                assert!(same(*a, *b), "dispatched, half {i:#06x}: {a} vs {b}");
            }
            #[cfg(target_arch = "x86_64")]
            {
                let f = crate::cpu::features();
                if f.f16c {
                    let mut eight = vec![0f32; len];
                    // SAFETY: F16C was detected; the lengths match.
                    unsafe { widen_eight(&all[..len], &mut eight) };
                    for (i, (a, b)) in eight.iter().zip(&reference).enumerate() {
                        assert!(same(*a, *b), "F16C, half {i:#06x}: {a} vs {b}");
                    }
                }
                if f.avx512 {
                    let mut sixteen = vec![0f32; len];
                    // SAFETY: AVX-512F was detected; the lengths match.
                    unsafe { widen_sixteen(&all[..len], &mut sixteen) };
                    for (i, (a, b)) in sixteen.iter().zip(&reference).enumerate() {
                        assert!(same(*a, *b), "AVX-512, half {i:#06x}: {a} vs {b}");
                    }
                }
            }
        }
        let finite: Vec<f32> = reference.iter().copied().filter(|x| !x.is_nan()).collect();
        let mut back = Vec::new();
        narrow(&finite, &mut back);
        let mut again = vec![0f32; back.len()];
        widen(&back, &mut again);
        assert!(finite
            .iter()
            .zip(&again)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    /// A pool that runs every task on the caller, last first, and counts them.
    struct Backwards(core::sync::atomic::AtomicUsize);

    impl Workers for Backwards {
        fn run(&self, count: usize, task: &(dyn Fn(usize) + Sync)) {
            for index in (0..count).rev() {
                self.0.fetch_add(1, Ordering::Relaxed);
                task(index);
            }
        }
    }

    #[test]
    fn borrowed_workers_see_every_chunk_once_including_a_short_last_one() {
        let pool = Backwards(core::sync::atomic::AtomicUsize::new(0));
        let mut out = vec![-1.0f32; ROWS_PER_TASK * 3 + 5];
        for_each_chunk_on(Some(&pool), &mut out, ROWS_PER_TASK, |index, slots| {
            assert!(slots.len() == ROWS_PER_TASK || index == 3);
            for (offset, slot) in slots.iter_mut().enumerate() {
                assert_eq!(*slot, -1.0, "written twice");
                *slot = (index * ROWS_PER_TASK + offset) as f32;
            }
        });
        assert_eq!(pool.0.load(Ordering::Relaxed), 4);
        for (i, v) in out.iter().enumerate() {
            assert_eq!(*v, i as f32);
        }
    }

    /// Build a `Q8_0` row of `blocks` blocks, and the activations to dot it
    /// with, from a cheap deterministic sequence — a random-looking pattern
    /// that is the same on every machine and in every run.
    fn row_and_activations(blocks: usize) -> (Vec<u8>, Vec<f32>) {
        let mut row = Vec::with_capacity(blocks * Q8_BYTES);
        let mut x = Vec::with_capacity(blocks * Q8_BLOCK);
        let mut state = 0x2BAD_B002u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state
        };
        for block in 0..blocks {
            // A scale that varies per block, including a small one, so that a
            // version applying it in the wrong place is visible.
            let scale = half::f16::from_f32(0.001 + block as f32 * 0.017);
            row.extend_from_slice(&scale.to_le_bytes());
            for _ in 0..Q8_BLOCK {
                row.push((next() >> 24) as u8);
                x.push((next() >> 16) as i32 as f32 / 65_536.0 - 0.5);
            }
        }
        (row, x)
    }

    /// The wide version has to agree with the scalar one. It is the only test
    /// that matters for a hand-written SIMD kernel: everything else it could
    /// get wrong still produces a number.
    #[test]
    fn the_wide_dot_product_agrees_with_the_scalar_one() {
        for blocks in [1, 2, 7, 64] {
            let (row, x) = row_and_activations(blocks);
            let scalar = dot_q8_0_scalar(&row, &x);
            let dispatched = dot_q8_0(&row, &x);
            let slack = scalar.abs().max(1.0) * 1e-4;
            assert!(
                (scalar - dispatched).abs() <= slack,
                "{blocks} blocks: scalar {scalar}, dispatched {dispatched}"
            );
        }
    }

    /// The integer path has to agree with the scalar integer path, which is a
    /// different question from whether either agrees with the float one.
    ///
    /// Note what this is on a processor without VNNI: `dot_q8_0_quantised`
    /// dispatches to `dot_q8_0_quant`, so it compares a function with itself
    /// and passes for free. The test above calls the VNNI kernel directly under
    /// its own feature check, which is the one that is not vacuous anywhere.
    ///
    /// It will not match the float product — quantising the activations is a
    /// real loss of precision and pretending otherwise with a loose tolerance
    /// would hide the wide kernel being wrong. So the wide integer version is
    /// checked against the narrow integer version, tightly, and whether the
    /// *model* survives the quantisation is checked by asking it questions.
    #[test]
    fn the_wide_integer_product_agrees_with_the_narrow_one() {
        for blocks in [1, 2, 7, 64] {
            let (row, x) = row_and_activations(blocks);
            let mut quantised = QuantAct::new();
            quantised.fill(&x);
            let narrow = dot_q8_0_quant(&row, &quantised);
            let wide = dot_q8_0_quantised(&row, &quantised);
            let slack = narrow.abs().max(1.0) * 1e-4;
            assert!(
                (narrow - wide).abs() <= slack,
                "{blocks} blocks: narrow {narrow}, wide {wide}"
            );
        }
    }

    /// And the integer product has to be a recognisable approximation of the
    /// float one. Not equal — it is 8-bit arithmetic — but a kernel with the
    /// correction term missing or the wrong sign would be wildly out, and this
    /// is what would catch that.
    #[test]
    fn the_integer_product_approximates_the_float_one() {
        let (row, x) = row_and_activations(64);
        let mut quantised = QuantAct::new();
        quantised.fill(&x);
        let exact = dot_q8_0_scalar(&row, &x);
        let approx = dot_q8_0_quant(&row, &quantised);
        let slack = exact.abs().max(1.0) * 0.02;
        assert!(
            (exact - approx).abs() <= slack,
            "quantised {approx} against exact {exact}, which is not the same shape of number"
        );
    }

    /// Every kernel this processor can execute, not just the one it chooses.
    ///
    /// The tests above go through the dispatcher, which picks exactly one:
    /// `wider` on a machine with AVX-512 and `wide` on a machine without. So on
    /// any given machine one of the two hand-written kernels is never run by
    /// the suite at all — and the one that is not run is the one whose bugs
    /// would reach somebody else's processor rather than this one. This calls
    /// each of them directly, under the same feature check the dispatcher uses.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn every_kernel_this_processor_has_agrees_with_the_scalar_one() {
        let mut ran = Vec::new();
        for blocks in [1, 2, 7, 64] {
            let (row, x) = row_and_activations(blocks);
            let scalar = dot_q8_0_scalar(&row, &x);
            let slack = scalar.abs().max(1.0) * 1e-4;

            if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
                // SAFETY: guarded by exactly the features it is compiled for.
                let wide = unsafe { dot_q8_0_wide(&row, &x) };
                assert!(
                    (scalar - wide).abs() <= slack,
                    "avx2, {blocks} blocks: scalar {scalar}, wide {wide}"
                );
                ran.push("avx2");
            }
            if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512bw") {
                // SAFETY: as above.
                let wider = unsafe { dot_q8_0_wider(&row, &x) };
                assert!(
                    (scalar - wider).abs() <= slack,
                    "avx512, {blocks} blocks: scalar {scalar}, wider {wider}"
                );
                ran.push("avx512");
            }

            // And the integer kernel, against the integer reference rather than
            // the float one -- quantising the activations is a real loss of
            // precision, and comparing across it would need a tolerance loose
            // enough to hide a wrong kernel.
            if is_x86_feature_detected!("avx512vnni")
                && is_x86_feature_detected!("avx512vl")
                && is_x86_feature_detected!("avx512bw")
            {
                let mut quantised = QuantAct::new();
                quantised.fill(&x);
                let narrow = dot_q8_0_quant(&row, &quantised);
                // SAFETY: as above.
                let vnni = unsafe { dot_q8_0_vnni(&row, &quantised) };
                let slack = narrow.abs().max(1.0) * 1e-4;
                assert!(
                    (narrow - vnni).abs() <= slack,
                    "vnni, {blocks} blocks: narrow {narrow}, vnni {vnni}"
                );
                ran.push("avx512vnni");
            }
        }
        // Reported rather than asserted: a processor with neither is a real
        // machine and this test is vacuous there, which is worth seeing in the
        // output rather than passing silently.
        ran.sort_unstable();
        ran.dedup();
        println!("kernels exercised beyond the scalar one: {ran:?}");
    }

    /// Summing in a different order gives a different rounding, so the tolerance
    /// above is real rather than decoration — but it must not be so loose that
    /// a wrong answer fits inside it.
    #[test]
    fn the_tolerance_would_not_hide_a_wrong_answer() {
        let (row, x) = row_and_activations(64);
        let right = dot_q8_0_scalar(&row, &x);
        // Dropping one block is the smallest plausible mistake a blocked kernel
        // makes, and it has to be outside the tolerance the test above allows.
        let short = dot_q8_0_scalar(&row[..63 * Q8_BYTES], &x[..63 * Q8_BLOCK]);
        let slack = right.abs().max(1.0) * 1e-4;
        assert!(
            (right - short).abs() > slack,
            "a missing block should not pass as agreement"
        );
    }
}
