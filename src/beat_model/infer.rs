//! Pure-Rust AVX2+FMA Beat This! (`final0` int8) inference engine with scalar fallback.

#[cfg(target_arch = "x86_64")]
use std::{arch::x86_64::*, mem::MaybeUninit};
use std::{
    path::Path,
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
};

use super::{
    BANDS, WINDOW_FRAMES,
    weights::{AttnWeights, DenseWeight, LinearWeight, MlpWeights, QuantWeight, Weights},
};
#[cfg(target_arch = "x86_64")]
use crate::audio::hsum_f32x8_avx2;
use simd::Avx2Fma;

const HEAD_DIM: usize = 32;
const GEMM_KB: usize = 256;
const SDPA_BK: usize = 64;
const SDPA_BQ: usize = 30;
// Caps chunked frontend attention QKV scratch at 6 MiB instead of 17.6 MiB.
const ATTN_QKV_MAX_FLOATS: usize = 6 * 1024 * 1024 / 4;
// Caps MLP hidden scratch at 4 MiB (chunks transformer M=1500 into 3 x 500).
const MLP_HIDDEN_MAX_FLOATS: usize = 4 * 1024 * 1024 / 4;

/// Reusable ping-pong activation arena held by `Model` to eliminate per-window OS churn.
struct Workspace {
    buf_a: Vec<f32>,
    buf_b: Vec<f32>,
    aux: Vec<f32>,
    gates: Vec<f32>,
}

impl Workspace {
    fn new() -> Self {
        Self {
            buf_a: Vec::new(),
            buf_b: Vec::new(),
            aux: Vec::new(),
            gates: Vec::new(),
        }
    }

    fn release(&mut self) {
        self.buf_a = Vec::new();
        self.buf_b = Vec::new();
        self.aux = Vec::new();
        self.gates = Vec::new();
    }
}

#[inline]
fn ensure_len(v: &mut Vec<f32>, len: usize) -> &mut [f32] {
    if v.len() < len {
        v.resize(len, 0.0);
    }
    &mut v[..len]
}

/// Loaded Beat This! (`final0` int8) model ready for repeated predictions.
pub struct Model {
    w: Weights,
    /// `stem_conv_w` transposed once at load from `[32, 12]` to `[12, 32]` for AVX2 stem conv.
    stem_conv_w_t: [[f32; 32]; 12],
    use_avx2: Option<Avx2Fma>,
    pool: WorkerPool,
    workspace: Mutex<Workspace>,
}

impl Model {
    // Maps and validates the weights file for inference.
    pub fn load(path: &Path) -> Result<Self, String> {
        let w = Weights::load(path)?;
        let mut stem_conv_w_t = [[0.0f32; 32]; 12];
        let w_raw: &[f32] = &w.stem_conv_w;
        for (tap, row) in stem_conv_w_t.iter_mut().enumerate() {
            for (co, slot) in row.iter_mut().enumerate() {
                *slot = w_raw[co * 12 + tap];
            }
        }
        Ok(Self {
            w,
            stem_conv_w_t,
            use_avx2: Avx2Fma::detect(),
            pool: WorkerPool::new(worker_count()),
            workspace: Mutex::new(Workspace::new()),
        })
    }

    /// Drops private scratch buffers while keeping the zero-private-commit mapped weights alive.
    pub fn release_workspace(&self) {
        self.workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release();
    }

    /// Runs a full `[1500, 128]` mel window and returns `(beats, downbeats)` logits.
    pub fn predict(
        &self,
        mel: &[f32],
        is_cancelled: impl Fn() -> bool + Sync,
    ) -> Result<(Vec<f32>, Vec<f32>), String> {
        if mel.len() != WINDOW_FRAMES * BANDS {
            return Err(format!(
                "expected {} mel floats, got {}",
                WINDOW_FRAMES * BANDS,
                mel.len()
            ));
        }
        self.predict_frames(mel, WINDOW_FRAMES, is_cancelled)
    }

    /// Runs a variable-length `[t_frames, 128]` mel window (`1..=WINDOW_FRAMES`) and returns
    /// `(beats, downbeats)` logits without attending over zero-padding.
    pub fn predict_frames(
        &self,
        mel: &[f32],
        t_frames: usize,
        is_cancelled: impl Fn() -> bool + Sync,
    ) -> Result<(Vec<f32>, Vec<f32>), String> {
        if t_frames == 0 || t_frames > WINDOW_FRAMES {
            return Err(format!(
                "expected 1..={WINDOW_FRAMES} frames, got {t_frames}"
            ));
        }
        if mel.len() != t_frames * BANDS {
            return Err(format!(
                "expected {} mel floats, got {}",
                t_frames * BANDS,
                mel.len()
            ));
        }
        check_cancel(&is_cancelled)?;
        // The caller runs chunks and all the glue too; it's a throwaway beat thread so this can stick.
        lower_thread_priority();

        let time_rope_cos = &self.w.time_rope_cos[..t_frames * HEAD_DIM];
        let time_rope_sin = &self.w.time_rope_sin[..t_frames * HEAD_DIM];

        let mut ws_guard = self
            .workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ws = &mut *ws_guard;
        // Keep the larger capacity in `buf_b` (used for 9 MiB QKV) even after a mid-window cancel.
        if ws.buf_a.capacity() > ws.buf_b.capacity() {
            std::mem::swap(&mut ws.buf_a, &mut ws.buf_b);
        }

        self.run_stem(mel, t_frames, ws);

        for (idx, blk) in self.w.frontend.iter().enumerate() {
            check_cancel(&is_cancelled)?;
            self.run_attention(
                ws,
                t_frames,
                blk.freq_bins,
                blk.dim,
                blk.heads,
                &blk.attnf,
                &blk.rope_cos,
                &blk.rope_sin,
                &is_cancelled,
            )?;
            check_cancel(&is_cancelled)?;
            self.run_mlp(
                ws,
                t_frames * blk.freq_bins,
                blk.dim,
                &blk.fff,
                &is_cancelled,
            )?;
            check_cancel(&is_cancelled)?;

            let tf_len = t_frames * blk.freq_bins * blk.dim;
            {
                let Workspace { buf_a, buf_b, .. } = ws;
                let dst = ensure_len(buf_b, tf_len);
                transpose_tf_to_ft_into(
                    &self.pool,
                    &buf_a[..tf_len],
                    dst,
                    t_frames,
                    blk.freq_bins,
                    blk.dim,
                );
            }
            std::mem::swap(&mut ws.buf_a, &mut ws.buf_b);

            check_cancel(&is_cancelled)?;
            self.run_attention(
                ws,
                blk.freq_bins,
                t_frames,
                blk.dim,
                blk.heads,
                &blk.attnt,
                time_rope_cos,
                time_rope_sin,
                &is_cancelled,
            )?;
            check_cancel(&is_cancelled)?;
            self.run_mlp(
                ws,
                blk.freq_bins * t_frames,
                blk.dim,
                &blk.fft,
                &is_cancelled,
            )?;
            check_cancel(&is_cancelled)?;

            self.run_downsample(
                ws,
                t_frames,
                blk.freq_bins,
                blk.dim,
                &blk.downsample,
                &is_cancelled,
            )?;
            std::mem::swap(&mut ws.buf_a, &mut ws.buf_b);

            // Block 2 ends with `[T, F=4, C=256]`; flatten as `[T, C, F]` -> `[T, 1024]`.
            if idx == 2 {
                check_cancel(&is_cancelled)?;
                {
                    let Workspace { buf_a, buf_b, .. } = ws;
                    let src_all = &buf_a[..t_frames * 1024];
                    let flat = ensure_len(buf_b, t_frames * 1024);
                    self.pool.parallel_chunks(flat, 1024, |t_start, chunk| {
                        let frames = chunk.len() / 1024;
                        for dt in 0..frames {
                            let t = t_start + dt;
                            let src = &src_all[t * 1024..(t + 1) * 1024];
                            let dst = &mut chunk[dt * 1024..(dt + 1) * 1024];
                            for f in 0..4 {
                                for c in 0..256 {
                                    dst[c * 4 + f] = src[f * 256 + c];
                                }
                            }
                        }
                    });
                    let proj = ensure_len(buf_a, t_frames * 512);
                    self.quant_linear(
                        &buf_b[..t_frames * 1024],
                        &self.w.frontend_linear,
                        proj,
                        false,
                    );
                }
            }
        }

        for blk in &self.w.transformer {
            check_cancel(&is_cancelled)?;
            self.run_attention(
                ws,
                1,
                t_frames,
                512,
                16,
                &blk.attn,
                time_rope_cos,
                time_rope_sin,
                &is_cancelled,
            )?;
            check_cancel(&is_cancelled)?;
            self.run_mlp(ws, t_frames, 512, &blk.mlp, &is_cancelled)?;
        }

        check_cancel(&is_cancelled)?;
        let Workspace {
            buf_a, buf_b, aux, ..
        } = ws;
        let normed = ensure_len(aux, t_frames * 512);
        self.rms_norm(&buf_a[..t_frames * 512], &self.w.final_norm_gamma, normed);

        let raw = ensure_len(buf_b, t_frames * 2);
        self.dense_linear(normed, &self.w.head, raw, false);

        // SumHead: beat logit = raw_beat + raw_downbeat, downbeat logit = raw_downbeat.
        let mut beats = Vec::with_capacity(t_frames);
        let mut downbeats = Vec::with_capacity(t_frames);
        for t in 0..t_frames {
            let b = raw[2 * t];
            let d = raw[2 * t + 1];
            beats.push(b + d);
            downbeats.push(d);
        }
        Ok((beats, downbeats))
    }

    /// Stem bn1d + `[32, 1, 4, 3]` conv + exact GELU -> `[t_frames, 32, 32]` in `ws.buf_a`.
    fn run_stem(&self, mel: &[f32], t_frames: usize, ws: &mut Workspace) {
        let Workspace { buf_a, aux, .. } = ws;
        let bn = ensure_len(aux, t_frames * BANDS);
        let (scale, shift): (&[f32], &[f32]) = (&self.w.stem_bn_scale, &self.w.stem_bn_shift);
        self.pool.parallel_chunks(bn, BANDS, |t_start, chunk| {
            let frames = chunk.len() / BANDS;
            for dt in 0..frames {
                let src = &mel[(t_start + dt) * BANDS..(t_start + dt + 1) * BANDS];
                let dst = &mut chunk[dt * BANDS..(dt + 1) * BANDS];
                for c in 0..BANDS {
                    dst[c] = src[c] * scale[c] + shift[c];
                }
            }
        });

        let bn_ro: &[f32] = bn;
        let out = ensure_len(buf_a, t_frames * 32 * 32);
        let w_t = &self.stem_conv_w_t;
        let b: &[f32] = &self.w.stem_conv_b;
        let use_avx2 = self.use_avx2;

        self.pool.parallel_chunks(out, 32 * 32, |t_start, chunk| {
            let frames = chunk.len() / (32 * 32);
            #[cfg(target_arch = "x86_64")]
            if use_avx2.is_some() {
                // SAFETY: `Avx2Fma` proves AVX2+FMA, `bn_ro` holds `t_frames * BANDS`,
                // `b` holds 32 floats, and `chunk` holds `frames * 32 * 32`.
                unsafe {
                    run_stem_conv_avx2(bn_ro, t_frames, t_start, frames, w_t, b, chunk);
                }
                gelu_inplace(chunk, use_avx2);
                return;
            }
            for dt in 0..frames {
                let t = t_start + dt;
                let dst_t = &mut chunk[dt * 32 * 32..(dt + 1) * 32 * 32];
                for f in 0..32 {
                    let f0 = f * 4;
                    let dst_f = &mut dst_t[f * 32..(f + 1) * 32];
                    dst_f.copy_from_slice(b);
                    if t > 0 {
                        let row = &bn_ro[(t - 1) * BANDS + f0..(t - 1) * BANDS + f0 + 4];
                        for (kf, &val) in row.iter().enumerate() {
                            for (dst, &w) in dst_f.iter_mut().zip(&w_t[kf]) {
                                *dst += val * w;
                            }
                        }
                    }
                    {
                        let row = &bn_ro[t * BANDS + f0..t * BANDS + f0 + 4];
                        for (kf, &val) in row.iter().enumerate() {
                            for (dst, &w) in dst_f.iter_mut().zip(&w_t[4 + kf]) {
                                *dst += val * w;
                            }
                        }
                    }
                    if t + 1 < t_frames {
                        let row = &bn_ro[(t + 1) * BANDS + f0..(t + 1) * BANDS + f0 + 4];
                        for (kf, &val) in row.iter().enumerate() {
                            for (dst, &w) in dst_f.iter_mut().zip(&w_t[8 + kf]) {
                                *dst += val * w;
                            }
                        }
                    }
                }
            }
            gelu_inplace(chunk, use_avx2);
        });
    }

    /// Downsample `[F_in, t_frames, C_in]` in `ws.buf_a` via stride `(2, 1)` conv + GELU ->
    /// `[t_frames, F_out, C_out]` in `ws.buf_b`.
    fn run_downsample(
        &self,
        ws: &mut Workspace,
        t_frames: usize,
        f_in: usize,
        c_in: usize,
        w: &QuantWeight,
        is_cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<(), String> {
        let f_out = f_in / 2;
        let c_out = w.rows;
        let k = 6 * c_in;
        // Caps `im2col` at 3 MiB (`250 * 4 * 768 = 768k` floats), matching transformer `aux` peak.
        let t_chunk = 250;
        let Workspace {
            buf_a, buf_b, aux, ..
        } = ws;
        let x = &buf_a[..t_frames * f_in * c_in];
        let out = ensure_len(buf_b, t_frames * f_out * c_out);
        let im2col = ensure_len(aux, t_frames.min(t_chunk) * f_out * k);

        for t0 in (0..t_frames).step_by(t_chunk) {
            check_cancel(is_cancelled)?;
            let tn = (t_frames - t0).min(t_chunk);
            let rows = tn * f_out;
            let cols = &mut im2col[..rows * k];
            cols.fill(0.0);

            for dt in 0..tn {
                let t = t0 + dt;
                for fo in 0..f_out {
                    let dst = &mut cols[(dt * f_out + fo) * k..(dt * f_out + fo + 1) * k];
                    for kf in 0..2 {
                        let fi = fo * 2 + kf;
                        let base_f = fi * t_frames * c_in;
                        if t > 0 {
                            let s = base_f + (t - 1) * c_in;
                            let d = (kf * 3) * c_in;
                            dst[d..d + c_in].copy_from_slice(&x[s..s + c_in]);
                        }
                        {
                            let s = base_f + t * c_in;
                            let d = (kf * 3 + 1) * c_in;
                            dst[d..d + c_in].copy_from_slice(&x[s..s + c_in]);
                        }
                        if t + 1 < t_frames {
                            let s = base_f + (t + 1) * c_in;
                            let d = (kf * 3 + 2) * c_in;
                            dst[d..d + c_in].copy_from_slice(&x[s..s + c_in]);
                        }
                    }
                }
            }

            let out_slice = &mut out[t0 * f_out * c_out..(t0 + tn) * f_out * c_out];
            self.quant_linear(cols, w, out_slice, false);
            self.pool.parallel_chunks(out_slice, c_out, |_, chunk| {
                gelu_inplace(chunk, self.use_avx2);
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_attention(
        &self,
        ws: &mut Workspace,
        batch: usize,
        seq_len: usize,
        dim: usize,
        heads: usize,
        attn: &AttnWeights,
        rope_cos: &[f32],
        rope_sin: &[f32],
        is_cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<(), String> {
        let use_avx2 = self.use_avx2;
        let Workspace {
            buf_a,
            buf_b,
            aux,
            gates,
        } = ws;

        if batch > 1 {
            // Chunk frontend batches evenly so QKV stays <= 6 MiB and reuse `aux` for norm + gated.
            let per_batch_qkv = seq_len * dim * 3;
            let max_batches = (ATTN_QKV_MAX_FLOATS / per_batch_qkv).clamp(1, batch);
            let chunks = batch.div_ceil(max_batches);
            let chunk_batches = batch.div_ceil(chunks);
            let chunk_tokens = chunk_batches * seq_len;
            let x = &mut buf_a[..batch * seq_len * dim];
            let buf = ensure_len(aux, chunk_tokens * dim);
            let qkv = ensure_len(buf_b, chunk_tokens * dim * 3);
            let gate_buf = ensure_len(gates, chunk_tokens * heads);

            for b0 in (0..batch).step_by(chunk_batches) {
                check_cancel(is_cancelled)?;
                let nb = (batch - b0).min(chunk_batches);
                let ct = nb * seq_len;
                let x_chunk = &mut x[b0 * seq_len * dim..(b0 + nb) * seq_len * dim];
                let buf_slice = &mut buf[..ct * dim];
                let qkv_slice = &mut qkv[..ct * dim * 3];
                let gate_slice = &mut gate_buf[..ct * heads];

                self.rms_norm(x_chunk, &attn.norm_gamma, buf_slice);
                self.quant_linear(buf_slice, &attn.qkv, qkv_slice, false);
                self.linear(buf_slice, &attn.gates, gate_slice, false);
                for g in gate_slice.iter_mut() {
                    *g = 1.0 / (1.0 + (-*g).exp());
                }
                check_cancel(is_cancelled)?;

                run_chunk_sdpa(
                    &self.pool,
                    use_avx2,
                    nb,
                    seq_len,
                    dim,
                    heads,
                    qkv_slice,
                    gate_slice,
                    rope_cos,
                    rope_sin,
                    buf_slice,
                    is_cancelled,
                );
                check_cancel(is_cancelled)?;
                self.linear(buf_slice, &attn.out, x_chunk, true);
            }
            return Ok(());
        }

        let tokens = seq_len;
        let x = &mut buf_a[..tokens * dim];
        let normed = ensure_len(aux, tokens * dim);
        self.rms_norm(x, &attn.norm_gamma, normed);
        check_cancel(is_cancelled)?;

        let qkv = ensure_len(buf_b, tokens * dim * 3);
        self.quant_linear(normed, &attn.qkv, qkv, false);
        check_cancel(is_cancelled)?;

        let gate_slice = ensure_len(gates, tokens * heads);
        self.linear(normed, &attn.gates, gate_slice, false);
        for g in gate_slice.iter_mut() {
            *g = 1.0 / (1.0 + (-*g).exp());
        }
        check_cancel(is_cancelled)?;

        // Reuse `aux` (`normed` is dead) as `gated` and scatter each head directly into
        // disjoint 128-byte column slices `[qi * dim + h * HEAD_DIM .. + HEAD_DIM]`.
        let gated = &mut aux[..tokens * dim];
        let gated_ptr = SendMutPtr(gated.as_mut_ptr());
        let qkv_ro: &[f32] = qkv;
        let gate_ro: &[f32] = gate_slice;
        self.pool.parallel_range(heads, |h_start, nh| {
            let mut scratch = SdpaScratch::new(seq_len);
            for dh in 0..nh {
                if is_cancelled() {
                    return;
                }
                let h = h_start + dh;
                // SAFETY: `h` ranges over a disjoint subset of `0..heads`, so each head writes
                // disjoint column slices `[qi * dim + h * HEAD_DIM .. + HEAD_DIM]` in `gated`.
                unsafe {
                    sdpa_head_scatter(
                        qkv_ro,
                        gate_ro,
                        seq_len,
                        dim,
                        heads,
                        h,
                        rope_cos,
                        rope_sin,
                        &mut scratch,
                        gated_ptr.as_ptr().add(h * HEAD_DIM),
                        dim,
                        use_avx2,
                    );
                }
            }
        });
        check_cancel(is_cancelled)?;

        self.linear(gated, &attn.out, x, true);
        Ok(())
    }

    fn run_mlp(
        &self,
        ws: &mut Workspace,
        tokens: usize,
        dim: usize,
        mlp: &MlpWeights,
        is_cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<(), String> {
        let ff = mlp.w1.rows;
        // Chunk evenly so hidden scratch stays <= 4 MiB (e.g. transformer M=1500 -> 3 x 500).
        let max_chunk = (MLP_HIDDEN_MAX_FLOATS / ff).max(1);
        let chunks = tokens.div_ceil(max_chunk);
        let chunk_tokens = tokens.div_ceil(chunks);
        let Workspace {
            buf_a, buf_b, aux, ..
        } = ws;
        let x = &mut buf_a[..tokens * dim];
        let normed = ensure_len(aux, chunk_tokens * dim);
        let hidden = ensure_len(buf_b, chunk_tokens * ff);

        for t0 in (0..tokens).step_by(chunk_tokens) {
            check_cancel(is_cancelled)?;
            let tn = (tokens - t0).min(chunk_tokens);
            let x_slice = &mut x[t0 * dim..(t0 + tn) * dim];
            let n_slice = &mut normed[..tn * dim];
            let h_slice = &mut hidden[..tn * ff];

            self.rms_norm(x_slice, &mlp.norm_gamma, n_slice);
            self.quant_linear(n_slice, &mlp.w1, h_slice, false);
            check_cancel(is_cancelled)?;
            self.pool.parallel_chunks(h_slice, ff, |_, chunk| {
                gelu_inplace(chunk, self.use_avx2);
            });
            self.quant_linear(h_slice, &mlp.w2, x_slice, true);
        }
        Ok(())
    }

    fn rms_norm(&self, x: &[f32], gamma: &[f32], out: &mut [f32]) {
        let dim = gamma.len();
        let use_avx2 = self.use_avx2;
        self.pool.parallel_chunks(out, dim, |r_start, chunk| {
            let rows = chunk.len() / dim;
            for dr in 0..rows {
                let r = r_start + dr;
                let src = &x[r * dim..(r + 1) * dim];
                let dst = &mut chunk[dr * dim..(dr + 1) * dim];
                rms_norm_row(src, gamma, dst, use_avx2);
            }
        });
    }

    fn linear(&self, a: &[f32], w: &LinearWeight, out: &mut [f32], accumulate: bool) {
        match w {
            LinearWeight::Quant(q) => self.quant_linear(a, q, out, accumulate),
            LinearWeight::Dense(d) => self.dense_linear(a, d, out, accumulate),
        }
    }

    fn dense_linear(&self, a: &[f32], w: &DenseWeight, out: &mut [f32], accumulate: bool) {
        let k = w.cols;
        let n = w.rows;
        let use_avx2 = self.use_avx2;
        self.pool.parallel_chunks(out, n, |m_start, out_chunk| {
            let rows = out_chunk.len() / n;
            let a_chunk = &a[m_start * k..(m_start + rows) * k];
            dense_linear_slice(a_chunk, rows, w, out_chunk, accumulate, use_avx2);
        });
    }

    fn quant_linear(&self, a: &[f32], w: &QuantWeight, out: &mut [f32], accumulate: bool) {
        let k = w.cols;
        let n = w.rows;
        let m = out.len() / n;
        let tiles = n / 16;
        let use_avx2 = self.use_avx2;

        // Adaptive N-split: partition across 16-col output tiles when there are enough tiles
        // so every weight byte is unpacked 1x across all threads instead of `threads`x.
        if self.pool.threads > 1 && m > 0 && k > 0 && tiles >= self.pool.threads * 2 {
            let out_ptr = SendMutPtr(out.as_mut_ptr());
            let out_len = out.len();
            self.pool.parallel_range(tiles, |nt_start, nt_count| {
                // SAFETY: each worker gets a disjoint range of 16-col tiles and writes only
                // columns `nt_start*16..(nt_start + nt_count)*16` for rows `0..m` of `out`.
                unsafe {
                    quant_linear_tile_range(
                        a,
                        m,
                        w,
                        out_ptr.as_ptr(),
                        out_len,
                        nt_start,
                        nt_start + nt_count,
                        accumulate,
                        use_avx2,
                    );
                }
            });
            return;
        }

        // Fall back to M-split when N has too few tiles to saturate all threads.
        self.pool.parallel_chunks(out, n, |m_start, out_chunk| {
            let rows = out_chunk.len() / n;
            let a_chunk = &a[m_start * k..(m_start + rows) * k];
            quant_linear_slice(a_chunk, rows, w, out_chunk, accumulate, use_avx2);
        });
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn run_stem_conv_avx2(
    bn: &[f32],
    t_frames: usize,
    t_start: usize,
    frames: usize,
    w_t: &[[f32; 32]; 12],
    bias: &[f32],
    chunk: &mut [f32],
) {
    // SAFETY: caller verified AVX2+FMA, `bn` holds `t_frames * BANDS`, `bias` holds 32,
    // and `chunk` holds `frames * 32 * 32`.
    unsafe {
        let bp = bias.as_ptr();
        let b0 = _mm256_loadu_ps(bp);
        let b1 = _mm256_loadu_ps(bp.add(8));
        let b2 = _mm256_loadu_ps(bp.add(16));
        let b3 = _mm256_loadu_ps(bp.add(24));
        let bn_ptr = bn.as_ptr();
        let dst_base = chunk.as_mut_ptr();

        for dt in 0..frames {
            let t = t_start + dt;
            let dst_t = dst_base.add(dt * 32 * 32);
            for f in 0..32 {
                let f0 = f * 4;
                let mut acc0 = b0;
                let mut acc1 = b1;
                let mut acc2 = b2;
                let mut acc3 = b3;

                if t > 0 {
                    let rp = bn_ptr.add((t - 1) * BANDS + f0);
                    for (kf, wtap) in w_t[..4].iter().enumerate() {
                        let v = _mm256_broadcast_ss(&*rp.add(kf));
                        let wp = wtap.as_ptr();
                        acc0 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp), acc0);
                        acc1 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(8)), acc1);
                        acc2 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(16)), acc2);
                        acc3 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(24)), acc3);
                    }
                }
                {
                    let rp = bn_ptr.add(t * BANDS + f0);
                    for (kf, wtap) in w_t[4..8].iter().enumerate() {
                        let v = _mm256_broadcast_ss(&*rp.add(kf));
                        let wp = wtap.as_ptr();
                        acc0 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp), acc0);
                        acc1 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(8)), acc1);
                        acc2 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(16)), acc2);
                        acc3 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(24)), acc3);
                    }
                }
                if t + 1 < t_frames {
                    let rp = bn_ptr.add((t + 1) * BANDS + f0);
                    for (kf, wtap) in w_t[8..12].iter().enumerate() {
                        let v = _mm256_broadcast_ss(&*rp.add(kf));
                        let wp = wtap.as_ptr();
                        acc0 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp), acc0);
                        acc1 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(8)), acc1);
                        acc2 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(16)), acc2);
                        acc3 = _mm256_fmadd_ps(v, _mm256_loadu_ps(wp.add(24)), acc3);
                    }
                }

                let dp = dst_t.add(f * 32);
                _mm256_storeu_ps(dp, acc0);
                _mm256_storeu_ps(dp.add(8), acc1);
                _mm256_storeu_ps(dp.add(16), acc2);
                _mm256_storeu_ps(dp.add(24), acc3);
            }
        }
    }
}

// Runs chunked frontend SDPA across `(batch, head)` pairs when `nb < pool.threads`, scattering
// directly into `out_slice` with no intermediate transpose buffer.
#[allow(clippy::too_many_arguments)]
fn run_chunk_sdpa(
    pool: &WorkerPool,
    use_avx2: Option<Avx2Fma>,
    nb: usize,
    seq_len: usize,
    dim: usize,
    heads: usize,
    qkv_slice: &[f32],
    gate_slice: &[f32],
    rope_cos: &[f32],
    rope_sin: &[f32],
    out_slice: &mut [f32],
    is_cancelled: &(impl Fn() -> bool + Sync),
) {
    assert!(out_slice.len() >= nb * seq_len * dim);
    if nb < pool.threads && heads > 1 {
        debug_assert_eq!(dim, heads * HEAD_DIM);
        let out_ptr = SendMutPtr(out_slice.as_mut_ptr());
        pool.parallel_range(nb * heads, |bh_start, count| {
            let mut scratch = SdpaScratch::new(seq_len);
            for idx in 0..count {
                if is_cancelled() {
                    return;
                }
                let bh = bh_start + idx;
                let b = bh / heads;
                let h = bh % heads;
                let qkv_b = &qkv_slice[b * seq_len * dim * 3..(b + 1) * seq_len * dim * 3];
                let gate_b = &gate_slice[b * seq_len * heads..(b + 1) * seq_len * heads];
                // SAFETY: each `(b, h)` is unique across workers and writes disjoint columns
                // `(b * seq_len + qi) * dim + h * HEAD_DIM .. + HEAD_DIM` within `out_slice`.
                unsafe {
                    sdpa_head_scatter(
                        qkv_b,
                        gate_b,
                        seq_len,
                        dim,
                        heads,
                        h,
                        rope_cos,
                        rope_sin,
                        &mut scratch,
                        out_ptr.as_ptr().add(b * seq_len * dim + h * HEAD_DIM),
                        dim,
                        use_avx2,
                    );
                }
            }
        });
        return;
    }

    pool.parallel_chunks(out_slice, seq_len * dim, |b_start, out_chunk| {
        let chunk_nb = out_chunk.len() / (seq_len * dim);
        let mut scratch = SdpaScratch::new(seq_len);
        for db in 0..chunk_nb {
            if is_cancelled() {
                return;
            }
            let b = b_start + db;
            let qkv_b = &qkv_slice[b * seq_len * dim * 3..(b + 1) * seq_len * dim * 3];
            let gate_b = &gate_slice[b * seq_len * heads..(b + 1) * seq_len * heads];
            let out_b = &mut out_chunk[db * seq_len * dim..(db + 1) * seq_len * dim];
            for h in 0..heads {
                if is_cancelled() {
                    return;
                }
                // SAFETY: `out_b` is exclusively borrowed for `seq_len * dim` floats and
                // `(h + 1) * HEAD_DIM <= dim`.
                unsafe {
                    sdpa_head_scatter(
                        qkv_b,
                        gate_b,
                        seq_len,
                        dim,
                        heads,
                        h,
                        rope_cos,
                        rope_sin,
                        &mut scratch,
                        out_b.as_mut_ptr().add(h * HEAD_DIM),
                        dim,
                        use_avx2,
                    );
                }
            }
        }
    });
}

fn check_cancel(is_cancelled: &impl Fn() -> bool) -> Result<(), String> {
    if is_cancelled() {
        Err("cancelled".to_owned())
    } else {
        Ok(())
    }
}

fn physical_core_count() -> Option<usize> {
    type GetLogicalProcInfoExFn = unsafe extern "system" fn(u32, *mut u8, *mut u32) -> i32;
    const RELATION_PROCESSOR_CORE: u32 = 0;

    // SAFETY: `kernel32.dll` is a NUL-terminated System32 library name, and
    // `GetLogicalProcInfoExFn` matches Win32 `GetLogicalProcessorInformationEx`.
    let get_info = unsafe {
        crate::platform::system_function::<GetLogicalProcInfoExFn>(
            windows_sys::core::w!("kernel32.dll"),
            c"GetLogicalProcessorInformationEx",
        )
    }?;

    let mut needed = 0u32;
    // SAFETY: null buffer with `needed = 0` queries the required byte length.
    let _ = unsafe { get_info(RELATION_PROCESSOR_CORE, std::ptr::null_mut(), &mut needed) };
    let needed_usize = needed as usize;
    if !(8..=1024 * 1024).contains(&needed_usize) {
        return None;
    }

    // `u64` backing ensures 8-byte alignment for `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX`.
    let mut aligned = vec![0u64; needed_usize.div_ceil(8)];
    let mut len = needed;
    // SAFETY: `aligned` is 8-byte aligned and holds at least `len` bytes.
    let ok = unsafe {
        get_info(
            RELATION_PROCESSOR_CORE,
            aligned.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if ok == 0 {
        return None;
    }

    let total = (len as usize).min(aligned.len() * size_of::<u64>());
    // SAFETY: `aligned` is initialised for `aligned.len() * 8 >= total` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), total) };
    let mut cores = 0usize;
    let mut offset = 0usize;
    while offset + 8 <= total {
        let rel = u32::from_le_bytes(bytes[offset..offset + 4].try_into().ok()?);
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        if size < 8 || offset + size > total {
            break;
        }
        if rel == RELATION_PROCESSOR_CORE {
            cores += 1;
        }
        offset += size;
    }
    (cores > 0).then_some(cores)
}

pub(super) fn worker_count() -> usize {
    physical_core_count()
        .or_else(|| thread::available_parallelism().ok().map(usize::from))
        .unwrap_or(4)
        .clamp(1, 8)
}

fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

// Walled off so nothing else in this file can forge the token.
mod simd {
    /// Proof that AVX2 and FMA were found at runtime; only `detect` makes one.
    #[derive(Clone, Copy)]
    pub(super) struct Avx2Fma(());

    impl Avx2Fma {
        pub(super) fn detect() -> Option<Self> {
            crate::audio::has_avx2_fma().then_some(Self(()))
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct SendMutPtr(pub(super) *mut f32);

// SAFETY: callers partition indices into strictly disjoint ranges per worker and keep the
// backing slice alive until `WorkerPool::parallel_range` finishes.
unsafe impl Send for SendMutPtr {}
// SAFETY: `SendMutPtr` carries only a raw address; disjointness is enforced by each caller.
unsafe impl Sync for SendMutPtr {}

impl SendMutPtr {
    #[inline]
    pub(super) fn as_ptr(self) -> *mut f32 {
        self.0
    }
}

#[derive(Clone, Copy)]
struct Job {
    run: unsafe fn(*const (), usize, *mut f32, usize),
    ctx: *const (),
    start: usize,
    out_ptr: *mut f32,
    out_len: usize,
}

// SAFETY: `ctx` points to `F: Sync`, and each `Job` holds either a disjoint mutable slice of
// `out` or a disjoint index range that stays live until `WaitAll` observes `pending == 0`.
unsafe impl Send for Job {}

struct PoolState {
    shutdown: bool,
    panicked: bool,
    jobs: Vec<Job>,
    next_job: usize,
    pending: usize,
}

type PoolSync = (Mutex<PoolState>, Condvar, Condvar);

/// Decrements `pending` and wakes the caller even if a chunk panics.
struct JobFinish<'a>(&'a PoolSync);

impl Drop for JobFinish<'_> {
    fn drop(&mut self) {
        let (lock, _, done_cv) = self.0;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if thread::panicking() {
            state.panicked = true;
        }
        state.pending -= 1;
        if state.pending == 0 {
            done_cv.notify_one();
        }
    }
}

/// Blocks until all dispatched jobs finish so stack borrows stay valid even on unwind.
struct WaitAll<'a>(&'a PoolSync);

impl Drop for WaitAll<'_> {
    fn drop(&mut self) {
        let (lock, _, done_cv) = self.0;
        let worker_panicked = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if thread::panicking() {
                let skipped = state.jobs.len().saturating_sub(state.next_job);
                state.next_job = state.jobs.len();
                state.pending -= skipped;
            }
            while state.pending > 0 {
                state = done_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.jobs.clear();
            state.next_job = 0;
            std::mem::take(&mut state.panicked)
        };
        if worker_panicked && !thread::panicking() {
            panic!("beat model worker panicked");
        }
    }
}

/// Reusable lowered-priority worker pool for scoped parallel chunk work.
pub(super) struct WorkerPool {
    dispatch: Mutex<()>,
    shared: Arc<PoolSync>,
    workers: Vec<thread::JoinHandle<()>>,
    threads: usize,
}

impl WorkerPool {
    pub(super) fn new(threads: usize) -> Self {
        let shared: Arc<PoolSync> = Arc::new((
            Mutex::new(PoolState {
                shutdown: false,
                panicked: false,
                jobs: Vec::new(),
                next_job: 0,
                pending: 0,
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let mut workers = Vec::with_capacity(threads.saturating_sub(1));
        for _ in 1..threads {
            let worker_shared = Arc::clone(&shared);
            if let Ok(handle) = thread::Builder::new()
                .name("beat-infer".into())
                .spawn(move || worker_loop(&worker_shared))
            {
                workers.push(handle);
            }
        }
        let threads = workers.len() + 1;
        Self {
            dispatch: Mutex::new(()),
            shared,
            workers,
            threads,
        }
    }

    /// Splits `out` (in units of `row_stride`) evenly across the calling thread and pool workers.
    pub(super) fn parallel_chunks<F>(&self, out: &mut [f32], row_stride: usize, f: F)
    where
        F: Fn(usize, &mut [f32]) + Sync,
    {
        let total_rows = out.len() / row_stride;
        if self.threads <= 1 || total_rows <= 1 {
            f(0, out);
            return;
        }
        let _dispatch = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner);
        let active = self.threads.min(total_rows);
        let base = total_rows / active;
        let rem = total_rows % active;

        let mut rest = out;
        let mut row = 0;
        let mut first: Option<(usize, &mut [f32])> = None;
        {
            let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.jobs.clear();
            for i in 0..active {
                let take_rows = base + usize::from(i < rem);
                let (head, tail) = rest.split_at_mut(take_rows * row_stride);
                rest = tail;
                let start = row;
                row += take_rows;
                if first.is_none() {
                    first = Some((start, head));
                } else {
                    state.jobs.push(Job {
                        run: invoke_chunk::<F>,
                        ctx: std::ptr::from_ref(&f).cast(),
                        start,
                        out_ptr: head.as_mut_ptr(),
                        out_len: head.len(),
                    });
                }
            }
            state.pending = state.jobs.len();
            state.next_job = 0;
            state.panicked = false;
        }
        let _wait = WaitAll(&self.shared);
        self.shared.1.notify_all();

        if let Some((start, head)) = first {
            f(start, head);
        }

        while let Some(job) = take_job(&self.shared.0) {
            let _finish = JobFinish(&self.shared);
            // SAFETY: `job` points to a disjoint slice of `out` and live `f`, guarded by `_wait`.
            unsafe {
                (job.run)(job.ctx, job.start, job.out_ptr, job.out_len);
            }
        }
    }

    /// Splits `0..total_items` evenly across the calling thread and pool workers.
    pub(super) fn parallel_range<F>(&self, total_items: usize, f: F)
    where
        F: Fn(usize, usize) + Sync,
    {
        if total_items == 0 {
            return;
        }
        if self.threads <= 1 || total_items <= 1 {
            f(0, total_items);
            return;
        }
        let _dispatch = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner);
        let active = self.threads.min(total_items);
        let base = total_items / active;
        let rem = total_items % active;

        let first_count = base + usize::from(rem > 0);
        let mut cursor = first_count;
        {
            let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.jobs.clear();
            for i in 1..active {
                let take = base + usize::from(i < rem);
                let start = cursor;
                cursor += take;
                state.jobs.push(Job {
                    run: invoke_range::<F>,
                    ctx: std::ptr::from_ref(&f).cast(),
                    start,
                    out_ptr: std::ptr::null_mut(),
                    out_len: take,
                });
            }
            state.pending = state.jobs.len();
            state.next_job = 0;
            state.panicked = false;
        }
        let _wait = WaitAll(&self.shared);
        self.shared.1.notify_all();

        f(0, first_count);

        while let Some(job) = take_job(&self.shared.0) {
            let _finish = JobFinish(&self.shared);
            // SAFETY: `job` points to live `f` and a disjoint index range, guarded by `_wait`.
            unsafe {
                (job.run)(job.ctx, job.start, job.out_ptr, job.out_len);
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.shutdown = true;
        }
        self.shared.1.notify_all();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn take_job(lock: &Mutex<PoolState>) -> Option<Job> {
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if state.next_job < state.jobs.len() {
        let idx = state.next_job;
        state.next_job += 1;
        Some(state.jobs[idx])
    } else {
        None
    }
}

fn worker_loop(shared: &PoolSync) {
    lower_thread_priority();
    let (lock, work_cv, _) = shared;
    loop {
        let job = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while state.next_job >= state.jobs.len() && !state.shutdown {
                state = work_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            if state.next_job < state.jobs.len() {
                let idx = state.next_job;
                state.next_job += 1;
                Some(state.jobs[idx])
            } else {
                None
            }
        };
        let Some(job) = job else {
            return;
        };
        let _finish = JobFinish(shared);
        // SAFETY: `job` comes from the active caller, which waits in `WaitAll` until `pending == 0`.
        unsafe {
            (job.run)(job.ctx, job.start, job.out_ptr, job.out_len);
        }
    }
}

unsafe fn invoke_chunk<F: Fn(usize, &mut [f32]) + Sync>(
    ctx: *const (),
    start: usize,
    out_ptr: *mut f32,
    out_len: usize,
) {
    // SAFETY: caller keeps `f` and disjoint slice `(out_ptr, out_len)` alive until `WaitAll` ends.
    unsafe {
        let f = &*ctx.cast::<F>();
        let slice = std::slice::from_raw_parts_mut(out_ptr, out_len);
        f(start, slice);
    }
}

unsafe fn invoke_range<F: Fn(usize, usize) + Sync>(
    ctx: *const (),
    start: usize,
    _out_ptr: *mut f32,
    count: usize,
) {
    // SAFETY: caller keeps `f` alive until `WaitAll` ends.
    unsafe {
        let f = &*ctx.cast::<F>();
        f(start, count);
    }
}

fn transpose_tf_to_ft_into(
    pool: &WorkerPool,
    x: &[f32],
    out: &mut [f32],
    t_len: usize,
    f_len: usize,
    c: usize,
) {
    let f_stride = t_len * c;
    pool.parallel_chunks(out, f_stride, |f_start, out_chunk| {
        let nf = out_chunk.len() / f_stride;
        for df in 0..nf {
            let f = f_start + df;
            let dst_f = &mut out_chunk[df * f_stride..(df + 1) * f_stride];
            for t in 0..t_len {
                let src = (t * f_len + f) * c;
                let dst = t * c;
                dst_f[dst..dst + c].copy_from_slice(&x[src..src + c]);
            }
        }
    });
}

fn dense_linear_slice(
    a: &[f32],
    m: usize,
    w: &DenseWeight,
    out: &mut [f32],
    accumulate: bool,
    use_avx2: Option<Avx2Fma>,
) {
    assert!(
        a.len() >= m * w.cols
            && out.len() >= m * w.rows
            && w.weight.len() >= w.rows * w.cols
            && w.bias.as_deref().is_none_or(|b| b.len() >= w.rows)
    );
    #[cfg(target_arch = "x86_64")]
    if use_avx2.is_some() && m > 0 && w.cols > 0 {
        if w.rows.is_multiple_of(16) {
            // SAFETY: AVX2+FMA detected at runtime, `w.rows % 16 == 0`, and slice bounds asserted above.
            unsafe { dense_linear_n16_avx2(a, m, w, out, accumulate) };
            return;
        }
        if w.cols.is_multiple_of(8) {
            // SAFETY: AVX2+FMA detected at runtime, `w.cols % 8 == 0`, and slice bounds asserted above.
            unsafe { dense_linear_dot_avx2(a, m, w, out, accumulate) };
            return;
        }
    }
    let _ = use_avx2;
    dense_linear_scalar(a, m, w, out, accumulate);
}

fn dense_linear_scalar(a: &[f32], m: usize, w: &DenseWeight, out: &mut [f32], accumulate: bool) {
    let k = w.cols;
    let n = w.rows;
    let weight: &[f32] = &w.weight;
    let bias = w.bias.as_deref();
    for r in 0..m {
        let ar = &a[r * k..(r + 1) * k];
        let cr = &mut out[r * n..(r + 1) * n];
        for col in 0..n {
            let wr = &weight[col * k..(col + 1) * k];
            let mut sum = bias.map_or(0.0, |b| b[col]);
            for j in 0..k {
                sum += ar[j] * wr[j];
            }
            if accumulate {
                cr[col] += sum;
            } else {
                cr[col] = sum;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[repr(C, align(64))]
struct AlignedBtile([[f32; 16]; GEMM_KB]);

#[cfg(target_arch = "x86_64")]
macro_rules! gemm_6x16_k_step {
    (
        $bp:expr, $b_off:expr, $k_off:expr,
        $a0:expr, $a1:expr, $a2:expr, $a3:expr, $a4:expr, $a5:expr,
        $c00:ident, $c01:ident, $c10:ident, $c11:ident, $c20:ident, $c21:ident,
        $c30:ident, $c31:ident, $c40:ident, $c41:ident, $c50:ident, $c51:ident,
        $load_b:ident
    ) => {{
        let b0 = $load_b($bp.add($b_off));
        let b1 = $load_b($bp.add($b_off + 8));

        let v = _mm256_broadcast_ss(&*$a0.add($k_off));
        $c00 = _mm256_fmadd_ps(v, b0, $c00);
        $c01 = _mm256_fmadd_ps(v, b1, $c01);

        let v = _mm256_broadcast_ss(&*$a1.add($k_off));
        $c10 = _mm256_fmadd_ps(v, b0, $c10);
        $c11 = _mm256_fmadd_ps(v, b1, $c11);

        let v = _mm256_broadcast_ss(&*$a2.add($k_off));
        $c20 = _mm256_fmadd_ps(v, b0, $c20);
        $c21 = _mm256_fmadd_ps(v, b1, $c21);

        let v = _mm256_broadcast_ss(&*$a3.add($k_off));
        $c30 = _mm256_fmadd_ps(v, b0, $c30);
        $c31 = _mm256_fmadd_ps(v, b1, $c31);

        let v = _mm256_broadcast_ss(&*$a4.add($k_off));
        $c40 = _mm256_fmadd_ps(v, b0, $c40);
        $c41 = _mm256_fmadd_ps(v, b1, $c41);

        let v = _mm256_broadcast_ss(&*$a5.add($k_off));
        $c50 = _mm256_fmadd_ps(v, b0, $c50);
        $c51 = _mm256_fmadd_ps(v, b1, $c51);
    }};
}

/// 4x k-unrolled 6x16 AVX2+FMA GEMM microkernel reading direct strided rows of `A`
/// and 64-byte-aligned `B` (`[kc, 16]`), with fused optional scale, bias, and residual epilogue.
#[cfg(target_arch = "x86_64")]
macro_rules! gemm_6x16_direct_avx2 {
    (
        $a_ptr:expr, $a_stride:expr, $b_ptr:expr, $c_ptr:expr, $c_stride:expr,
        $kc:expr, $load_c_before:expr, $scale_ptr:expr, $bias_ptr:expr, $add_c_after:expr
    ) => {{
        let c_ptr: *mut f32 = $c_ptr;
        let c_stride: usize = $c_stride;
        let c1 = c_ptr.add(c_stride);
        let c2 = c1.add(c_stride);
        let c3 = c2.add(c_stride);
        let c4 = c3.add(c_stride);
        let c5 = c4.add(c_stride);
        let (mut c00, mut c01, mut c10, mut c11, mut c20, mut c21);
        let (mut c30, mut c31, mut c40, mut c41, mut c50, mut c51);
        if $load_c_before {
            c00 = _mm256_loadu_ps(c_ptr);
            c01 = _mm256_loadu_ps(c_ptr.add(8));
            c10 = _mm256_loadu_ps(c1);
            c11 = _mm256_loadu_ps(c1.add(8));
            c20 = _mm256_loadu_ps(c2);
            c21 = _mm256_loadu_ps(c2.add(8));
            c30 = _mm256_loadu_ps(c3);
            c31 = _mm256_loadu_ps(c3.add(8));
            c40 = _mm256_loadu_ps(c4);
            c41 = _mm256_loadu_ps(c4.add(8));
            c50 = _mm256_loadu_ps(c5);
            c51 = _mm256_loadu_ps(c5.add(8));
        } else {
            let z = _mm256_setzero_ps();
            c00 = z;
            c01 = z;
            c10 = z;
            c11 = z;
            c20 = z;
            c21 = z;
            c30 = z;
            c31 = z;
            c40 = z;
            c41 = z;
            c50 = z;
            c51 = z;
        }

        let a_stride: usize = $a_stride;
        let a0: *const f32 = $a_ptr;
        let a1 = a0.add(a_stride);
        let a2 = a1.add(a_stride);
        let a3 = a2.add(a_stride);
        let a4 = a3.add(a_stride);
        let a5 = a4.add(a_stride);
        let mut bp: *const f32 = $b_ptr;
        let kc: usize = $kc;
        let mut j = 0usize;

        while j + 4 <= kc {
            gemm_6x16_k_step!(
                bp,
                0,
                j,
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                c00,
                c01,
                c10,
                c11,
                c20,
                c21,
                c30,
                c31,
                c40,
                c41,
                c50,
                c51,
                _mm256_load_ps
            );
            gemm_6x16_k_step!(
                bp,
                16,
                j + 1,
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                c00,
                c01,
                c10,
                c11,
                c20,
                c21,
                c30,
                c31,
                c40,
                c41,
                c50,
                c51,
                _mm256_load_ps
            );
            gemm_6x16_k_step!(
                bp,
                32,
                j + 2,
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                c00,
                c01,
                c10,
                c11,
                c20,
                c21,
                c30,
                c31,
                c40,
                c41,
                c50,
                c51,
                _mm256_load_ps
            );
            gemm_6x16_k_step!(
                bp,
                48,
                j + 3,
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                c00,
                c01,
                c10,
                c11,
                c20,
                c21,
                c30,
                c31,
                c40,
                c41,
                c50,
                c51,
                _mm256_load_ps
            );
            bp = bp.add(64);
            j += 4;
        }
        while j < kc {
            gemm_6x16_k_step!(
                bp,
                0,
                j,
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                c00,
                c01,
                c10,
                c11,
                c20,
                c21,
                c30,
                c31,
                c40,
                c41,
                c50,
                c51,
                _mm256_load_ps
            );
            bp = bp.add(16);
            j += 1;
        }

        let scale_ptr: *const f32 = $scale_ptr;
        let bias_ptr: *const f32 = $bias_ptr;
        if !scale_ptr.is_null() {
            let s0 = _mm256_loadu_ps(scale_ptr);
            let s1 = _mm256_loadu_ps(scale_ptr.add(8));
            if !bias_ptr.is_null() {
                let b0 = _mm256_loadu_ps(bias_ptr);
                let b1 = _mm256_loadu_ps(bias_ptr.add(8));
                c00 = _mm256_fmadd_ps(c00, s0, b0);
                c01 = _mm256_fmadd_ps(c01, s1, b1);
                c10 = _mm256_fmadd_ps(c10, s0, b0);
                c11 = _mm256_fmadd_ps(c11, s1, b1);
                c20 = _mm256_fmadd_ps(c20, s0, b0);
                c21 = _mm256_fmadd_ps(c21, s1, b1);
                c30 = _mm256_fmadd_ps(c30, s0, b0);
                c31 = _mm256_fmadd_ps(c31, s1, b1);
                c40 = _mm256_fmadd_ps(c40, s0, b0);
                c41 = _mm256_fmadd_ps(c41, s1, b1);
                c50 = _mm256_fmadd_ps(c50, s0, b0);
                c51 = _mm256_fmadd_ps(c51, s1, b1);
            } else {
                c00 = _mm256_mul_ps(c00, s0);
                c01 = _mm256_mul_ps(c01, s1);
                c10 = _mm256_mul_ps(c10, s0);
                c11 = _mm256_mul_ps(c11, s1);
                c20 = _mm256_mul_ps(c20, s0);
                c21 = _mm256_mul_ps(c21, s1);
                c30 = _mm256_mul_ps(c30, s0);
                c31 = _mm256_mul_ps(c31, s1);
                c40 = _mm256_mul_ps(c40, s0);
                c41 = _mm256_mul_ps(c41, s1);
                c50 = _mm256_mul_ps(c50, s0);
                c51 = _mm256_mul_ps(c51, s1);
            }
        } else if !bias_ptr.is_null() {
            let b0 = _mm256_loadu_ps(bias_ptr);
            let b1 = _mm256_loadu_ps(bias_ptr.add(8));
            c00 = _mm256_add_ps(c00, b0);
            c01 = _mm256_add_ps(c01, b1);
            c10 = _mm256_add_ps(c10, b0);
            c11 = _mm256_add_ps(c11, b1);
            c20 = _mm256_add_ps(c20, b0);
            c21 = _mm256_add_ps(c21, b1);
            c30 = _mm256_add_ps(c30, b0);
            c31 = _mm256_add_ps(c31, b1);
            c40 = _mm256_add_ps(c40, b0);
            c41 = _mm256_add_ps(c41, b1);
            c50 = _mm256_add_ps(c50, b0);
            c51 = _mm256_add_ps(c51, b1);
        }

        if $add_c_after {
            c00 = _mm256_add_ps(c00, _mm256_loadu_ps(c_ptr));
            c01 = _mm256_add_ps(c01, _mm256_loadu_ps(c_ptr.add(8)));
            c10 = _mm256_add_ps(c10, _mm256_loadu_ps(c1));
            c11 = _mm256_add_ps(c11, _mm256_loadu_ps(c1.add(8)));
            c20 = _mm256_add_ps(c20, _mm256_loadu_ps(c2));
            c21 = _mm256_add_ps(c21, _mm256_loadu_ps(c2.add(8)));
            c30 = _mm256_add_ps(c30, _mm256_loadu_ps(c3));
            c31 = _mm256_add_ps(c31, _mm256_loadu_ps(c3.add(8)));
            c40 = _mm256_add_ps(c40, _mm256_loadu_ps(c4));
            c41 = _mm256_add_ps(c41, _mm256_loadu_ps(c4.add(8)));
            c50 = _mm256_add_ps(c50, _mm256_loadu_ps(c5));
            c51 = _mm256_add_ps(c51, _mm256_loadu_ps(c5.add(8)));
        }

        _mm256_storeu_ps(c_ptr, c00);
        _mm256_storeu_ps(c_ptr.add(8), c01);
        _mm256_storeu_ps(c1, c10);
        _mm256_storeu_ps(c1.add(8), c11);
        _mm256_storeu_ps(c2, c20);
        _mm256_storeu_ps(c2.add(8), c21);
        _mm256_storeu_ps(c3, c30);
        _mm256_storeu_ps(c3.add(8), c31);
        _mm256_storeu_ps(c4, c40);
        _mm256_storeu_ps(c4.add(8), c41);
        _mm256_storeu_ps(c5, c50);
        _mm256_storeu_ps(c5.add(8), c51);
    }};
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn dense_linear_n16_avx2(
    a: &[f32],
    m: usize,
    w: &DenseWeight,
    out: &mut [f32],
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let tiles = n / 16;
    let weight: &[f32] = &w.weight;
    let bias = w.bias.as_deref();
    let mut b_tile = MaybeUninit::<AlignedBtile>::uninit();
    let b_ptr = b_tile.as_mut_ptr().cast::<f32>();

    for k0 in (0..k).step_by(GEMM_KB) {
        let kc = (k - k0).min(GEMM_KB);
        let load_c = accumulate || k0 > 0;
        let is_last_k = k0 + kc == k;

        for nt in 0..tiles {
            let n0 = nt * 16;
            // SAFETY: `b_ptr` points to 64-byte-aligned `AlignedBtile` covering `GEMM_KB * 16` floats,
            // `n0 + 16 <= n`, and `k0 + kc <= k`.
            unsafe {
                for lane in 0..16 {
                    let w_row = weight.as_ptr().add((n0 + lane) * k + k0);
                    for j in 0..kc {
                        *b_ptr.add(j * 16 + lane) = *w_row.add(j);
                    }
                }
                let bias_ptr = if is_last_k {
                    bias.map_or(std::ptr::null(), |b| b.as_ptr().add(n0))
                } else {
                    std::ptr::null()
                };
                let mut r = 0;
                while r + 6 <= m {
                    gemm_6x16_direct_avx2!(
                        a.as_ptr().add(r * k + k0),
                        k,
                        b_ptr,
                        out.as_mut_ptr().add(r * n + n0),
                        n,
                        kc,
                        load_c,
                        std::ptr::null(),
                        bias_ptr,
                        false
                    );
                    r += 6;
                }
                while r < m {
                    gemm_1x16_epilogue_avx2(
                        a.as_ptr().add(r * k + k0),
                        b_ptr,
                        16,
                        out.as_mut_ptr().add(r * n + n0),
                        kc,
                        load_c,
                        std::ptr::null(),
                        bias_ptr,
                        false,
                    );
                    r += 1;
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn dense_linear_dot_avx2(
    a: &[f32],
    m: usize,
    w: &DenseWeight,
    out: &mut [f32],
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let weight = w.weight.as_ptr();
    let bias = w.bias.as_deref();
    // SAFETY: caller verified AVX2+FMA, `k % 8 == 0`, and slice bounds for `a`, `w`, and `out`.
    unsafe {
        for r in 0..m {
            let ar = a.as_ptr().add(r * k);
            let cr = out.as_mut_ptr().add(r * n);
            for col in 0..n {
                let wr = weight.add(col * k);
                let mut acc = _mm256_setzero_ps();
                for j in (0..k).step_by(8) {
                    acc = _mm256_fmadd_ps(
                        _mm256_loadu_ps(ar.add(j)),
                        _mm256_loadu_ps(wr.add(j)),
                        acc,
                    );
                }
                let sum = hsum_f32x8_avx2(acc) + bias.map_or(0.0, |b| b[col]);
                if accumulate {
                    *cr.add(col) += sum;
                } else {
                    *cr.add(col) = sum;
                }
            }
        }
    }
}

fn quant_linear_slice(
    a: &[f32],
    m: usize,
    w: &QuantWeight,
    out: &mut [f32],
    accumulate: bool,
    use_avx2: Option<Avx2Fma>,
) {
    // SAFETY: `out` is exclusively borrowed for all `w.rows / 16` output tiles.
    unsafe {
        quant_linear_tile_range(
            a,
            m,
            w,
            out.as_mut_ptr(),
            out.len(),
            0,
            w.rows / 16,
            accumulate,
            use_avx2,
        );
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn quant_linear_tile_range(
    a: &[f32],
    m: usize,
    w: &QuantWeight,
    out_ptr: *mut f32,
    out_len: usize,
    nt_start: usize,
    nt_end: usize,
    accumulate: bool,
    use_avx2: Option<Avx2Fma>,
) {
    assert!(
        w.rows.is_multiple_of(16)
            && nt_start <= nt_end
            && nt_end * 16 <= w.rows
            && a.len() >= m * w.cols
            && out_len >= m * w.rows
            && w.data.len() >= w.rows * w.cols
            && w.scale.len() >= w.rows
            && w.bias.as_deref().is_none_or(|b| b.len() >= w.rows)
    );
    if m == 0 || w.cols == 0 || nt_start == nt_end {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if use_avx2.is_some() {
        // SAFETY: `Avx2Fma` proves AVX2+FMA at runtime, slice bounds are asserted above,
        // and caller guarantees exclusive write access to columns `nt_start*16..nt_end*16`.
        unsafe { quant_linear_tile_range_avx2(a, m, w, out_ptr, nt_start, nt_end, accumulate) };
        return;
    }
    let _ = use_avx2;
    // SAFETY: slice bounds are asserted above and caller guarantees exclusive write access
    // to columns `nt_start*16..nt_end*16`.
    unsafe {
        quant_linear_scalar_range(a, m, w, out_ptr, nt_start * 16, nt_end * 16, accumulate);
    }
}

#[cfg(test)]
fn quant_linear_scalar(a: &[f32], m: usize, w: &QuantWeight, out: &mut [f32], accumulate: bool) {
    assert!(a.len() >= m * w.cols && out.len() >= m * w.rows);
    // SAFETY: `out` is exclusively borrowed and bounds are asserted above.
    unsafe {
        quant_linear_scalar_range(a, m, w, out.as_mut_ptr(), 0, w.rows, accumulate);
    }
}

unsafe fn quant_linear_scalar_range(
    a: &[f32],
    m: usize,
    w: &QuantWeight,
    out_ptr: *mut f32,
    col_start: usize,
    col_end: usize,
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let data: &[i8] = &w.data;
    let scale: &[f32] = &w.scale;
    let bias = w.bias.as_deref();
    for r in 0..m {
        let ar = &a[r * k..(r + 1) * k];
        for col in col_start..col_end {
            let tile = &data[col / 16 * 16 * k..];
            let mut sum = 0.0f32;
            for j in 0..k {
                sum += ar[j] * f32::from(tile[j * 16 + col % 16]);
            }
            let val = sum * scale[col] + bias.map_or(0.0, |b| b[col]);
            // SAFETY: `r < m`, `col < n`, and caller owns exclusive writes to `col_start..col_end`.
            unsafe {
                let dst = out_ptr.add(r * n + col);
                if accumulate {
                    *dst += val;
                } else {
                    *dst = val;
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn quant_linear_tile_range_avx2(
    a: &[f32],
    m: usize,
    w: &QuantWeight,
    out_ptr: *mut f32,
    nt_start: usize,
    nt_end: usize,
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let data: &[i8] = &w.data;
    let scale = w.scale.as_ptr();
    let bias = w.bias.as_deref();
    let mut b_tile = MaybeUninit::<AlignedBtile>::uninit();
    let b_ptr = b_tile.as_mut_ptr().cast::<f32>();

    // Defer scale to the final `k0` epilogue whenever we aren't accumulating into a
    // pre-existing `C` across multiple `k0` blocks (which would wrongly scale `C_old`).
    let scale_in_unpack = accumulate && k > GEMM_KB;
    let add_c_after = accumulate && k <= GEMM_KB;

    for k0 in (0..k).step_by(GEMM_KB) {
        let kc = (k - k0).min(GEMM_KB);
        let is_first_k = k0 == 0;
        let is_last_k = k0 + kc == k;
        let load_c_before = !is_first_k || scale_in_unpack;
        let scale_in_epilogue = !scale_in_unpack && is_last_k;

        for nt in nt_start..nt_end {
            let n0 = nt * 16;
            // SAFETY: `n0 + 16 <= n`, `k0 + kc <= k`, `b_ptr` is 64-byte-aligned for `kc * 16`
            // floats, and caller owns exclusive writes to columns `n0..n0+16`.
            unsafe {
                let src = data.as_ptr().add(n0 * k + k0 * 16);
                if scale_in_unpack {
                    unpack_i8_tile_scaled_avx2(src, scale.add(n0), b_ptr, kc);
                } else {
                    unpack_i8_tile_unscaled_avx2(src, b_ptr, kc);
                }
                let scale_ptr = if scale_in_epilogue {
                    scale.add(n0)
                } else {
                    std::ptr::null()
                };
                let bias_ptr = if is_last_k {
                    bias.map_or(std::ptr::null(), |b| b.as_ptr().add(n0))
                } else {
                    std::ptr::null()
                };
                let mut r = 0;
                while r + 6 <= m {
                    gemm_6x16_direct_avx2!(
                        a.as_ptr().add(r * k + k0),
                        k,
                        b_ptr,
                        out_ptr.add(r * n + n0),
                        n,
                        kc,
                        load_c_before,
                        scale_ptr,
                        bias_ptr,
                        add_c_after
                    );
                    r += 6;
                }
                while r < m {
                    gemm_1x16_epilogue_avx2(
                        a.as_ptr().add(r * k + k0),
                        b_ptr,
                        16,
                        out_ptr.add(r * n + n0),
                        kc,
                        load_c_before,
                        scale_ptr,
                        bias_ptr,
                        add_c_after,
                    );
                    r += 1;
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[inline]
unsafe fn unpack_i8_tile_unscaled_avx2(src: *const i8, dst: *mut f32, kc: usize) {
    // SAFETY: caller ensures `src` covers `kc * 16` bytes and `dst` is 32-byte-aligned for `kc * 16` floats.
    unsafe {
        let mut j = 0;
        while j + 4 <= kc {
            for u in 0..4 {
                let off = (j + u) * 16;
                let v = _mm_loadu_si128(src.add(off).cast::<__m128i>());
                let lo = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(v));
                let hi = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_unpackhi_epi64(v, v)));
                _mm256_store_ps(dst.add(off), lo);
                _mm256_store_ps(dst.add(off + 8), hi);
            }
            j += 4;
        }
        while j < kc {
            let off = j * 16;
            let v = _mm_loadu_si128(src.add(off).cast::<__m128i>());
            let lo = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(v));
            let hi = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_unpackhi_epi64(v, v)));
            _mm256_store_ps(dst.add(off), lo);
            _mm256_store_ps(dst.add(off + 8), hi);
            j += 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[inline]
unsafe fn unpack_i8_tile_scaled_avx2(src: *const i8, scale: *const f32, dst: *mut f32, kc: usize) {
    // SAFETY: caller ensures `src` covers `kc * 16` bytes, `scale` has 16 floats, and `dst` is 32-byte-aligned.
    unsafe {
        let s0 = _mm256_loadu_ps(scale);
        let s1 = _mm256_loadu_ps(scale.add(8));
        let mut j = 0;
        while j + 4 <= kc {
            for u in 0..4 {
                let off = (j + u) * 16;
                let v = _mm_loadu_si128(src.add(off).cast::<__m128i>());
                let lo = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(v));
                let hi = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_unpackhi_epi64(v, v)));
                _mm256_store_ps(dst.add(off), _mm256_mul_ps(lo, s0));
                _mm256_store_ps(dst.add(off + 8), _mm256_mul_ps(hi, s1));
            }
            j += 4;
        }
        while j < kc {
            let off = j * 16;
            let v = _mm_loadu_si128(src.add(off).cast::<__m128i>());
            let lo = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(v));
            let hi = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_unpackhi_epi64(v, v)));
            _mm256_store_ps(dst.add(off), _mm256_mul_ps(lo, s0));
            _mm256_store_ps(dst.add(off + 8), _mm256_mul_ps(hi, s1));
            j += 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[inline]
#[allow(clippy::too_many_arguments)]
unsafe fn gemm_1x16_epilogue_avx2(
    a_ptr: *const f32,
    b_ptr: *const f32,
    b_stride: usize,
    c_ptr: *mut f32,
    kc: usize,
    load_c_before: bool,
    scale_ptr: *const f32,
    bias_ptr: *const f32,
    add_c_after: bool,
) {
    // SAFETY: caller guarantees valid bounds for 1 row of A (`kc`), B (`kc` x 16), C (16),
    // and 16 floats at any non-null `scale_ptr`/`bias_ptr`.
    unsafe {
        let (mut c0, mut c1) = if load_c_before {
            (_mm256_loadu_ps(c_ptr), _mm256_loadu_ps(c_ptr.add(8)))
        } else {
            (_mm256_setzero_ps(), _mm256_setzero_ps())
        };
        let mut j = 0;
        while j + 4 <= kc {
            let bp0 = b_ptr.add(j * b_stride);
            let v0 = _mm256_broadcast_ss(&*a_ptr.add(j));
            c0 = _mm256_fmadd_ps(v0, _mm256_loadu_ps(bp0), c0);
            c1 = _mm256_fmadd_ps(v0, _mm256_loadu_ps(bp0.add(8)), c1);

            let bp1 = b_ptr.add((j + 1) * b_stride);
            let v1 = _mm256_broadcast_ss(&*a_ptr.add(j + 1));
            c0 = _mm256_fmadd_ps(v1, _mm256_loadu_ps(bp1), c0);
            c1 = _mm256_fmadd_ps(v1, _mm256_loadu_ps(bp1.add(8)), c1);

            let bp2 = b_ptr.add((j + 2) * b_stride);
            let v2 = _mm256_broadcast_ss(&*a_ptr.add(j + 2));
            c0 = _mm256_fmadd_ps(v2, _mm256_loadu_ps(bp2), c0);
            c1 = _mm256_fmadd_ps(v2, _mm256_loadu_ps(bp2.add(8)), c1);

            let bp3 = b_ptr.add((j + 3) * b_stride);
            let v3 = _mm256_broadcast_ss(&*a_ptr.add(j + 3));
            c0 = _mm256_fmadd_ps(v3, _mm256_loadu_ps(bp3), c0);
            c1 = _mm256_fmadd_ps(v3, _mm256_loadu_ps(bp3.add(8)), c1);

            j += 4;
        }
        while j < kc {
            let bp = b_ptr.add(j * b_stride);
            let v = _mm256_broadcast_ss(&*a_ptr.add(j));
            c0 = _mm256_fmadd_ps(v, _mm256_loadu_ps(bp), c0);
            c1 = _mm256_fmadd_ps(v, _mm256_loadu_ps(bp.add(8)), c1);
            j += 1;
        }
        if !scale_ptr.is_null() {
            let s0 = _mm256_loadu_ps(scale_ptr);
            let s1 = _mm256_loadu_ps(scale_ptr.add(8));
            if !bias_ptr.is_null() {
                let b0 = _mm256_loadu_ps(bias_ptr);
                let b1 = _mm256_loadu_ps(bias_ptr.add(8));
                c0 = _mm256_fmadd_ps(c0, s0, b0);
                c1 = _mm256_fmadd_ps(c1, s1, b1);
            } else {
                c0 = _mm256_mul_ps(c0, s0);
                c1 = _mm256_mul_ps(c1, s1);
            }
        } else if !bias_ptr.is_null() {
            c0 = _mm256_add_ps(c0, _mm256_loadu_ps(bias_ptr));
            c1 = _mm256_add_ps(c1, _mm256_loadu_ps(bias_ptr.add(8)));
        }
        if add_c_after {
            c0 = _mm256_add_ps(c0, _mm256_loadu_ps(c_ptr));
            c1 = _mm256_add_ps(c1, _mm256_loadu_ps(c_ptr.add(8)));
        }
        _mm256_storeu_ps(c_ptr, c0);
        _mm256_storeu_ps(c_ptr.add(8), c1);
    }
}

struct SdpaScratch {
    q: Vec<f32>,
    k_packed: Vec<f32>,
    v: Vec<f32>,
}

impl SdpaScratch {
    fn new(seq_len: usize) -> Self {
        let k_tiles = seq_len.div_ceil(16);
        Self {
            q: vec![0.0; seq_len * HEAD_DIM],
            k_packed: vec![0.0; k_tiles * HEAD_DIM * 16],
            v: vec![0.0; seq_len * HEAD_DIM],
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn sdpa_head(
    qkv_b: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    dim: usize,
    heads: usize,
    h: usize,
    rope_cos: &[f32],
    rope_sin: &[f32],
    scratch: &mut SdpaScratch,
    out: &mut [f32],
    use_avx2: Option<Avx2Fma>,
) {
    assert!(out.len() >= seq_len * HEAD_DIM);
    // SAFETY: `out` is exclusively borrowed for `seq_len * HEAD_DIM` contiguous floats.
    unsafe {
        sdpa_head_scatter(
            qkv_b,
            gate_b,
            seq_len,
            dim,
            heads,
            h,
            rope_cos,
            rope_sin,
            scratch,
            out.as_mut_ptr(),
            HEAD_DIM,
            use_avx2,
        );
    }
}

/// Extracts one head with interleaved RoPE and runs FlashAttention-2 online SDPA + head gating,
/// scattering `[seq_len, 32]` directly to `out_ptr[qi * out_stride .. + 32]`.
#[allow(clippy::too_many_arguments)]
unsafe fn sdpa_head_scatter(
    qkv_b: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    dim: usize,
    heads: usize,
    h: usize,
    rope_cos: &[f32],
    rope_sin: &[f32],
    scratch: &mut SdpaScratch,
    out_ptr: *mut f32,
    out_stride: usize,
    use_avx2: Option<Avx2Fma>,
) {
    if seq_len == 0 {
        return;
    }
    let k_tiles = seq_len.div_ceil(16);
    assert!(
        (h + 1) * HEAD_DIM <= dim
            && qkv_b.len() >= seq_len * 3 * dim
            && gate_b.len() >= seq_len * heads
            && rope_cos.len() >= seq_len * HEAD_DIM
            && rope_sin.len() >= seq_len * HEAD_DIM
            && scratch.q.len() >= seq_len * HEAD_DIM
            && scratch.k_packed.len() >= k_tiles * HEAD_DIM * 16
            && scratch.v.len() >= seq_len * HEAD_DIM
    );

    #[cfg(target_arch = "x86_64")]
    if use_avx2.is_some() {
        // SAFETY: `Avx2Fma` proves AVX2+FMA at runtime, slice bounds are asserted above,
        // and caller guarantees exclusive writes to `out_ptr[qi * out_stride .. + HEAD_DIM]`.
        unsafe {
            sdpa_prep_qkv_avx2(
                qkv_b,
                seq_len,
                dim,
                h,
                rope_cos,
                rope_sin,
                &mut scratch.q,
                &mut scratch.k_packed,
                &mut scratch.v,
            );
            sdpa_core_avx2(
                &scratch.q,
                &scratch.k_packed,
                &scratch.v,
                gate_b,
                seq_len,
                heads,
                h,
                out_ptr,
                out_stride,
            );
        }
        return;
    }
    let _ = use_avx2;

    let scale = 1.0 / (HEAD_DIM as f32).sqrt();
    // Zero the final K tile in case `seq_len` isn't a multiple of 16.
    let last_tile = (k_tiles - 1) * HEAD_DIM * 16;
    scratch.k_packed[last_tile..last_tile + HEAD_DIM * 16].fill(0.0);

    for p in 0..seq_len {
        let base = p * 3 * dim;
        let q_src = &qkv_b[base + h * HEAD_DIM..base + (h + 1) * HEAD_DIM];
        let k_src = &qkv_b[base + dim + h * HEAD_DIM..base + dim + (h + 1) * HEAD_DIM];
        let v_src = &qkv_b[base + 2 * dim + h * HEAD_DIM..base + 2 * dim + (h + 1) * HEAD_DIM];
        let cos = &rope_cos[p * HEAD_DIM..(p + 1) * HEAD_DIM];
        let sin = &rope_sin[p * HEAD_DIM..(p + 1) * HEAD_DIM];

        let q_dst = &mut scratch.q[p * HEAD_DIM..(p + 1) * HEAD_DIM];
        let kp_base = (p / 16) * HEAD_DIM * 16 + (p % 16);

        // Interleaved RoPE pairs `(2i, 2i+1)` -> `(x0*c - x1*s, x1*c + x0*s)`.
        for i in 0..(HEAD_DIM / 2) {
            let d0 = 2 * i;
            let d1 = d0 + 1;
            let c = cos[d0];
            let s = sin[d0];

            let q0 = q_src[d0];
            let q1 = q_src[d1];
            q_dst[d0] = q0 * c - q1 * s;
            q_dst[d1] = q1 * c + q0 * s;

            let k0 = k_src[d0];
            let k1 = k_src[d1];
            scratch.k_packed[kp_base + d0 * 16] = (k0 * c - k1 * s) * scale;
            scratch.k_packed[kp_base + d1 * 16] = (k1 * c + k0 * s) * scale;
        }
        scratch.v[p * HEAD_DIM..(p + 1) * HEAD_DIM].copy_from_slice(v_src);
    }

    // SAFETY: slice bounds are asserted above and caller owns `out_ptr[qi * out_stride .. + 32]`.
    unsafe {
        sdpa_core_scalar(
            &scratch.q,
            &scratch.k_packed,
            &scratch.v,
            gate_b,
            seq_len,
            heads,
            h,
            out_ptr,
            out_stride,
        );
    }
}

/// Applies interleaved RoPE via 3-instruction `_mm256_fmaddsub_ps`, pre-scales `K` by
/// `LOG2_E / sqrt(32)` for FlashAttention-2 base-2 softmax, and packs `K` into 16-key panels.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[inline]
#[allow(clippy::too_many_arguments)]
unsafe fn sdpa_prep_qkv_avx2(
    qkv_b: &[f32],
    seq_len: usize,
    dim: usize,
    h: usize,
    rope_cos: &[f32],
    rope_sin: &[f32],
    q_out: &mut [f32],
    k_packed: &mut [f32],
    v_out: &mut [f32],
) {
    let k_scale = std::f32::consts::LOG2_E / (HEAD_DIM as f32).sqrt();
    let k_tiles = seq_len.div_ceil(16);
    let last_tile = (k_tiles - 1) * HEAD_DIM * 16;
    k_packed[last_tile..last_tile + HEAD_DIM * 16].fill(0.0);

    // SAFETY: caller verified AVX2+FMA and all slice lengths for `seq_len`, `dim`, and `h`.
    unsafe {
        let scale_v = _mm256_set1_ps(k_scale);
        let mut k_tmp = MaybeUninit::<[f32; HEAD_DIM]>::uninit();
        let kt_ptr = k_tmp.as_mut_ptr().cast::<f32>();
        let qkv_ptr = qkv_b.as_ptr();
        let cos_ptr = rope_cos.as_ptr();
        let sin_ptr = rope_sin.as_ptr();
        let q_ptr = q_out.as_mut_ptr();
        let v_ptr = v_out.as_mut_ptr();
        let kp_ptr_base = k_packed.as_mut_ptr();

        macro_rules! rope_chunk {
            ($q_src:expr, $k_src:expr, $v_src:expr, $cos_p:expr, $sin_p:expr, $q_dst:expr, $v_dst:expr, $d:expr) => {{
                let c = _mm256_moveldup_ps(_mm256_loadu_ps($cos_p.add($d)));
                let s = _mm256_moveldup_ps(_mm256_loadu_ps($sin_p.add($d)));

                let qv = _mm256_loadu_ps($q_src.add($d));
                let q_rot =
                    _mm256_fmaddsub_ps(qv, c, _mm256_mul_ps(_mm256_permute_ps::<0xB1>(qv), s));
                _mm256_storeu_ps($q_dst.add($d), q_rot);

                let kv = _mm256_loadu_ps($k_src.add($d));
                let k_rot = _mm256_mul_ps(
                    _mm256_fmaddsub_ps(kv, c, _mm256_mul_ps(_mm256_permute_ps::<0xB1>(kv), s)),
                    scale_v,
                );
                _mm256_storeu_ps(kt_ptr.add($d), k_rot);

                _mm256_storeu_ps($v_dst.add($d), _mm256_loadu_ps($v_src.add($d)));
            }};
        }

        for p in 0..seq_len {
            let base = p * 3 * dim;
            let q_src = qkv_ptr.add(base + h * HEAD_DIM);
            let k_src = qkv_ptr.add(base + dim + h * HEAD_DIM);
            let v_src = qkv_ptr.add(base + 2 * dim + h * HEAD_DIM);
            let cos_p = cos_ptr.add(p * HEAD_DIM);
            let sin_p = sin_ptr.add(p * HEAD_DIM);
            let q_dst = q_ptr.add(p * HEAD_DIM);
            let v_dst = v_ptr.add(p * HEAD_DIM);

            rope_chunk!(q_src, k_src, v_src, cos_p, sin_p, q_dst, v_dst, 0);
            rope_chunk!(q_src, k_src, v_src, cos_p, sin_p, q_dst, v_dst, 8);
            rope_chunk!(q_src, k_src, v_src, cos_p, sin_p, q_dst, v_dst, 16);
            rope_chunk!(q_src, k_src, v_src, cos_p, sin_p, q_dst, v_dst, 24);

            let kp_ptr = kp_ptr_base.add((p / 16) * HEAD_DIM * 16 + (p % 16));
            for di in 0..HEAD_DIM {
                *kp_ptr.add(di * 16) = *kt_ptr.add(di);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn sdpa_core_scalar(
    q: &[f32],
    k_packed: &[f32],
    v: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    heads: usize,
    h: usize,
    out_ptr: *mut f32,
    out_stride: usize,
) {
    let mut scores = [0.0f32; SDPA_BK];
    for qi in 0..seq_len {
        let qr = &q[qi * HEAD_DIM..(qi + 1) * HEAD_DIM];
        let mut m = f32::NEG_INFINITY;
        let mut l = 0.0f32;
        let mut acc = [0.0f32; HEAD_DIM];

        for k0 in (0..seq_len).step_by(SDPA_BK) {
            let bk = (seq_len - k0).min(SDPA_BK);
            let mut blk_max = f32::NEG_INFINITY;
            for (j, slot) in scores.iter_mut().enumerate().take(bk) {
                let kp_idx = k0 + j;
                let kt = kp_idx / 16;
                let lane = kp_idx % 16;
                let base = kt * HEAD_DIM * 16 + lane;
                let mut dot = 0.0f32;
                for d in 0..HEAD_DIM {
                    dot += qr[d] * k_packed[base + d * 16];
                }
                *slot = dot;
                if dot > blk_max {
                    blk_max = dot;
                }
            }

            let m_new = m.max(blk_max);
            let alpha = if m.is_finite() {
                (m - m_new).exp()
            } else {
                0.0
            };
            for a in &mut acc {
                *a *= alpha;
            }
            l *= alpha;

            for j in 0..bk {
                let p = (scores[j] - m_new).exp();
                l += p;
                let vr = &v[(k0 + j) * HEAD_DIM..(k0 + j + 1) * HEAD_DIM];
                for d in 0..HEAD_DIM {
                    acc[d] += p * vr[d];
                }
            }
            m = m_new;
        }

        let mult = gate_b[qi * heads + h] / l;
        // SAFETY: caller grants exclusive write access to `out_ptr[qi * out_stride .. + HEAD_DIM]`.
        unsafe {
            let dst = out_ptr.add(qi * out_stride);
            for (d, &val) in acc.iter().enumerate() {
                *dst.add(d) = val * mult;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hmax_f32x8_avx2(v: __m256) -> f32 {
    let hi = _mm256_extractf128_ps::<1>(v);
    let lo = _mm256_castps256_ps128(v);
    let m128 = _mm_max_ps(lo, hi);
    let m64 = _mm_max_ps(m128, _mm_movehl_ps(m128, m128));
    let m32 = _mm_max_ss(m64, _mm_shuffle_ps::<0x55>(m64, m64));
    _mm_cvtss_f32(m32)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn row_max_avx2(rp: *const f32, bk: usize) -> f32 {
    // SAFETY: caller ensures `rp` is valid for `bk` floats (`bk >= 1`).
    unsafe {
        if bk == SDPA_BK {
            let m0 = _mm256_max_ps(_mm256_loadu_ps(rp), _mm256_loadu_ps(rp.add(8)));
            let m1 = _mm256_max_ps(_mm256_loadu_ps(rp.add(16)), _mm256_loadu_ps(rp.add(24)));
            let m2 = _mm256_max_ps(_mm256_loadu_ps(rp.add(32)), _mm256_loadu_ps(rp.add(40)));
            let m3 = _mm256_max_ps(_mm256_loadu_ps(rp.add(48)), _mm256_loadu_ps(rp.add(56)));
            let m01 = _mm256_max_ps(m0, m1);
            let m23 = _mm256_max_ps(m2, m3);
            return hmax_f32x8_avx2(_mm256_max_ps(m01, m23));
        }
        let mut blk_max = f32::NEG_INFINITY;
        let mut j = 0;
        if bk >= 8 {
            let mut mv = _mm256_loadu_ps(rp);
            j = 8;
            while j + 8 <= bk {
                mv = _mm256_max_ps(mv, _mm256_loadu_ps(rp.add(j)));
                j += 8;
            }
            blk_max = hmax_f32x8_avx2(mv);
        }
        while j < bk {
            let s = *rp.add(j);
            if s > blk_max {
                blk_max = s;
            }
            j += 1;
        }
        blk_max
    }
}

#[cfg(target_arch = "x86_64")]
#[repr(C, align(64))]
struct AlignedSdpaScores([[f32; SDPA_BK]; 6]);

#[cfg(target_arch = "x86_64")]
#[repr(C, align(64))]
struct AlignedSdpaAcc([[f32; HEAD_DIM]; SDPA_BQ]);

/// FlashAttention-2 base-2 softmax SDPA, tiled to stay in L1 with `HEAD_DIM = 32` inlined.
/// A row skips key blocks trailing its running max by over 26 bits, dropping weights below 2^-26.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn sdpa_core_avx2(
    q: &[f32],
    k_packed: &[f32],
    v: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    heads: usize,
    h: usize,
    out_ptr: *mut f32,
    out_stride: usize,
) {
    // `-18.0` nats in base-2 (`-18 * log2(e) ≈ -26.0` bits): `2^-26 < 1.5e-8`.
    const SKIP_BITS: f32 = -26.0;

    let mut scores_buf = MaybeUninit::<AlignedSdpaScores>::uninit();
    let mut acc_buf = MaybeUninit::<AlignedSdpaAcc>::uninit();
    let mut m_buf = [MaybeUninit::<f32>::uninit(); SDPA_BQ];
    let mut l_buf = [MaybeUninit::<f32>::uninit(); SDPA_BQ];

    // SAFETY: caller verified AVX2+FMA, `seq_len >= 1`, slice lengths for `q`, `k_packed`, `v`,
    // `gate_b`, and exclusive writes to `out_ptr[qi * out_stride .. + HEAD_DIM]`.
    // `scores_buf` and `acc_buf` are 64-byte-aligned; `k0 == 0` runs first and initialises all
    // `m_buf[..bq]`, `l_buf[..bq]`, and `acc_buf[..bq]` before any subsequent read.
    unsafe {
        let scores_ptr = scores_buf.as_mut_ptr().cast::<f32>();
        let acc_ptr = acc_buf.as_mut_ptr().cast::<f32>();
        let m_ptr = m_buf.as_mut_ptr().cast::<f32>();
        let l_ptr = l_buf.as_mut_ptr().cast::<f32>();

        let q_base = q.as_ptr();
        let kp_base = k_packed.as_ptr();
        let v_base = v.as_ptr();

        for q_blk in (0..seq_len).step_by(SDPA_BQ) {
            let bq = (seq_len - q_blk).min(SDPA_BQ);

            for k0 in (0..seq_len).step_by(SDPA_BK) {
                let is_first_k = k0 == 0;
                let bk = (seq_len - k0).min(SDPA_BK);
                let panels = bk.div_ceil(16);
                let v_ptr = v_base.add(k0 * HEAD_DIM);

                for rq in (0..bq).step_by(6) {
                    let mr = (bq - rq).min(6);
                    let q0 = q_blk + rq;

                    // 1. Q[mr, 32] @ K_packed[bk, 32]^T -> scores[mr, bk] (fixed HEAD_DIM = 32).
                    if mr == 6 {
                        let a0 = q_base.add(q0 * HEAD_DIM);
                        let a1 = a0.add(HEAD_DIM);
                        let a2 = a1.add(HEAD_DIM);
                        let a3 = a2.add(HEAD_DIM);
                        let a4 = a3.add(HEAD_DIM);
                        let a5 = a4.add(HEAD_DIM);
                        for p in 0..panels {
                            let mut bp = kp_base.add((k0 / 16 + p) * HEAD_DIM * 16);
                            let z = _mm256_setzero_ps();
                            let (mut c00, mut c01, mut c10, mut c11, mut c20, mut c21) =
                                (z, z, z, z, z, z);
                            let (mut c30, mut c31, mut c40, mut c41, mut c50, mut c51) =
                                (z, z, z, z, z, z);
                            let mut d = 0usize;
                            while d < HEAD_DIM {
                                gemm_6x16_k_step!(
                                    bp,
                                    0,
                                    d,
                                    a0,
                                    a1,
                                    a2,
                                    a3,
                                    a4,
                                    a5,
                                    c00,
                                    c01,
                                    c10,
                                    c11,
                                    c20,
                                    c21,
                                    c30,
                                    c31,
                                    c40,
                                    c41,
                                    c50,
                                    c51,
                                    _mm256_loadu_ps
                                );
                                gemm_6x16_k_step!(
                                    bp,
                                    16,
                                    d + 1,
                                    a0,
                                    a1,
                                    a2,
                                    a3,
                                    a4,
                                    a5,
                                    c00,
                                    c01,
                                    c10,
                                    c11,
                                    c20,
                                    c21,
                                    c30,
                                    c31,
                                    c40,
                                    c41,
                                    c50,
                                    c51,
                                    _mm256_loadu_ps
                                );
                                gemm_6x16_k_step!(
                                    bp,
                                    32,
                                    d + 2,
                                    a0,
                                    a1,
                                    a2,
                                    a3,
                                    a4,
                                    a5,
                                    c00,
                                    c01,
                                    c10,
                                    c11,
                                    c20,
                                    c21,
                                    c30,
                                    c31,
                                    c40,
                                    c41,
                                    c50,
                                    c51,
                                    _mm256_loadu_ps
                                );
                                gemm_6x16_k_step!(
                                    bp,
                                    48,
                                    d + 3,
                                    a0,
                                    a1,
                                    a2,
                                    a3,
                                    a4,
                                    a5,
                                    c00,
                                    c01,
                                    c10,
                                    c11,
                                    c20,
                                    c21,
                                    c30,
                                    c31,
                                    c40,
                                    c41,
                                    c50,
                                    c51,
                                    _mm256_loadu_ps
                                );
                                bp = bp.add(64);
                                d += 4;
                            }
                            let sp = scores_ptr.add(p * 16);
                            _mm256_store_ps(sp, c00);
                            _mm256_store_ps(sp.add(8), c01);
                            _mm256_store_ps(sp.add(SDPA_BK), c10);
                            _mm256_store_ps(sp.add(SDPA_BK + 8), c11);
                            _mm256_store_ps(sp.add(SDPA_BK * 2), c20);
                            _mm256_store_ps(sp.add(SDPA_BK * 2 + 8), c21);
                            _mm256_store_ps(sp.add(SDPA_BK * 3), c30);
                            _mm256_store_ps(sp.add(SDPA_BK * 3 + 8), c31);
                            _mm256_store_ps(sp.add(SDPA_BK * 4), c40);
                            _mm256_store_ps(sp.add(SDPA_BK * 4 + 8), c41);
                            _mm256_store_ps(sp.add(SDPA_BK * 5), c50);
                            _mm256_store_ps(sp.add(SDPA_BK * 5 + 8), c51);
                        }
                    } else {
                        for r in 0..mr {
                            let ar = q_base.add((q0 + r) * HEAD_DIM);
                            for p in 0..panels {
                                let mut bp = kp_base.add((k0 / 16 + p) * HEAD_DIM * 16);
                                let mut c0 = _mm256_setzero_ps();
                                let mut c1 = _mm256_setzero_ps();
                                let mut d = 0usize;
                                while d < HEAD_DIM {
                                    let v0 = _mm256_broadcast_ss(&*ar.add(d));
                                    c0 = _mm256_fmadd_ps(v0, _mm256_loadu_ps(bp), c0);
                                    c1 = _mm256_fmadd_ps(v0, _mm256_loadu_ps(bp.add(8)), c1);

                                    let v1 = _mm256_broadcast_ss(&*ar.add(d + 1));
                                    c0 = _mm256_fmadd_ps(v1, _mm256_loadu_ps(bp.add(16)), c0);
                                    c1 = _mm256_fmadd_ps(v1, _mm256_loadu_ps(bp.add(24)), c1);

                                    let v2 = _mm256_broadcast_ss(&*ar.add(d + 2));
                                    c0 = _mm256_fmadd_ps(v2, _mm256_loadu_ps(bp.add(32)), c0);
                                    c1 = _mm256_fmadd_ps(v2, _mm256_loadu_ps(bp.add(40)), c1);

                                    let v3 = _mm256_broadcast_ss(&*ar.add(d + 3));
                                    c0 = _mm256_fmadd_ps(v3, _mm256_loadu_ps(bp.add(48)), c0);
                                    c1 = _mm256_fmadd_ps(v3, _mm256_loadu_ps(bp.add(56)), c1);

                                    bp = bp.add(64);
                                    d += 4;
                                }
                                let sp = scores_ptr.add(r * SDPA_BK + p * 16);
                                _mm256_store_ps(sp, c0);
                                _mm256_store_ps(sp.add(8), c1);
                            }
                        }
                    }

                    // 2. Vectorised `blk_max`, conditional rescale, lossless zero-block skip,
                    // and 4x-interleaved inlined base-2 softmax.
                    let mut active_mask = 0u8;
                    for r in 0..mr {
                        let idx = rq + r;
                        let rp = scores_ptr.add(r * SDPA_BK);
                        let blk_max = if bk == SDPA_BK {
                            let m0 = _mm256_max_ps(_mm256_load_ps(rp), _mm256_load_ps(rp.add(8)));
                            let m1 = _mm256_max_ps(
                                _mm256_load_ps(rp.add(16)),
                                _mm256_load_ps(rp.add(24)),
                            );
                            let m2 = _mm256_max_ps(
                                _mm256_load_ps(rp.add(32)),
                                _mm256_load_ps(rp.add(40)),
                            );
                            let m3 = _mm256_max_ps(
                                _mm256_load_ps(rp.add(48)),
                                _mm256_load_ps(rp.add(56)),
                            );
                            let v = _mm256_max_ps(_mm256_max_ps(m0, m1), _mm256_max_ps(m2, m3));
                            let m128 = _mm_max_ps(
                                _mm256_castps256_ps128(v),
                                _mm256_extractf128_ps::<1>(v),
                            );
                            let m64 = _mm_max_ps(m128, _mm_movehl_ps(m128, m128));
                            _mm_cvtss_f32(_mm_max_ss(m64, _mm_shuffle_ps::<0x55>(m64, m64)))
                        } else {
                            row_max_avx2(rp, bk)
                        };

                        if is_first_k {
                            *m_ptr.add(idx) = blk_max;
                            active_mask |= 1 << r;
                        } else {
                            let prev_m = *m_ptr.add(idx);
                            if blk_max - prev_m < SKIP_BITS {
                                continue;
                            }
                            active_mask |= 1 << r;
                            if blk_max > prev_m {
                                let alpha = (prev_m - blk_max).exp2();
                                let av = _mm256_set1_ps(alpha);
                                let ap = acc_ptr.add(idx * HEAD_DIM);
                                _mm256_store_ps(ap, _mm256_mul_ps(_mm256_load_ps(ap), av));
                                _mm256_store_ps(
                                    ap.add(8),
                                    _mm256_mul_ps(_mm256_load_ps(ap.add(8)), av),
                                );
                                _mm256_store_ps(
                                    ap.add(16),
                                    _mm256_mul_ps(_mm256_load_ps(ap.add(16)), av),
                                );
                                _mm256_store_ps(
                                    ap.add(24),
                                    _mm256_mul_ps(_mm256_load_ps(ap.add(24)), av),
                                );
                                *l_ptr.add(idx) *= alpha;
                                *m_ptr.add(idx) = blk_max;
                            }
                        }

                        let m_cur = *m_ptr.add(idx);
                        let mv = _mm256_set1_ps(m_cur);
                        let mut sum_v0 = _mm256_setzero_ps();
                        let mut sum_v1 = _mm256_setzero_ps();
                        let mut j = 0usize;
                        while j + 32 <= bk {
                            let neg127 = _mm256_set1_ps(-127.0);
                            let xc0 =
                                _mm256_max_ps(_mm256_sub_ps(_mm256_load_ps(rp.add(j)), mv), neg127);
                            let xc1 = _mm256_max_ps(
                                _mm256_sub_ps(_mm256_load_ps(rp.add(j + 8)), mv),
                                neg127,
                            );
                            let xc2 = _mm256_max_ps(
                                _mm256_sub_ps(_mm256_load_ps(rp.add(j + 16)), mv),
                                neg127,
                            );
                            let xc3 = _mm256_max_ps(
                                _mm256_sub_ps(_mm256_load_ps(rp.add(j + 24)), mv),
                                neg127,
                            );

                            let fx0 = _mm256_round_ps::<
                                { _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC },
                            >(xc0);
                            let fx1 = _mm256_round_ps::<
                                { _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC },
                            >(xc1);
                            let fx2 = _mm256_round_ps::<
                                { _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC },
                            >(xc2);
                            let fx3 = _mm256_round_ps::<
                                { _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC },
                            >(xc3);

                            let r0 = _mm256_sub_ps(xc0, fx0);
                            let r1 = _mm256_sub_ps(xc1, fx1);
                            let r2 = _mm256_sub_ps(xc2, fx2);
                            let r3 = _mm256_sub_ps(xc3, fx3);

                            let i127 = _mm256_set1_epi32(127);
                            let pow0 = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(
                                _mm256_add_epi32(_mm256_cvtps_epi32(fx0), i127),
                            ));
                            let pow1 = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(
                                _mm256_add_epi32(_mm256_cvtps_epi32(fx1), i127),
                            ));
                            let pow2 = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(
                                _mm256_add_epi32(_mm256_cvtps_epi32(fx2), i127),
                            ));
                            let pow3 = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(
                                _mm256_add_epi32(_mm256_cvtps_epi32(fx3), i127),
                            ));

                            let c5 = _mm256_set1_ps(1.340_03e-3);
                            let c4 = _mm256_set1_ps(9.675_892e-3);
                            let p0 = _mm256_fmadd_ps(c5, r0, c4);
                            let p1 = _mm256_fmadd_ps(c5, r1, c4);
                            let p2 = _mm256_fmadd_ps(c5, r2, c4);
                            let p3 = _mm256_fmadd_ps(c5, r3, c4);

                            let c3 = _mm256_set1_ps(5.550_327_4e-2);
                            let p0 = _mm256_fmadd_ps(p0, r0, c3);
                            let p1 = _mm256_fmadd_ps(p1, r1, c3);
                            let p2 = _mm256_fmadd_ps(p2, r2, c3);
                            let p3 = _mm256_fmadd_ps(p3, r3, c3);

                            let c2 = _mm256_set1_ps(2.402_210_9e-1);
                            let p0 = _mm256_fmadd_ps(p0, r0, c2);
                            let p1 = _mm256_fmadd_ps(p1, r1, c2);
                            let p2 = _mm256_fmadd_ps(p2, r2, c2);
                            let p3 = _mm256_fmadd_ps(p3, r3, c2);

                            let c1 = _mm256_set1_ps(6.931_472e-1);
                            let p0 = _mm256_fmadd_ps(p0, r0, c1);
                            let p1 = _mm256_fmadd_ps(p1, r1, c1);
                            let p2 = _mm256_fmadd_ps(p2, r2, c1);
                            let p3 = _mm256_fmadd_ps(p3, r3, c1);

                            let one = _mm256_set1_ps(1.0);
                            let p0 = _mm256_fmadd_ps(p0, r0, one);
                            let p1 = _mm256_fmadd_ps(p1, r1, one);
                            let p2 = _mm256_fmadd_ps(p2, r2, one);
                            let p3 = _mm256_fmadd_ps(p3, r3, one);

                            let e0 = _mm256_mul_ps(p0, pow0);
                            let e1 = _mm256_mul_ps(p1, pow1);
                            let e2 = _mm256_mul_ps(p2, pow2);
                            let e3 = _mm256_mul_ps(p3, pow3);

                            _mm256_store_ps(rp.add(j), e0);
                            _mm256_store_ps(rp.add(j + 8), e1);
                            _mm256_store_ps(rp.add(j + 16), e2);
                            _mm256_store_ps(rp.add(j + 24), e3);
                            sum_v0 = _mm256_add_ps(sum_v0, _mm256_add_ps(e0, e1));
                            sum_v1 = _mm256_add_ps(sum_v1, _mm256_add_ps(e2, e3));
                            j += 32;
                        }
                        while j + 8 <= bk {
                            let e =
                                exp2_neg_f32x8_avx2(_mm256_sub_ps(_mm256_load_ps(rp.add(j)), mv));
                            _mm256_store_ps(rp.add(j), e);
                            sum_v0 = _mm256_add_ps(sum_v0, e);
                            j += 8;
                        }
                        let sv = _mm256_add_ps(sum_v0, sum_v1);
                        let s4 =
                            _mm_add_ps(_mm256_castps256_ps128(sv), _mm256_extractf128_ps::<1>(sv));
                        let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
                        let mut sum_p = _mm_cvtss_f32(_mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2)));
                        while j < bk {
                            let e = (*rp.add(j) - m_cur).exp2();
                            *rp.add(j) = e;
                            sum_p += e;
                            j += 1;
                        }
                        if is_first_k {
                            *l_ptr.add(idx) = sum_p;
                        } else {
                            *l_ptr.add(idx) += sum_p;
                        }
                    }

                    if active_mask == 0 {
                        continue;
                    }

                    // 3. acc[rq..rq+mr, 32] += P[mr, bk] @ V[k0..k0+bk, 32] (inlined 3x32 & 1x32).
                    for r0 in (0..mr).step_by(3) {
                        let group_rows = (mr - r0).min(3);
                        let group_mask = (active_mask >> r0) & 0b111;
                        if group_mask == 0 {
                            continue;
                        }
                        if group_rows == 3 && group_mask == 0b111 {
                            let a0 = acc_ptr.add((rq + r0) * HEAD_DIM);
                            let a1 = a0.add(HEAD_DIM);
                            let a2 = a1.add(HEAD_DIM);
                            let (mut c00, mut c01, mut c02, mut c03);
                            let (mut c10, mut c11, mut c12, mut c13);
                            let (mut c20, mut c21, mut c22, mut c23);
                            if is_first_k {
                                let z = _mm256_setzero_ps();
                                c00 = z;
                                c01 = z;
                                c02 = z;
                                c03 = z;
                                c10 = z;
                                c11 = z;
                                c12 = z;
                                c13 = z;
                                c20 = z;
                                c21 = z;
                                c22 = z;
                                c23 = z;
                            } else {
                                c00 = _mm256_load_ps(a0);
                                c01 = _mm256_load_ps(a0.add(8));
                                c02 = _mm256_load_ps(a0.add(16));
                                c03 = _mm256_load_ps(a0.add(24));
                                c10 = _mm256_load_ps(a1);
                                c11 = _mm256_load_ps(a1.add(8));
                                c12 = _mm256_load_ps(a1.add(16));
                                c13 = _mm256_load_ps(a1.add(24));
                                c20 = _mm256_load_ps(a2);
                                c21 = _mm256_load_ps(a2.add(8));
                                c22 = _mm256_load_ps(a2.add(16));
                                c23 = _mm256_load_ps(a2.add(24));
                            }
                            let s0 = scores_ptr.add(r0 * SDPA_BK);
                            let s1 = s0.add(SDPA_BK);
                            let s2 = s1.add(SDPA_BK);

                            macro_rules! pv3_step {
                                ($j:expr) => {{
                                    let vp = v_ptr.add(($j) * HEAD_DIM);
                                    let p0 = _mm256_broadcast_ss(&*s0.add($j));
                                    let p1 = _mm256_broadcast_ss(&*s1.add($j));
                                    let p2 = _mm256_broadcast_ss(&*s2.add($j));

                                    let v0 = _mm256_loadu_ps(vp);
                                    c00 = _mm256_fmadd_ps(p0, v0, c00);
                                    c10 = _mm256_fmadd_ps(p1, v0, c10);
                                    c20 = _mm256_fmadd_ps(p2, v0, c20);

                                    let v1 = _mm256_loadu_ps(vp.add(8));
                                    c01 = _mm256_fmadd_ps(p0, v1, c01);
                                    c11 = _mm256_fmadd_ps(p1, v1, c11);
                                    c21 = _mm256_fmadd_ps(p2, v1, c21);

                                    let v2 = _mm256_loadu_ps(vp.add(16));
                                    c02 = _mm256_fmadd_ps(p0, v2, c02);
                                    c12 = _mm256_fmadd_ps(p1, v2, c12);
                                    c22 = _mm256_fmadd_ps(p2, v2, c22);

                                    let v3 = _mm256_loadu_ps(vp.add(24));
                                    c03 = _mm256_fmadd_ps(p0, v3, c03);
                                    c13 = _mm256_fmadd_ps(p1, v3, c13);
                                    c23 = _mm256_fmadd_ps(p2, v3, c23);
                                }};
                            }

                            let mut j = 0usize;
                            while j + 2 <= bk {
                                pv3_step!(j);
                                pv3_step!(j + 1);
                                j += 2;
                            }
                            while j < bk {
                                pv3_step!(j);
                                j += 1;
                            }

                            _mm256_store_ps(a0, c00);
                            _mm256_store_ps(a0.add(8), c01);
                            _mm256_store_ps(a0.add(16), c02);
                            _mm256_store_ps(a0.add(24), c03);
                            _mm256_store_ps(a1, c10);
                            _mm256_store_ps(a1.add(8), c11);
                            _mm256_store_ps(a1.add(16), c12);
                            _mm256_store_ps(a1.add(24), c13);
                            _mm256_store_ps(a2, c20);
                            _mm256_store_ps(a2.add(8), c21);
                            _mm256_store_ps(a2.add(16), c22);
                            _mm256_store_ps(a2.add(24), c23);
                        } else {
                            for dr in 0..group_rows {
                                if (group_mask & (1 << dr)) != 0 {
                                    let r = r0 + dr;
                                    let ap = acc_ptr.add((rq + r) * HEAD_DIM);
                                    let (mut c0, mut c1, mut c2, mut c3) = if is_first_k {
                                        let z = _mm256_setzero_ps();
                                        (z, z, z, z)
                                    } else {
                                        (
                                            _mm256_load_ps(ap),
                                            _mm256_load_ps(ap.add(8)),
                                            _mm256_load_ps(ap.add(16)),
                                            _mm256_load_ps(ap.add(24)),
                                        )
                                    };
                                    let sp = scores_ptr.add(r * SDPA_BK);
                                    let mut j = 0usize;
                                    while j + 2 <= bk {
                                        let vp0 = v_ptr.add(j * HEAD_DIM);
                                        let p0 = _mm256_broadcast_ss(&*sp.add(j));
                                        c0 = _mm256_fmadd_ps(p0, _mm256_loadu_ps(vp0), c0);
                                        c1 = _mm256_fmadd_ps(p0, _mm256_loadu_ps(vp0.add(8)), c1);
                                        c2 = _mm256_fmadd_ps(p0, _mm256_loadu_ps(vp0.add(16)), c2);
                                        c3 = _mm256_fmadd_ps(p0, _mm256_loadu_ps(vp0.add(24)), c3);

                                        let vp1 = vp0.add(HEAD_DIM);
                                        let p1 = _mm256_broadcast_ss(&*sp.add(j + 1));
                                        c0 = _mm256_fmadd_ps(p1, _mm256_loadu_ps(vp1), c0);
                                        c1 = _mm256_fmadd_ps(p1, _mm256_loadu_ps(vp1.add(8)), c1);
                                        c2 = _mm256_fmadd_ps(p1, _mm256_loadu_ps(vp1.add(16)), c2);
                                        c3 = _mm256_fmadd_ps(p1, _mm256_loadu_ps(vp1.add(24)), c3);

                                        j += 2;
                                    }
                                    while j < bk {
                                        let vp = v_ptr.add(j * HEAD_DIM);
                                        let p = _mm256_broadcast_ss(&*sp.add(j));
                                        c0 = _mm256_fmadd_ps(p, _mm256_loadu_ps(vp), c0);
                                        c1 = _mm256_fmadd_ps(p, _mm256_loadu_ps(vp.add(8)), c1);
                                        c2 = _mm256_fmadd_ps(p, _mm256_loadu_ps(vp.add(16)), c2);
                                        c3 = _mm256_fmadd_ps(p, _mm256_loadu_ps(vp.add(24)), c3);
                                        j += 1;
                                    }
                                    _mm256_store_ps(ap, c0);
                                    _mm256_store_ps(ap.add(8), c1);
                                    _mm256_store_ps(ap.add(16), c2);
                                    _mm256_store_ps(ap.add(24), c3);
                                }
                            }
                        }
                    }
                }
            }

            // 4. Normalise by `l_buf`, apply head sigmoid gate, and scatter directly to output.
            for rq in 0..bq {
                let qi = q_blk + rq;
                let mult = gate_b[qi * heads + h] / *l_ptr.add(rq);
                let mv = _mm256_set1_ps(mult);
                let sp = acc_ptr.add(rq * HEAD_DIM);
                let dp = out_ptr.add(qi * out_stride);
                _mm256_storeu_ps(dp, _mm256_mul_ps(_mm256_load_ps(sp), mv));
                _mm256_storeu_ps(dp.add(8), _mm256_mul_ps(_mm256_load_ps(sp.add(8)), mv));
                _mm256_storeu_ps(dp.add(16), _mm256_mul_ps(_mm256_load_ps(sp.add(16)), mv));
                _mm256_storeu_ps(dp.add(24), _mm256_mul_ps(_mm256_load_ps(sp.add(24)), mv));
            }
        }
    }
}

fn rms_norm_row(x: &[f32], gamma: &[f32], out: &mut [f32], use_avx2: Option<Avx2Fma>) {
    assert!(gamma.len() == x.len() && out.len() == x.len());
    #[cfg(target_arch = "x86_64")]
    if use_avx2.is_some() && x.len().is_multiple_of(8) {
        // SAFETY: an `Avx2Fma` token proves AVX2+FMA, lengths match and are a multiple of 8.
        unsafe { rms_norm_row_avx2(x, gamma, out) };
        return;
    }
    let _ = use_avx2;
    rms_norm_row_scalar(x, gamma, out);
}

fn rms_norm_row_scalar(x: &[f32], gamma: &[f32], out: &mut [f32]) {
    let dim = x.len();
    let mut sum_sq = 0.0f32;
    for &v in x {
        sum_sq += v * v;
    }
    let scale = if sum_sq > 0.0 {
        (dim as f32).sqrt() / sum_sq.sqrt().max(1e-12)
    } else {
        0.0
    };
    for i in 0..dim {
        out[i] = x[i] * scale * gamma[i];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn rms_norm_row_avx2(x: &[f32], gamma: &[f32], out: &mut [f32]) {
    let dim = x.len();
    // SAFETY: caller ensures `x`, `gamma`, `out` all have identical length divisible by 8.
    unsafe {
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let xp = x.as_ptr();
        let mut i = 0;
        while i + 32 <= dim {
            let v0 = _mm256_loadu_ps(xp.add(i));
            let v1 = _mm256_loadu_ps(xp.add(i + 8));
            let v2 = _mm256_loadu_ps(xp.add(i + 16));
            let v3 = _mm256_loadu_ps(xp.add(i + 24));
            acc0 = _mm256_fmadd_ps(v0, v0, acc0);
            acc1 = _mm256_fmadd_ps(v1, v1, acc1);
            acc2 = _mm256_fmadd_ps(v2, v2, acc2);
            acc3 = _mm256_fmadd_ps(v3, v3, acc3);
            i += 32;
        }
        while i < dim {
            let v = _mm256_loadu_ps(xp.add(i));
            acc0 = _mm256_fmadd_ps(v, v, acc0);
            i += 8;
        }
        let sum_sq = hsum_f32x8_avx2(_mm256_add_ps(
            _mm256_add_ps(acc0, acc1),
            _mm256_add_ps(acc2, acc3),
        ));
        let scale = if sum_sq >= 1e-24 {
            // `_mm_rsqrt_ss` + 1 Newton-Raphson refinement gives `< 2e-7` relative error.
            let mean_sq = _mm_set_ss(sum_sq / (dim as f32));
            let y0 = _mm_rsqrt_ss(mean_sq);
            let half_x = _mm_mul_ss(_mm_set_ss(0.5), mean_sq);
            let nr = _mm_fnmadd_ss(half_x, _mm_mul_ss(y0, y0), _mm_set_ss(1.5));
            _mm_cvtss_f32(_mm_mul_ss(y0, nr))
        } else if sum_sq > 0.0 {
            (dim as f32).sqrt() / 1e-12
        } else {
            0.0
        };

        let sv = _mm256_set1_ps(scale);
        let gp = gamma.as_ptr();
        let op = out.as_mut_ptr();
        let mut j = 0;
        while j + 32 <= dim {
            let o0 = _mm256_mul_ps(
                _mm256_mul_ps(_mm256_loadu_ps(xp.add(j)), sv),
                _mm256_loadu_ps(gp.add(j)),
            );
            let o1 = _mm256_mul_ps(
                _mm256_mul_ps(_mm256_loadu_ps(xp.add(j + 8)), sv),
                _mm256_loadu_ps(gp.add(j + 8)),
            );
            let o2 = _mm256_mul_ps(
                _mm256_mul_ps(_mm256_loadu_ps(xp.add(j + 16)), sv),
                _mm256_loadu_ps(gp.add(j + 16)),
            );
            let o3 = _mm256_mul_ps(
                _mm256_mul_ps(_mm256_loadu_ps(xp.add(j + 24)), sv),
                _mm256_loadu_ps(gp.add(j + 24)),
            );
            _mm256_storeu_ps(op.add(j), o0);
            _mm256_storeu_ps(op.add(j + 8), o1);
            _mm256_storeu_ps(op.add(j + 16), o2);
            _mm256_storeu_ps(op.add(j + 24), o3);
            j += 32;
        }
        while j < dim {
            let v = _mm256_loadu_ps(xp.add(j));
            let g = _mm256_loadu_ps(gp.add(j));
            _mm256_storeu_ps(op.add(j), _mm256_mul_ps(_mm256_mul_ps(v, sv), g));
            j += 8;
        }
    }
}

fn gelu_inplace(xs: &mut [f32], use_avx2: Option<Avx2Fma>) {
    #[cfg(target_arch = "x86_64")]
    if use_avx2.is_some() {
        // SAFETY: an `Avx2Fma` token proves AVX2+FMA at runtime.
        unsafe { gelu_inplace_avx2(xs) };
        return;
    }
    let _ = use_avx2;
    for x in xs {
        *x = gelu_scalar(*x);
    }
}

/// Exact GELU via Abramowitz & Stegun 7.1.26 (`< 1.5e-7` max error).
fn gelu_scalar(x: f32) -> f32 {
    let z = x * std::f32::consts::FRAC_1_SQRT_2;
    let a = z.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * a);
    let poly = t
        * (0.254_829_6
            + t * (-0.284_496_74 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
    let erf_abs = 1.0 - poly * (-a * a).exp();
    let erf = if z >= 0.0 { erf_abs } else { -erf_abs };
    0.5 * x * (1.0 + erf)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn gelu_inplace_avx2(xs: &mut [f32]) {
    let n = xs.len();
    let mut i = 0;
    // SAFETY: loops only while `i + 16 <= n` or `i + 8 <= n`.
    unsafe {
        let half = _mm256_set1_ps(0.5);
        let one = _mm256_set1_ps(1.0);
        let inv_sqrt2 = _mm256_set1_ps(std::f32::consts::FRAC_1_SQRT_2);
        let neg_log2e = _mm256_set1_ps(-std::f32::consts::LOG2_E);
        let sign_mask = _mm256_set1_ps(-0.0);
        let p = _mm256_set1_ps(0.327_591_1);
        let a1 = _mm256_set1_ps(0.254_829_6);
        let a2 = _mm256_set1_ps(-0.284_496_74);
        let a3 = _mm256_set1_ps(1.421_413_7);
        let a4 = _mm256_set1_ps(-1.453_152);
        let a5 = _mm256_set1_ps(1.061_405_4);
        let ptr = xs.as_mut_ptr();

        while i + 16 <= n {
            let x0 = _mm256_loadu_ps(ptr.add(i));
            let x1 = _mm256_loadu_ps(ptr.add(i + 8));

            let z0 = _mm256_mul_ps(x0, inv_sqrt2);
            let z1 = _mm256_mul_ps(x1, inv_sqrt2);

            let sign0 = _mm256_and_ps(z0, sign_mask);
            let sign1 = _mm256_and_ps(z1, sign_mask);
            let a0 = _mm256_andnot_ps(sign_mask, z0);
            let a1_v = _mm256_andnot_ps(sign_mask, z1);

            let d0 = _mm256_fmadd_ps(p, a0, one);
            let d1 = _mm256_fmadd_ps(p, a1_v, one);
            let r0 = _mm256_rcp_ps(d0);
            let r1 = _mm256_rcp_ps(d1);
            let t0 = _mm256_fmadd_ps(r0, _mm256_fnmadd_ps(d0, r0, one), r0);
            let t1 = _mm256_fmadd_ps(r1, _mm256_fnmadd_ps(d1, r1, one), r1);

            let poly0 = _mm256_fmadd_ps(a5, t0, a4);
            let poly1 = _mm256_fmadd_ps(a5, t1, a4);
            let poly0 = _mm256_fmadd_ps(poly0, t0, a3);
            let poly1 = _mm256_fmadd_ps(poly1, t1, a3);
            let poly0 = _mm256_fmadd_ps(poly0, t0, a2);
            let poly1 = _mm256_fmadd_ps(poly1, t1, a2);
            let poly0 = _mm256_fmadd_ps(poly0, t0, a1);
            let poly1 = _mm256_fmadd_ps(poly1, t1, a1);
            let poly0 = _mm256_mul_ps(poly0, t0);
            let poly1 = _mm256_mul_ps(poly1, t1);

            let e0 = exp2_neg_f32x8_avx2(_mm256_mul_ps(_mm256_mul_ps(a0, a0), neg_log2e));
            let e1 = exp2_neg_f32x8_avx2(_mm256_mul_ps(_mm256_mul_ps(a1_v, a1_v), neg_log2e));

            let erf0 = _mm256_or_ps(_mm256_fnmadd_ps(poly0, e0, one), sign0);
            let erf1 = _mm256_or_ps(_mm256_fnmadd_ps(poly1, e1, one), sign1);

            let y0 = _mm256_mul_ps(_mm256_mul_ps(half, x0), _mm256_add_ps(one, erf0));
            let y1 = _mm256_mul_ps(_mm256_mul_ps(half, x1), _mm256_add_ps(one, erf1));
            _mm256_storeu_ps(ptr.add(i), y0);
            _mm256_storeu_ps(ptr.add(i + 8), y1);
            i += 16;
        }
        while i + 8 <= n {
            let x = _mm256_loadu_ps(ptr.add(i));
            let z = _mm256_mul_ps(x, inv_sqrt2);
            let sign = _mm256_and_ps(z, sign_mask);
            let a = _mm256_andnot_ps(sign_mask, z);
            let d = _mm256_fmadd_ps(p, a, one);
            let r = _mm256_rcp_ps(d);
            let t = _mm256_fmadd_ps(r, _mm256_fnmadd_ps(d, r, one), r);
            let poly = _mm256_fmadd_ps(a5, t, a4);
            let poly = _mm256_fmadd_ps(poly, t, a3);
            let poly = _mm256_fmadd_ps(poly, t, a2);
            let poly = _mm256_fmadd_ps(poly, t, a1);
            let poly = _mm256_mul_ps(poly, t);
            let e = exp2_neg_f32x8_avx2(_mm256_mul_ps(_mm256_mul_ps(a, a), neg_log2e));
            let erf_abs = _mm256_fnmadd_ps(poly, e, one);
            let erf = _mm256_or_ps(erf_abs, sign);
            let y = _mm256_mul_ps(_mm256_mul_ps(half, x), _mm256_add_ps(one, erf));
            _mm256_storeu_ps(ptr.add(i), y);
            i += 8;
        }
    }
    while i < n {
        xs[i] = gelu_scalar(xs[i]);
        i += 1;
    }
}

/// Fast AVX2 `2^x` for `x <= 0.0` (`< 2.2e-7` relative error; flushes `<= -126.5` cleanly to 0).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[inline]
unsafe fn exp2_neg_f32x8_avx2(x: __m256) -> __m256 {
    // Clamp so `n + 127 >= 0` (`x = -127.0` -> `e = 0` -> bit pattern `0.0`, exact zero flush).
    let xc = _mm256_max_ps(x, _mm256_set1_ps(-127.0));
    let fx = _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(xc);
    let r = _mm256_sub_ps(xc, fx);

    // Degree-5 Chebyshev minimax polynomial for `2^r` on `[-0.5, 0.5]` (exact 1.0 at `r = 0`).
    let c5 = _mm256_set1_ps(1.340_03e-3);
    let c4 = _mm256_set1_ps(9.675_892e-3);
    let c3 = _mm256_set1_ps(5.550_327_4e-2);
    let c2 = _mm256_set1_ps(2.402_210_9e-1);
    let c1 = _mm256_set1_ps(6.931_472e-1);
    let one = _mm256_set1_ps(1.0);

    let p = _mm256_fmadd_ps(c5, r, c4);
    let p = _mm256_fmadd_ps(p, r, c3);
    let p = _mm256_fmadd_ps(p, r, c2);
    let p = _mm256_fmadd_ps(p, r, c1);
    let p = _mm256_fmadd_ps(p, r, one);

    let n = _mm256_cvtps_epi32(fx);
    let pow2n = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(_mm256_add_epi32(
        n,
        _mm256_set1_epi32(127),
    )));
    _mm256_mul_ps(p, pow2n)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::beat_model::weights::{le_bytes, with_test_tensors};

    fn pseudo_vec(len: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((s >> 8) as f32 / 8_388_608.0) - 1.0
            })
            .collect()
    }

    #[test]
    fn avx2_quant_linear_matches_scalar_across_odd_shapes() {
        let Some(avx2) = Avx2Fma::detect() else {
            return;
        };
        for (m, k, n, has_bias) in [
            (1, 16, 16, true),
            (3, 7, 16, false),
            (5, 32, 32, true),
            (7, 64, 48, false),
            (49, 260, 32, true),
            (55, 17, 64, true),
            (100, 300, 32, false),
        ] {
            let a = pseudo_vec(m * k, 11);
            let raw: Vec<u8> = (0..n * k)
                .map(|i| (((i * 37 + 13) % 251) as i32 - 125) as u8)
                .collect();
            let scale: Vec<f32> = (0..n).map(|i| 0.005 + (i as f32) * 0.0003).collect();
            let (scale, bias) = (le_bytes(&scale), le_bytes(&pseudo_vec(n, 29)));
            let all = [&raw[..], &scale, &bias];
            with_test_tensors(&all[..2 + usize::from(has_bias)], |r| {
                let w = r.quant(n, k, has_bias).unwrap();
                for acc in [false, true] {
                    let mut out_scalar = pseudo_vec(m * n, 7);
                    let mut out_avx2 = out_scalar.clone();
                    quant_linear_scalar(&a, m, &w, &mut out_scalar, acc);
                    quant_linear_slice(&a, m, &w, &mut out_avx2, acc, Some(avx2));
                    for (i, (&s, &v)) in out_scalar.iter().zip(&out_avx2).enumerate() {
                        assert!(
                            (s - v).abs() < 1e-4,
                            "mismatch m={m} k={k} n={n} acc={acc} idx={i}: scalar={s} avx2={v}"
                        );
                    }
                }
            });
        }
    }

    #[test]
    fn avx2_sdpa_and_activations_match_scalar() {
        let Some(avx2) = Avx2Fma::detect() else {
            return;
        };
        // RMSNorm
        for dim in [32, 64, 128, 512] {
            let x = pseudo_vec(dim, 3);
            let g = pseudo_vec(dim, 5);
            let mut s = vec![0.0; dim];
            let mut v = vec![0.0; dim];
            rms_norm_row_scalar(&x, &g, &mut s);
            rms_norm_row(&x, &g, &mut v, Some(avx2));
            for (a, b) in s.iter().zip(&v) {
                assert!((a - b).abs() < 1e-5, "rmsnorm {a} vs {b}");
            }
        }

        // Exact GELU (including odd tail length)
        let xs: Vec<f32> = (-60..=60).map(|i| i as f32 * 0.1).collect();
        let mut s = xs.clone();
        let mut v = xs;
        gelu_inplace(&mut s, None);
        gelu_inplace(&mut v, Some(avx2));
        for (a, b) in s.iter().zip(&v) {
            assert!((a - b).abs() < 1e-5, "gelu {a} vs {b}");
        }

        // SDPA across odd/unaligned sequence lengths
        for seq_len in [7, 17, 65, 130] {
            let heads = 2;
            let dim = heads * HEAD_DIM;
            let qkv = pseudo_vec(seq_len * 3 * dim, 41);
            let gates: Vec<f32> = pseudo_vec(seq_len * heads, 53)
                .into_iter()
                .map(|g| 1.0 / (1.0 + (-g).exp()))
                .collect();
            let mut cos = vec![0.0; seq_len * HEAD_DIM];
            let mut sin = vec![0.0; seq_len * HEAD_DIM];
            for p in 0..seq_len {
                for i in 0..HEAD_DIM / 2 {
                    let freq = 10_000.0_f32.powf(-2.0 * i as f32 / HEAD_DIM as f32);
                    let ang = p as f32 * freq;
                    cos[p * HEAD_DIM + 2 * i] = ang.cos();
                    cos[p * HEAD_DIM + 2 * i + 1] = ang.cos();
                    sin[p * HEAD_DIM + 2 * i] = ang.sin();
                    sin[p * HEAD_DIM + 2 * i + 1] = ang.sin();
                }
            }
            let mut s_scratch = SdpaScratch::new(seq_len);
            let mut v_scratch = SdpaScratch::new(seq_len);
            let mut s_out = vec![0.0; seq_len * HEAD_DIM];
            let mut v_out = vec![0.0; seq_len * HEAD_DIM];
            sdpa_head(
                &qkv,
                &gates,
                seq_len,
                dim,
                heads,
                1,
                &cos,
                &sin,
                &mut s_scratch,
                &mut s_out,
                None,
            );
            sdpa_head(
                &qkv,
                &gates,
                seq_len,
                dim,
                heads,
                1,
                &cos,
                &sin,
                &mut v_scratch,
                &mut v_out,
                Some(avx2),
            );
            for (i, (&a, &b)) in s_out.iter().zip(&v_out).enumerate() {
                assert!(
                    (a - b).abs() < 1e-4,
                    "sdpa seq_len={seq_len} idx={i}: scalar={a} avx2={b}"
                );
            }
        }
    }

    #[test]
    fn avx2_sdpa_block_skip_matches_scalar() {
        let Some(avx2) = Avx2Fma::detect() else {
            return;
        };
        // Large q and k spread block maxima well past 26 bits, so the AVX2 path skips blocks.
        let (seq_len, heads) = (130, 2);
        let dim = heads * HEAD_DIM;
        let mut qkv = pseudo_vec(seq_len * 3 * dim, 41);
        for row in qkv.chunks_exact_mut(3 * dim) {
            row[..2 * dim].iter_mut().for_each(|x| *x *= 8.0);
        }
        let gates: Vec<f32> = pseudo_vec(seq_len * heads, 53)
            .into_iter()
            .map(|g| 1.0 / (1.0 + (-g).exp()))
            .collect();
        // Identity RoPE keeps scores plain dot products for the reach check below.
        let cos = vec![1.0; seq_len * HEAD_DIM];
        let sin = vec![0.0; seq_len * HEAD_DIM];
        let bits = std::f32::consts::LOG2_E / (HEAD_DIM as f32).sqrt();
        let skips = (0..heads).any(|h| {
            (0..seq_len).any(|qi| {
                let q = &qkv[qi * 3 * dim + h * HEAD_DIM..][..HEAD_DIM];
                let score = |ki: usize| {
                    let k = &qkv[ki * 3 * dim + dim + h * HEAD_DIM..][..HEAD_DIM];
                    bits * q.iter().zip(k).map(|(a, b)| a * b).sum::<f32>()
                };
                let block_max = |k0: usize| {
                    (k0..(k0 + SDPA_BK).min(seq_len))
                        .map(&score)
                        .fold(f32::MIN, f32::max)
                };
                let mut running = block_max(0);
                (SDPA_BK..seq_len).step_by(SDPA_BK).any(|k0| {
                    let m = block_max(k0);
                    let skipped = m - running < -27.0;
                    running = running.max(m);
                    skipped
                })
            })
        });
        assert!(skips, "inputs reach the block skip");
        let mut s_scratch = SdpaScratch::new(seq_len);
        let mut v_scratch = SdpaScratch::new(seq_len);
        let mut s_out = vec![0.0; seq_len * HEAD_DIM];
        let mut v_out = vec![0.0; seq_len * HEAD_DIM];
        for h in 0..heads {
            sdpa_head(
                &qkv,
                &gates,
                seq_len,
                dim,
                heads,
                h,
                &cos,
                &sin,
                &mut s_scratch,
                &mut s_out,
                None,
            );
            sdpa_head(
                &qkv,
                &gates,
                seq_len,
                dim,
                heads,
                h,
                &cos,
                &sin,
                &mut v_scratch,
                &mut v_out,
                Some(avx2),
            );
            for (i, (&a, &b)) in s_out.iter().zip(&v_out).enumerate() {
                assert!(
                    (a - b).abs() < 1e-4,
                    "block-skip sdpa h={h} idx={i}: scalar={a} avx2={b}"
                );
            }
        }
    }

    /// Generates a 30 s 120 BPM 4/4 chord + drum track at `sr` Hz.
    pub(in crate::beat_model) fn synthetic_120bpm_audio(sr: usize) -> Vec<f32> {
        let n_samples = sr * 30;
        let mut audio = vec![0.0f32; n_samples];

        // 120 BPM = 0.5 s/beat; accented downbeat every 4th beat (2.0 s).
        let beat_samples = sr / 2;
        let mut rng = 0x1234_5678_u32;
        let mut next_noise = || -> f32 {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((rng >> 8) as f32 / 8_388_608.0) - 1.0
        };

        // 4/4 bass/chord roots changing every bar (C2, G1, A1, F1) so bar 1 is unambiguous.
        const ROOTS: [f64; 4] = [65.41, 49.00, 55.00, 43.65];
        let bar_samples = beat_samples * 4;
        for bar in 0..15 {
            let start = bar * bar_samples;
            let dur = bar_samples.min(n_samples.saturating_sub(start));
            let root = ROOTS[bar % ROOTS.len()];
            let fifth = root * 1.5;
            let third = root * 2.5;
            for i in 0..dur {
                let t = i as f64 / sr as f64;
                let env = (1.0 - (-t * 40.0).exp()) * (-t * 1.2).exp();
                let chord = (2.0 * std::f64::consts::PI * root * t).sin() * 0.28
                    + (2.0 * std::f64::consts::PI * (root * 2.0) * t).sin() * 0.16
                    + (2.0 * std::f64::consts::PI * fifth * 2.0 * t).sin() * 0.12
                    + (2.0 * std::f64::consts::PI * third * 2.0 * t).sin() * 0.10;
                audio[start + i] += (chord * env) as f32;
            }
        }

        for beat in 0..60 {
            let start = beat * beat_samples;
            let is_downbeat = beat % 4 == 0;
            // Kick drum on beats 0, 2; snare on beats 1, 3; crash cymbal on bar start (beat 0).
            let is_kick = beat % 2 == 0;
            let dur = (sr / 3).min(n_samples.saturating_sub(start));
            let mut phase = 0.0f64;
            for i in 0..dur {
                let t = i as f64 / sr as f64;
                let s = if is_kick {
                    let f = 45.0 + 110.0 * (-t * 35.0).exp();
                    phase += 2.0 * std::f64::consts::PI * f / sr as f64;
                    let amp = if is_downbeat { 0.9 } else { 0.65 };
                    let kick = (phase.sin() as f32) * (-t as f32 * 14.0).exp() * amp;
                    let crash = if is_downbeat {
                        next_noise() * (-t as f32 * 6.0).exp() * 0.25
                    } else {
                        0.0
                    };
                    kick + crash
                } else {
                    let body = (2.0 * std::f64::consts::PI * 190.0 * t).sin() as f32
                        * (-t as f32 * 24.0).exp()
                        * 0.32;
                    let snap = next_noise() * (-t as f32 * 30.0).exp() * 0.48;
                    body + snap
                };
                audio[start + i] += s;
            }
            // Eighth-note hi-hat.
            let hat_start = start + beat_samples / 2;
            let hat_dur = (sr / 25).min(n_samples.saturating_sub(hat_start));
            let mut prev = 0.0f32;
            for i in 0..hat_dur {
                let t = i as f32 / sr as f32;
                let n = next_noise();
                let hp = n - prev;
                prev = n;
                audio[hat_start + i] += hp * (-t * 80.0).exp() * 0.12;
            }
        }
        audio
    }

    /// Feeds the synthetic 120 BPM track through `BeatMel` to build the model input.
    fn synthetic_120bpm_mel() -> Vec<f32> {
        let mut mel = crate::audio::BeatMel::new(22_050.0, crate::audio::BeatMel::SECONDS).unwrap();
        mel.add(&synthetic_120bpm_audio(22_050), 1);
        mel.finish();
        mel.window(0)
    }

    #[test]
    fn worker_pool_reuses_threads_across_repeated_calls() {
        let pool = WorkerPool::new(4);
        for rows in [1, 2, 7, 100] {
            let stride = 8;
            let mut out = vec![0.0f32; rows * stride];
            pool.parallel_chunks(&mut out, stride, |r_start, chunk| {
                let count = chunk.len() / stride;
                for dr in 0..count {
                    let r = r_start + dr;
                    for c in 0..stride {
                        chunk[dr * stride + c] = (r * stride + c) as f32;
                    }
                }
            });
            for (i, &v) in out.iter().enumerate() {
                assert_eq!(v, i as f32);
            }
        }
    }

    #[test]
    fn avx2_dense_linear_matches_scalar_across_shapes() {
        let Some(avx2) = Avx2Fma::detect() else {
            return;
        };
        for (m, k, n, has_bias) in [
            (1, 32, 1, true),
            (7, 32, 32, false),
            (13, 512, 2, true),
            (19, 260, 32, true),
            (55, 64, 48, false),
            (5, 17, 32, true),
        ] {
            let a = pseudo_vec(m * k, 17);
            let weight = le_bytes(&pseudo_vec(n * k, 23));
            let bias = le_bytes(&pseudo_vec(n, 31));
            let all = [&weight[..], &bias];
            with_test_tensors(&all[..1 + usize::from(has_bias)], |r| {
                let w = r.dense(n, k, has_bias).unwrap();
                for acc in [false, true] {
                    let mut out_scalar = pseudo_vec(m * n, 9);
                    let mut out_avx2 = out_scalar.clone();
                    dense_linear_scalar(&a, m, &w, &mut out_scalar, acc);
                    dense_linear_slice(&a, m, &w, &mut out_avx2, acc, Some(avx2));
                    for (i, (&s, &v)) in out_scalar.iter().zip(&out_avx2).enumerate() {
                        assert!(
                            (s - v).abs() < 1e-4,
                            "mismatch m={m} k={k} n={n} acc={acc} idx={i}: scalar={s} avx2={v}"
                        );
                    }
                }
            });
        }
    }

    /// The real weights from `LILY_BEAT_MODEL_PATH` or the installed model; fails loudly without.
    pub(in crate::beat_model) fn real_weights() -> std::path::PathBuf {
        let path = std::env::var_os("LILY_BEAT_MODEL_PATH")
            .map(std::path::PathBuf::from)
            .or_else(|| crate::beat_model::AutomixModels::installed().beats)
            .expect("set LILY_BEAT_MODEL_PATH or install the beat model");
        assert!(path.is_file(), "no beat model at {}", path.display());
        path
    }

    #[test]
    #[ignore = "needs the beat model weights"]
    fn real_weights_track_120bpm_beats_and_downbeats() {
        let path = real_weights();
        let load_start = std::time::Instant::now();
        let model = Model::load(&path).expect("real weights load");
        let load_ms = load_start.elapsed().as_millis();

        let mel = synthetic_120bpm_mel();
        let run_start = std::time::Instant::now();
        let (beats, downbeats) = model.predict(&mel, || false).expect("inference succeeds");
        let run_ms = run_start.elapsed().as_millis();

        assert_eq!(beats.len(), WINDOW_FRAMES);
        assert_eq!(downbeats.len(), WINDOW_FRAMES);

        // Find local maxima above logit 0 (probability > 0.5) in the interior `[50..1450]`.
        let find_peaks = |xs: &[f32], min_sep: usize| -> Vec<usize> {
            let mut peaks = Vec::new();
            for i in 50..1450 {
                if xs[i] > 0.0 && xs[i] >= xs[i - 1] && xs[i] > xs[i + 1] {
                    if let Some(&last) = peaks.last()
                        && i - last < min_sep
                    {
                        if xs[i] > xs[last] {
                            *peaks.last_mut().unwrap() = i;
                        }
                        continue;
                    }
                    peaks.push(i);
                }
            }
            peaks
        };

        let beat_peaks = find_peaks(&beats, 10);
        let db_peaks = find_peaks(&downbeats, 40);
        let max_beat = beats.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let max_db = downbeats.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        eprintln!(
            "BeatThis! real-weight test: load={load_ms} ms, infer={run_ms} ms (avx2={}, threads={}), \
             beat_peaks={} (max_logit={max_beat:.2}), downbeat_peaks={} (max_logit={max_db:.2})",
            model.use_avx2.is_some(),
            model.pool.threads,
            beat_peaks.len(),
            db_peaks.len()
        );

        assert!(
            beat_peaks.len() >= 50,
            "expected ~56 beat peaks, got {}: {:?}",
            beat_peaks.len(),
            &beat_peaks[..beat_peaks.len().min(12)]
        );
        for w in beat_peaks.windows(2) {
            let diff = w[1] - w[0];
            assert!(
                (24..=26).contains(&diff),
                "beat interval {diff} not 25±1 between {} and {}",
                w[0],
                w[1]
            );
        }

        assert!(
            db_peaks.len() >= 12,
            "expected ~14 downbeat peaks, got {}: {:?}",
            db_peaks.len(),
            &db_peaks[..db_peaks.len().min(10)]
        );
        for w in db_peaks.windows(2) {
            let diff = w[1] - w[0];
            assert!(
                (99..=101).contains(&diff),
                "downbeat interval {diff} not 100±1 between {} and {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn chunk_sdpa_batch_head_split_matches_batch_parallel_exactly() {
        let (nb, seq_len, heads) = (2, 17, 4);
        let dim = heads * HEAD_DIM;
        let ct = nb * seq_len;
        let qkv_orig = pseudo_vec(ct * dim * 3, 71);
        let gates: Vec<f32> = pseudo_vec(ct * heads, 73)
            .into_iter()
            .map(|g| 1.0 / (1.0 + (-g).exp()))
            .collect();
        let mut cos = vec![0.0; seq_len * HEAD_DIM];
        let mut sin = vec![0.0; seq_len * HEAD_DIM];
        for p in 0..seq_len {
            for i in 0..HEAD_DIM / 2 {
                let ang = p as f32 * 10_000.0_f32.powf(-2.0 * i as f32 / HEAD_DIM as f32);
                cos[p * HEAD_DIM + 2 * i] = ang.cos();
                cos[p * HEAD_DIM + 2 * i + 1] = ang.cos();
                sin[p * HEAD_DIM + 2 * i] = ang.sin();
                sin[p * HEAD_DIM + 2 * i + 1] = ang.sin();
            }
        }
        let mut buf_ref = vec![0.0; ct * dim];
        run_chunk_sdpa(
            &WorkerPool::new(1),
            Avx2Fma::detect(),
            nb,
            seq_len,
            dim,
            heads,
            &qkv_orig,
            &gates,
            &cos,
            &sin,
            &mut buf_ref,
            &|| false,
        );

        let mut buf_par = vec![0.0; ct * dim];
        run_chunk_sdpa(
            &WorkerPool::new(4),
            Avx2Fma::detect(),
            nb,
            seq_len,
            dim,
            heads,
            &qkv_orig,
            &gates,
            &cos,
            &sin,
            &mut buf_par,
            &|| false,
        );
        assert_eq!(buf_par, buf_ref);
    }

    #[test]
    fn worker_pool_balances_chunks_and_ranges_across_all_threads() {
        let pool = WorkerPool::new(8);
        let chunks = Mutex::new(Vec::new());
        let mut out = vec![0.0f32; 10 * 4];
        pool.parallel_chunks(&mut out, 4, |start, slice| {
            chunks.lock().unwrap().push((start, slice.len() / 4));
        });
        let mut got = chunks.into_inner().unwrap();
        got.sort_by_key(|&(start, _)| start);
        assert_eq!(
            got.len(),
            8,
            "10 rows across 8 threads must use all 8 slots"
        );
        assert_eq!(got.iter().map(|&(_, n)| n).sum::<usize>(), 10);
        assert!(got.iter().all(|&(_, n)| (1..=2).contains(&n)), "{got:?}");

        let ranges = Mutex::new(Vec::new());
        pool.parallel_range(10, |start, count| {
            ranges.lock().unwrap().push((start, count));
        });
        let mut got_r = ranges.into_inner().unwrap();
        got_r.sort_by_key(|&(start, _)| start);
        assert_eq!(got_r, got);
    }

    #[test]
    fn avx2_quant_linear_n_split_matches_scalar() {
        let Some(avx2) = Avx2Fma::detect() else {
            return;
        };
        let pool = WorkerPool::new(4);
        for (m, k, n, has_bias) in [
            (53, 128, 128, true),
            (61, 300, 128, true),
            (37, 260, 128, false),
        ] {
            let a = pseudo_vec(m * k, 19);
            let raw: Vec<u8> = (0..n * k)
                .map(|i| (((i * 41 + 7) % 251) as i32 - 125) as u8)
                .collect();
            let scale: Vec<f32> = (0..n).map(|i| 0.004 + (i as f32) * 0.0002).collect();
            let (scale, bias) = (le_bytes(&scale), le_bytes(&pseudo_vec(n, 37)));
            let all = [&raw[..], &scale, &bias];
            with_test_tensors(&all[..2 + usize::from(has_bias)], |r| {
                let w = r.quant(n, k, has_bias).unwrap();
                let tiles = n / 16;
                for acc in [false, true] {
                    let mut out_scalar = pseudo_vec(m * n, 13);
                    let mut out_par = out_scalar.clone();
                    quant_linear_scalar(&a, m, &w, &mut out_scalar, acc);
                    let out_ptr = SendMutPtr(out_par.as_mut_ptr());
                    let out_len = out_par.len();
                    pool.parallel_range(tiles, |nt_start, nt_count| {
                        // SAFETY: disjoint 16-col tile ranges within `out_par`.
                        unsafe {
                            quant_linear_tile_range(
                                &a,
                                m,
                                &w,
                                out_ptr.as_ptr(),
                                out_len,
                                nt_start,
                                nt_start + nt_count,
                                acc,
                                Some(avx2),
                            );
                        }
                    });
                    for (i, (&s, &v)) in out_scalar.iter().zip(&out_par).enumerate() {
                        assert!(
                            (s - v).abs() < 1e-4,
                            "N-split mismatch m={m} k={k} n={n} acc={acc} idx={i}: scalar={s} avx2={v}"
                        );
                    }
                }
            });
        }
    }
}
