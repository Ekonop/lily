//! Pure-Rust radix-2 real FFT shared by BeatMel, ToneMeter, and Stretch.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::{f64::consts::TAU, sync::OnceLock};

/// Real-to-complex and complex-to-real FFT of a power-of-two length `len >= 4`.
/// Packed spectrum: `real[0]` is DC, `imag[0]` is Nyquist, `1..len/2` are bins.
pub(super) struct RealFft {
    len: usize,
    bit_rev: Vec<u32>,
    twiddle_re: Vec<f32>,
    twiddle_im: Vec<f32>,
    unpack_cos: Vec<f32>,
    unpack_sin: Vec<f32>,
    use_avx2: bool,
}

impl RealFft {
    /// Shared immutable FFT plan for engine sizes (`512..=131_072`), built lazily once.
    pub(super) fn shared(len: usize) -> &'static Self {
        static CACHE: [OnceLock<RealFft>; 9] = [const { OnceLock::new() }; 9];
        assert!(
            len.is_power_of_two() && (512..=131_072).contains(&len),
            "unsupported shared FFT size {len}"
        );
        CACHE[len.trailing_zeros() as usize - 9].get_or_init(|| Self::new(len))
    }

    /// Builds twiddle and bit-reversal tables for `len` (power of two, `>= 4`).
    pub(super) fn new(len: usize) -> Self {
        assert!(len >= 4 && len.is_power_of_two(), "invalid FFT size {len}");
        let half = len / 2;
        let bits = half.trailing_zeros();
        let bit_rev = (0..half)
            .map(|i| (i as u32).reverse_bits().wrapping_shr(32 - bits))
            .collect();

        // Stage twiddles for the half-size complex FFT, contiguous per stage.
        let mut twiddle_re = Vec::with_capacity(half - 1);
        let mut twiddle_im = Vec::with_capacity(half - 1);
        let mut step = 1;
        while step < half {
            let angle_step = -TAU / (2 * step) as f64;
            for j in 0..step {
                let (sin, cos) = (angle_step * j as f64).sin_cos();
                twiddle_re.push(cos as f32);
                twiddle_im.push(sin as f32);
            }
            step <<= 1;
        }

        let quarter = half / 2;
        let mut unpack_cos = Vec::with_capacity(quarter + 1);
        let mut unpack_sin = Vec::with_capacity(quarter + 1);
        for k in 0..=quarter {
            let (sin, cos) = (TAU * k as f64 / len as f64).sin_cos();
            unpack_cos.push(cos as f32);
            unpack_sin.push(sin as f32);
        }

        Self {
            len,
            bit_rev,
            twiddle_re,
            twiddle_im,
            unpack_cos,
            unpack_sin,
            use_avx2: super::has_avx2_fma(),
        }
    }

    /// Unscaled forward DFT of `input` into packed `(real, imag)` of length `len / 2`.
    pub(super) fn forward(&self, input: &[f32], real: &mut [f32], imag: &mut [f32]) {
        let half = self.len / 2;
        assert_eq!(input.len(), self.len);
        assert_eq!(real.len(), half);
        assert_eq!(imag.len(), half);
        assert_eq!(self.bit_rev.len(), half);

        for (i, &rev) in self.bit_rev.iter().enumerate() {
            let j = rev as usize;
            real[j] = input[2 * i];
            imag[j] = input[2 * i + 1];
        }
        self.complex_forward(real, imag);

        let dc = real[0] + imag[0];
        let nyq = real[0] - imag[0];
        real[0] = dc;
        imag[0] = nyq;

        let quarter = half / 2;
        imag[quarter] = -imag[quarter];
        let start = {
            #[cfg(target_arch = "x86_64")]
            if self.use_avx2 && half >= 16 {
                // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, `real`/`imag` have length
                // `half`, and `unpack_cos`/`unpack_sin` have length `quarter + 1`.
                unsafe {
                    unpack_forward_avx2(
                        real,
                        imag,
                        &self.unpack_cos,
                        &self.unpack_sin,
                        half,
                        quarter,
                    )
                }
            } else {
                1
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                1
            }
        };
        for k in start..quarter {
            let mk = half - k;
            let (ar, ai) = (real[k], imag[k]);
            let (br, bi) = (real[mk], -imag[mk]);
            let (er, ei) = (0.5 * (ar + br), 0.5 * (ai + bi));
            let (or, oi) = (0.5 * (ai - bi), 0.5 * (br - ar));
            let (c, s) = (self.unpack_cos[k], self.unpack_sin[k]);
            let (wr, wi) = (c * or + s * oi, c * oi - s * or);
            real[k] = er + wr;
            imag[k] = ei + wi;
            real[mk] = er - wr;
            imag[mk] = wi - ei;
        }
    }

    /// Normalised inverse DFT from packed `(real, imag)` into `output`, using `scratch`.
    pub(super) fn inverse(
        &self,
        real: &[f32],
        imag: &[f32],
        output: &mut [f32],
        buf_re: &mut [f32],
        buf_im: &mut [f32],
    ) {
        let half = self.len / 2;
        assert_eq!(real.len(), half);
        assert_eq!(imag.len(), half);
        assert_eq!(output.len(), self.len);
        assert_eq!(buf_re.len(), half);
        assert_eq!(buf_im.len(), half);
        assert_eq!(self.bit_rev.len(), half);

        // Conjugate while packing in bit-reversed order so `complex_forward` runs the IDFT.
        buf_re[0] = 0.5 * (real[0] + imag[0]);
        buf_im[0] = -0.5 * (real[0] - imag[0]);

        let quarter = half / 2;
        let q_rev = self.bit_rev[quarter] as usize;
        buf_re[q_rev] = real[quarter];
        buf_im[q_rev] = imag[quarter];

        let start = {
            #[cfg(target_arch = "x86_64")]
            if self.use_avx2 && half >= 16 {
                // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, all slice lengths are
                // asserted above (`half` and `quarter + 1`).
                unsafe {
                    pack_inverse_avx2(
                        real,
                        imag,
                        buf_re,
                        buf_im,
                        &self.unpack_cos,
                        &self.unpack_sin,
                        &self.bit_rev,
                        half,
                        quarter,
                    )
                }
            } else {
                1
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                1
            }
        };
        for k in start..quarter {
            let mk = half - k;
            let (xr, xi) = (real[k], imag[k]);
            let (yr, yi) = (real[mk], -imag[mk]);
            let (er, ei) = (0.5 * (xr + yr), 0.5 * (xi + yi));
            let (dr, di) = (0.5 * (xr - yr), 0.5 * (xi - yi));
            let (c, s) = (self.unpack_cos[k], self.unpack_sin[k]);
            let (or, oi) = (c * dr - s * di, c * di + s * dr);
            let jk = self.bit_rev[k] as usize;
            let jmk = self.bit_rev[mk] as usize;
            buf_re[jk] = er - oi;
            buf_im[jk] = -(ei + or);
            buf_re[jmk] = er + oi;
            buf_im[jmk] = -(or - ei);
        }

        self.complex_forward(buf_re, buf_im);

        let scale = 1.0 / half as f32;
        #[cfg(target_arch = "x86_64")]
        if self.use_avx2 && half >= 8 {
            // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, `buf_re`/`buf_im` have length
            // `half` (power of two >= 8), and `output` has length `2 * half`.
            unsafe { scale_interleave_avx2(buf_re, buf_im, output, scale) };
            return;
        }
        for m in 0..half {
            output[2 * m] = buf_re[m] * scale;
            output[2 * m + 1] = -buf_im[m] * scale;
        }
    }

    /// In-place radix-2 DIT complex forward FFT on already bit-reversed `(re, im)`.
    fn complex_forward(&self, re: &mut [f32], im: &mut [f32]) {
        let n = self.len / 2;
        assert_eq!(re.len(), n);
        assert_eq!(im.len(), n);
        assert_eq!(self.twiddle_re.len(), n - 1);
        assert_eq!(self.twiddle_im.len(), n - 1);

        #[cfg(target_arch = "x86_64")]
        if self.use_avx2 && n >= 8 {
            // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, `n >= 8` is a power of two,
            // `re`/`im` have length `n`, and `twiddle_re`/`twiddle_im` have length `n - 1`.
            unsafe { complex_forward_avx2(re, im, &self.twiddle_re, &self.twiddle_im) };
            return;
        }

        // Stage 1: stride 2, twiddle is (1, 0).
        for base in (0..n).step_by(2) {
            let (ar, ai) = (re[base], im[base]);
            let (br, bi) = (re[base + 1], im[base + 1]);
            re[base] = ar + br;
            im[base] = ai + bi;
            re[base + 1] = ar - br;
            im[base + 1] = ai - bi;
        }
        if n == 2 {
            return;
        }
        // Stage 2: stride 4, twiddles are (1, 0) and (0, -1).
        for base in (0..n).step_by(4) {
            let (ar, ai) = (re[base], im[base]);
            let (br, bi) = (re[base + 2], im[base + 2]);
            re[base] = ar + br;
            im[base] = ai + bi;
            re[base + 2] = ar - br;
            im[base + 2] = ai - bi;

            let (cr, ci) = (re[base + 1], im[base + 1]);
            let (dr, di) = (im[base + 3], -re[base + 3]);
            re[base + 1] = cr + dr;
            im[base + 1] = ci + di;
            re[base + 3] = cr - dr;
            im[base + 3] = ci - di;
        }

        let mut half = 4;
        let mut tw_offset = 3; // Skips stages 1 (1) and 2 (2).
        while half < n {
            let step = half << 1;
            let tw_re = &self.twiddle_re[tw_offset..tw_offset + half];
            let tw_im = &self.twiddle_im[tw_offset..tw_offset + half];
            for base in (0..n).step_by(step) {
                let (re_lo, re_hi) = re[base..base + step].split_at_mut(half);
                let (im_lo, im_hi) = im[base..base + step].split_at_mut(half);
                for j in 0..half {
                    let (wr, wi) = (tw_re[j], tw_im[j]);
                    let (br, bi) = (re_hi[j], im_hi[j]);
                    let tr = wr * br - wi * bi;
                    let ti = wr * bi + wi * br;
                    let (ar, ai) = (re_lo[j], im_lo[j]);
                    re_lo[j] = ar + tr;
                    im_lo[j] = ai + ti;
                    re_hi[j] = ar - tr;
                    im_hi[j] = ai - ti;
                }
            }
            tw_offset += half;
            half = step;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn complex_forward_avx2(re: &mut [f32], im: &mut [f32], tw_re: &[f32], tw_im: &[f32]) {
    let n = re.len();
    debug_assert!(n >= 8 && n.is_power_of_two());
    debug_assert_eq!(im.len(), n);
    debug_assert_eq!(tw_re.len(), n - 1);
    debug_assert_eq!(tw_im.len(), n - 1);

    // SAFETY: caller verified AVX2+FMA, `n >= 8` is a power of two (multiple of 8),
    // `re`/`im` have length `n`, and `tw_re`/`tw_im` have length `n - 1` (>= 7).
    unsafe {
        let re_p = re.as_mut_ptr();
        let im_p = im.as_mut_ptr();
        let tw_re_p = tw_re.as_ptr();
        let tw_im_p = tw_im.as_ptr();

        // Fused stages 1 (stride 2), 2 (stride 4), and 3 (stride 8) in registers.
        let sign_s1 = _mm256_setr_ps(0.0, -0.0, 0.0, -0.0, 0.0, -0.0, 0.0, -0.0);
        let sign_s2_re = _mm256_setr_ps(0.0, 0.0, -0.0, -0.0, 0.0, 0.0, -0.0, -0.0);
        let sign_s2_im = _mm256_setr_ps(0.0, -0.0, -0.0, 0.0, 0.0, -0.0, -0.0, 0.0);
        let w3_re = _mm_loadu_ps(tw_re_p.add(3));
        let w3_im = _mm_loadu_ps(tw_im_p.add(3));

        let mut base = 0;
        while base < n {
            let r0 = _mm256_loadu_ps(re_p.add(base));
            let i0 = _mm256_loadu_ps(im_p.add(base));

            // Stage 1: pairs (0,1), (2,3), (4,5), (6,7).
            let r1 = _mm256_add_ps(
                _mm256_moveldup_ps(r0),
                _mm256_xor_ps(_mm256_movehdup_ps(r0), sign_s1),
            );
            let i1 = _mm256_add_ps(
                _mm256_moveldup_ps(i0),
                _mm256_xor_ps(_mm256_movehdup_ps(i0), sign_s1),
            );

            // Stage 2: quads (0..4) and (4..8) with twiddles (1, 0) and (0, -1).
            let lo_r = _mm256_shuffle_ps::<0b01_00_01_00>(r1, r1);
            let lo_i = _mm256_shuffle_ps::<0b01_00_01_00>(i1, i1);
            let bd_r_mix = _mm256_blend_ps::<0b1010_1010>(r1, i1);
            let bd_i_mix = _mm256_blend_ps::<0b1010_1010>(i1, r1);
            let bd_r = _mm256_shuffle_ps::<0b11_10_11_10>(bd_r_mix, bd_r_mix);
            let bd_i = _mm256_shuffle_ps::<0b11_10_11_10>(bd_i_mix, bd_i_mix);
            let r2 = _mm256_add_ps(lo_r, _mm256_xor_ps(bd_r, sign_s2_re));
            let i2 = _mm256_add_ps(lo_i, _mm256_xor_ps(bd_i, sign_s2_im));

            // Stage 3: half = 4 across low/high 128-bit lanes.
            let ar = _mm256_castps256_ps128(r2);
            let br = _mm256_extractf128_ps::<1>(r2);
            let ai = _mm256_castps256_ps128(i2);
            let bi = _mm256_extractf128_ps::<1>(i2);
            let tr = _mm_fmsub_ps(w3_re, br, _mm_mul_ps(w3_im, bi));
            let ti = _mm_fmadd_ps(w3_re, bi, _mm_mul_ps(w3_im, br));
            let out_r = _mm256_insertf128_ps::<1>(
                _mm256_castps128_ps256(_mm_add_ps(ar, tr)),
                _mm_sub_ps(ar, tr),
            );
            let out_i = _mm256_insertf128_ps::<1>(
                _mm256_castps128_ps256(_mm_add_ps(ai, ti)),
                _mm_sub_ps(ai, ti),
            );
            _mm256_storeu_ps(re_p.add(base), out_r);
            _mm256_storeu_ps(im_p.add(base), out_i);
            base += 8;
        }

        // Stages 4+: half >= 8, 8 butterflies per iteration in SoA layout.
        let mut half = 8;
        let mut tw_offset = 7; // Skips stages 1 (1), 2 (2), and 3 (4).
        while half < n {
            let step = half << 1;
            let st_re_p = tw_re_p.add(tw_offset);
            let st_im_p = tw_im_p.add(tw_offset);
            let mut base = 0;
            while base < n {
                let re_lo = re_p.add(base);
                let re_hi = re_lo.add(half);
                let im_lo = im_p.add(base);
                let im_hi = im_lo.add(half);
                let mut j = 0;
                while j < half {
                    let wr = _mm256_loadu_ps(st_re_p.add(j));
                    let wi = _mm256_loadu_ps(st_im_p.add(j));
                    let br = _mm256_loadu_ps(re_hi.add(j));
                    let bi = _mm256_loadu_ps(im_hi.add(j));
                    let tr = _mm256_fmsub_ps(wr, br, _mm256_mul_ps(wi, bi));
                    let ti = _mm256_fmadd_ps(wr, bi, _mm256_mul_ps(wi, br));
                    let ar = _mm256_loadu_ps(re_lo.add(j));
                    let ai = _mm256_loadu_ps(im_lo.add(j));
                    _mm256_storeu_ps(re_lo.add(j), _mm256_add_ps(ar, tr));
                    _mm256_storeu_ps(im_lo.add(j), _mm256_add_ps(ai, ti));
                    _mm256_storeu_ps(re_hi.add(j), _mm256_sub_ps(ar, tr));
                    _mm256_storeu_ps(im_hi.add(j), _mm256_sub_ps(ai, ti));
                    j += 8;
                }
                base += step;
            }
            tw_offset += half;
            half = step;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn unpack_forward_avx2(
    real: &mut [f32],
    imag: &mut [f32],
    unpack_cos: &[f32],
    unpack_sin: &[f32],
    half: usize,
    quarter: usize,
) -> usize {
    let mut k = 1;
    // SAFETY: caller verified AVX2+FMA; loop guard `k + 8 <= quarter` guarantees
    // `[k..k+8]` and `[half-k-7..half-k+1]` are disjoint and within `0..half`,
    // and `[k..k+8]` is within `0..quarter+1`.
    unsafe {
        let re_p = real.as_mut_ptr();
        let im_p = imag.as_mut_ptr();
        let cos_p = unpack_cos.as_ptr();
        let sin_p = unpack_sin.as_ptr();
        let rev = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
        let half_v = _mm256_set1_ps(0.5);
        let neg0 = _mm256_set1_ps(-0.0);

        while k + 8 <= quarter {
            let mk_base = half - k - 7;
            let ar = _mm256_loadu_ps(re_p.add(k));
            let ai = _mm256_loadu_ps(im_p.add(k));
            let br = _mm256_permutevar8x32_ps(_mm256_loadu_ps(re_p.add(mk_base)), rev);
            let bi = _mm256_xor_ps(
                _mm256_permutevar8x32_ps(_mm256_loadu_ps(im_p.add(mk_base)), rev),
                neg0,
            );
            let er = _mm256_mul_ps(half_v, _mm256_add_ps(ar, br));
            let ei = _mm256_mul_ps(half_v, _mm256_add_ps(ai, bi));
            let or = _mm256_mul_ps(half_v, _mm256_sub_ps(ai, bi));
            let oi = _mm256_mul_ps(half_v, _mm256_sub_ps(br, ar));
            let c = _mm256_loadu_ps(cos_p.add(k));
            let s = _mm256_loadu_ps(sin_p.add(k));
            let wr = _mm256_fmadd_ps(c, or, _mm256_mul_ps(s, oi));
            let wi = _mm256_fmsub_ps(c, oi, _mm256_mul_ps(s, or));

            _mm256_storeu_ps(re_p.add(k), _mm256_add_ps(er, wr));
            _mm256_storeu_ps(im_p.add(k), _mm256_add_ps(ei, wi));
            _mm256_storeu_ps(
                re_p.add(mk_base),
                _mm256_permutevar8x32_ps(_mm256_sub_ps(er, wr), rev),
            );
            _mm256_storeu_ps(
                im_p.add(mk_base),
                _mm256_permutevar8x32_ps(_mm256_sub_ps(wi, ei), rev),
            );
            k += 8;
        }
    }
    k
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn pack_inverse_avx2(
    real: &[f32],
    imag: &[f32],
    buf_re: &mut [f32],
    buf_im: &mut [f32],
    unpack_cos: &[f32],
    unpack_sin: &[f32],
    bit_rev: &[u32],
    half: usize,
    quarter: usize,
) -> usize {
    let mut k = 1;
    // SAFETY: caller verified AVX2+FMA; loop guard `k + 8 <= quarter` guarantees all
    // loads from `real`, `imag`, `unpack_cos`, `unpack_sin` are in-bounds.
    unsafe {
        let re_p = real.as_ptr();
        let im_p = imag.as_ptr();
        let cos_p = unpack_cos.as_ptr();
        let sin_p = unpack_sin.as_ptr();
        let rev = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
        let half_v = _mm256_set1_ps(0.5);
        let neg0 = _mm256_set1_ps(-0.0);
        let mut rk_arr = [0.0f32; 8];
        let mut ik_arr = [0.0f32; 8];
        let mut rmk_arr = [0.0f32; 8];
        let mut imk_arr = [0.0f32; 8];

        while k + 8 <= quarter {
            let mk_base = half - k - 7;
            let xr = _mm256_loadu_ps(re_p.add(k));
            let xi = _mm256_loadu_ps(im_p.add(k));
            let yr = _mm256_permutevar8x32_ps(_mm256_loadu_ps(re_p.add(mk_base)), rev);
            let yi = _mm256_xor_ps(
                _mm256_permutevar8x32_ps(_mm256_loadu_ps(im_p.add(mk_base)), rev),
                neg0,
            );
            let er = _mm256_mul_ps(half_v, _mm256_add_ps(xr, yr));
            let ei = _mm256_mul_ps(half_v, _mm256_add_ps(xi, yi));
            let dr = _mm256_mul_ps(half_v, _mm256_sub_ps(xr, yr));
            let di = _mm256_mul_ps(half_v, _mm256_sub_ps(xi, yi));
            let c = _mm256_loadu_ps(cos_p.add(k));
            let s = _mm256_loadu_ps(sin_p.add(k));
            let or = _mm256_fmsub_ps(c, dr, _mm256_mul_ps(s, di));
            let oi = _mm256_fmadd_ps(c, di, _mm256_mul_ps(s, dr));

            _mm256_storeu_ps(rk_arr.as_mut_ptr(), _mm256_sub_ps(er, oi));
            _mm256_storeu_ps(
                ik_arr.as_mut_ptr(),
                _mm256_xor_ps(_mm256_add_ps(ei, or), neg0),
            );
            _mm256_storeu_ps(rmk_arr.as_mut_ptr(), _mm256_add_ps(er, oi));
            _mm256_storeu_ps(imk_arr.as_mut_ptr(), _mm256_sub_ps(ei, or));

            for m in 0..8 {
                let jk = bit_rev[k + m] as usize;
                let jmk = bit_rev[half - k - m] as usize;
                buf_re[jk] = rk_arr[m];
                buf_im[jk] = ik_arr[m];
                buf_re[jmk] = rmk_arr[m];
                buf_im[jmk] = imk_arr[m];
            }
            k += 8;
        }
    }
    k
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn scale_interleave_avx2(buf_re: &[f32], buf_im: &[f32], output: &mut [f32], scale: f32) {
    let half = buf_re.len();
    debug_assert!(half >= 8 && half.is_multiple_of(8));
    debug_assert_eq!(buf_im.len(), half);
    debug_assert_eq!(output.len(), 2 * half);

    // SAFETY: caller verified AVX2+FMA, `half` is a multiple of 8, `buf_re`/`buf_im`
    // hold `half` floats, and `output` holds `2 * half` floats.
    unsafe {
        let re_p = buf_re.as_ptr();
        let im_p = buf_im.as_ptr();
        let out_p = output.as_mut_ptr();
        let vscale = _mm256_set1_ps(scale);
        let vneg_scale = _mm256_set1_ps(-scale);
        let mut m = 0;
        while m < half {
            let r = _mm256_mul_ps(_mm256_loadu_ps(re_p.add(m)), vscale);
            let i = _mm256_mul_ps(_mm256_loadu_ps(im_p.add(m)), vneg_scale);
            let lo = _mm256_unpacklo_ps(r, i);
            let hi = _mm256_unpackhi_ps(r, i);
            _mm256_storeu_ps(out_p.add(2 * m), _mm256_permute2f128_ps::<0x20>(lo, hi));
            _mm256_storeu_ps(out_p.add(2 * m + 8), _mm256_permute2f128_ps::<0x31>(lo, hi));
            m += 8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(len: usize) -> Vec<f32> {
        let mut seed = 1u32;
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    #[test]
    fn matches_naive_dft_across_sizes() {
        for n in [4, 8, 16, 64, 512] {
            let x = signal(n);
            let fft = RealFft::new(n);
            let mut real = vec![0.0; n / 2];
            let mut imag = vec![0.0; n / 2];
            fft.forward(&x, &mut real, &mut imag);

            for k in 0..=n / 2 {
                let (mut dr, mut di) = (0.0f64, 0.0f64);
                for (i, &s) in x.iter().enumerate() {
                    let (sin, cos) = (-TAU * (k * i) as f64 / n as f64).sin_cos();
                    dr += f64::from(s) * cos;
                    di += f64::from(s) * sin;
                }
                let (fr, fi) = if k == 0 {
                    (real[0], 0.0)
                } else if k == n / 2 {
                    (imag[0], 0.0)
                } else {
                    (real[k], imag[k])
                };
                assert!(
                    (f64::from(fr) - dr).abs() < 1e-4 && (f64::from(fi) - di).abs() < 1e-4,
                    "n={n} k={k}: got ({fr}, {fi}) want ({dr}, {di})"
                );
            }
        }
    }

    #[test]
    fn round_trips_forward_and_inverse_for_all_used_sizes() {
        for n in [512, 1_024, 2_048, 16_384, 32_768, 65_536, 131_072] {
            let x = signal(n);
            let fft = RealFft::shared(n);
            assert!(std::ptr::eq(fft, RealFft::shared(n)));
            let mut real = vec![0.0; n / 2];
            let mut imag = vec![0.0; n / 2];
            let mut out = vec![0.0; n];
            let mut buf_re = vec![0.0; n / 2];
            let mut buf_im = vec![0.0; n / 2];

            fft.forward(&x, &mut real, &mut imag);
            fft.inverse(&real, &imag, &mut out, &mut buf_re, &mut buf_im);

            let worst = x
                .iter()
                .zip(&out)
                .fold(0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(worst < 1e-5, "n={n}: max round-trip error {worst}");
        }
    }

    #[test]
    fn places_a_pure_cosine_and_nyquist_exactly() {
        let n = 1_024;
        let fft = RealFft::new(n);
        let mut real = vec![0.0; n / 2];
        let mut imag = vec![0.0; n / 2];

        // DC + bin 17 cosine + Nyquist alternating sign.
        let x: Vec<f32> = (0..n)
            .map(|i| {
                0.25 + (TAU * 17.0 * i as f64 / n as f64).cos() as f32
                    + if i.is_multiple_of(2) { 0.5 } else { -0.5 }
            })
            .collect();
        fft.forward(&x, &mut real, &mut imag);
        assert!((real[0] - 0.25 * n as f32).abs() < 1e-3, "DC: {}", real[0]);
        assert!(
            (imag[0] - 0.5 * n as f32).abs() < 1e-3,
            "Nyquist: {}",
            imag[0]
        );
        assert!(
            (real[17] - 0.5 * n as f32).abs() < 1e-3 && imag[17].abs() < 1e-3,
            "bin 17: ({}, {})",
            real[17],
            imag[17]
        );
    }
}
