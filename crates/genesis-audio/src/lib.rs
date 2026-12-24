//! Audio output abstraction for the Genesis emulator.
//!
//! Provides `AudioOut` trait and two implementations:
//!   `CpalOut`  — real-time output via the system default audio device (cpal)
//!   `NullOut`  — silent, zero-overhead sink used in headless / trace mode
//!
//! # Sample convention
//! All callers push **interleaved signed 16-bit PCM** (L, R, L, R, …).
//! The number of i16 values per video frame is:
//!   `sample_rate() * channels() / fps`
//! where fps ≈ 60 for NTSC.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

// ── Public trait ──────────────────────────────────────────────────────────────

/// Sink for 16-bit interleaved PCM audio.
pub trait AudioOut {
    /// Push interleaved stereo i16 samples.
    /// Non-blocking: if the internal buffer is full the oldest samples are
    /// silently dropped to avoid stalling the emulation loop.
    fn push_samples(&mut self, samples: &[i16]);

    /// Negotiated sample rate of the open device (e.g. 44100 or 48000).
    fn sample_rate(&self) -> u32;

    /// Number of channels in the output stream (always 2 for stereo).
    fn channels(&self) -> u16;
}

// ── NullOut ───────────────────────────────────────────────────────────────────

/// Silent sink — discards every sample, zero overhead.
pub struct NullOut;

impl AudioOut for NullOut {
    fn push_samples(&mut self, _: &[i16]) {}
    fn sample_rate(&self) -> u32 { 44100 }
    fn channels(&self) -> u16 { 2 }
}

// ── CpalOut ───────────────────────────────────────────────────────────────────

/// Live playback via cpal (system default output device).
///
/// An `Arc<Mutex<VecDeque<i16>>>` is shared between the emulator (writer)
/// and the cpal callback thread (reader).  The lock contention is minimal —
/// the emulator holds the lock once per frame (~16 ms) to extend the deque,
/// while the callback holds it briefly per callback quantum (~5 ms).
pub struct CpalOut {
    shared:      Arc<Mutex<VecDeque<i16>>>,
    _stream:     cpal::Stream,   // kept alive; drop stops playback
    sample_rate: u32,
    channels:    u16,
    /// Maximum samples kept in the buffer (~200 ms of audio).
    max_samples: usize,
}

impl AudioOut for CpalOut {
    fn push_samples(&mut self, samples: &[i16]) {
        let Ok(mut q) = self.shared.try_lock() else { return };
        // Keep the buffer bounded: drop oldest samples if overfull.
        let need = q.len().saturating_add(samples.len());
        if need > self.max_samples {
            let drop = need - self.max_samples;
            q.drain(..drop);
        }
        q.extend(samples.iter().copied());
    }

    fn sample_rate(&self) -> u32 { self.sample_rate }
    fn channels(&self) -> u16 { self.channels }
}

// ── Factory ───────────────────────────────────────────────────────────────────

/// Open the default system audio output.
///
/// Returns `CpalOut` on success.  On any failure (no device, unsupported
/// format, driver error) prints a warning and returns `NullOut` so the rest
/// of the emulator keeps running silently.
pub fn open_default() -> Box<dyn AudioOut> {
    match try_open_cpal() {
        Ok(out) => {
            eprintln!(
                "[audio] opened: {}Hz × {} ch",
                out.sample_rate, out.channels
            );
            Box::new(out)
        }
        Err(e) => {
            eprintln!("[audio] cannot open audio device ({e}) — running silent");
            Box::new(NullOut)
        }
    }
}

// ── Internal cpal setup ───────────────────────────────────────────────────────

fn try_open_cpal() -> Result<CpalOut, Box<dyn std::error::Error>> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host   = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("no default audio output device")?;

    let supported = device.default_output_config()?;
    let sample_rate = supported.sample_rate().0;
    let channels    = supported.channels();
    let fmt         = supported.sample_format();
    let stream_cfg: cpal::StreamConfig = supported.into();

    // ~200 ms of audio at the negotiated rate.
    let max_samples = (sample_rate as usize * channels as usize / 5)
        .next_power_of_two();

    let shared: Arc<Mutex<VecDeque<i16>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(max_samples)));

    let stream = make_stream(&device, &stream_cfg, fmt, Arc::clone(&shared))?;
    stream.play()?;

    Ok(CpalOut { shared, _stream: stream, sample_rate, channels, max_samples })
}

/// Build a cpal output stream that drains from `shared` on the audio thread.
fn make_stream(
    device:  &cpal::Device,
    config:  &cpal::StreamConfig,
    fmt:     cpal::SampleFormat,
    shared:  Arc<Mutex<VecDeque<i16>>>,
) -> Result<cpal::Stream, Box<dyn std::error::Error>> {
    use cpal::traits::DeviceTrait;
    use cpal::SampleFormat;

    let err_fn = |e: cpal::StreamError| eprintln!("[audio] stream error: {e}");

    let stream = match fmt {
        SampleFormat::I16 => {
            let buf = shared;
            device.build_output_stream(
                config,
                move |data: &mut [i16], _| drain_i16(&buf, data),
                err_fn,
                None,
            )?
        }

        SampleFormat::F32 => {
            let buf = shared;
            device.build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    let mut tmp = vec![0i16; data.len()];
                    drain_i16(&buf, &mut tmp);
                    for (out, s) in data.iter_mut().zip(&tmp) {
                        *out = *s as f32 / 32_768.0;
                    }
                },
                err_fn,
                None,
            )?
        }

        other => {
            return Err(format!("unsupported cpal sample format: {other:?}").into());
        }
    };

    Ok(stream)
}

/// Pull up to `data.len()` samples from `buf` into `data`; zero-fill the rest.
fn drain_i16(buf: &Mutex<VecDeque<i16>>, data: &mut [i16]) {
    let mut q = buf.lock().unwrap_or_else(|p| p.into_inner());
    let avail = q.len().min(data.len());
    // VecDeque may wrap around; copy from each contiguous slice.
    let (a, b) = q.as_slices();
    let from_a = avail.min(a.len());
    data[..from_a].copy_from_slice(&a[..from_a]);
    let from_b = avail - from_a;
    data[from_a..avail].copy_from_slice(&b[..from_b]);
    q.drain(..avail);
    data[avail..].fill(0); // silence if buffer ran dry
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_out_accepts_samples_silently() {
        let mut out = NullOut;
        out.push_samples(&[1, 2, 3, 4]);
        assert_eq!(out.sample_rate(), 44100);
        assert_eq!(out.channels(), 2);
    }

    #[test]
    fn drain_fills_silence_when_empty() {
        let buf: Mutex<VecDeque<i16>> = Mutex::new(VecDeque::new());
        let mut data = [0xABi16; 8];
        drain_i16(&buf, &mut data);
        assert!(data.iter().all(|&s| s == 0), "empty buffer should produce silence");
    }

    #[test]
    fn drain_copies_then_silences() {
        let buf: Mutex<VecDeque<i16>> = Mutex::new(VecDeque::from(vec![10, 20, 30]));
        let mut data = [0i16; 6];
        drain_i16(&buf, &mut data);
        assert_eq!(data, [10, 20, 30, 0, 0, 0]);
    }

    #[test]
    fn push_samples_drops_oldest_when_full() {
        // Build a CpalOut with a tiny max_samples so we can observe the cap.
        // We bypass open_default() and construct directly for this unit test.
        let max = 4usize;
        let shared: Arc<Mutex<VecDeque<i16>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        // Build a dummy stream-less CpalOut by constructing manually.
        // (We only test push_samples, not the stream itself.)
        struct FakeCpalOut {
            shared:      Arc<Mutex<VecDeque<i16>>>,
            sample_rate: u32,
            channels:    u16,
            max_samples: usize,
        }
        impl AudioOut for FakeCpalOut {
            fn push_samples(&mut self, samples: &[i16]) {
                let Ok(mut q) = self.shared.try_lock() else { return };
                let need = q.len().saturating_add(samples.len());
                if need > self.max_samples {
                    let drop = need - self.max_samples;
                    q.drain(..drop);
                }
                q.extend(samples.iter().copied());
            }
            fn sample_rate(&self) -> u32 { self.sample_rate }
            fn channels(&self) -> u16 { self.channels }
        }

        let mut out = FakeCpalOut {
            shared: Arc::clone(&shared),
            sample_rate: 44100,
            channels: 2,
            max_samples: max,
        };

        out.push_samples(&[1, 2, 3, 4]);
        out.push_samples(&[5, 6]); // should drop [1,2] to stay at cap=4
        let q = shared.lock().unwrap();
        assert_eq!(q.len(), max, "buffer should not exceed max_samples");
        assert_eq!(q[0], 3, "oldest samples dropped, [3,4,5,6] remain");
    }

    #[test]
    fn samples_per_frame_at_common_rates() {
        for &rate in &[44100u32, 48000] {
            let channels = 2u16;
            let per_frame = rate as usize * channels as usize / 60;
            // NTSC: ~1470 at 44100Hz stereo / ~1600 at 48000Hz stereo
            assert!(
                per_frame >= 1400 && per_frame <= 1700,
                "unexpected per_frame={per_frame} for rate={rate}"
            );
        }
    }
}
