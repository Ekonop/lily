//! Beat This! (`final0` int8) weights, used in place from the mapped `lily-beat-v1.bin`.

use std::{
    fs::File,
    marker::PhantomData,
    ops::Deref,
    path::Path,
    sync::Arc,
};

#[cfg(windows)]
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr,
};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::CloseHandle,
    Storage::FileSystem::FILE_SHARE_READ,
    System::{
        Memory::{
            CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
            PAGE_READONLY, PrefetchVirtualMemory, UnmapViewOfFile, WIN32_MEMORY_RANGE_ENTRY,
        },
        Threading::GetCurrentProcess,
    },
};

use super::{BANDS, DOWNLOAD_BYTES, WINDOW_FRAMES};

const MAGIC: &[u8; 8] = b"LILYBEAT";
const VERSION: u32 = 1;
// Header size, and the boundary every tensor starts on.
const ALIGN: usize = 64;

// Read-only Windows file mapping that keeps the view alive without private commit.
#[cfg(windows)]
pub(crate) struct ReadOnlyMapping {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    _file: File,
}

// SAFETY: the mapped view is read-only and stays immutable until dropped.
#[cfg(windows)]
unsafe impl Send for ReadOnlyMapping {}

// SAFETY: concurrent reads from a read-only mapped view are data-race free.
#[cfg(windows)]
unsafe impl Sync for ReadOnlyMapping {}

#[cfg(windows)]
impl ReadOnlyMapping {
    fn open(path: &Path, expected_len: u64) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .map_err(|e| format!("couldn't read weights: {e}"))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("couldn't read weights: {e}"))?
            .len();
        if file_len != expected_len {
            return Err(format!(
                "expected {expected_len} weight bytes, got {file_len}"
            ));
        }
        let len =
            isize::try_from(file_len).map_err(|_| "weights file too large".to_owned())? as usize;
        if len == 0 {
            return Err("weights file is empty".into());
        }
        // SAFETY: `file` is an open handle and null pointers request default unnamed mapping.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                ptr::null(),
                PAGE_READONLY,
                0,
                0,
                ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(format!(
                "couldn't create weights mapping: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `mapping` is a valid read-only section covering `len` bytes.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        let map_err = view.Value.is_null().then(io::Error::last_os_error);
        // SAFETY: `mapping` is owned here and Windows keeps the section alive while mapped.
        unsafe { CloseHandle(mapping) };
        if let Some(err) = map_err {
            return Err(format!("couldn't map weights view: {err}"));
        }
        prefetch_view(view.Value, len);
        Ok(Self {
            view,
            len,
            _file: file,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `view.Value` is non-null and mapped read-only for `self.len` bytes while `_file` blocks writers.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast::<u8>().cast_const(), self.len) }
    }
}

#[cfg(windows)]
impl Drop for ReadOnlyMapping {
    fn drop(&mut self) {
        // SAFETY: `self.view` came from `MapViewOfFile` and is unmapped once here.
        unsafe { UnmapViewOfFile(self.view) };
    }
}

// Best-effort sequential page-in hint so cold weight loads issue large sequential reads
// instead of thousands of 4 KB demand faults.
#[cfg(windows)]
fn prefetch_view(addr: *mut c_void, len: usize) {
    let entry = WIN32_MEMORY_RANGE_ENTRY {
        VirtualAddress: addr,
        NumberOfBytes: len,
    };
    // SAFETY: a valid pseudo-handle, and `entry` describes the live mapped view for the call.
    unsafe {
        let _ = PrefetchVirtualMemory(GetCurrentProcess(), 1, ptr::from_ref(&entry), 0);
    }
}

/// Read-only mapping of the weights file, so the three models share pages with
/// the page cache instead of each holding a private copy in memory.
#[cfg(not(windows))]
pub(crate) struct ReadOnlyMapping {
    map: memmap2::Mmap,
    len: usize,
}

// SAFETY: the mapping is read-only for as long as it lives.
unsafe impl Send for ReadOnlyMapping {}

// SAFETY: concurrent reads from a read-only mapping are data-race free.
unsafe impl Sync for ReadOnlyMapping {}

#[cfg(not(windows))]
impl ReadOnlyMapping {
    fn open(path: &Path, expected_len: u64) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("couldn't read weights: {e}"))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("couldn't read weights: {e}"))?
            .len();
        if file_len != expected_len {
            return Err(format!(
                "expected {expected_len} weight bytes, got {file_len}"
            ));
        }
        let len =
            usize::try_from(file_len).map_err(|_| "weights file too large".to_owned())?;
        if len == 0 {
            return Err("weights file is empty".into());
        }
        // SAFETY: the file stays open for this call only, which mmap allows:
        // the mapping keeps its own reference to the inode.
        let map = unsafe { memmap2::Mmap::map(&file) }
            .map_err(|e| format!("couldn't map weights view: {e}"))?;
        // Best-effort sequential hint, as the Windows path prefetches: Linux
        // faults pages in as they are read, and MADV_WILLNEED asks for large
        // reads up front.
        let _ = map.advise(memmap2::Advice::WillNeed);
        Ok(Self { map, len })
    }

    fn as_bytes(&self) -> &[u8] {
        &self.map[..self.len]
    }
}

/// # Safety
/// Implementors accept every bit pattern and have an alignment that divides `ALIGN`.
pub(crate) unsafe trait Plain: Copy {}

// SAFETY: every bit pattern is a valid `f32`, aligned to 4.
unsafe impl Plain for f32 {}

// SAFETY: every bit pattern is a valid `i8`, aligned to 1.
unsafe impl Plain for i8 {}

/// Read-only `[T]` inside the mapped weights, holding the mapping open while it lives.
pub(crate) struct Mapped<T> {
    map: Arc<ReadOnlyMapping>,
    offset: usize,
    len: usize,
    _t: PhantomData<T>,
}

impl<T: Plain> Mapped<T> {
    // `None` when the range runs past the end of the mapping.
    fn new(map: Arc<ReadOnlyMapping>, offset: usize, len: usize) -> Option<Self> {
        let end = len.checked_mul(size_of::<T>())?.checked_add(offset)?;
        // Views are allocation-granularity aligned, so a 64-byte offset aligns every `Plain` type.
        assert!(offset.is_multiple_of(ALIGN));
        (end <= map.len).then_some(Self {
            map,
            offset,
            len,
            _t: PhantomData,
        })
    }
}

impl<T: Plain> Deref for Mapped<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        // SAFETY: `new` checked the range lies inside the read-only view and is aligned for `T`, and `Plain` makes any bytes valid.
        unsafe {
            std::slice::from_raw_parts(
                self.map.as_bytes().as_ptr().add(self.offset).cast::<T>(),
                self.len,
            )
        }
    }
}

// Int8 `[rows, cols]` matrix stored as 16-row tiles `[rows / 16, cols, 16]`, with per-row `f32` scale.
pub(crate) struct QuantWeight {
    pub rows: usize,
    pub cols: usize,
    pub data: Mapped<i8>,
    pub scale: Mapped<f32>,
    pub bias: Option<Mapped<f32>>,
}

/// Small unquantised matrix in row-major `[rows, cols]` order.
pub(crate) struct DenseWeight {
    pub rows: usize,
    pub cols: usize,
    pub weight: Mapped<f32>,
    pub bias: Option<Mapped<f32>>,
}

pub(crate) enum LinearWeight {
    Quant(QuantWeight),
    Dense(DenseWeight),
}

pub(crate) struct AttnWeights {
    pub norm_gamma: Mapped<f32>,
    pub qkv: QuantWeight,
    pub gates: LinearWeight,
    pub out: LinearWeight,
}

pub(crate) struct MlpWeights {
    pub norm_gamma: Mapped<f32>,
    pub w1: QuantWeight,
    pub w2: QuantWeight,
}

pub(crate) struct FrontendBlock {
    pub freq_bins: usize,
    pub dim: usize,
    pub heads: usize,
    pub rope_cos: Mapped<f32>,
    pub rope_sin: Mapped<f32>,
    pub attnf: AttnWeights,
    pub fff: MlpWeights,
    pub attnt: AttnWeights,
    pub fft: MlpWeights,
    pub downsample: QuantWeight,
}

pub(crate) struct TransformerBlock {
    pub attn: AttnWeights,
    pub mlp: MlpWeights,
}

pub(crate) struct Weights {
    pub stem_bn_scale: Mapped<f32>,
    pub stem_bn_shift: Mapped<f32>,
    /// `[out_ch=32, kt=3, kf=4]` for contiguous mel reads.
    pub stem_conv_w: Mapped<f32>,
    pub stem_conv_b: Mapped<f32>,
    pub time_rope_cos: Mapped<f32>,
    pub time_rope_sin: Mapped<f32>,
    pub frontend: [FrontendBlock; 3],
    pub frontend_linear: QuantWeight,
    pub transformer: [TransformerBlock; 6],
    pub final_norm_gamma: Mapped<f32>,
    pub head: DenseWeight,
}

impl Weights {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let mut r = Reader::new(Arc::new(ReadOnlyMapping::open(path, DOWNLOAD_BYTES)?))?;

        let stem_bn_scale = r.take(BANDS)?;
        let stem_bn_shift = r.take(BANDS)?;
        let stem_conv_w = r.take(32 * 3 * 4)?;
        let stem_conv_b = r.take(32)?;

        // Frontend block 0 (C=32, F=32, H=1): time RoPE sits inside attnt.
        let b0_attnf_norm = r.take(32)?;
        let b0_attnf_qkv = r.quant(96, 32, false)?;
        let b0_cos = r.take(32 * 32)?;
        let b0_sin = r.take(32 * 32)?;
        let b0_attnf_gates = LinearWeight::Dense(r.dense(1, 32, true)?);
        let b0_attnf_out = LinearWeight::Dense(r.dense(32, 32, false)?);
        let b0_fff = r.mlp(32)?;

        let b0_attnt_norm = r.take(32)?;
        let b0_attnt_qkv = r.quant(96, 32, false)?;
        let time_rope_cos = r.take(WINDOW_FRAMES * 32)?;
        let time_rope_sin = r.take(WINDOW_FRAMES * 32)?;
        let b0_attnt_gates = LinearWeight::Dense(r.dense(1, 32, true)?);
        let b0_attnt_out = LinearWeight::Dense(r.dense(32, 32, false)?);
        let b0_fft = r.mlp(32)?;
        let b0_down = r.quant(64, 6 * 32, true)?;

        let block0 = FrontendBlock {
            freq_bins: 32,
            dim: 32,
            heads: 1,
            rope_cos: b0_cos,
            rope_sin: b0_sin,
            attnf: AttnWeights {
                norm_gamma: b0_attnf_norm,
                qkv: b0_attnf_qkv,
                gates: b0_attnf_gates,
                out: b0_attnf_out,
            },
            fff: b0_fff,
            attnt: AttnWeights {
                norm_gamma: b0_attnt_norm,
                qkv: b0_attnt_qkv,
                gates: b0_attnt_gates,
                out: b0_attnt_out,
            },
            fft: b0_fft,
            downsample: b0_down,
        };

        // Frontend block 1 (C=64, F=16, H=2) and block 2 (C=128, F=8, H=4).
        let block1 = r.frontend_block(16, 64, 2)?;
        let block2 = r.frontend_block(8, 128, 4)?;

        let frontend_linear = r.quant(512, 1024, true)?;

        let mut tf_vec = Vec::with_capacity(6);
        for _ in 0..6 {
            let norm_gamma = r.take(512)?;
            let qkv = r.quant(1536, 512, false)?;
            let gates = LinearWeight::Quant(r.quant(16, 512, true)?);
            let out = LinearWeight::Quant(r.quant(512, 512, false)?);
            let mlp = r.mlp(512)?;
            tf_vec.push(TransformerBlock {
                attn: AttnWeights {
                    norm_gamma,
                    qkv,
                    gates,
                    out,
                },
                mlp,
            });
        }
        let transformer: [TransformerBlock; 6] = tf_vec
            .try_into()
            .map_err(|_| "unexpected transformer block count".to_owned())?;

        let final_norm_gamma = r.take(512)?;
        let head = r.dense(2, 512, true)?;

        r.finish()?;

        Ok(Self {
            stem_bn_scale,
            stem_bn_shift,
            stem_conv_w,
            stem_conv_b,
            time_rope_cos,
            time_rope_sin,
            frontend: [block0, block1, block2],
            frontend_linear,
            transformer,
            final_norm_gamma,
            head,
        })
    }
}

// Walks the tensors in file order; their shapes are fixed, so the file stores none.
pub(super) struct Reader {
    map: Arc<ReadOnlyMapping>,
    pos: usize,
}

impl Reader {
    fn new(map: Arc<ReadOnlyMapping>) -> Result<Self, String> {
        let bytes = map.as_bytes();
        if bytes.len() < ALIGN || &bytes[..8] != MAGIC {
            return Err("weights file isn't a Lily beat model".into());
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(format!("unsupported beat model version {version}"));
        }
        Ok(Self { map, pos: ALIGN })
    }

    fn take<T: Plain>(&mut self, len: usize) -> Result<Mapped<T>, String> {
        let view =
            Mapped::new(Arc::clone(&self.map), self.pos, len).ok_or("weights file ends early")?;
        self.pos = (self.pos + size_of_val::<[T]>(&view)).next_multiple_of(ALIGN);
        Ok(view)
    }

    pub(super) fn quant(
        &mut self,
        rows: usize,
        cols: usize,
        bias: bool,
    ) -> Result<QuantWeight, String> {
        Ok(QuantWeight {
            rows,
            cols,
            data: self.take(rows * cols)?,
            scale: self.take(rows)?,
            bias: bias.then(|| self.take(rows)).transpose()?,
        })
    }

    pub(super) fn dense(
        &mut self,
        rows: usize,
        cols: usize,
        bias: bool,
    ) -> Result<DenseWeight, String> {
        Ok(DenseWeight {
            rows,
            cols,
            weight: self.take(rows * cols)?,
            bias: bias.then(|| self.take(rows)).transpose()?,
        })
    }

    fn mlp(&mut self, dim: usize) -> Result<MlpWeights, String> {
        Ok(MlpWeights {
            norm_gamma: self.take(dim)?,
            w1: self.quant(dim * 4, dim, true)?,
            w2: self.quant(dim, dim * 4, true)?,
        })
    }

    fn frontend_block(
        &mut self,
        freq_bins: usize,
        dim: usize,
        heads: usize,
    ) -> Result<FrontendBlock, String> {
        let attnf_norm = self.take(dim)?;
        let attnf_qkv = self.quant(dim * 3, dim, false)?;
        let rope_cos = self.take(freq_bins * 32)?;
        let rope_sin = self.take(freq_bins * 32)?;
        let attnf = AttnWeights {
            norm_gamma: attnf_norm,
            qkv: attnf_qkv,
            gates: LinearWeight::Dense(self.dense(heads, dim, true)?),
            out: LinearWeight::Quant(self.quant(dim, dim, false)?),
        };
        Ok(FrontendBlock {
            freq_bins,
            dim,
            heads,
            rope_cos,
            rope_sin,
            attnf,
            fff: self.mlp(dim)?,
            attnt: AttnWeights {
                norm_gamma: self.take(dim)?,
                qkv: self.quant(dim * 3, dim, false)?,
                gates: LinearWeight::Dense(self.dense(heads, dim, true)?),
                out: LinearWeight::Quant(self.quant(dim, dim, false)?),
            },
            fft: self.mlp(dim)?,
            // Columns ordered `[2, 3, c_in]` for GEMM, then tiled like every `QuantWeight`.
            downsample: self.quant(dim * 2, 6 * dim, true)?,
        })
    }

    fn finish(self) -> Result<(), String> {
        if self.pos != self.map.len {
            return Err(format!(
                "weights stopped at byte {} of {}",
                self.pos, self.map.len
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn le_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Maps `tensors`, each padded to `ALIGN`, from a temp file for `f` to read from the start.
#[cfg(test)]
pub(super) fn with_test_tensors<R>(tensors: &[&[u8]], f: impl FnOnce(&mut Reader) -> R) -> R {
    let mut bytes = Vec::new();
    for t in tensors {
        bytes.extend_from_slice(t);
        bytes.resize(bytes.len().next_multiple_of(ALIGN), 0);
    }
    let path = crate::settings::partial(&std::env::temp_dir().join("lily-beat-test"), "bin");
    std::fs::write(&path, &bytes).unwrap();
    let map = ReadOnlyMapping::open(&path, bytes.len() as u64).unwrap();
    let out = f(&mut Reader {
        map: Arc::new(map),
        pos: 0,
    });
    // Every view is dropped by now, so Windows lets the file go.
    std::fs::remove_file(&path).unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_checks_header_and_reads_padded_views() {
        let mut header = [0u8; ALIGN];
        header[..8].copy_from_slice(MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        let ints = [-3i8, 0, 7, 127, -128];
        let floats = [1.5f32, -0.25, 3.0];
        let float_bytes = le_bytes(&floats);
        let ints_bytes = ints.map(|b| b as u8);
        with_test_tensors(&[&header, &ints_bytes, &float_bytes], |r| {
            let mut ok = Reader::new(Arc::clone(&r.map)).unwrap();
            assert_eq!(*ok.take::<i8>(5).unwrap(), ints);
            assert_eq!(*ok.take::<f32>(3).unwrap(), floats);
            ok.finish().unwrap();

            let mut short = Reader::new(Arc::clone(&r.map)).unwrap();
            short.take::<i8>(5).unwrap();
            assert!(short.finish().is_err(), "stopping before EOF fails");
            assert!(
                Reader::new(Arc::clone(&r.map))
                    .unwrap()
                    .take::<f32>(64)
                    .is_err()
            );
        });

        let mut bad_magic = header;
        bad_magic[0] = b'X';
        let mut bad_version = header;
        bad_version[8] = 2;
        for bad in [bad_magic, bad_version] {
            with_test_tensors(&[&bad], |r| {
                assert!(Reader::new(Arc::clone(&r.map)).is_err());
            });
        }
    }

    #[test]
    fn load_rejects_wrong_length() {
        let path = crate::settings::partial(&std::env::temp_dir().join("lily-beat-short"), "bin");
        std::fs::write(&path, MAGIC).unwrap();
        let err = Weights::load(&path).err().expect("short file is refused");
        assert!(err.contains("expected"), "{err}");
        std::fs::remove_file(&path).unwrap();
    }
}
