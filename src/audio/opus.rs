//! A safe handle on libopus's decoder, from the Rust translation of the
//! reference implementation.

use unsafe_libopus::{
    OPUS_OK, OpusDecoder as RawDecoder, opus_decode_float, opus_decoder_create,
    opus_decoder_destroy, opus_decoder_init, opus_packet_get_nb_samples,
};

/// The longest Opus frame is 120 ms at 48 kHz.
pub const MAX_FRAME: usize = 5_760;

pub struct OpusDecoder {
    raw: *mut RawDecoder,
    rate: u32,
    channels: usize,
}

// SAFETY: the decoder state is plain memory owned by this handle and is only
// touched through `&mut self`.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new(rate: u32, channels: usize) -> Result<Self, String> {
        let mut error = 0;
        // SAFETY: `error` outlives the call; libopus validates its arguments.
        let raw = unsafe { opus_decoder_create(rate as i32, channels as i32, &mut error) };
        if raw.is_null() || error != 0 {
            return Err(format!(
                "libopus could not create a decoder (error {error})"
            ));
        }
        Ok(Self {
            raw,
            rate,
            channels,
        })
    }

    /// Decodes one packet into `pcm` (interleaved), returning frames written.
    pub fn decode(&mut self, packet: &[u8], pcm: &mut [f32]) -> Result<usize, String> {
        let frame_size = (pcm.len() / self.channels).min(MAX_FRAME) as i32;
        // SAFETY: `packet` and `pcm` are valid for the lengths passed, and
        // `pcm` holds `frame_size * channels` samples.
        let frames = unsafe {
            opus_decode_float(
                self.raw,
                packet.as_ptr(),
                packet.len() as i32,
                pcm.as_mut_ptr(),
                frame_size,
                0,
            )
        };
        if frames < 0 {
            return Err(format!("libopus error {frames}"));
        }
        Ok(frames as usize)
    }

    /// Decodes one packet directly into `out`, dropping `trim_end` trailing
    /// frames, returning frames appended.
    pub(super) fn decode_into(
        &mut self,
        packet: &[u8],
        out: &mut Vec<f32>,
        trim_end: usize,
    ) -> Result<usize, String> {
        let len = i32::try_from(packet.len()).map_err(|_| "Opus packet too large".to_owned())?;
        let expected = if len > 0 {
            // SAFETY: `packet` is valid for `len` bytes; libopus only inspects
            // the packet header without retaining the pointer.
            unsafe { opus_packet_get_nb_samples(packet.as_ptr(), len, self.rate as i32) }
        } else {
            0
        };
        let frame_size = if expected > 0 {
            (expected as usize).min(MAX_FRAME)
        } else {
            MAX_FRAME
        };
        out.reserve(frame_size * self.channels);
        let old_len = out.len();
        let spare = out.spare_capacity_mut();
        // SAFETY: `packet` is valid for `len` bytes, and `spare` holds at least
        // `frame_size * self.channels` `f32` slots which libopus writes up to
        // `frames * self.channels` on success.
        let frames = unsafe {
            opus_decode_float(
                self.raw,
                packet.as_ptr(),
                len,
                spare.as_mut_ptr().cast::<f32>(),
                frame_size as i32,
                0,
            )
        };
        if frames < 0 {
            return Err(format!("libopus error {frames}"));
        }
        let kept = (frames as usize).min(frame_size).saturating_sub(trim_end);
        // SAFETY: `opus_decode_float` initialized at least `kept * self.channels`
        // samples starting at `old_len`, within `out`'s reserved capacity.
        unsafe { out.set_len(old_len + kept * self.channels) };
        Ok(kept)
    }

    /// Clears the decoder's history in place, as after a seek.
    pub fn reset(&mut self) -> Result<(), String> {
        // SAFETY: `self.raw` was allocated by `opus_decoder_create` for
        // `self.channels` and is exclusively owned by `&mut self`;
        // `opus_decoder_init` zeroes and reinitialises the state in place.
        let err = unsafe { opus_decoder_init(self.raw, self.rate as i32, self.channels as i32) };
        if err == OPUS_OK {
            return Ok(());
        }
        *self = Self::new(self.rate, self.channels)?;
        Ok(())
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `opus_decoder_create` and is freed once.
        unsafe { opus_decoder_destroy(self.raw) };
    }
}
