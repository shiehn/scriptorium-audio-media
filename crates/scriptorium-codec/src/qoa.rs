//! Pure-Rust QOA ("Quite OK Audio") encoder and decoder.
//!
//! QOA stores 20-sample slices in fixed 8-byte words using a 4-tap LMS adaptive predictor and a 16-entry
//! scale-factor table. That gives ~3.2 bits/sample (~5× smaller than 16-bit PCM), $O(1)$ frame-accurate seeking,
//! and ultra-low CPU decode cost for multi-stem mobile and WebAssembly playback.

use core::fmt;

const QOA_MAGIC: [u8; 4] = *b"qoaf";
const QOA_SLICE_LEN: usize = 20;
const QOA_SLICES_PER_FRAME: usize = 256;
const QOA_FRAME_LEN: usize = QOA_SLICE_LEN * QOA_SLICES_PER_FRAME; // 5120 samples per channel
const QOA_MAX_CHANNELS: usize = 8;
const QOA_LMS_LEN: usize = 4;

const QUANT_TAB: [i32; 17] = [7, 7, 7, 5, 5, 3, 3, 1, 0, 0, 2, 2, 4, 4, 6, 6, 6];
const RECIPROCAL_TAB: [i32; 16] = [
    65536, 9363, 3121, 1457, 781, 475, 311, 216, 156, 117, 90, 71, 57, 47, 39, 32,
];
const DEQUANT_TAB: [[i32; 8]; 16] = [
    [1, -1, 3, -3, 5, -5, 7, -7],
    [5, -5, 18, -18, 32, -32, 49, -49],
    [16, -16, 53, -53, 95, -95, 147, -147],
    [34, -34, 113, -113, 203, -203, 315, -315],
    [63, -63, 210, -210, 378, -378, 588, -588],
    [104, -104, 345, -345, 621, -621, 966, -966],
    [158, -158, 528, -528, 950, -950, 1477, -1477],
    [228, -228, 760, -760, 1368, -1368, 2128, -2128],
    [316, -316, 1053, -1053, 1895, -1895, 2947, -2947],
    [422, -422, 1405, -1405, 2529, -2529, 3934, -3934],
    [548, -548, 1828, -1828, 3290, -3290, 5117, -5117],
    [696, -696, 2320, -2320, 4176, -4176, 6496, -6496],
    [868, -868, 2893, -2893, 5207, -5207, 8099, -8099],
    [1064, -1064, 3548, -3548, 6386, -6386, 9933, -9933],
    [1286, -1286, 4288, -4288, 7718, -7718, 12005, -12005],
    [1536, -1536, 5120, -5120, 9216, -9216, 14336, -14336],
];

/// Errors from encoding or decoding QOA audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QoaError {
    /// Input is shorter than the 8-byte file header or 8-byte frame header.
    Truncated,
    /// File does not start with `qoaf`.
    BadMagic,
    /// Channel count is 0 or > 8, or sample rate is 0.
    InvalidFormat,
    /// Frame header disagrees with file header or has invalid frame size.
    InvalidFrame,
}

impl fmt::Display for QoaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QoaError::Truncated => write!(f, "unexpected end of QOA data"),
            QoaError::BadMagic => write!(f, "not a QOA file (missing 'qoaf' magic)"),
            QoaError::InvalidFormat => write!(f, "invalid QOA channel count or sample rate"),
            QoaError::InvalidFrame => write!(f, "invalid QOA frame header or size"),
        }
    }
}

impl std::error::Error for QoaError {}

/// Decoded QOA stream metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QoaHeader {
    /// Number of channels (`1..=8`).
    pub channels: u8,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Total samples per channel (`0` when streaming).
    pub total_samples: u32,
}

/// Decoded planar `f32` audio from a QOA stream.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedQoa {
    /// Stream metadata.
    pub header: QoaHeader,
    /// Planar `f32` channels in `[-1.0, 1.0]`.
    pub channels: Vec<Vec<f32>>,
    /// Frames per channel.
    pub frames: usize,
}

#[derive(Clone, Copy, Default)]
struct Lms {
    history: [i32; QOA_LMS_LEN],
    weights: [i32; QOA_LMS_LEN],
}

impl Lms {
    #[inline]
    fn predict(&self) -> i32 {
        let mut pred = 0i32;
        for i in 0..QOA_LMS_LEN {
            pred = pred.wrapping_add(self.weights[i].wrapping_mul(self.history[i]));
        }
        pred >> 13
    }

    #[inline]
    fn update(&mut self, sample: i32, residual: i32) {
        let delta = residual >> 4;
        for i in 0..QOA_LMS_LEN {
            self.weights[i] = self.weights[i].wrapping_add(if self.history[i] < 0 {
                -delta
            } else {
                delta
            });
        }
        for i in 0..(QOA_LMS_LEN - 1) {
            self.history[i] = self.history[i + 1];
        }
        self.history[QOA_LMS_LEN - 1] = sample;
    }
}

#[inline]
fn clamp_i16(v: i32) -> i32 {
    v.clamp(-32768, 32767)
}

#[inline]
fn div_round(v: i32, scalefactor: i32) -> i32 {
    let recip = i64::from(RECIPROCAL_TAB[scalefactor as usize]);
    let n = ((i64::from(v) * recip + (1 << 15)) >> 16) as i32;
    n + i32::from(v > 0) - i32::from(v < 0) - i32::from(n > 0) + i32::from(n < 0)
}

/// Parses the 8-byte QOA file header.
pub fn parse_header(bytes: &[u8]) -> Result<QoaHeader, QoaError> {
    if bytes.len() < 8 {
        return Err(QoaError::Truncated);
    }
    if bytes[0..4] != QOA_MAGIC {
        return Err(QoaError::BadMagic);
    }
    let total_samples = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    // Peek first frame header for channels & sample rate
    if bytes.len() < 16 {
        return Err(QoaError::Truncated);
    }
    let channels = bytes[8];
    let sample_rate = u32::from_be_bytes([0, bytes[9], bytes[10], bytes[11]]);
    if channels == 0 || usize::from(channels) > QOA_MAX_CHANNELS || sample_rate == 0 {
        return Err(QoaError::InvalidFormat);
    }
    Ok(QoaHeader {
        channels,
        sample_rate,
        total_samples,
    })
}

/// Returns the byte offset of the QOA frame containing `sample_index` (O(1) seek for fixed-rate streams).
pub fn frame_byte_offset(channels: u8, sample_index: u32) -> Result<usize, QoaError> {
    if channels == 0 || usize::from(channels) > QOA_MAX_CHANNELS {
        return Err(QoaError::InvalidFormat);
    }
    let frame_idx = (sample_index as usize) / QOA_FRAME_LEN;
    let max_frame_bytes = 8 + usize::from(channels) * (16 + QOA_SLICES_PER_FRAME * 8);
    Ok(8 + frame_idx * max_frame_bytes)
}

/// Encodes planar `f32` channels into a QOA byte buffer.
pub fn encode_qoa(channels: &[&[f32]], sample_rate: u32) -> Result<Vec<u8>, QoaError> {
    if channels.is_empty()
        || channels.len() > QOA_MAX_CHANNELS
        || sample_rate == 0
        || sample_rate > 0x00FF_FFFF
    {
        return Err(QoaError::InvalidFormat);
    }
    let num_ch = channels.len();
    let total_samples = channels[0].len();
    if channels.iter().any(|c| c.len() != total_samples) || total_samples > u32::MAX as usize {
        return Err(QoaError::InvalidFormat);
    }

    let num_frames = total_samples.div_ceil(QOA_FRAME_LEN);
    let mut out = Vec::with_capacity(
        8 + num_frames * (8 + num_ch * (16 + QOA_SLICES_PER_FRAME * 8)),
    );
    out.extend_from_slice(&QOA_MAGIC);
    out.extend_from_slice(&(total_samples as u32).to_be_bytes());

    let mut lms = [Lms::default(); QOA_MAX_CHANNELS];
    for c in &mut lms[..num_ch] {
        c.weights = [0, 0, -(1 << 13), 1 << 14];
    }

    let mut sample_idx = 0usize;
    while sample_idx < total_samples {
        let frame_samples = (total_samples - sample_idx).min(QOA_FRAME_LEN);
        let slices = frame_samples.div_ceil(QOA_SLICE_LEN);
        let frame_size = 8 + num_ch * (16 + slices * 8);

        let sr_bytes = sample_rate.to_be_bytes();
        out.push(num_ch as u8);
        out.extend_from_slice(&sr_bytes[1..4]);
        out.extend_from_slice(&(frame_samples as u16).to_be_bytes());
        out.extend_from_slice(&(frame_size as u16).to_be_bytes());

        for l in &lms[..num_ch] {
            for &h in &l.history {
                out.extend_from_slice(&(h as i16).to_be_bytes());
            }
            for &w in &l.weights {
                out.extend_from_slice(&(w as i16).to_be_bytes());
            }
        }

        for slice_idx in 0..slices {
            let slice_start = sample_idx + slice_idx * QOA_SLICE_LEN;
            let slice_len = (sample_idx + frame_samples - slice_start).min(QOA_SLICE_LEN);
            for (ch, ch_buf) in channels.iter().enumerate() {
                let mut best_rank = u64::MAX;
                let mut best_lms = lms[ch];
                let mut best_slice = 0u64;

                for sf_idx in 0..16i32 {
                    let mut cur_lms = lms[ch];
                    let mut slice_word = (sf_idx as u64) << 60;
                    let mut cur_rank = 0u64;

                    for i in 0..slice_len {
                        let raw = (ch_buf[slice_start + i].clamp(-1.0, 1.0) * 32767.0).round() as i32;
                        let pred = cur_lms.predict();
                        let residual = raw - pred;
                        let scaled = div_round(residual, sf_idx);
                        let clamped = scaled.clamp(-8, 8);
                        let quantized = QUANT_TAB[(clamped + 8) as usize];
                        let dequantized = DEQUANT_TAB[sf_idx as usize][quantized as usize];
                        let reconstructed = clamp_i16(pred + dequantized);

                        let weights_penalty = ((cur_lms.weights[0] * cur_lms.weights[0]
                            + cur_lms.weights[1] * cur_lms.weights[1]
                            + cur_lms.weights[2] * cur_lms.weights[2]
                            + cur_lms.weights[3] * cur_lms.weights[3])
                            >> 18)
                            .max(0) as u64;
                        let err = i64::from(raw - reconstructed);
                        cur_rank = cur_rank.saturating_add((err * err) as u64 + weights_penalty);
                        if cur_rank >= best_rank {
                            break;
                        }

                        cur_lms.update(reconstructed, dequantized);
                        slice_word |= (quantized as u64) << ((QOA_SLICE_LEN - 1 - i) * 3);
                    }

                    if cur_rank < best_rank {
                        best_rank = cur_rank;
                        best_lms = cur_lms;
                        best_slice = slice_word;
                    }
                }

                lms[ch] = best_lms;
                out.extend_from_slice(&best_slice.to_be_bytes());
            }
        }
        sample_idx += frame_samples;
    }

    Ok(out)
}

/// Decodes a complete QOA file in memory into planar `f32` channels.
pub fn decode_qoa(bytes: &[u8]) -> Result<DecodedQoa, QoaError> {
    let header = parse_header(bytes)?;
    let num_ch = usize::from(header.channels);
    let mut channels = vec![Vec::with_capacity(header.total_samples as usize); num_ch];

    let mut pos = 8usize;
    let mut lms = [Lms::default(); QOA_MAX_CHANNELS];

    while pos < bytes.len() {
        if pos + 8 > bytes.len() {
            return Err(QoaError::Truncated);
        }
        let ch = bytes[pos];
        let sr = u32::from_be_bytes([0, bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        let frame_samples = usize::from(u16::from_be_bytes([bytes[pos + 4], bytes[pos + 5]]));
        let frame_size = usize::from(u16::from_be_bytes([bytes[pos + 6], bytes[pos + 7]]));

        if ch != header.channels || sr != header.sample_rate || frame_samples > QOA_FRAME_LEN {
            return Err(QoaError::InvalidFrame);
        }
        if pos + frame_size > bytes.len() || frame_size < 8 + num_ch * 16 {
            return Err(QoaError::Truncated);
        }

        let mut p = pos + 8;
        for l in &mut lms[..num_ch] {
            for h in &mut l.history {
                *h = i32::from(i16::from_be_bytes([bytes[p], bytes[p + 1]]));
                p += 2;
            }
            for w in &mut l.weights {
                *w = i32::from(i16::from_be_bytes([bytes[p], bytes[p + 1]]));
                p += 2;
            }
        }

        let slices = frame_samples.div_ceil(QOA_SLICE_LEN);
        for slice_idx in 0..slices {
            let slice_len = (frame_samples - slice_idx * QOA_SLICE_LEN).min(QOA_SLICE_LEN);
            for (c, out_ch) in channels.iter_mut().enumerate() {
                if p + 8 > pos + frame_size {
                    return Err(QoaError::Truncated);
                }
                let mut slice = u64::from_be_bytes([
                    bytes[p],
                    bytes[p + 1],
                    bytes[p + 2],
                    bytes[p + 3],
                    bytes[p + 4],
                    bytes[p + 5],
                    bytes[p + 6],
                    bytes[p + 7],
                ]);
                p += 8;

                let sf_idx = ((slice >> 60) & 0x0F) as usize;
                slice <<= 4;
                for _ in 0..slice_len {
                    let quantized = ((slice >> 61) & 0x07) as usize;
                    slice <<= 3;
                    let pred = lms[c].predict();
                    let dequantized = DEQUANT_TAB[sf_idx][quantized];
                    let sample = clamp_i16(pred + dequantized);
                    lms[c].update(sample, dequantized);
                    out_ch.push(sample as f32 / 32768.0);
                }
            }
        }
        pos += frame_size;
    }

    let frames = channels.first().map_or(0, Vec::len);
    Ok(DecodedQoa {
        header,
        channels,
        frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_sine_and_o1_seek_offset() {
        let rate = 48_000u32;
        let len = 10_240usize; // exactly 2 QOA frames
        let left: Vec<f32> = (0..len)
            .map(|i| 0.6 * (i as f32 * 440.0 / rate as f32 * core::f32::consts::TAU).sin())
            .collect();
        let right: Vec<f32> = (0..len)
            .map(|i| 0.4 * (i as f32 * 660.0 / rate as f32 * core::f32::consts::TAU).sin())
            .collect();

        let encoded = encode_qoa(&[&left, &right], rate).unwrap();
        // ~3.2 bits/sample vs 16-bit PCM (40_960 bytes) -> should be < 9_500 bytes
        assert!(encoded.len() < 9_500, "got {} bytes", encoded.len());

        let decoded = decode_qoa(&encoded).unwrap();
        assert_eq!(decoded.header.channels, 2);
        assert_eq!(decoded.header.sample_rate, rate);
        assert_eq!(decoded.frames, len);

        let max_err = left
            .iter()
            .zip(&decoded.channels[0])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_err < 0.01, "max reconstruction error {max_err}");

        // Frame 1 starts at sample 5120
        let off = frame_byte_offset(2, 5_120).unwrap();
        assert_eq!(&encoded[off..off + 1], &[2]); // channel count in frame 1 header
    }

    #[test]
    fn multistem_8_channel_qoa_fixture_compression_and_seek() {
        let rate = 48_000u32;
        let frames_per_stem = QOA_FRAME_LEN * 4; // 20,480 samples (~0.43s x 8 stems)
        let freqs = [55.0f32, 110.0, 220.0, 330.0, 440.0, 554.37, 659.25, 880.0];
        let stems: Vec<Vec<f32>> = freqs
            .iter()
            .enumerate()
            .map(|(ch, &f)| {
                (0..frames_per_stem)
                    .map(|i| {
                        let t = i as f32 / rate as f32;
                        let env = if ch == 1 {
                            // Kick-like transient with 1ms attack + exponential decay every 4096 samples
                            let pos = (i % 4096) as f32;
                            0.65 * (1.0 - (-pos / 48.0).exp()) * (-pos / 600.0).exp()
                        } else {
                            0.55
                        };
                        env * (t * f * core::f32::consts::TAU).sin()
                    })
                    .collect()
            })
            .collect();
        let stem_refs: Vec<&[f32]> = stems.iter().map(Vec::as_slice).collect();

        let encoded = encode_qoa(&stem_refs, rate).unwrap();
        let pcm_16bit_bytes = frames_per_stem * 8 * 2; // 327,680 bytes
        // ~3.2 bits/sample (~5x smaller than 16-bit PCM)
        assert!(
            encoded.len() < pcm_16bit_bytes / 4,
            "expected >4x compression, got {} vs {}",
            encoded.len(),
            pcm_16bit_bytes
        );

        let decoded = decode_qoa(&encoded).unwrap();
        assert_eq!(decoded.header.channels, 8);
        assert_eq!(decoded.header.sample_rate, rate);
        assert_eq!(decoded.frames, frames_per_stem);

        for (ch, orig) in stems.iter().enumerate() {
            let mut sum_sq = 0.0f64;
            let mut max_err = 0.0f32;
            for (&a, &b) in orig.iter().zip(&decoded.channels[ch]) {
                let d = (a - b).abs();
                max_err = max_err.max(d);
                sum_sq += f64::from(d) * f64::from(d);
            }
            let rms_err = (sum_sq / orig.len() as f64).sqrt();
            assert!(max_err < 0.05, "stem {ch} max error {max_err}");
            assert!(rms_err < 0.01, "stem {ch} rms error {rms_err}");
        }

        // O(1) seek offset to frame 2 (sample 10,240)
        let off = frame_byte_offset(8, (QOA_FRAME_LEN * 2) as u32).unwrap();
        assert_eq!(encoded[off], 8);
    }

    #[test]
    fn qoa_partial_final_frame_seek_and_signed_extrema_rounding() {
        let rate = 48_000u32;
        let total_len = QOA_FRAME_LEN * 3 + 500; // 3 full frames + partial final frame
        let mut ch0 = vec![0.0f32; total_len];
        let mut ch1 = vec![0.0f32; total_len];
        for (i, (s0, s1)) in ch0.iter_mut().zip(ch1.iter_mut()).enumerate() {
            *s0 = 0.5 * (i as f32 * 330.0 / rate as f32 * core::f32::consts::TAU).sin();
            *s1 = -0.5 * (i as f32 * 220.0 / rate as f32 * core::f32::consts::TAU).sin();
        }
        // Inject signed extrema, out-of-range clamps, signed zero, and NaN in the partial tail
        ch0[0] = 1.0;
        ch0[1] = -1.0;
        ch0[2] = 1.5;
        ch0[3] = -1.5;
        ch0[4] = -0.0;
        ch0[5] = f32::NAN;
        ch1[total_len - 1] = -1.0;

        let encoded = encode_qoa(&[&ch0, &ch1], rate).unwrap();
        let decoded = decode_qoa(&encoded).unwrap();
        assert_eq!(decoded.frames, total_len);
        assert!(decoded.channels[0].iter().all(|s| s.is_finite() && *s >= -1.0 && *s <= 1.0));
        assert!(decoded.channels[1].iter().all(|s| s.is_finite() && *s >= -1.0 && *s <= 1.0));

        // Seek to final partial frame (frame 3)
        let partial_off = frame_byte_offset(2, (QOA_FRAME_LEN * 3) as u32).unwrap();
        assert_eq!(encoded[partial_off], 2);
        let partial_samples = u16::from_be_bytes([encoded[partial_off + 4], encoded[partial_off + 5]]);
        assert_eq!(partial_samples, 500);
    }
}
