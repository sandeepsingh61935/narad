//! Optional RNNoise (FR-AUD-5) via `nnnoiseless`.
//!
//! The crate wants 48 kHz frames of `DenoiseState::FRAME_SIZE` (480) in the
//! signed 16-bit range. Capture and ASR stay at 16 kHz mono f32; this module
//! adapts only at that boundary.

use nnnoiseless::DenoiseState;

use crate::audio::{resample_to_16k, TARGET_SAMPLE_RATE};

const RNNOISE_RATE: i32 = 48_000;
/// `nnnoiseless` treats f32 samples as i16 PCM, not [-1, 1].
const I16_SCALE: f32 = 32768.0;
/// 10 ms at 16 kHz = 160 samples, matching `DenoiseState::FRAME_SIZE` (480) at 48 kHz.
const FRAME_16K: usize = DenoiseState::FRAME_SIZE / 3;

/// First-order IIR high-pass filter (~80 Hz at 16 kHz) to remove DC offset and low-frequency rumble.
#[derive(Debug, Clone)]
pub struct HighPassFilter {
    alpha: f32,
    prev_in: f32,
    prev_out: f32,
}

impl Default for HighPassFilter {
    fn default() -> Self {
        Self::new(80.0, TARGET_SAMPLE_RATE as f32)
    }
}

impl HighPassFilter {
    pub fn new(cutoff_hz: f32, sample_rate_hz: f32) -> Self {
        let dt = 1.0 / sample_rate_hz.max(1.0);
        let rc = 1.0 / (2.0 * std::f32::consts::PI * cutoff_hz.max(1.0));
        let alpha = rc / (rc + dt);
        Self {
            alpha,
            prev_in: 0.0,
            prev_out: 0.0,
        }
    }

    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        for x in samples {
            let y = self.alpha * (self.prev_out + *x - self.prev_in);
            self.prev_in = *x;
            self.prev_out = y;
            *x = y;
        }
    }
}

/// Stateful incremental 16 kHz denoiser (80 Hz HPF + RNNoise RNN state kept across live capture reads).
pub struct StreamingDenoiser {
    hpf: HighPassFilter,
    state: Box<DenoiseState<'static>>,
    pending_16k: Vec<f32>,
}

impl Default for StreamingDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingDenoiser {
    pub fn new() -> Self {
        Self {
            hpf: HighPassFilter::default(),
            state: DenoiseState::new(),
            pending_16k: Vec::with_capacity(FRAME_16K * 2),
        }
    }

    /// Filter and denoise an incoming 16 kHz mono chunk, returning all complete 10 ms denoised frames.
    pub fn process_chunk(&mut self, samples: &[f32]) -> Vec<f32> {
        if samples.is_empty() {
            return Vec::new();
        }
        let mut hp = samples.to_vec();
        self.hpf.process_in_place(&mut hp);
        self.pending_16k.extend_from_slice(&hp);

        let complete_frames = self.pending_16k.len() / FRAME_16K;
        if complete_frames == 0 {
            return Vec::new();
        }

        let mut out = Vec::with_capacity(complete_frames * FRAME_16K);
        let mut out_buf = [0.0f32; DenoiseState::FRAME_SIZE];
        let consumed = complete_frames * FRAME_16K;

        for frame_16k in self.pending_16k[..consumed].chunks_exact(FRAME_16K) {
            let mut up = upsample_16k_to_48k(frame_16k);
            for s in &mut up {
                *s = (*s * I16_SCALE).clamp(-32768.0, 32767.0);
            }
            self.state.process_frame(&mut out_buf, &up);
            for s in &mut out_buf {
                *s /= I16_SCALE;
            }
            let down = resample_to_16k(&out_buf, RNNOISE_RATE);
            out.extend_from_slice(&fit_len(down, FRAME_16K));
        }

        self.pending_16k.drain(..consumed);
        out
    }

    /// Flush any final sub-10 ms remainder at capture stop, preserving exact residual sample length.
    pub fn flush(&mut self) -> Vec<f32> {
        let rem = self.pending_16k.len();
        if rem == 0 {
            return Vec::new();
        }
        let mut padded = std::mem::take(&mut self.pending_16k);
        padded.resize(FRAME_16K, 0.0);
        let mut up = upsample_16k_to_48k(&padded);
        for s in &mut up {
            *s = (*s * I16_SCALE).clamp(-32768.0, 32767.0);
        }
        let mut out_buf = [0.0f32; DenoiseState::FRAME_SIZE];
        self.state.process_frame(&mut out_buf, &up);
        for s in &mut out_buf {
            *s /= I16_SCALE;
        }
        let down = resample_to_16k(&out_buf, RNNOISE_RATE);
        fit_len(down, rem)
    }
}

/// `false` returns `samples` with no denoise pass (FR-AUD-5 default).
pub fn apply(samples: Vec<f32>, enabled: bool) -> Vec<f32> {
    if !enabled {
        return samples;
    }
    suppress_16k(&samples)
}

/// Run `nnnoiseless` on 16 kHz mono PCM. Output length and rate match `samples`.
pub fn suppress_16k(samples: &[f32]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mut hp = samples.to_vec();
    HighPassFilter::default().process_in_place(&mut hp);
    let mut up = upsample_16k_to_48k(&hp);
    let up_len = up.len();
    for sample in &mut up {
        *sample = (*sample * I16_SCALE).clamp(-32768.0, 32767.0);
    }
    let frame = DenoiseState::FRAME_SIZE;
    let rem = up.len() % frame;
    if rem != 0 {
        up.resize(up.len() + (frame - rem), 0.0);
    }
    let mut state = DenoiseState::new();
    let mut out_buf = [0.0f32; DenoiseState::FRAME_SIZE];
    let mut denoised_48k = Vec::with_capacity(up.len());
    for chunk in up.chunks_exact(frame) {
        state.process_frame(&mut out_buf, chunk);
        denoised_48k.extend_from_slice(&out_buf);
    }
    denoised_48k.truncate(up_len);
    for sample in &mut denoised_48k {
        *sample /= I16_SCALE;
    }
    let down = resample_to_16k(&denoised_48k, RNNOISE_RATE);
    if down.len() == samples.len() {
        return down;
    }
    // Rate conversion can round off by one sample. Keep the recognizer's length.
    fit_len(down, samples.len())
}

/// 16 kHz → 48 kHz, sample 0 of each triplet on the original grid.
fn upsample_16k_to_48k(samples: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(samples.len() * 3);
    for i in 0..samples.len() {
        let a = samples[i];
        let b = samples.get(i + 1).copied().unwrap_or(a);
        out.push(a);
        out.push(a + (b - a) / 3.0);
        out.push(a + (b - a) * (2.0 / 3.0));
    }
    debug_assert_eq!(RNNOISE_RATE / TARGET_SAMPLE_RATE, 3);
    out
}

fn fit_len(mut samples: Vec<f32>, len: usize) -> Vec<f32> {
    if samples.len() > len {
        samples.truncate(len);
        return samples;
    }
    samples.resize(len, 0.0);
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_leaves_samples_unchanged() {
        let samples = vec![0.1f32, -0.25, 0.0, 0.5, -1.0];
        assert_eq!(apply(samples.clone(), false), samples);
    }

    #[test]
    fn on_invokes_denoise_for_a_short_buffer() {
        // Shorter than one 10 ms RNNoise frame (160 samples at 16 kHz).
        let samples: Vec<f32> = (0..32).map(|i| (i as f32 * 0.35).sin() * 0.4).collect();
        let denoised = suppress_16k(&samples);
        assert_eq!(apply(samples.clone(), true), denoised);
        assert_eq!(denoised.len(), samples.len());
        assert!(denoised.iter().all(|sample| sample.is_finite()));
        assert_ne!(denoised, samples);
    }

    #[test]
    fn empty_stays_empty_when_enabled() {
        assert!(apply(Vec::new(), true).is_empty());
    }

    #[test]
    fn streaming_denoiser_strips_dc_and_preserves_total_sample_count() {
        let mut hpf = HighPassFilter::default();
        let mut dc = vec![0.25f32; 2000];
        hpf.process_in_place(&mut dc);
        assert!(
            dc.last().copied().unwrap_or(1.0).abs() < 0.01,
            "80 Hz HPF must decay pure DC offset toward zero"
        );

        let mut streaming = StreamingDenoiser::new();
        let input: Vec<f32> = (0..1000)
            .map(|i| 0.05 + (i as f32 * 0.12).sin() * 0.25)
            .collect();
        let mut out = Vec::new();
        for chunk in input.chunks(123) {
            out.extend_from_slice(&streaming.process_chunk(chunk));
        }
        out.extend_from_slice(&streaming.flush());
        assert_eq!(out.len(), input.len());
        assert!(out.iter().all(|s| s.is_finite()));
    }
}
