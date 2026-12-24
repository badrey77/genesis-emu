//! SN76489 Programmable Sound Generator.
//!
//! The Genesis contains a Texas Instruments SN76489 PSG clocked at 3.579545 MHz.
//! It provides four channels:
//!   Channels 0–2: square-wave tone generators
//!   Channel 3:    noise generator (periodic or white noise via 16-bit LFSR)
//!
//! # Command byte format
//! Each byte written to the PSG port follows one of two formats:
//!
//! **Latch byte** (bit 7 = 1):
//!   `1 C1 C0 T D3 D2 D1 D0`
//!   C1:C0 = channel (0–3), T = type (0=frequency, 1=volume), D3:D0 = data
//!
//! **Data byte** (bit 7 = 0):
//!   `0 0 D5 D4 D3 D2 D1 D0`
//!   Upper 6 bits of the most recently latched tone channel's frequency register.
//!
//! # Tone frequency
//!   internal_clock = 3,579,545 / 16 ≈ 223,722 Hz
//!   frequency      = internal_clock / (2 × N),  N = 10-bit period register
//!
//! # Volume (attenuation)
//!   4-bit level; 0 = full volume, 15 = muted.  Each step is 2 dB of attenuation.

use serde::{Deserialize, Serialize};

/// SN76489 internal clock: master clock / 16.
const PSG_CLOCK: f64 = 3_579_545.0 / 16.0; // ≈ 223,722 Hz

/// Amplitude table: attenuation level 0–15 → signed 16-bit peak amplitude.
/// Derived from 8191 × 10^(−2n/20) dB for n = 0..14; level 15 = mute.
/// Four channels summed stay within i16 range (4 × 8191 = 32764 < 32767).
const VOLUME: [i16; 16] = [
    8191, 6507, 5168, 4105, 3261, 2591, 2058, 1636,
    1299, 1032,  820,  651,  517,  411,  326,    0,
];

/// SN76489 PSG state.
#[derive(Serialize, Deserialize)]
pub struct Psg {
    // ── Tone channels 0–2 ─────────────────────────────────────────────────────
    /// 10-bit period register N; frequency = PSG_CLOCK / (2 × N).
    pub tone_period: [u16; 3],
    /// 4-bit attenuation level (0 = loud, 15 = silent).
    pub tone_vol: [u8; 3],

    // ── Noise channel (channel 3) ─────────────────────────────────────────────
    /// Noise control: bit 2 = FB (0=periodic, 1=white), bits 1:0 = NF (rate select).
    pub noise_ctrl: u8,
    /// 4-bit attenuation level for the noise channel.
    pub noise_vol: u8,

    // ── Synthesis state ───────────────────────────────────────────────────────
    /// Fractional phase counter per tone channel, in PSG clock ticks.
    tone_phase: [f64; 3],
    /// Current polarity of each tone channel's square wave (true = +amplitude).
    tone_out: [bool; 3],
    /// Fractional phase counter for the noise clock.
    noise_phase: f64,
    /// Current output bit of the LFSR (the bit driving the noise DAC).
    noise_out: bool,
    /// 16-bit linear feedback shift register for noise generation.
    lfsr: u16,

    // ── Command parser state ──────────────────────────────────────────────────
    /// Channel addressed by the last latch byte (0–3), for data-byte continuation.
    latched_ch: u8,
    /// Register type addressed by the last latch byte: 0 = frequency, 1 = volume.
    latched_type: u8,
}

impl Psg {
    pub fn new() -> Self {
        Psg {
            // Tone channels start with maximum period and full attenuation (silent).
            tone_period: [0x3FF; 3],
            tone_vol:    [0xF; 3],
            // Noise channel: white noise, slowest rate, silent.
            noise_ctrl: 0x04, // FB=1 (white), NF=00
            noise_vol:  0xF,
            // Synthesis state
            tone_phase: [0.0; 3],
            tone_out:   [false; 3],
            noise_phase: 0.0,
            noise_out:   false,
            lfsr: 0x8000, // hardware reset value
            // Parser
            latched_ch:   0,
            latched_type: 0,
        }
    }

    // ── Command parser ────────────────────────────────────────────────────────

    /// Write one byte to the PSG command port.
    pub fn write(&mut self, byte: u8) {
        if byte & 0x80 != 0 {
            self.write_latch(byte);
        } else {
            self.write_data(byte);
        }
    }

    /// Latch byte: `1 C1 C0 T D3 D2 D1 D0`
    fn write_latch(&mut self, byte: u8) {
        let ch   = (byte >> 5) & 0x03;
        let typ  = (byte >> 4) & 0x01;
        let data = byte & 0x0F;

        self.latched_ch   = ch;
        self.latched_type = typ;

        match ch {
            0 | 1 | 2 => {
                let i = ch as usize;
                if typ == 1 {
                    self.tone_vol[i] = data;
                } else {
                    // Bits [3:0] of the 10-bit period
                    self.tone_period[i] = (self.tone_period[i] & 0x3F0) | data as u16;
                }
            }
            3 => {
                if typ == 1 {
                    self.noise_vol = data;
                } else {
                    // Noise control: bits [2:0]
                    self.noise_ctrl = data & 0x07;
                    // Any noise control write resets the LFSR to its initial value.
                    self.lfsr       = 0x8000;
                    self.noise_phase = 0.0;
                }
            }
            _ => unreachable!(),
        }
    }

    /// Data byte: `0 0 D5 D4 D3 D2 D1 D0` — upper 6 bits of latched tone period.
    fn write_data(&mut self, byte: u8) {
        let data = byte & 0x3F;
        let ch   = self.latched_ch as usize;
        // Data bytes only update tone frequency; volume is fully specified by its latch byte.
        if self.latched_type == 0 && ch < 3 {
            // Bits [9:4] of the 10-bit period
            self.tone_period[ch] = (self.tone_period[ch] & 0x00F) | ((data as u16) << 4);
        }
    }

    // ── Sample generation ─────────────────────────────────────────────────────

    /// Synthesize `n_samples` mono i16 samples at `sample_rate` Hz.
    ///
    /// State (phase counters, LFSR) is preserved across calls so the output
    /// is continuous between frames.
    pub fn generate_samples(&mut self, sample_rate: u32, n_samples: usize) -> Vec<i16> {
        (0..n_samples).map(|_| self.next_sample(sample_rate as f64)).collect()
    }

    /// Synthesize one mono sample at `sample_rate` Hz.
    pub fn next_sample(&mut self, sample_rate: f64) -> i16 {
        let ticks_per_sample = PSG_CLOCK / sample_rate;
        let mut mix = 0i32;

        // ── Tone channels ─────────────────────────────────────────────────
        for ch in 0..3usize {
            let period = self.tone_period[ch] as f64;
            if period >= 1.0 {
                self.tone_phase[ch] += ticks_per_sample;
                // Toggle every N PSG ticks (half-cycle = period).
                while self.tone_phase[ch] >= period {
                    self.tone_phase[ch] -= period;
                    self.tone_out[ch] = !self.tone_out[ch];
                }
            }
            if self.tone_out[ch] {
                mix += VOLUME[self.tone_vol[ch] as usize] as i32;
            }
        }

        // ── Noise channel ─────────────────────────────────────────────────
        let noise_period = self.noise_half_period() as f64;
        self.noise_phase += ticks_per_sample;
        while self.noise_phase >= noise_period {
            self.noise_phase -= noise_period;
            self.advance_lfsr();
        }
        if self.noise_out {
            mix += VOLUME[self.noise_vol as usize] as i32;
        }

        mix.clamp(i16::MIN as i32, i16::MAX as i32) as i16
    }

    /// Half-period of the noise clock in PSG ticks.
    ///
    /// NF bits:  00 = 16 ticks  01 = 32 ticks  10 = 64 ticks  11 = tone ch2 period
    fn noise_half_period(&self) -> u32 {
        match self.noise_ctrl & 0x03 {
            0 => 16,
            1 => 32,
            2 => 64,
            _ => self.tone_period[2].max(1) as u32, // tone channel 2's period
        }
    }

    /// Clock the LFSR by one step and update `noise_out`.
    fn advance_lfsr(&mut self) {
        // Output = current bit 0 (the bit about to shift out).
        self.noise_out = (self.lfsr & 1) != 0;

        // Feedback: periodic (FB=0) = bit 0 only; white (FB=1) = bit 0 XOR bit 3.
        let fb_bit = if self.noise_ctrl & 0x04 != 0 {
            (self.lfsr & 1) ^ ((self.lfsr >> 3) & 1)
        } else {
            self.lfsr & 1
        };

        self.lfsr = (self.lfsr >> 1) | (fb_bit << 15);
    }
}

impl Default for Psg {
    fn default() -> Self { Psg::new() }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── Command parsing ───────────────────────────────────────────────────────

    #[test]
    fn latch_sets_tone_volume() {
        let mut psg = Psg::new();
        // 0x95 = 1_00_1_0101 → ch=0, type=vol, data=5
        psg.write(0x95);
        assert_eq!(psg.tone_vol[0], 5);
    }

    #[test]
    fn latch_sets_tone_period_low_nibble() {
        let mut psg = Psg::new();
        // 0x8A = 1_00_0_1010 → ch=0, type=freq, data=0xA
        psg.write(0x8A);
        assert_eq!(psg.tone_period[0] & 0x00F, 0xA);
    }

    #[test]
    fn data_byte_sets_tone_period_high_bits() {
        let mut psg = Psg::new();
        // Latch: ch=1, type=freq, low nibble = 0x3
        // 0xA3 = 1_01_0_0011 → ch=1, freq, data=3
        psg.write(0xA3);
        // Data byte: upper 6 bits = 0x1F (= 31 decimal)
        // 0x1F = 0_0_0001_1111 → bits [9:4] of period = 0x1F
        psg.write(0x1F);
        // period = (0x1F << 4) | 0x03 = 0x1F3 = 499
        assert_eq!(psg.tone_period[1], 0x1F3);
    }

    #[test]
    fn latch_sets_noise_volume() {
        let mut psg = Psg::new();
        // 0xFF = 1_11_1_1111 → ch=3, type=vol, data=0xF (mute)
        psg.write(0xFF);
        assert_eq!(psg.noise_vol, 0xF);
    }

    #[test]
    fn latch_sets_noise_control_and_resets_lfsr() {
        let mut psg = Psg::new();
        // Dirty the LFSR first
        for _ in 0..10 { psg.advance_lfsr(); }
        assert_ne!(psg.lfsr, 0x8000, "precondition: LFSR advanced");
        // 0xE4 = 1_11_0_0100 → ch=3, type=freq, data=0x4 (FB=1, NF=00)
        psg.write(0xE4);
        assert_eq!(psg.noise_ctrl, 0x04); // white noise, NF=00
        assert_eq!(psg.lfsr, 0x8000, "noise ctrl write must reset LFSR");
    }

    #[test]
    fn channel_2_addressed_by_correct_bits() {
        let mut psg = Psg::new();
        // 0xD0 = 1_10_1_0000 → ch=2, type=vol, data=0
        psg.write(0xD0);
        assert_eq!(psg.tone_vol[2], 0);
        // 0xB5 = 1_01_1_0101 → ch=1, type=vol, data=5
        psg.write(0xB5);
        assert_eq!(psg.tone_vol[1], 5);
        // Channel 2 vol should be unchanged
        assert_eq!(psg.tone_vol[2], 0);
    }

    // ── LFSR ─────────────────────────────────────────────────────────────────

    #[test]
    fn lfsr_initial_output_from_initial_state() {
        let mut psg = Psg::new();
        // Initial LFSR = 0x8000; bit 0 = 0 → noise_out = false after first clock
        psg.advance_lfsr();
        assert!(!psg.noise_out, "bit0 of 0x8000 is 0 → noise_out should be false");
    }

    #[test]
    fn periodic_lfsr_eventually_repeats() {
        let mut psg = Psg::new();
        psg.noise_ctrl = 0x00; // periodic noise
        psg.lfsr = 0x8000;
        let initial = psg.lfsr;
        let mut saw_repeat = false;
        for _ in 0..65536 {
            psg.advance_lfsr();
            if psg.lfsr == initial {
                saw_repeat = true;
                break;
            }
        }
        assert!(saw_repeat, "periodic LFSR must cycle back to its initial state");
    }

    #[test]
    fn white_noise_lfsr_output_is_not_constant() {
        let mut psg = Psg::new();
        psg.noise_ctrl = 0x04; // white noise (FB=1)
        psg.lfsr = 0x8000;
        let mut high_count = 0u32;
        for _ in 0..1024 {
            psg.advance_lfsr();
            if psg.noise_out { high_count += 1; }
        }
        // White noise: roughly 50% of bits should be 1
        assert!(high_count > 300 && high_count < 700,
            "white LFSR output should be roughly 50% high, got {high_count}/1024");
    }

    // ── Sample generation ─────────────────────────────────────────────────────

    #[test]
    fn all_muted_produces_silence() {
        let mut psg = Psg::new(); // default: all channels muted (vol=15)
        let samples = psg.generate_samples(44100, 100);
        assert!(samples.iter().all(|&s| s == 0),
            "all-muted PSG must produce silence");
    }

    #[test]
    fn generate_returns_correct_sample_count() {
        let mut psg = Psg::new();
        let n = 735;
        let samples = psg.generate_samples(44100, n);
        assert_eq!(samples.len(), n);
    }

    #[test]
    fn tone_channel_0_audible_when_unmuted() {
        let mut psg = Psg::new();
        // Channel 0: unmute (vol=0), period=0x100 → freq = 223722/(2×256) ≈ 437 Hz
        psg.write(0x8F); // ch0 freq low nibble = 0xF
        psg.write(0x1F); // ch0 freq high bits = 0x1F → period = (0x1F << 4)|0xF = 0x1FF = 511
        psg.write(0x90); // ch0 vol = 0 (full volume)
        let samples = psg.generate_samples(44100, 1000);
        // At least some samples should be non-zero
        assert!(samples.iter().any(|&s| s != 0),
            "unmuted tone channel should produce non-zero samples");
        // Samples must be within i16 range (guaranteed by clamp, just sanity-check)
        assert!(samples.iter().all(|&s| s >= -8192 && s <= 8191),
            "single-channel output must stay within ±8191");
    }

    #[test]
    fn noise_channel_audible_when_unmuted() {
        let mut psg = Psg::new();
        // Unmute noise channel: vol=0
        psg.write(0xF0); // ch3 vol = 0
        let samples = psg.generate_samples(44100, 1000);
        assert!(samples.iter().any(|&s| s != 0),
            "unmuted noise channel should produce non-zero samples");
    }

    #[test]
    fn noise_half_period_nf_selects_correct_rate() {
        let mut psg = Psg::new();
        psg.noise_ctrl = 0x00; assert_eq!(psg.noise_half_period(), 16);
        psg.noise_ctrl = 0x01; assert_eq!(psg.noise_half_period(), 32);
        psg.noise_ctrl = 0x02; assert_eq!(psg.noise_half_period(), 64);
        psg.noise_ctrl = 0x03;
        psg.tone_period[2] = 100;
        assert_eq!(psg.noise_half_period(), 100);
    }

    #[test]
    fn volume_table_boundaries() {
        assert_eq!(VOLUME[0],  8191, "level 0 must be max amplitude");
        assert_eq!(VOLUME[15],    0, "level 15 must be silent");
        // Strictly decreasing
        for i in 1..16 {
            assert!(VOLUME[i] < VOLUME[i - 1],
                "volume must decrease at each level (failed at level {i})");
        }
    }

    #[test]
    fn four_max_channels_do_not_clip() {
        let mut psg = Psg::new();
        // Use a large period (0x3FF = 1023 PSG ticks per half-cycle).
        // One output sample ≈ 5.07 PSG ticks, so the tone never toggles within
        // the first sample → output stays at the initial high state.
        psg.tone_period = [0x3FF; 3];
        psg.tone_phase  = [0.0; 3];
        psg.tone_out    = [true; 3]; // all tone channels high
        psg.tone_vol    = [0; 3];    // full volume (attenuation = 0)
        psg.noise_vol   = 0;         // noise also full volume
        psg.noise_out   = true;      // noise high
        // noise_ctrl = 0x02 → half_period = 64 ticks > 5.07 → no LFSR clock this sample
        psg.noise_ctrl  = 0x02;
        psg.noise_phase = 0.0;

        let samples = psg.generate_samples(44100, 1);
        // 4 channels × VOLUME[0] = 4 × 8191 = 32764 < i16::MAX(32767) → no clamp
        assert_eq!(samples[0], 32764, "four max-volume channels must sum to 32764");
    }
}
