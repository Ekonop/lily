//! Pure-Rust AVX2+FMA inference engines for `LilyEvents` (EfficientSED FMN10) and `LilyVocals` (Open-Unmix HQ).

use std::{
    arch::x86_64::*,
    fs,
    path::Path,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use super::infer::{SendMutPtr, WorkerPool, worker_count};
use crate::audio::has_avx2_fma;

const EVENTS_INPUT_LEN: usize = 128 * 1_000;
const EVENTS_OUTPUT_LEN: usize = 250;
const VOCALS_FRAMES: usize = 1_292;
const VOCALS_BINS: usize = 1_487;
const VOCALS_INPUT_LEN: usize = VOCALS_FRAMES * (2 * VOCALS_BINS);
const VOCALS_OUTPUT_LEN: usize = VOCALS_FRAMES;

const BLOB_HEADER_LEN: usize = 64;
const BLOB_SENTINEL: u32 = 0xDEAD_BEEF;
const BLOB_VERSION: u32 = 2;
const BLOB_DTYPE_FP16: u32 = 1;

// Inline 8-class singing head bias from `LilyEvents-fmn10-fp16-v1.model.mlmodel`.
const EVENTS_HEAD_BIAS: [f32; 8] = [
    -0.265_869_14,
    -0.249_389_65,
    -0.219_238_28,
    -0.211_425_78,
    -0.252_441_4,
    -0.212_402_34,
    -0.247_802_73,
    -0.242_797_85,
];

// Inline energy-ratio constants from `LilyVocals-umxhq-fp16-v1.model.mlmodel`.
const VOCALS_INV_STFT_SCALE: f32 = 0.015_625;
const VOCALS_ENERGY_FLOOR: f32 = 0.010_002_136;
const VOCALS_BAND_START: usize = 18;
const VOCALS_BAND_LEN: usize = 355;

#[inline]
fn has_f16c() -> bool {
    std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("f16c")
}

/// Converts one IEEE 754 binary16 value to `f32`.
#[inline]
fn f16_to_f32_scalar(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);
    let out = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Normalise subnormal binary16 into binary32.
            let shift = mant.leading_zeros() - 21;
            let e = 127 - 14 - shift;
            let m = (mant << (shift + 1)) & 0x03FF;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xFF << 23) | (mant << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };
    f32::from_bits(out)
}

#[target_feature(enable = "avx2", enable = "f16c")]
unsafe fn decode_f16_f16c(src: &[u8], dst: &mut [f32]) {
    let n = dst.len();
    debug_assert_eq!(src.len(), n * 2);
    let mut i = 0;
    // SAFETY: caller verified AVX2+F16C, `src` holds `2 * n` bytes, and `dst` holds `n` floats.
    unsafe {
        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        while i + 8 <= n {
            let h = _mm_loadu_si128(sp.add(i * 2).cast::<__m128i>());
            let f = _mm256_cvtph_ps(h);
            _mm256_storeu_ps(dp.add(i), f);
            i += 8;
        }
    }
    while i < n {
        let bits = u16::from_le_bytes([src[i * 2], src[i * 2 + 1]]);
        dst[i] = f16_to_f32_scalar(bits);
        i += 1;
    }
}

fn decode_f16_slice(src: &[u8], elems: usize) -> Result<Vec<f32>, String> {
    if src.len() != elems * 2 {
        return Err(format!(
            "expected {} FP16 bytes, got {}",
            elems * 2,
            src.len()
        ));
    }
    let mut out = vec![0.0f32; elems];
    if has_f16c() && elems >= 8 {
        // SAFETY: `has_f16c()` verified AVX2+F16C and `src.len() == elems * 2`.
        unsafe { decode_f16_f16c(src, &mut out) };
    } else {
        let (chunks, _) = src.as_chunks::<2>();
        for (dst, &chunk) in out.iter_mut().zip(chunks) {
            *dst = f16_to_f32_scalar(u16::from_le_bytes(chunk));
        }
    }
    if out.iter().any(|v| !v.is_finite()) {
        return Err("weights contain non-finite values".to_owned());
    }
    Ok(out)
}

/// Sequential reader for Core ML MIL `0xDEAD_BEEF` FP16 blobfiles.
struct BlobReader {
    data: Vec<u8>,
    pos: usize,
    remaining: u32,
}

impl BlobReader {
    fn from_bytes(data: Vec<u8>, expected_count: u32) -> Result<Self, String> {
        if data.len() < BLOB_HEADER_LEN {
            return Err("weight blobfile is too short".to_owned());
        }
        let count = u32::from_le_bytes(data[0..4].try_into().unwrap());
        let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
        if version != BLOB_VERSION {
            return Err(format!("unsupported MIL blob version {version}"));
        }
        if count != expected_count {
            return Err(format!(
                "expected {expected_count} weight blobs, got {count}"
            ));
        }
        Ok(Self {
            data,
            pos: BLOB_HEADER_LEN,
            remaining: count,
        })
    }

    fn take_f16(&mut self, expected_elems: usize) -> Result<Vec<f32>, String> {
        if self.remaining == 0 || self.pos + BLOB_HEADER_LEN > self.data.len() {
            return Err("weight blobfile ended early".to_owned());
        }
        let meta = &self.data[self.pos..self.pos + BLOB_HEADER_LEN];
        let sentinel = u32::from_le_bytes(meta[0..4].try_into().unwrap());
        let dtype = u32::from_le_bytes(meta[4..8].try_into().unwrap());
        let size = u64::from_le_bytes(meta[8..16].try_into().unwrap());
        let offset = u64::from_le_bytes(meta[16..24].try_into().unwrap());
        if sentinel != BLOB_SENTINEL {
            return Err(format!("bad MIL blob sentinel {sentinel:#x}"));
        }
        if dtype != BLOB_DTYPE_FP16 {
            return Err(format!("unsupported MIL blob dtype {dtype}"));
        }
        let expected_bytes = (expected_elems as u64)
            .checked_mul(2)
            .ok_or_else(|| "blob size overflow".to_owned())?;
        if size != expected_bytes {
            return Err(format!("expected {expected_bytes} blob bytes, got {size}"));
        }
        let start = usize::try_from(offset).map_err(|_| "blob offset overflow".to_owned())?;
        let len = usize::try_from(size).map_err(|_| "blob length overflow".to_owned())?;
        let end = start
            .checked_add(len)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| "blob extends past EOF".to_owned())?;
        let tensor = decode_f16_slice(&self.data[start..end], expected_elems)?;
        self.remaining -= 1;
        self.pos = end.next_multiple_of(BLOB_HEADER_LEN);
        Ok(tensor)
    }

    fn finish(self) -> Result<(), String> {
        if self.remaining != 0 {
            return Err(format!("{} unread weight blobs remain", self.remaining));
        }
        Ok(())
    }
}

#[inline]
fn check_cancel(is_cancelled: &impl Fn() -> bool) -> Result<(), String> {
    if is_cancelled() {
        Err("cancelled".to_owned())
    } else {
        Ok(())
    }
}

#[inline]
fn ensure_len(buf: &mut Vec<f32>, len: usize) -> &mut [f32] {
    if buf.len() < len {
        buf.resize(len, 0.0);
    }
    &mut buf[..len]
}

#[inline]
fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[inline]
fn hard_swish(x: f32) -> f32 {
    if x <= -3.0 {
        0.0
    } else if x >= 3.0 {
        x
    } else {
        x * (x * (1.0 / 6.0) + 0.5)
    }
}

/// Weight matrix `[rows, cols]` packed into `[rows.div_ceil(16), cols, 16]` for 6x16 AVX2 GEMM.
struct PackedMatrix {
    rows: usize,
    cols: usize,
    blocks: usize,
    data: Vec<f32>,
}

impl PackedMatrix {
    fn pack(src: &[f32], rows: usize, cols: usize) -> Self {
        assert_eq!(src.len(), rows * cols);
        let blocks = rows.div_ceil(16);
        let mut data = vec![0.0f32; blocks * cols * 16];
        for b in 0..blocks {
            let r0 = b * 16;
            let count = (rows - r0).min(16);
            let dst_base = b * cols * 16;
            for k in 0..cols {
                let col_off = dst_base + k * 16;
                for r in 0..count {
                    data[col_off + r] = src[(r0 + r) * cols + k];
                }
            }
        }
        Self {
            rows,
            cols,
            blocks,
            data,
        }
    }
}

/// Row source for `gemm_packed` that copies row `r` of the `[_, k]` matrix `a`.
fn rows_of(a: &[f32], k: usize) -> impl Fn(usize, &mut [f32]) + Sync + '_ {
    move |r: usize, dst: &mut [f32]| dst.copy_from_slice(&a[r * k..(r + 1) * k])
}

/// Computes `out[m, n] = sum_k a[m, k] * b[n, k] + bias[n]`, where `fill(r, dst)` writes row `r`
/// of `a`. Rows are built six at a time, so a derived input never needs a whole-matrix buffer.
fn gemm_packed(
    m: usize,
    b: &PackedMatrix,
    bias: Option<&[f32]>,
    out: &mut [f32],
    use_avx2: bool,
    pool: &WorkerPool,
    fill: impl Fn(usize, &mut [f32]) + Sync,
) {
    let n = b.rows;
    let k = b.cols;
    assert!(k > 0);
    assert_eq!(out.len(), m * n);
    let out_ptr = SendMutPtr(out.as_mut_ptr());
    // Six-row groups match the kernel's tile, and each row's sums never depend on the split.
    let run = |first: usize, count: usize| {
        let mut tile = vec![0.0f32; 6 * k];
        for group in first..first + count {
            let r0 = group * 6;
            let rows = (m - r0).min(6);
            for (r, dst) in tile.chunks_exact_mut(k).take(rows).enumerate() {
                fill(r0 + r, dst);
            }
            // SAFETY: each group owns rows `r0..r0 + rows` of `out`, which outlives this call.
            let o =
                unsafe { std::slice::from_raw_parts_mut(out_ptr.as_ptr().add(r0 * n), rows * n) };
            gemm_packed_range(&tile[..rows * k], rows, b, bias, o, use_avx2);
        }
    };
    if m.saturating_mul(n).saturating_mul(k) >= 2_000_000 {
        pool.parallel_range(m.div_ceil(6), run);
    } else {
        run(0, m.div_ceil(6));
    }
}

fn gemm_packed_range(
    a: &[f32],
    m: usize,
    b: &PackedMatrix,
    bias: Option<&[f32]>,
    out: &mut [f32],
    use_avx2: bool,
) {
    let n = b.rows;
    let k = b.cols;
    assert_eq!(a.len(), m * k);
    assert_eq!(out.len(), m * n);
    assert!(bias.is_none_or(|bias| bias.len() == n));
    if use_avx2 {
        // SAFETY: caller verified AVX2+FMA and the slice bounds are asserted above.
        unsafe { gemm_packed_avx2(a, m, b, bias, out) };
        return;
    }
    for row in 0..m {
        let a_row = &a[row * k..(row + 1) * k];
        let o_row = &mut out[row * n..(row + 1) * n];
        for blk in 0..b.blocks {
            let c0 = blk * 16;
            let count = (n - c0).min(16);
            let mut acc = [0.0f32; 16];
            if let Some(bias) = bias {
                acc[..count].copy_from_slice(&bias[c0..c0 + count]);
            }
            let b_blk = &b.data[blk * k * 16..(blk + 1) * k * 16];
            for kk in 0..k {
                let av = a_row[kk];
                let brow = &b_blk[kk * 16..kk * 16 + 16];
                for j in 0..16 {
                    acc[j] += av * brow[j];
                }
            }
            o_row[c0..c0 + count].copy_from_slice(&acc[..count]);
        }
    }
}

#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn gemm_packed_avx2(
    a: &[f32],
    m: usize,
    b: &PackedMatrix,
    bias: Option<&[f32]>,
    out: &mut [f32],
) {
    let n = b.rows;
    let k = b.cols;
    let ap = a.as_ptr();
    let bp = b.data.as_ptr();
    let op = out.as_mut_ptr();

    // SAFETY: caller verified AVX2+FMA; all pointer offsets are strictly inside `a`, `b.data`, `out`.
    unsafe {
        let mut row = 0;
        while row + 6 <= m {
            let a0 = ap.add(row * k);
            let a1 = a0.add(k);
            let a2 = a1.add(k);
            let a3 = a2.add(k);
            let a4 = a3.add(k);
            let a5 = a4.add(k);
            let o0 = op.add(row * n);
            let o1 = o0.add(n);
            let o2 = o1.add(n);
            let o3 = o2.add(n);
            let o4 = o3.add(n);
            let o5 = o4.add(n);

            for blk in 0..b.blocks {
                let c0 = blk * 16;
                let count = (n - c0).min(16);
                let (init0, init1) = load_bias_16(bias, c0, count);
                let (mut c00, mut c01) = (init0, init1);
                let (mut c10, mut c11) = (init0, init1);
                let (mut c20, mut c21) = (init0, init1);
                let (mut c30, mut c31) = (init0, init1);
                let (mut c40, mut c41) = (init0, init1);
                let (mut c50, mut c51) = (init0, init1);

                let mut b_ptr = bp.add(blk * k * 16);
                for kk in 0..k {
                    let bv0 = _mm256_loadu_ps(b_ptr);
                    let bv1 = _mm256_loadu_ps(b_ptr.add(8));
                    b_ptr = b_ptr.add(16);

                    let va0 = _mm256_broadcast_ss(&*a0.add(kk));
                    c00 = _mm256_fmadd_ps(va0, bv0, c00);
                    c01 = _mm256_fmadd_ps(va0, bv1, c01);

                    let va1 = _mm256_broadcast_ss(&*a1.add(kk));
                    c10 = _mm256_fmadd_ps(va1, bv0, c10);
                    c11 = _mm256_fmadd_ps(va1, bv1, c11);

                    let va2 = _mm256_broadcast_ss(&*a2.add(kk));
                    c20 = _mm256_fmadd_ps(va2, bv0, c20);
                    c21 = _mm256_fmadd_ps(va2, bv1, c21);

                    let va3 = _mm256_broadcast_ss(&*a3.add(kk));
                    c30 = _mm256_fmadd_ps(va3, bv0, c30);
                    c31 = _mm256_fmadd_ps(va3, bv1, c31);

                    let va4 = _mm256_broadcast_ss(&*a4.add(kk));
                    c40 = _mm256_fmadd_ps(va4, bv0, c40);
                    c41 = _mm256_fmadd_ps(va4, bv1, c41);

                    let va5 = _mm256_broadcast_ss(&*a5.add(kk));
                    c50 = _mm256_fmadd_ps(va5, bv0, c50);
                    c51 = _mm256_fmadd_ps(va5, bv1, c51);
                }

                store_16(o0.add(c0), c00, c01, count);
                store_16(o1.add(c0), c10, c11, count);
                store_16(o2.add(c0), c20, c21, count);
                store_16(o3.add(c0), c30, c31, count);
                store_16(o4.add(c0), c40, c41, count);
                store_16(o5.add(c0), c50, c51, count);
            }
            row += 6;
        }
        while row < m {
            let ar = ap.add(row * k);
            let or = op.add(row * n);
            for blk in 0..b.blocks {
                let c0 = blk * 16;
                let count = (n - c0).min(16);
                let (mut c00, mut c01) = load_bias_16(bias, c0, count);
                let mut b_ptr = bp.add(blk * k * 16);
                for kk in 0..k {
                    let bv0 = _mm256_loadu_ps(b_ptr);
                    let bv1 = _mm256_loadu_ps(b_ptr.add(8));
                    b_ptr = b_ptr.add(16);
                    let va = _mm256_broadcast_ss(&*ar.add(kk));
                    c00 = _mm256_fmadd_ps(va, bv0, c00);
                    c01 = _mm256_fmadd_ps(va, bv1, c01);
                }
                store_16(or.add(c0), c00, c01, count);
            }
            row += 1;
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn load_bias_16(bias: Option<&[f32]>, c0: usize, count: usize) -> (__m256, __m256) {
    // SAFETY: caller verified AVX2; partial tail copies into stack buffer before loading.
    unsafe {
        let Some(bias) = bias else {
            return (_mm256_setzero_ps(), _mm256_setzero_ps());
        };
        if count == 16 {
            let p = bias.as_ptr().add(c0);
            (_mm256_loadu_ps(p), _mm256_loadu_ps(p.add(8)))
        } else {
            let mut tmp = [0.0f32; 16];
            tmp[..count].copy_from_slice(&bias[c0..c0 + count]);
            (
                _mm256_loadu_ps(tmp.as_ptr()),
                _mm256_loadu_ps(tmp.as_ptr().add(8)),
            )
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn store_16(dst: *mut f32, v0: __m256, v1: __m256, count: usize) {
    // SAFETY: caller verified AVX2 and `dst` is writable for `count` floats.
    unsafe {
        if count == 16 {
            _mm256_storeu_ps(dst, v0);
            _mm256_storeu_ps(dst.add(8), v1);
        } else {
            let mut tmp = [0.0f32; 16];
            _mm256_storeu_ps(tmp.as_mut_ptr(), v0);
            _mm256_storeu_ps(tmp.as_mut_ptr().add(8), v1);
            std::ptr::copy_nonoverlapping(tmp.as_ptr(), dst, count);
        }
    }
}

/// Computes `out[n] = base[n] + sum_k h[k] * w[n, k]` for a single LSTM step (`n % 16 == 0`).
fn gemv_add_packed(base: &[f32], h: &[f32], w: &PackedMatrix, out: &mut [f32], use_avx2: bool) {
    let n = w.rows;
    let k = w.cols;
    assert_eq!(base.len(), n);
    assert_eq!(h.len(), k);
    assert_eq!(out.len(), n);
    assert!(n.is_multiple_of(16));

    if use_avx2 {
        // SAFETY: caller verified AVX2+FMA, and the asserts above bound every slice.
        unsafe { gemv_add_packed_avx2(base, h, w, out) };
        return;
    }
    for blk in 0..w.blocks {
        let c0 = blk * 16;
        let mut acc = [0.0f32; 16];
        acc.copy_from_slice(&base[c0..c0 + 16]);
        let w_blk = &w.data[blk * k * 16..(blk + 1) * k * 16];
        for (kk, &hv) in h.iter().enumerate() {
            let row = &w_blk[kk * 16..kk * 16 + 16];
            for j in 0..16 {
                acc[j] += hv * row[j];
            }
        }
        out[c0..c0 + 16].copy_from_slice(&acc);
    }
}

#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn gemv_add_packed_avx2(base: &[f32], h: &[f32], w: &PackedMatrix, out: &mut [f32]) {
    let k = w.cols;
    // SAFETY: caller verified AVX2+FMA and `w.rows == w.blocks * 16 == base.len() == out.len()`.
    unsafe {
        let bp = base.as_ptr();
        let hp = h.as_ptr();
        let wp = w.data.as_ptr();
        let op = out.as_mut_ptr();
        for blk in 0..w.blocks {
            let c0 = blk * 16;
            let mut acc0 = _mm256_loadu_ps(bp.add(c0));
            let mut acc1 = _mm256_loadu_ps(bp.add(c0 + 8));
            let mut w_ptr = wp.add(blk * k * 16);
            for kk in 0..k {
                let vh = _mm256_broadcast_ss(&*hp.add(kk));
                acc0 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w_ptr), acc0);
                acc1 = _mm256_fmadd_ps(vh, _mm256_loadu_ps(w_ptr.add(8)), acc1);
                w_ptr = w_ptr.add(16);
            }
            _mm256_storeu_ps(op.add(c0), acc0);
            _mm256_storeu_ps(op.add(c0 + 8), acc1);
        }
    }
}

// LilyEvents (EfficientSED FMN10) inference path.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    None,
    Relu,
    HardSwish,
}

struct Conv1x1 {
    out_c: usize,
    in_c: usize,
    weight: Vec<f32>,
    bias: Vec<f32>,
}

struct DepthwiseConv {
    channels: usize,
    k: usize,
    stride_h: usize,
    stride_w: usize,
    weight: Vec<f32>,
    bias: Vec<f32>,
}

struct SeBlock {
    mid: usize,
    fc1_w: Vec<f32>,
    fc1_b: Vec<f32>,
    fc2_w: Vec<f32>,
    fc2_b: Vec<f32>,
}

struct InvertedResidual {
    expand: Option<Conv1x1>,
    depthwise: DepthwiseConv,
    se: Option<SeBlock>,
    project: Conv1x1,
    act: Act,
    residual: bool,
}

struct EventsBlockSpec {
    in_c: usize,
    exp_c: Option<usize>,
    out_c: usize,
    k: usize,
    stride: (usize, usize),
    act: Act,
    se_mid: Option<usize>,
    residual: bool,
}

const EVENTS_SPECS: [EventsBlockSpec; 15] = [
    EventsBlockSpec {
        in_c: 16,
        exp_c: None,
        out_c: 16,
        k: 3,
        stride: (1, 1),
        act: Act::Relu,
        se_mid: None,
        residual: true,
    },
    EventsBlockSpec {
        in_c: 16,
        exp_c: Some(64),
        out_c: 24,
        k: 3,
        stride: (2, 2),
        act: Act::Relu,
        se_mid: None,
        residual: false,
    },
    EventsBlockSpec {
        in_c: 24,
        exp_c: Some(72),
        out_c: 24,
        k: 3,
        stride: (2, 1),
        act: Act::Relu,
        se_mid: None,
        residual: false,
    },
    EventsBlockSpec {
        in_c: 24,
        exp_c: Some(72),
        out_c: 40,
        k: 5,
        stride: (1, 1),
        act: Act::Relu,
        se_mid: Some(24),
        residual: false,
    },
    EventsBlockSpec {
        in_c: 40,
        exp_c: Some(120),
        out_c: 40,
        k: 5,
        stride: (1, 1),
        act: Act::Relu,
        se_mid: Some(32),
        residual: true,
    },
    EventsBlockSpec {
        in_c: 40,
        exp_c: Some(120),
        out_c: 40,
        k: 5,
        stride: (2, 1),
        act: Act::Relu,
        se_mid: Some(32),
        residual: false,
    },
    EventsBlockSpec {
        in_c: 40,
        exp_c: Some(240),
        out_c: 80,
        k: 3,
        stride: (1, 1),
        act: Act::HardSwish,
        se_mid: None,
        residual: false,
    },
    EventsBlockSpec {
        in_c: 80,
        exp_c: Some(200),
        out_c: 80,
        k: 3,
        stride: (2, 1),
        act: Act::HardSwish,
        se_mid: None,
        residual: false,
    },
    EventsBlockSpec {
        in_c: 80,
        exp_c: Some(184),
        out_c: 80,
        k: 3,
        stride: (1, 1),
        act: Act::HardSwish,
        se_mid: None,
        residual: true,
    },
    EventsBlockSpec {
        in_c: 80,
        exp_c: Some(184),
        out_c: 80,
        k: 3,
        stride: (1, 1),
        act: Act::HardSwish,
        se_mid: None,
        residual: true,
    },
    EventsBlockSpec {
        in_c: 80,
        exp_c: Some(480),
        out_c: 112,
        k: 3,
        stride: (2, 1),
        act: Act::HardSwish,
        se_mid: Some(120),
        residual: false,
    },
    EventsBlockSpec {
        in_c: 112,
        exp_c: Some(672),
        out_c: 112,
        k: 3,
        stride: (1, 1),
        act: Act::HardSwish,
        se_mid: Some(168),
        residual: true,
    },
    EventsBlockSpec {
        in_c: 112,
        exp_c: Some(672),
        out_c: 160,
        k: 5,
        stride: (1, 1),
        act: Act::HardSwish,
        se_mid: Some(168),
        residual: false,
    },
    EventsBlockSpec {
        in_c: 160,
        exp_c: Some(960),
        out_c: 160,
        k: 5,
        stride: (1, 1),
        act: Act::HardSwish,
        se_mid: Some(240),
        residual: true,
    },
    EventsBlockSpec {
        in_c: 160,
        exp_c: Some(960),
        out_c: 160,
        k: 5,
        stride: (2, 1),
        act: Act::HardSwish,
        se_mid: Some(240),
        residual: false,
    },
];

struct EventsWorkspace {
    buf_a: Vec<f32>,
    buf_b: Vec<f32>,
    buf_c: Vec<f32>,
}

impl EventsWorkspace {
    fn new() -> Self {
        Self {
            buf_a: Vec::new(),
            buf_b: Vec::new(),
            buf_c: Vec::new(),
        }
    }

    fn release(&mut self) {
        self.buf_a = Vec::new();
        self.buf_b = Vec::new();
        self.buf_c = Vec::new();
    }
}

/// Loaded `LilyEvents` (EfficientSED FMN10) neural network ready for repeated 10 s predictions.
pub(super) struct EventsModel {
    stem_w: Vec<f32>,
    stem_b: Vec<f32>,
    blocks: Vec<InvertedResidual>,
    final_conv: Conv1x1,
    head_w: Vec<f32>,
    use_avx2: bool,
    pool: WorkerPool,
    workspace: Mutex<EventsWorkspace>,
}

impl EventsModel {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|e| format!("couldn't read LilyEvents weights: {e}"))?;
        Self::from_blob_bytes(bytes)
    }

    fn from_blob_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        let mut reader = BlobReader::from_bytes(bytes, 125)?;
        let stem_w = reader.take_f16(16 * 3 * 3)?;
        let stem_b = reader.take_f16(16)?;

        let mut blocks = Vec::with_capacity(EVENTS_SPECS.len());
        for spec in &EVENTS_SPECS {
            let expand = if let Some(exp) = spec.exp_c {
                Some(Conv1x1 {
                    out_c: exp,
                    in_c: spec.in_c,
                    weight: reader.take_f16(exp * spec.in_c)?,
                    bias: reader.take_f16(exp)?,
                })
            } else {
                None
            };
            let mid_c = spec.exp_c.unwrap_or(spec.in_c);
            let depthwise = DepthwiseConv {
                channels: mid_c,
                k: spec.k,
                stride_h: spec.stride.0,
                stride_w: spec.stride.1,
                weight: reader.take_f16(mid_c * spec.k * spec.k)?,
                bias: reader.take_f16(mid_c)?,
            };
            let se = if let Some(se_mid) = spec.se_mid {
                Some(SeBlock {
                    mid: se_mid,
                    fc1_w: reader.take_f16(se_mid * mid_c)?,
                    fc1_b: reader.take_f16(se_mid)?,
                    fc2_w: reader.take_f16(mid_c * se_mid)?,
                    fc2_b: reader.take_f16(mid_c)?,
                })
            } else {
                None
            };
            let project = Conv1x1 {
                out_c: spec.out_c,
                in_c: mid_c,
                weight: reader.take_f16(spec.out_c * mid_c)?,
                bias: reader.take_f16(spec.out_c)?,
            };
            blocks.push(InvertedResidual {
                expand,
                depthwise,
                se,
                project,
                act: spec.act,
                residual: spec.residual,
            });
        }

        let final_conv = Conv1x1 {
            out_c: 960,
            in_c: 160,
            weight: reader.take_f16(960 * 160)?,
            bias: reader.take_f16(960)?,
        };
        let head_w = reader.take_f16(8 * 960)?;
        reader.finish()?;

        Ok(Self {
            stem_w,
            stem_b,
            blocks,
            final_conv,
            head_w,
            use_avx2: has_avx2_fma(),
            pool: WorkerPool::new(worker_count()),
            workspace: Mutex::new(EventsWorkspace::new()),
        })
    }

    pub(super) fn release_workspace(&self) {
        self.workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release();
    }

    /// Runs a `[128, 1000]` log-mel spectrogram and returns 250 singing probabilities in `[0, 1]`.
    pub(super) fn predict(
        &self,
        spectrum: &[f32],
        is_cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>, String> {
        if spectrum.len() != EVENTS_INPUT_LEN {
            return Err(format!(
                "expected {EVENTS_INPUT_LEN} LilyEvents floats, got {}",
                spectrum.len()
            ));
        }
        check_cancel(&is_cancelled)?;
        let mut ws = self
            .workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ws = &mut *ws;

        // Stem: [1, 128, 1000] -> [16, 64, 500].
        let mut h = 64usize;
        let mut w = 500usize;
        let stem_out = ensure_len(&mut ws.buf_a, 16 * h * w);
        run_stem_conv(spectrum, &self.stem_w, &self.stem_b, stem_out);

        for blk in &self.blocks {
            check_cancel(&is_cancelled)?;
            let spatial = h * w;
            let dw_in_len = blk.depthwise.channels * spatial;
            let next_h = h.div_ceil(blk.depthwise.stride_h);
            let next_w = w.div_ceil(blk.depthwise.stride_w);
            let next_spatial = next_h * next_w;

            // Expand (optional) -> buf_b, then depthwise -> buf_c (keeping input in buf_a for residual).
            if let Some(exp) = &blk.expand {
                let x = &ws.buf_a[..exp.in_c * spatial];
                let mid = ensure_len(&mut ws.buf_b, dw_in_len);
                conv1x1_nchw(
                    x,
                    spatial,
                    exp,
                    blk.act,
                    None,
                    mid,
                    self.use_avx2,
                    &self.pool,
                );
                let dw_out = ensure_len(&mut ws.buf_c, blk.depthwise.channels * next_spatial);
                depthwise_conv2d(
                    &ws.buf_b[..dw_in_len],
                    h,
                    w,
                    &blk.depthwise,
                    blk.act,
                    dw_out,
                    self.use_avx2,
                );
            } else {
                let x = &ws.buf_a[..blk.depthwise.channels * spatial];
                let dw_out = ensure_len(&mut ws.buf_c, blk.depthwise.channels * next_spatial);
                depthwise_conv2d(x, h, w, &blk.depthwise, blk.act, dw_out, self.use_avx2);
            }

            if let Some(se) = &blk.se {
                let feat = &mut ws.buf_c[..blk.depthwise.channels * next_spatial];
                apply_se(
                    feat,
                    blk.depthwise.channels,
                    next_spatial,
                    se,
                    self.use_avx2,
                );
            }

            let out_len = blk.project.out_c * next_spatial;
            let skip = blk.residual.then_some(&ws.buf_a[..out_len]);
            let proj_out = ensure_len(&mut ws.buf_b, out_len);
            conv1x1_nchw(
                &ws.buf_c[..blk.depthwise.channels * next_spatial],
                next_spatial,
                &blk.project,
                Act::None,
                skip,
                proj_out,
                self.use_avx2,
                &self.pool,
            );

            std::mem::swap(&mut ws.buf_a, &mut ws.buf_b);
            h = next_h;
            w = next_w;
        }
        check_cancel(&is_cancelled)?;
        debug_assert_eq!((h, w), (1, EVENTS_OUTPUT_LEN));

        // Final 1x1 conv: [160, 1, 250] -> [960, 1, 250] with HardSwish.
        let final_out = ensure_len(&mut ws.buf_b, 960 * EVENTS_OUTPUT_LEN);
        conv1x1_nchw(
            &ws.buf_a[..160 * EVENTS_OUTPUT_LEN],
            EVENTS_OUTPUT_LEN,
            &self.final_conv,
            Act::HardSwish,
            None,
            final_out,
            self.use_avx2,
            &self.pool,
        );

        // Head: for each frame t in 0..250, compute max over 8 classes then sigmoid.
        let feat = &ws.buf_b[..960 * EVENTS_OUTPUT_LEN];
        let mut scores = vec![0.0f32; EVENTS_OUTPUT_LEN];
        for (t, score) in scores.iter_mut().enumerate() {
            let mut best = f32::NEG_INFINITY;
            for (cls, &bias) in EVENTS_HEAD_BIAS.iter().enumerate() {
                let w_row = &self.head_w[cls * 960..(cls + 1) * 960];
                let mut acc = bias;
                for (c, &wc) in w_row.iter().enumerate() {
                    acc += wc * feat[c * EVENTS_OUTPUT_LEN + t];
                }
                if acc > best {
                    best = acc;
                }
            }
            *score = sigmoid(best);
        }
        Ok(scores)
    }
}

fn run_stem_conv(input: &[f32], weight: &[f32], bias: &[f32], out: &mut [f32]) {
    const IN_H: usize = 128;
    const IN_W: usize = 1_000;
    const OUT_H: usize = 64;
    const OUT_W: usize = 500;
    for co in 0..16 {
        let w = &weight[co * 9..co * 9 + 9];
        let b = bias[co];
        let dst = &mut out[co * OUT_H * OUT_W..(co + 1) * OUT_H * OUT_W];
        for oh in 0..OUT_H {
            let ih0 = (oh * 2) as isize - 1;
            let row_off = oh * OUT_W;
            for ow in 0..OUT_W {
                let iw0 = (ow * 2) as isize - 1;
                let mut acc = b;
                for kh in 0..3isize {
                    let ih = ih0 + kh;
                    if ih < 0 || ih >= IN_H as isize {
                        continue;
                    }
                    let in_row = ih as usize * IN_W;
                    let wk = kh as usize * 3;
                    for kw in 0..3isize {
                        let iw = iw0 + kw;
                        if iw >= 0 && iw < IN_W as isize {
                            acc += w[wk + kw as usize] * input[in_row + iw as usize];
                        }
                    }
                }
                dst[row_off + ow] = hard_swish(acc);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn conv1x1_nchw(
    x: &[f32],
    spatial: usize,
    conv: &Conv1x1,
    act: Act,
    skip: Option<&[f32]>,
    out: &mut [f32],
    use_avx2: bool,
    pool: &WorkerPool,
) {
    let co_total = conv.out_c;
    let ci_total = conv.in_c;
    assert_eq!(out.len(), co_total * spatial);
    let out_ptr = SendMutPtr(out.as_mut_ptr());
    // Splits stay on four-channel groups, as the kernel's leftover channels skip FMA and
    // splitting elsewhere would change the bits.
    let run = |first: usize, count: usize| {
        let c0 = first * 4;
        let take = ((first + count) * 4).min(co_total) - c0;
        let span = c0 * spatial..(c0 + take) * spatial;
        // SAFETY: each range owns channels `c0..c0 + take` of `out`, which outlives this call.
        let o =
            unsafe { std::slice::from_raw_parts_mut(out_ptr.as_ptr().add(span.start), span.len()) };
        conv1x1_nchw_range(
            x,
            spatial,
            ci_total,
            take,
            &conv.weight[c0 * ci_total..(c0 + take) * ci_total],
            &conv.bias[c0..c0 + take],
            act,
            skip.map(|sk| &sk[span.clone()]),
            o,
            use_avx2,
        );
    };
    if co_total.saturating_mul(ci_total).saturating_mul(spatial) >= 1_500_000 {
        pool.parallel_range(co_total.div_ceil(4), run);
    } else {
        run(0, co_total.div_ceil(4));
    }
}

#[allow(clippy::too_many_arguments)]
fn conv1x1_nchw_range(
    x: &[f32],
    spatial: usize,
    ci_total: usize,
    co_count: usize,
    weight: &[f32],
    bias: &[f32],
    act: Act,
    skip: Option<&[f32]>,
    out: &mut [f32],
    use_avx2: bool,
) {
    assert_eq!(x.len(), ci_total * spatial);
    assert_eq!(weight.len(), co_count * ci_total);
    assert_eq!(bias.len(), co_count);
    assert_eq!(out.len(), co_count * spatial);
    assert!(skip.is_none_or(|sk| sk.len() == co_count * spatial));
    if use_avx2 && spatial >= 16 {
        // SAFETY: caller verified AVX2+FMA, and the asserts above bound every slice.
        unsafe { conv1x1_nchw_avx2(x, spatial, ci_total, co_count, weight, bias, act, skip, out) };
        return;
    }
    for co in 0..co_count {
        let w_row = &weight[co * ci_total..(co + 1) * ci_total];
        let dst = &mut out[co * spatial..(co + 1) * spatial];
        dst.fill(bias[co]);
        for (ci, &wc) in w_row.iter().enumerate() {
            let x_row = &x[ci * spatial..(ci + 1) * spatial];
            for (d, &xv) in dst.iter_mut().zip(x_row) {
                *d += wc * xv;
            }
        }
        if let Some(sk) = skip {
            let sk_row = &sk[co * spatial..(co + 1) * spatial];
            for (d, &sv) in dst.iter_mut().zip(sk_row) {
                *d += sv;
            }
        }
        apply_act_scalar(dst, act);
    }
}

fn apply_act_scalar(buf: &mut [f32], act: Act) {
    match act {
        Act::None => {}
        Act::Relu => {
            for v in buf.iter_mut() {
                *v = v.max(0.0);
            }
        }
        Act::HardSwish => {
            for v in buf.iter_mut() {
                *v = hard_swish(*v);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn conv1x1_nchw_avx2(
    x: &[f32],
    spatial: usize,
    ci_total: usize,
    co_count: usize,
    weight: &[f32],
    bias: &[f32],
    act: Act,
    skip: Option<&[f32]>,
    out: &mut [f32],
) {
    let xp = x.as_ptr();
    let wp = weight.as_ptr();
    let bp = bias.as_ptr();
    let op = out.as_mut_ptr();
    let sp = skip.map_or(std::ptr::null(), <[f32]>::as_ptr);

    // SAFETY: caller verified AVX2+FMA; every pointer arithmetic stays inside `x`, `weight`, `bias`, `skip`, `out`.
    unsafe {
        let zero = _mm256_setzero_ps();
        let neg3 = _mm256_set1_ps(-3.0);
        let one = _mm256_set1_ps(1.0);
        let sixth = _mm256_set1_ps(1.0 / 6.0);
        let half = _mm256_set1_ps(0.5);

        let activate = |v: __m256| -> __m256 {
            match act {
                Act::None => v,
                Act::Relu => _mm256_max_ps(v, zero),
                Act::HardSwish => {
                    let mask = _mm256_cmp_ps::<_CMP_GT_OQ>(v, neg3);
                    let t = _mm256_and_ps(v, mask);
                    let sig =
                        _mm256_min_ps(_mm256_max_ps(_mm256_fmadd_ps(t, sixth, half), zero), one);
                    _mm256_mul_ps(t, sig)
                }
            }
        };

        let mut co = 0;
        while co + 4 <= co_count {
            let w0 = wp.add(co * ci_total);
            let w1 = w0.add(ci_total);
            let w2 = w1.add(ci_total);
            let w3 = w2.add(ci_total);
            let o0 = op.add(co * spatial);
            let o1 = o0.add(spatial);
            let o2 = o1.add(spatial);
            let o3 = o2.add(spatial);
            let b0 = _mm256_set1_ps(*bp.add(co));
            let b1 = _mm256_set1_ps(*bp.add(co + 1));
            let b2 = _mm256_set1_ps(*bp.add(co + 2));
            let b3 = _mm256_set1_ps(*bp.add(co + 3));

            let mut n = 0;
            while n + 16 <= spatial {
                let (mut a00, mut a01) = (b0, b0);
                let (mut a10, mut a11) = (b1, b1);
                let (mut a20, mut a21) = (b2, b2);
                let (mut a30, mut a31) = (b3, b3);

                let mut x_ptr = xp.add(n);
                for ci in 0..ci_total {
                    let xv0 = _mm256_loadu_ps(x_ptr);
                    let xv1 = _mm256_loadu_ps(x_ptr.add(8));
                    x_ptr = x_ptr.add(spatial);

                    let vw0 = _mm256_broadcast_ss(&*w0.add(ci));
                    a00 = _mm256_fmadd_ps(vw0, xv0, a00);
                    a01 = _mm256_fmadd_ps(vw0, xv1, a01);

                    let vw1 = _mm256_broadcast_ss(&*w1.add(ci));
                    a10 = _mm256_fmadd_ps(vw1, xv0, a10);
                    a11 = _mm256_fmadd_ps(vw1, xv1, a11);

                    let vw2 = _mm256_broadcast_ss(&*w2.add(ci));
                    a20 = _mm256_fmadd_ps(vw2, xv0, a20);
                    a21 = _mm256_fmadd_ps(vw2, xv1, a21);

                    let vw3 = _mm256_broadcast_ss(&*w3.add(ci));
                    a30 = _mm256_fmadd_ps(vw3, xv0, a30);
                    a31 = _mm256_fmadd_ps(vw3, xv1, a31);
                }

                if !sp.is_null() {
                    let s0 = sp.add(co * spatial + n);
                    let s1 = s0.add(spatial);
                    let s2 = s1.add(spatial);
                    let s3 = s2.add(spatial);
                    a00 = _mm256_add_ps(a00, _mm256_loadu_ps(s0));
                    a01 = _mm256_add_ps(a01, _mm256_loadu_ps(s0.add(8)));
                    a10 = _mm256_add_ps(a10, _mm256_loadu_ps(s1));
                    a11 = _mm256_add_ps(a11, _mm256_loadu_ps(s1.add(8)));
                    a20 = _mm256_add_ps(a20, _mm256_loadu_ps(s2));
                    a21 = _mm256_add_ps(a21, _mm256_loadu_ps(s2.add(8)));
                    a30 = _mm256_add_ps(a30, _mm256_loadu_ps(s3));
                    a31 = _mm256_add_ps(a31, _mm256_loadu_ps(s3.add(8)));
                }

                _mm256_storeu_ps(o0.add(n), activate(a00));
                _mm256_storeu_ps(o0.add(n + 8), activate(a01));
                _mm256_storeu_ps(o1.add(n), activate(a10));
                _mm256_storeu_ps(o1.add(n + 8), activate(a11));
                _mm256_storeu_ps(o2.add(n), activate(a20));
                _mm256_storeu_ps(o2.add(n + 8), activate(a21));
                _mm256_storeu_ps(o3.add(n), activate(a30));
                _mm256_storeu_ps(o3.add(n + 8), activate(a31));
                n += 16;
            }
            for rem in n..spatial {
                let mut acc = [
                    *bp.add(co),
                    *bp.add(co + 1),
                    *bp.add(co + 2),
                    *bp.add(co + 3),
                ];
                for ci in 0..ci_total {
                    let xv = *xp.add(ci * spatial + rem);
                    acc[0] += *w0.add(ci) * xv;
                    acc[1] += *w1.add(ci) * xv;
                    acc[2] += *w2.add(ci) * xv;
                    acc[3] += *w3.add(ci) * xv;
                }
                if !sp.is_null() {
                    for (r, a) in acc.iter_mut().enumerate() {
                        *a += *sp.add((co + r) * spatial + rem);
                    }
                }
                apply_act_scalar(&mut acc, act);
                *o0.add(rem) = acc[0];
                *o1.add(rem) = acc[1];
                *o2.add(rem) = acc[2];
                *o3.add(rem) = acc[3];
            }
            co += 4;
        }
        while co < co_count {
            let w_row = &weight[co * ci_total..(co + 1) * ci_total];
            let dst = &mut out[co * spatial..(co + 1) * spatial];
            dst.fill(bias[co]);
            for (ci, &wc) in w_row.iter().enumerate() {
                let x_row = &x[ci * spatial..(ci + 1) * spatial];
                for (d, &xv) in dst.iter_mut().zip(x_row) {
                    *d += wc * xv;
                }
            }
            if let Some(sk) = skip {
                let sk_row = &sk[co * spatial..(co + 1) * spatial];
                for (d, &sv) in dst.iter_mut().zip(sk_row) {
                    *d += sv;
                }
            }
            apply_act_scalar(dst, act);
            co += 1;
        }
    }
}

fn depthwise_conv2d(
    x: &[f32],
    in_h: usize,
    in_w: usize,
    dw: &DepthwiseConv,
    act: Act,
    out: &mut [f32],
    use_avx2: bool,
) {
    let out_h = in_h.div_ceil(dw.stride_h);
    let out_w = in_w.div_ceil(dw.stride_w);
    let pad = (dw.k / 2) as isize;
    let k = dw.k;
    let k2 = k * k;
    let in_hw = in_h * in_w;
    let out_hw = out_h * out_w;

    for c in 0..dw.channels {
        let src = &x[c * in_hw..(c + 1) * in_hw];
        let dst = &mut out[c * out_hw..(c + 1) * out_hw];
        let w = &dw.weight[c * k2..(c + 1) * k2];
        let b = dw.bias[c];

        for oh in 0..out_h {
            let ih0 = (oh * dw.stride_h) as isize - pad;
            let dst_row = &mut dst[oh * out_w..(oh + 1) * out_w];
            if dw.stride_w == 1 && in_w >= k {
                let pad_u = pad as usize;
                // Left edge (0..pad).
                for (ow, slot) in dst_row.iter_mut().enumerate().take(pad_u.min(out_w)) {
                    *slot = dw_pixel(src, in_h, in_w, w, b, k, ih0, ow as isize - pad);
                }
                // Contiguous interior (pad..out_w - pad): zero horizontal bounds checks.
                let mid_end = out_w.saturating_sub(pad_u);
                if pad_u < mid_end {
                    let mid = &mut dst_row[pad_u..mid_end];
                    mid.fill(b);
                    for kh in 0..k {
                        let ih = ih0 + kh as isize;
                        if ih < 0 || ih >= in_h as isize {
                            continue;
                        }
                        let src_row = &src[ih as usize * in_w..(ih as usize + 1) * in_w];
                        for kw in 0..k {
                            let wv = w[kh * k + kw];
                            let s_slice = &src_row[kw..kw + mid.len()];
                            if use_avx2 {
                                // SAFETY: `use_avx2` checked AVX2+FMA and slices have equal length.
                                unsafe { axpy_avx2(wv, s_slice, mid) };
                            } else {
                                for (d, &sv) in mid.iter_mut().zip(s_slice) {
                                    *d += wv * sv;
                                }
                            }
                        }
                    }
                }
                // Right edge (mid_end..out_w).
                for (ow, slot) in dst_row
                    .iter_mut()
                    .enumerate()
                    .take(out_w)
                    .skip(mid_end.max(pad_u))
                {
                    *slot = dw_pixel(src, in_h, in_w, w, b, k, ih0, ow as isize - pad);
                }
            } else {
                for (ow, slot) in dst_row.iter_mut().enumerate() {
                    *slot = dw_pixel(
                        src,
                        in_h,
                        in_w,
                        w,
                        b,
                        k,
                        ih0,
                        (ow * dw.stride_w) as isize - pad,
                    );
                }
            }
            apply_act_scalar(dst_row, act);
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn dw_pixel(
    src: &[f32],
    in_h: usize,
    in_w: usize,
    w: &[f32],
    bias: f32,
    k: usize,
    ih0: isize,
    iw0: isize,
) -> f32 {
    let mut acc = bias;
    for kh in 0..k {
        let ih = ih0 + kh as isize;
        if ih < 0 || ih >= in_h as isize {
            continue;
        }
        let row = ih as usize * in_w;
        for kw in 0..k {
            let iw = iw0 + kw as isize;
            if iw >= 0 && iw < in_w as isize {
                acc += w[kh * k + kw] * src[row + iw as usize];
            }
        }
    }
    acc
}

#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn axpy_avx2(alpha: f32, x: &[f32], y: &mut [f32]) {
    let n = x.len().min(y.len());
    let mut i = 0;
    // SAFETY: caller verified AVX2+FMA and `i + 8 <= n` stays within both slices.
    unsafe {
        let va = _mm256_set1_ps(alpha);
        let xp = x.as_ptr();
        let yp = y.as_mut_ptr();
        while i + 8 <= n {
            let xv = _mm256_loadu_ps(xp.add(i));
            let yv = _mm256_loadu_ps(yp.add(i));
            _mm256_storeu_ps(yp.add(i), _mm256_fmadd_ps(va, xv, yv));
            i += 8;
        }
    }
    while i < n {
        y[i] += alpha * x[i];
        i += 1;
    }
}

fn apply_se(feat: &mut [f32], channels: usize, spatial: usize, se: &SeBlock, use_avx2: bool) {
    let inv = 1.0 / spatial as f32;
    let mut pooled = vec![0.0f32; channels];
    for (c, slot) in pooled.iter_mut().enumerate() {
        let slice = &feat[c * spatial..(c + 1) * spatial];
        let mut sum = 0.0f32;
        for &v in slice {
            sum += v;
        }
        *slot = sum * inv;
    }
    let mut hidden = vec![0.0f32; se.mid];
    for (m, slot) in hidden.iter_mut().enumerate() {
        let w_row = &se.fc1_w[m * channels..(m + 1) * channels];
        let mut acc = se.fc1_b[m];
        for (&p, &w) in pooled.iter().zip(w_row) {
            acc += p * w;
        }
        *slot = acc.max(0.0);
    }
    for c in 0..channels {
        let w_row = &se.fc2_w[c * se.mid..(c + 1) * se.mid];
        let mut acc = se.fc2_b[c];
        for (&h, &w) in hidden.iter().zip(w_row) {
            acc += h * w;
        }
        let scale = sigmoid(acc);
        let slice = &mut feat[c * spatial..(c + 1) * spatial];
        if use_avx2 {
            // SAFETY: `use_avx2` verified AVX2+FMA.
            unsafe { scale_slice_avx2(slice, scale) };
        } else {
            for v in slice.iter_mut() {
                *v *= scale;
            }
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn scale_slice_avx2(slice: &mut [f32], scale: f32) {
    let n = slice.len();
    let mut i = 0;
    // SAFETY: caller verified AVX2 and `i + 8 <= n` stays within `slice`.
    unsafe {
        let vs = _mm256_set1_ps(scale);
        let p = slice.as_mut_ptr();
        while i + 8 <= n {
            _mm256_storeu_ps(p.add(i), _mm256_mul_ps(_mm256_loadu_ps(p.add(i)), vs));
            i += 8;
        }
    }
    while i < n {
        slice[i] *= scale;
        i += 1;
    }
}

// LilyVocals (Open-Unmix HQ) inference path.

struct LstmDirection {
    w_ih: PackedMatrix,
    w_hh: PackedMatrix,
    bias: Vec<f32>,
}

struct BiLstmLayer {
    fwd: LstmDirection,
    bwd: LstmDirection,
}

struct VocalsWorkspace {
    fc1: Vec<f32>,
    lstm_a: Vec<f32>,
    lstm_b: Vec<f32>,
    proj_fwd: Vec<f32>,
    proj_bwd: Vec<f32>,
    /// Forward then backward recurrence outputs, one `[1292, 256]` half each.
    dir_out: Vec<f32>,
    fc2: Vec<f32>,
    mask: Vec<f32>,
}

impl VocalsWorkspace {
    fn new() -> Self {
        Self {
            fc1: Vec::new(),
            lstm_a: Vec::new(),
            lstm_b: Vec::new(),
            proj_fwd: Vec::new(),
            proj_bwd: Vec::new(),
            dir_out: Vec::new(),
            fc2: Vec::new(),
            mask: Vec::new(),
        }
    }

    fn release(&mut self) {
        self.fc1 = Vec::new();
        self.lstm_a = Vec::new();
        self.lstm_b = Vec::new();
        self.proj_fwd = Vec::new();
        self.proj_bwd = Vec::new();
        self.dir_out = Vec::new();
        self.fc2 = Vec::new();
        self.mask = Vec::new();
    }
}

/// Loaded `LilyVocals` (Open-Unmix HQ) neural network for 30 s stereo vocal energy scoring.
pub(super) struct VocalsModel {
    input_offset: Vec<f32>,
    input_scale: Vec<f32>,
    fc1_w: PackedMatrix,
    fc1_b: Vec<f32>,
    lstm: [BiLstmLayer; 3],
    fc2_w: PackedMatrix,
    fc2_b: Vec<f32>,
    fc3_w: PackedMatrix,
    fc3_b: Vec<f32>,
    use_avx2: bool,
    pool: WorkerPool,
    workspace: Mutex<VocalsWorkspace>,
}

impl VocalsModel {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|e| format!("couldn't read LilyVocals weights: {e}"))?;
        Self::from_blob_bytes(bytes)
    }

    fn from_blob_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        let mut reader = BlobReader::from_bytes(bytes, 27)?;
        let cols = 2 * VOCALS_BINS;
        let input_offset = reader.take_f16(cols)?;
        let input_scale = reader.take_f16(cols)?;
        let fc1_w = PackedMatrix::pack(&reader.take_f16(512 * cols)?, 512, cols);
        let fc1_b = reader.take_f16(512)?;
        // Blob 4 is the zero initial_h / initial_c vector [1, 512].
        let _initial_hc = reader.take_f16(512)?;

        let mut layers = Vec::with_capacity(3);
        for _ in 0..3 {
            let fwd = LstmDirection {
                w_ih: PackedMatrix::pack(&reader.take_f16(1_024 * 512)?, 1_024, 512),
                w_hh: PackedMatrix::pack(&reader.take_f16(1_024 * 256)?, 1_024, 256),
                bias: reader.take_f16(1_024)?,
            };
            let bwd = LstmDirection {
                w_ih: PackedMatrix::pack(&reader.take_f16(1_024 * 512)?, 1_024, 512),
                w_hh: PackedMatrix::pack(&reader.take_f16(1_024 * 256)?, 1_024, 256),
                bias: reader.take_f16(1_024)?,
            };
            layers.push(BiLstmLayer { fwd, bwd });
        }
        let lstm: [BiLstmLayer; 3] = layers
            .try_into()
            .map_err(|_| "unexpected BiLSTM layer count".to_owned())?;

        let fc2_w = PackedMatrix::pack(&reader.take_f16(512 * 1_024)?, 512, 1_024);
        let fc2_b = reader.take_f16(512)?;
        let fc3_w = PackedMatrix::pack(&reader.take_f16(710 * 512)?, 710, 512);
        let fc3_b = reader.take_f16(710)?;
        reader.finish()?;

        Ok(Self {
            input_offset,
            input_scale,
            fc1_w,
            fc1_b,
            lstm,
            fc2_w,
            fc2_b,
            fc3_w,
            fc3_b,
            use_avx2: has_avx2_fma(),
            pool: WorkerPool::new(worker_count()),
            workspace: Mutex::new(VocalsWorkspace::new()),
        })
    }

    pub(super) fn release_workspace(&self) {
        self.workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release();
    }

    /// Runs a `[1292, 2974]` magnitude spectrogram and returns 1,292 vocal energy scores in `[0, 1]`.
    pub(super) fn predict(
        &self,
        spectrum: &[f32],
        is_cancelled: impl Fn() -> bool + Sync,
    ) -> Result<Vec<f32>, String> {
        if spectrum.len() != VOCALS_INPUT_LEN {
            return Err(format!(
                "expected {VOCALS_INPUT_LEN} LilyVocals floats, got {}",
                spectrum.len()
            ));
        }
        check_cancel(&is_cancelled)?;
        let mut ws = self
            .workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ws = &mut *ws;

        let cols = 2 * VOCALS_BINS;
        // FC1 + tanh on rows normalised as (x + offset) * scale: [1292, 2974] -> [1292, 512].
        let fc1 = ensure_len(&mut ws.fc1, VOCALS_FRAMES * 512);
        gemm_packed(
            VOCALS_FRAMES,
            &self.fc1_w,
            Some(&self.fc1_b),
            fc1,
            self.use_avx2,
            &self.pool,
            |t, dst| {
                let src = &spectrum[t * cols..(t + 1) * cols];
                let affine = self.input_offset.iter().zip(&self.input_scale);
                for ((d, &x), (&offset, &scale)) in dst.iter_mut().zip(src).zip(affine) {
                    *d = (x + offset) * scale;
                }
            },
        );
        for v in fc1.iter_mut() {
            *v = v.tanh();
        }

        // 3-layer Bidirectional LSTM with Core ML MIL gate order [i, f, o, z].
        let lstm_len = VOCALS_FRAMES * 512;
        let dir_len = VOCALS_FRAMES * 256;
        let lstm_in = ensure_len(&mut ws.lstm_a, lstm_len);
        lstm_in.copy_from_slice(&ws.fc1[..lstm_len]);
        let _ = ensure_len(&mut ws.lstm_b, lstm_len);
        let _ = ensure_len(&mut ws.proj_fwd, VOCALS_FRAMES * 1_024);
        let _ = ensure_len(&mut ws.proj_bwd, VOCALS_FRAMES * 1_024);
        let _ = ensure_len(&mut ws.dir_out, 2 * dir_len);

        for layer in &self.lstm {
            check_cancel(&is_cancelled)?;
            gemm_packed(
                VOCALS_FRAMES,
                &layer.fwd.w_ih,
                Some(&layer.fwd.bias),
                &mut ws.proj_fwd[..VOCALS_FRAMES * 1_024],
                self.use_avx2,
                &self.pool,
                rows_of(&ws.lstm_a[..lstm_len], 512),
            );
            check_cancel(&is_cancelled)?;
            gemm_packed(
                VOCALS_FRAMES,
                &layer.bwd.w_ih,
                Some(&layer.bwd.bias),
                &mut ws.proj_bwd[..VOCALS_FRAMES * 1_024],
                self.use_avx2,
                &self.pool,
                rows_of(&ws.lstm_a[..lstm_len], 512),
            );
            check_cancel(&is_cancelled)?;

            // Forward and backward recurrences run side by side, one half of `dir_out` each.
            let proj_f = &ws.proj_fwd[..VOCALS_FRAMES * 1_024];
            let proj_b = &ws.proj_bwd[..VOCALS_FRAMES * 1_024];
            let use_avx2 = self.use_avx2;
            let stopped = AtomicBool::new(false);
            self.pool
                .parallel_chunks(&mut ws.dir_out[..2 * dir_len], dir_len, |first, outs| {
                    for (d, out) in (first..).zip(outs.chunks_exact_mut(dir_len)) {
                        let (proj, w_hh) =
                            [(proj_f, &layer.fwd.w_hh), (proj_b, &layer.bwd.w_hh)][d];
                        if run_lstm_direction(proj, w_hh, d == 1, out, use_avx2, &is_cancelled)
                            .is_err()
                        {
                            stopped.store(true, Ordering::Relaxed);
                        }
                    }
                });
            if stopped.into_inner() {
                return Err("cancelled".to_owned());
            }

            let (fwd_out, bwd_out) = ws.dir_out[..2 * dir_len].split_at(dir_len);
            let dst = &mut ws.lstm_b[..lstm_len];
            for t in 0..VOCALS_FRAMES {
                dst[t * 512..t * 512 + 256].copy_from_slice(&fwd_out[t * 256..(t + 1) * 256]);
                dst[t * 512 + 256..(t + 1) * 512].copy_from_slice(&bwd_out[t * 256..(t + 1) * 256]);
            }
            std::mem::swap(&mut ws.lstm_a, &mut ws.lstm_b);
        }
        check_cancel(&is_cancelled)?;

        // FC2 + ReLU on the skip concat([fc1, lstm_out]): [1292, 1024] -> [1292, 512].
        let fc2 = ensure_len(&mut ws.fc2, VOCALS_FRAMES * 512);
        let (fc1, lstm_out) = (&ws.fc1[..lstm_len], &ws.lstm_a[..lstm_len]);
        gemm_packed(
            VOCALS_FRAMES,
            &self.fc2_w,
            Some(&self.fc2_b),
            fc2,
            self.use_avx2,
            &self.pool,
            |t, dst| {
                let (head, tail) = dst.split_at_mut(512);
                head.copy_from_slice(&fc1[t * 512..(t + 1) * 512]);
                tail.copy_from_slice(&lstm_out[t * 512..(t + 1) * 512]);
            },
        );
        for v in fc2.iter_mut() {
            *v = v.max(0.0);
        }
        check_cancel(&is_cancelled)?;

        // FC3 + clip(0, 1): [1292, 512] -> [1292, 710].
        let mask = ensure_len(&mut ws.mask, VOCALS_FRAMES * 710);
        gemm_packed(
            VOCALS_FRAMES,
            &self.fc3_w,
            Some(&self.fc3_b),
            mask,
            self.use_avx2,
            &self.pool,
            rows_of(&ws.fc2[..VOCALS_FRAMES * 512], 512),
        );

        // Energy ratio in vocal band bins 18..373 across both stereo channels.
        let mut scores = vec![0.0f32; VOCALS_OUTPUT_LEN];
        for (t, score) in scores.iter_mut().enumerate() {
            let spec_row = &spectrum[t * cols..(t + 1) * cols];
            let mask_row = &mask[t * 710..(t + 1) * 710];
            let mut vocal_power = 0.0f32;
            let mut mix_power = 0.0f32;
            // Left channel bins 18..373.
            for j in 0..VOCALS_BAND_LEN {
                let s = spec_row[VOCALS_BAND_START + j] * VOCALS_INV_STFT_SCALE;
                let p = s * s;
                let m = mask_row[j].clamp(0.0, 1.0);
                vocal_power += (m * m) * p;
                mix_power += p;
            }
            // Right channel bins 1505..1860 (= 1487 + 18 .. 1487 + 373).
            for j in 0..VOCALS_BAND_LEN {
                let s = spec_row[VOCALS_BINS + VOCALS_BAND_START + j] * VOCALS_INV_STFT_SCALE;
                let p = s * s;
                let m = mask_row[VOCALS_BAND_LEN + j].clamp(0.0, 1.0);
                vocal_power += (m * m) * p;
                mix_power += p;
            }
            *score = (vocal_power / (mix_power + VOCALS_ENERGY_FLOOR))
                .sqrt()
                .min(1.0);
        }
        Ok(scores)
    }
}

fn run_lstm_direction(
    proj: &[f32],
    w_hh: &PackedMatrix,
    reverse: bool,
    out: &mut [f32],
    use_avx2: bool,
    is_cancelled: &impl Fn() -> bool,
) -> Result<(), String> {
    let mut h = [0.0f32; 256];
    let mut c = [0.0f32; 256];
    let mut gates = [0.0f32; 1_024];

    for step in 0..VOCALS_FRAMES {
        if step & 63 == 0 {
            check_cancel(is_cancelled)?;
        }
        let t = if reverse {
            VOCALS_FRAMES - 1 - step
        } else {
            step
        };
        let p_row = &proj[t * 1_024..(t + 1) * 1_024];
        gemv_add_packed(p_row, &h, w_hh, &mut gates, use_avx2);
        // Core ML MIL LSTM gate layout: [i, f, o, z].
        for j in 0..256 {
            let i = sigmoid(gates[j]);
            let f = sigmoid(gates[256 + j]);
            let o = sigmoid(gates[512 + j]);
            let z = gates[768 + j].tanh();
            let next_c = f * c[j] + i * z;
            c[j] = next_c;
            h[j] = o * next_c.tanh();
        }
        out[t * 256..(t + 1) * 256].copy_from_slice(&h);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_to_f16_bits(val: f32) -> u16 {
        let bits = val.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
        let mant = bits & 0x007F_FFFF;
        if exp <= 0 {
            sign
        } else if exp >= 31 {
            sign | 0x7C00
        } else {
            sign | ((exp as u16) << 10) | ((mant >> 13) as u16)
        }
    }

    fn build_blobfile(tensors: &[&[f32]]) -> Vec<u8> {
        let mut out = vec![0u8; BLOB_HEADER_LEN];
        out[0..4].copy_from_slice(&(tensors.len() as u32).to_le_bytes());
        out[4..8].copy_from_slice(&BLOB_VERSION.to_le_bytes());
        for t in tensors {
            let meta_off = out.len();
            let data_off = meta_off + BLOB_HEADER_LEN;
            let size = (t.len() * 2) as u64;
            out.resize(data_off, 0);
            out[meta_off..meta_off + 4].copy_from_slice(&BLOB_SENTINEL.to_le_bytes());
            out[meta_off + 4..meta_off + 8].copy_from_slice(&BLOB_DTYPE_FP16.to_le_bytes());
            out[meta_off + 8..meta_off + 16].copy_from_slice(&size.to_le_bytes());
            out[meta_off + 16..meta_off + 24].copy_from_slice(&(data_off as u64).to_le_bytes());
            for &v in *t {
                out.extend_from_slice(&f32_to_f16_bits(v).to_le_bytes());
            }
            let padded = out.len().next_multiple_of(BLOB_HEADER_LEN);
            out.resize(padded, 0);
        }
        out
    }

    #[test]
    fn f16_decoder_handles_normals_subnormals_and_zero() {
        let samples = [
            0.0f32,
            -0.0,
            1.0,
            -2.5,
            0.015_625,
            65_504.0,
            -0.000_061_035_156,
        ];
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &v in &samples {
            bytes.extend_from_slice(&f32_to_f16_bits(v).to_le_bytes());
        }
        let decoded = decode_f16_slice(&bytes, samples.len()).unwrap();
        for (&a, &b) in samples.iter().zip(&decoded) {
            assert!((a - b).abs() < 1e-3, "got {b}, want {a}");
        }
        // Smallest positive subnormal binary16 = 2^-24.
        assert!((f16_to_f32_scalar(1) - 2f32.powi(-24)).abs() < 1e-10);
        // Rejects NaN / Inf in blob tensors.
        let nan_bytes = 0x7E00u16.to_le_bytes();
        assert!(decode_f16_slice(&nan_bytes, 1).is_err());
    }

    #[test]
    fn blob_reader_validates_header_sentinel_and_counts() {
        let blob = build_blobfile(&[&[1.0, -0.5, 0.25], &[2.0]]);
        let mut reader = BlobReader::from_bytes(blob.clone(), 2).unwrap();
        assert_eq!(reader.take_f16(3).unwrap(), vec![1.0, -0.5, 0.25]);
        assert_eq!(reader.take_f16(1).unwrap(), vec![2.0]);
        reader.finish().unwrap();

        assert!(BlobReader::from_bytes(blob.clone(), 3).is_err());
        let mut bad_sentinel = blob;
        bad_sentinel[64] = 0;
        let mut r = BlobReader::from_bytes(bad_sentinel, 2).unwrap();
        assert!(r.take_f16(3).is_err());
    }

    #[test]
    fn avx2_gemm_and_conv1x1_match_scalar_reference() {
        let (m, n, k) = (13, 37, 29);
        let a: Vec<f32> = (0..m * k)
            .map(|i| ((i * 7 % 19) as f32 - 9.0) * 0.1)
            .collect();
        let b_raw: Vec<f32> = (0..n * k)
            .map(|i| ((i * 11 % 23) as f32 - 11.0) * 0.1)
            .collect();
        let bias: Vec<f32> = (0..n).map(|i| i as f32 * 0.05 - 0.5).collect();
        let packed = PackedMatrix::pack(&b_raw, n, k);
        let (one, two) = (WorkerPool::new(1), WorkerPool::new(2));
        let mut out_scalar = vec![0.0f32; m * n];
        let mut out_avx2 = vec![0.0f32; m * n];
        gemm_packed(
            m,
            &packed,
            Some(&bias),
            &mut out_scalar,
            false,
            &one,
            rows_of(&a, k),
        );
        gemm_packed(
            m,
            &packed,
            Some(&bias),
            &mut out_avx2,
            has_avx2_fma(),
            &two,
            rows_of(&a, k),
        );
        for (i, (&s, &v)) in out_scalar.iter().zip(&out_avx2).enumerate() {
            assert!((s - v).abs() < 1e-4, "gemm idx {i}: scalar={s}, avx2={v}");
        }

        // Verify conv1x1 NCHW + HardSwish + residual skip.
        let (ci, co, sp) = (12, 10, 35);
        let x: Vec<f32> = (0..ci * sp)
            .map(|i| ((i * 5 % 17) as f32 - 8.0) * 0.2)
            .collect();
        let w: Vec<f32> = (0..co * ci)
            .map(|i| ((i * 3 % 13) as f32 - 6.0) * 0.1)
            .collect();
        let b: Vec<f32> = (0..co).map(|i| i as f32 * 0.1 - 0.3).collect();
        let skip: Vec<f32> = (0..co * sp).map(|i| (i % 7) as f32 * 0.05).collect();
        let conv = Conv1x1 {
            out_c: co,
            in_c: ci,
            weight: w,
            bias: b,
        };
        let mut c_scalar = vec![0.0f32; co * sp];
        let mut c_avx2 = vec![0.0f32; co * sp];
        conv1x1_nchw(
            &x,
            sp,
            &conv,
            Act::HardSwish,
            Some(&skip),
            &mut c_scalar,
            false,
            &one,
        );
        conv1x1_nchw(
            &x,
            sp,
            &conv,
            Act::HardSwish,
            Some(&skip),
            &mut c_avx2,
            has_avx2_fma(),
            &two,
        );
        for (i, (&s, &v)) in c_scalar.iter().zip(&c_avx2).enumerate() {
            assert!(
                (s - v).abs() < 1e-4,
                "conv1x1 idx {i}: scalar={s}, avx2={v}"
            );
        }
    }

    #[test]
    fn pooled_gemm_and_conv1x1_match_one_thread_bit_for_bit() {
        // Above both parallel thresholds, with a partial six-row and four-channel tail.
        let (one, four) = (WorkerPool::new(1), WorkerPool::new(4));
        let (act, use_avx2) = (Act::HardSwish, has_avx2_fma());
        let (m, n, k) = (40, 48, 1_100);
        let a: Vec<f32> = (0..m * k)
            .map(|i| ((i * 7 % 19) as f32 - 9.0) * 0.1)
            .collect();
        let b_raw: Vec<f32> = (0..n * k)
            .map(|i| ((i * 11 % 23) as f32 - 11.0) * 0.01)
            .collect();
        let bias: Vec<f32> = (0..n).map(|i| i as f32 * 0.05 - 0.5).collect();
        let packed = PackedMatrix::pack(&b_raw, n, k);
        let gemm = |pool: &WorkerPool| {
            let mut out = vec![0.0f32; m * n];
            let fill = rows_of(&a, k);
            gemm_packed(m, &packed, Some(&bias), &mut out, use_avx2, pool, fill);
            out
        };
        assert_eq!(gemm(&one), gemm(&four));

        let (ci, co, sp) = (70, 22, 1_000);
        let x: Vec<f32> = (0..ci * sp)
            .map(|i| ((i * 5 % 17) as f32 - 8.0) * 0.2)
            .collect();
        let skip: Vec<f32> = (0..co * sp).map(|i| (i % 7) as f32 * 0.05).collect();
        let conv = Conv1x1 {
            out_c: co,
            in_c: ci,
            weight: (0..co * ci)
                .map(|i| ((i * 3 % 13) as f32 - 6.0) * 0.1)
                .collect(),
            bias: (0..co).map(|i| i as f32 * 0.1 - 0.3).collect(),
        };
        let conv1x1 = |pool: &WorkerPool| {
            let mut out = vec![0.0f32; co * sp];
            conv1x1_nchw(&x, sp, &conv, act, Some(&skip), &mut out, use_avx2, pool);
            out
        };
        assert_eq!(conv1x1(&one), conv1x1(&four));
    }

    #[test]
    fn synthetic_events_model_produces_finite_probabilities_and_respects_cancel() {
        // Build a zero-weight 125-blob LilyEvents file; head bias determines exact sigmoid output.
        let mut blobs: Vec<Vec<f32>> = Vec::with_capacity(125);
        blobs.push(vec![0.0; 16 * 9]);
        blobs.push(vec![0.0; 16]);
        for spec in &EVENTS_SPECS {
            if let Some(exp) = spec.exp_c {
                blobs.push(vec![0.0; exp * spec.in_c]);
                blobs.push(vec![0.0; exp]);
            }
            let mid = spec.exp_c.unwrap_or(spec.in_c);
            blobs.push(vec![0.0; mid * spec.k * spec.k]);
            blobs.push(vec![0.0; mid]);
            if let Some(se_mid) = spec.se_mid {
                blobs.push(vec![0.0; se_mid * mid]);
                blobs.push(vec![0.0; se_mid]);
                blobs.push(vec![0.0; mid * se_mid]);
                blobs.push(vec![0.0; mid]);
            }
            blobs.push(vec![0.0; spec.out_c * mid]);
            blobs.push(vec![0.0; spec.out_c]);
        }
        blobs.push(vec![0.0; 960 * 160]);
        blobs.push(vec![0.0; 960]);
        blobs.push(vec![0.0; 8 * 960]);
        assert_eq!(blobs.len(), 125);

        let refs: Vec<&[f32]> = blobs.iter().map(Vec::as_slice).collect();
        let model = EventsModel::from_blob_bytes(build_blobfile(&refs)).unwrap();
        let input = vec![0.0f32; EVENTS_INPUT_LEN];
        let cancel = AtomicBool::new(false);
        let is_cancelled = || cancel.load(Ordering::Relaxed);
        let scores = model.predict(&input, is_cancelled).unwrap();
        assert_eq!(scores.len(), EVENTS_OUTPUT_LEN);
        let expected = sigmoid(
            EVENTS_HEAD_BIAS
                .iter()
                .copied()
                .fold(f32::NEG_INFINITY, f32::max),
        );
        for &s in &scores {
            assert!((s - expected).abs() < 1e-5, "got {s}, want {expected}");
        }
        model.release_workspace();

        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            model.predict(&input, is_cancelled).unwrap_err(),
            "cancelled"
        );
    }

    #[test]
    fn vocals_energy_ratio_formula_stays_bounded_on_silent_and_unit_inputs() {
        // Verify exact formula with zero mask vs unit mask on synthetic spectrum.
        let mut spec = vec![0.0f32; VOCALS_INPUT_LEN];
        for j in 0..VOCALS_BAND_LEN {
            spec[VOCALS_BAND_START + j] = 64.0;
            spec[VOCALS_BINS + VOCALS_BAND_START + j] = 64.0;
        }
        let mut blobs: Vec<Vec<f32>> = Vec::with_capacity(27);
        let cols = 2 * VOCALS_BINS;
        blobs.push(vec![0.0; cols]);
        blobs.push(vec![0.0; cols]);
        blobs.push(vec![0.0; 512 * cols]);
        blobs.push(vec![0.0; 512]);
        blobs.push(vec![0.0; 512]);
        for _ in 0..3 {
            blobs.push(vec![0.0; 1_024 * 512]);
            blobs.push(vec![0.0; 1_024 * 256]);
            blobs.push(vec![0.0; 1_024]);
            blobs.push(vec![0.0; 1_024 * 512]);
            blobs.push(vec![0.0; 1_024 * 256]);
            blobs.push(vec![0.0; 1_024]);
        }
        blobs.push(vec![0.0; 512 * 1_024]);
        blobs.push(vec![0.0; 512]);
        blobs.push(vec![0.0; 710 * 512]);
        blobs.push(vec![1.0; 710]); // Unit mask on every bin.
        assert_eq!(blobs.len(), 27);

        let refs: Vec<&[f32]> = blobs.iter().map(Vec::as_slice).collect();
        let model = VocalsModel::from_blob_bytes(build_blobfile(&refs)).unwrap();
        let scores = model.predict(&spec, || false).unwrap();
        assert_eq!(scores.len(), VOCALS_OUTPUT_LEN);
        // Frame 0 has 710 bins of value 64 -> scaled = 1 -> mix_power = 710 -> sqrt(710/(710+0.01)).
        let want0 = (710.0f32 / (710.0 + VOCALS_ENERGY_FLOOR)).sqrt();
        assert!(
            (scores[0] - want0).abs() < 1e-5,
            "got {}, want {want0}",
            scores[0]
        );
        // Silent frames have 0 energy -> score 0.0.
        assert_eq!(scores[1], 0.0);
        model.release_workspace();
    }

    #[test]
    #[ignore = "needs LilyEvents/LilyVocals weight.bin files via env vars"]
    fn real_vocal_weights_run_finite_and_match_scalar() {
        if let Some(path) = std::env::var_os("LILY_EVENTS_MODEL_PATH") {
            let model = EventsModel::load(Path::new(&path)).expect("LilyEvents loads");
            let input: Vec<f32> = (0..EVENTS_INPUT_LEN)
                .map(|i| ((i % 97) as f32 / 97.0) * 2.0 - 1.5)
                .collect();
            let t0 = std::time::Instant::now();
            let scores = model.predict(&input, || false).expect("LilyEvents runs");
            let elapsed = t0.elapsed();
            assert_eq!(scores.len(), EVENTS_OUTPUT_LEN);
            assert!(
                scores
                    .iter()
                    .all(|&s| s.is_finite() && (0.0..=1.0).contains(&s))
            );
            let mut scalar = model;
            scalar.use_avx2 = false;
            scalar.pool = WorkerPool::new(1);
            let ref_scores = scalar.predict(&input, || false).expect("scalar runs");
            let max_diff = scores
                .iter()
                .zip(&ref_scores)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            eprintln!(
                "LilyEvents elapsed={elapsed:?} max_avx2_diff={max_diff:.6} first={:.4}",
                scores[0]
            );
            assert!(max_diff < 1e-3, "max AVX2 diff {max_diff}");
        }
        if let Some(path) = std::env::var_os("LILY_VOCALS_MODEL_PATH") {
            let model = VocalsModel::load(Path::new(&path)).expect("LilyVocals loads");
            let input: Vec<f32> = (0..VOCALS_INPUT_LEN)
                .map(|i| ((i % 53) as f32) * 0.5)
                .collect();
            let t0 = std::time::Instant::now();
            let scores = model.predict(&input, || false).expect("LilyVocals runs");
            let elapsed = t0.elapsed();
            assert_eq!(scores.len(), VOCALS_OUTPUT_LEN);
            assert!(
                scores
                    .iter()
                    .all(|&s| s.is_finite() && (0.0..=1.0).contains(&s))
            );
            let mut scalar = model;
            scalar.use_avx2 = false;
            scalar.pool = WorkerPool::new(1);
            let ref_scores = scalar.predict(&input, || false).expect("scalar runs");
            let max_diff = scores
                .iter()
                .zip(&ref_scores)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            eprintln!(
                "LilyVocals elapsed={elapsed:?} max_avx2_diff={max_diff:.6} first={:.4}",
                scores[0]
            );
            assert!(max_diff < 1e-3, "max AVX2 diff {max_diff}");
        }
    }
}
