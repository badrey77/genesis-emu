//! Yamaha YM2612 (OPN2) FM synthesizer emulation.
//!
//! 6 channels × 4 FM operators; channel 6 optionally in PCM DAC mode.
//! Native rate: master_clock / 144 ≈ 53 267 Hz (NTSC).
//! Register writes arrive as (part: 0|1, addr, data); part 0 → CH 1-3,
//! part 1 → CH 4-6.

use serde::{Deserialize, Serialize};
use std::f64::consts::TAU;

// ─── Constants ───────────────────────────────────────────────────────────────

/// Native YM2612 output sample rate (NTSC master clock / 144).
const YM_RATE: f64 = 7_670_454.0 / 144.0; // ≈ 53 267 Hz

/// EG update clock = YM_RATE / 3.
const EG_RATE: f64 = YM_RATE / 3.0;

/// Silence threshold in 10-bit envelope units (0 = max volume, 1024 = 96 dB).
const ENV_MAX: f64 = 1024.0;

/// Envelope units per halving of amplitude (6.02 dB).
const ENV_PER_OCTAVE: f64 = 64.0;

/// Phase offset, in cycles, produced by a full-scale modulating operator (8π rad).
const MOD_DEPTH: f64 = 4.0;

/// Detune in cents for DT values 0-7 (4-7 mirror 0-3 with opposite sign).
const DETUNE_CENTS: [f64; 8] = [0.0, 3.0, 6.0, 12.0, 0.0, -3.0, -6.0, -12.0];

// ─── Envelope generator ───────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Eg { Off, Attack, Decay, Sustain, Release }

/// Effective 6-bit envelope rate for a 5-bit register rate plus key scaling.
/// Register rate 0 freezes the envelope regardless of key scaling.
fn eg_rate(rate5: u8, key_scale: u8) -> u8 {
    if rate5 == 0 { 0 } else { (rate5 * 2 + key_scale).min(63) }
}

/// Average envelope step per EG tick for a 6-bit rate: the step size doubles
/// every 4 rates, with rates 60-63 all at the maximum of 8 units per tick.
fn eg_step(rate6: u8) -> f64 {
    if rate6 < 2 { return 0.0; }
    let r = rate6.min(60) as i32;
    (4 + (r & 3)) as f64 / 8.0 * 2.0f64.powi((r >> 2) - 11)
}

// ─── Operator ────────────────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize)]
struct Operator {
    // Parameters (written via registers)
    mult:          u8,  // 0-15 (0 ⟶ ×0.5, 1-15 ⟶ ×1..15)
    detune:        u8,  // 0-7
    total_level:   u8,  // 0-127  (0 = loudest, 127 = nearly silent)
    attack_rate:   u8,  // 0-31
    decay_rate:    u8,  // 0-31
    sustain_rate:  u8,  // 0-31
    sustain_level: u8,  // 0-15
    release_rate:  u8,  // 0-15
    rate_scaling:  u8,  // 0-3 (KS)

    // State
    keyed:  bool,   // key currently held (retrigger only on off→on)
    phase:  f64,    // fractional cycle [0, 1)
    env:    f64,    // attenuation in [0, ENV_MAX]  (0 = full amplitude)
    eg:     Eg,
    output: f64,    // last sample  (used for feedback reads)
}

impl Operator {
    fn new() -> Self {
        Operator {
            mult: 1, detune: 0, total_level: 127,
            attack_rate: 0, decay_rate: 0, sustain_rate: 0,
            sustain_level: 15, release_rate: 0, rate_scaling: 0,
            keyed: false, phase: 0.0, env: ENV_MAX, eg: Eg::Off, output: 0.0,
        }
    }

    fn key_on(&mut self) {
        if self.keyed { return; }
        self.keyed = true;
        self.phase = 0.0;
        self.eg = Eg::Attack;
    }

    fn key_off(&mut self) {
        self.keyed = false;
        if self.eg != Eg::Off {
            self.eg = Eg::Release;
        }
    }

    /// Advance envelope + phase, compute and return sample output.
    ///
    /// `base_inc` — phase increment (cycles/sample) before MULT/DT.
    /// `mod_in`   — phase offset (cycles) from modulating operators.
    /// `key_code` — 5-bit pitch code used for envelope key scaling.
    fn clock(&mut self, base_inc: f64, mod_in: f64, key_code: u8, host_rate: f64) -> f64 {
        // ── Envelope ────────────────────────────────────────────────────────
        let ticks = EG_RATE / host_rate;
        let ks = key_code >> (3 - self.rate_scaling);
        // SL steps are 3 dB, except 15 which means 93 dB.
        let sl = if self.sustain_level == 15 { 31.0 } else { self.sustain_level as f64 } * 32.0;
        match self.eg {
            Eg::Off => {}
            Eg::Attack => {
                let rate = eg_rate(self.attack_rate, ks);
                if rate >= 62 {
                    self.env = 0.0;
                } else {
                    // Each tick removes step/16 of the remaining attenuation.
                    self.env = (self.env + 1.0) * (-eg_step(rate) / 16.0 * ticks).exp() - 1.0;
                }
                if self.env <= 0.0 { self.env = 0.0; self.eg = Eg::Decay; }
            }
            Eg::Decay => {
                self.env += eg_step(eg_rate(self.decay_rate, ks)) * ticks;
                if self.env >= sl { self.eg = Eg::Sustain; }
            }
            Eg::Sustain => {
                self.env = (self.env + eg_step(eg_rate(self.sustain_rate, ks)) * ticks).min(ENV_MAX);
            }
            Eg::Release => {
                // RR is 4-bit; the chip appends a 1 to make it a 5-bit rate.
                self.env += eg_step(eg_rate(self.release_rate * 2 + 1, ks)) * ticks;
                if self.env >= ENV_MAX { self.env = ENV_MAX; self.eg = Eg::Off; }
            }
        }

        // ── Phase ───────────────────────────────────────────────────────────
        let mult = if self.mult == 0 { 0.5 } else { self.mult as f64 };
        let dt   = (DETUNE_CENTS[self.detune as usize] / 1200.0).exp2();
        let inc  = base_inc * mult * dt;

        self.phase = (self.phase + inc).fract();

        // ── Output ──────────────────────────────────────────────────────────
        let atten = self.env + self.total_level as f64 * 8.0;
        let amp   = if atten >= ENV_MAX { 0.0 } else { (-atten / ENV_PER_OCTAVE).exp2() };
        self.output = ((self.phase + mod_in) * TAU).sin() * amp;
        self.output
    }
}

// ─── Channel ─────────────────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize)]
struct Channel {
    f_number:  u16,   // 11-bit frequency number
    block:     u8,    // 0-7  (octave)
    algorithm: u8,    // 0-7
    feedback:  u8,    // 0-7  (OP1 self-feedback depth)
    stereo_l:  bool,
    stereo_r:  bool,
    ops:       [Operator; 4],  // [OP1, OP2, OP3, OP4]
    fb_buf:    [f64; 2],       // circular feedback history for OP1
}

impl Channel {
    fn new() -> Self {
        Channel {
            f_number: 0, block: 0,
            algorithm: 0, feedback: 0,
            stereo_l: true, stereo_r: true,
            ops: std::array::from_fn(|_| Operator::new()),
            fb_buf: [0.0; 2],
        }
    }

    /// Phase increment (cycles/sample) for the fundamental.
    fn base_inc(&self, host_rate: f64) -> f64 {
        let block_mult = if self.block == 0 { 0.5 } else { (1u32 << (self.block - 1)) as f64 };
        let freq = self.f_number as f64 * block_mult * YM_RATE / (1u32 << 20) as f64;
        freq / host_rate
    }

    /// 5-bit key code: block plus a 2-bit note derived from the F-number.
    fn key_code(&self) -> u8 {
        let f = self.f_number;
        let (f11, f10, f9, f8) = (f >> 10 & 1, f >> 9 & 1, f >> 8 & 1, f >> 7 & 1);
        let n3 = (f11 & (f10 | f9 | f8)) | ((f11 ^ 1) & f10 & f9 & f8);
        (self.block << 2) | (f11 << 1 | n3) as u8
    }

    /// Compute one mono sample, applying the selected algorithm.
    /// Returns the mono signal in an amplitude-normalised float range.
    fn sample(&mut self, host_rate: f64) -> f64 {
        let pi = self.base_inc(host_rate);
        let fm = MOD_DEPTH;
        let kc = self.key_code();

        // OP1 feedback: mean of its last two outputs. FB=7 → ±2 cycles (4π),
        // halving with each step down; FB=0 disables it.
        let fb = if self.feedback == 0 {
            0.0
        } else {
            (self.fb_buf[0] + self.fb_buf[1]) * 0.5 * 2.0f64.powi(self.feedback as i32 - 6)
        };

        let mix = match self.algorithm {
            // 0: OP1→OP2→OP3→OP4
            0 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, o1 * fm, kc, host_rate);
                let o3 = self.ops[2].clock(pi, o2 * fm, kc, host_rate);
                self.ops[3].clock(pi, o3 * fm, kc, host_rate)
            }
            // 1: (OP1 + OP2) → OP3 → OP4
            1 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, 0.0, kc, host_rate);
                let o3 = self.ops[2].clock(pi, (o1 + o2) * fm, kc, host_rate);
                self.ops[3].clock(pi, o3 * fm, kc, host_rate)
            }
            // 2: OP1 + (OP2 → OP3) → OP4
            2 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, 0.0, kc, host_rate);
                let o3 = self.ops[2].clock(pi, o2 * fm, kc, host_rate);
                self.ops[3].clock(pi, (o1 + o3) * fm, kc, host_rate)
            }
            // 3: (OP1 → OP2 + OP3) → OP4
            3 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, o1 * fm, kc, host_rate);
                let o3 = self.ops[2].clock(pi, 0.0, kc, host_rate);
                self.ops[3].clock(pi, (o2 + o3) * fm, kc, host_rate)
            }
            // 4: (OP1 → OP2) + (OP3 → OP4)
            4 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, o1 * fm, kc, host_rate);
                let o3 = self.ops[2].clock(pi, 0.0, kc, host_rate);
                let o4 = self.ops[3].clock(pi, o3 * fm, kc, host_rate);
                o2 + o4
            }
            // 5: OP1 → (OP2 + OP3 + OP4)
            5 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, o1 * fm, kc, host_rate);
                let o3 = self.ops[2].clock(pi, o1 * fm, kc, host_rate);
                let o4 = self.ops[3].clock(pi, o1 * fm, kc, host_rate);
                o2 + o3 + o4
            }
            // 6: (OP1 → OP2) + OP3 + OP4
            6 => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, o1 * fm, kc, host_rate);
                let o3 = self.ops[2].clock(pi, 0.0, kc, host_rate);
                let o4 = self.ops[3].clock(pi, 0.0, kc, host_rate);
                o2 + o3 + o4
            }
            // 7: OP1 + OP2 + OP3 + OP4
            _ => {
                let o1 = self.ops[0].clock(pi, fb, kc, host_rate);
                let o2 = self.ops[1].clock(pi, 0.0, kc, host_rate);
                let o3 = self.ops[2].clock(pi, 0.0, kc, host_rate);
                let o4 = self.ops[3].clock(pi, 0.0, kc, host_rate);
                o1 + o2 + o3 + o4
            }
        };

        self.fb_buf[1] = self.fb_buf[0];
        self.fb_buf[0] = self.ops[0].output;
        // The channel accumulator saturates at one operator's full scale.
        mix.clamp(-1.0, 1.0)
    }
}

// ─── YM2612 ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
pub struct Ym2612 {
    channels: [Channel; 6],
    addr:     [u8; 2],       // address latch for parts 0 / 1
    // DAC (overrides channel 6 when enabled)
    dac_enable: bool,
    dac_sample: i8,
    // LFO (stub — no AM/FM modulation applied yet)
    lfo_enable: bool,
    lfo_rate:   u8,
}

impl Ym2612 {
    pub fn new() -> Self {
        Ym2612 {
            channels: [
                Channel::new(), Channel::new(), Channel::new(),
                Channel::new(), Channel::new(), Channel::new(),
            ],
            addr: [0; 2],
            dac_enable: false, dac_sample: 0,
            lfo_enable: false, lfo_rate: 0,
        }
    }

    /// Latch an address for part 0 or 1 (called on a port-0/2 write).
    pub fn write_addr(&mut self, part: u8, addr: u8) {
        self.addr[(part & 1) as usize] = addr;
    }

    /// Write data to the previously latched address (called on a port-1/3 write).
    pub fn write_data(&mut self, part: u8, data: u8) {
        let part = part & 1;
        let addr = self.addr[part as usize];
        self.write_reg(part, addr, data);
    }

    /// Combined write: (part, addr, data) as queued by the APU.
    pub fn write(&mut self, part: u8, addr: u8, data: u8) {
        self.write_reg(part & 1, addr, data);
    }

    fn write_reg(&mut self, part: u8, addr: u8, data: u8) {
        // Channel index (0-5): part*3 + (addr & 3), clamped to 2 within part.
        let ch = (part as usize * 3) + (addr as usize & 0x03).min(2);
        // Operator index: addr[3:2] maps 0→OP1, 1→OP3, 2→OP2, 3→OP4.
        let op = match (addr >> 2) & 0x03 {
            0 => 0,
            1 => 2,
            2 => 1,
            _ => 3,
        };

        match addr {
            // ── Global ────────────────────────────────────────────────────
            0x22 => {
                self.lfo_enable = data & 0x08 != 0;
                self.lfo_rate   = data & 0x07;
            }
            // 0x24-0x27 (timers) are handled by `Timers`, on the Z80 bus.
            0x28 => {
                // Key On/Off: data[2:0] = channel (3 unused, 4-6 → ch 3-5)
                let ch_idx = match data & 0x07 {
                    c @ 0..=2 => c as usize,
                    4 => 3,
                    5 => 4,
                    6 => 5,
                    _ => return,
                };
                for op_i in 0..4usize {
                    if data & (1 << (4 + op_i)) != 0 {
                        self.channels[ch_idx].ops[op_i].key_on();
                    } else {
                        self.channels[ch_idx].ops[op_i].key_off();
                    }
                }
            }
            // 8-bit unsigned PCM, 0x80 = silence.
            0x2A => { self.dac_sample = (data ^ 0x80) as i8; }
            0x2B => { self.dac_enable = data & 0x80 != 0; }

            // ── Per-operator ──────────────────────────────────────────────
            0x30..=0x3F => {
                self.channels[ch].ops[op].detune = (data >> 4) & 0x07;
                self.channels[ch].ops[op].mult   = data & 0x0F;
            }
            0x40..=0x4F => { self.channels[ch].ops[op].total_level   = data & 0x7F; }
            0x50..=0x5F => {
                self.channels[ch].ops[op].rate_scaling = data >> 6;
                self.channels[ch].ops[op].attack_rate  = data & 0x1F;
            }
            0x60..=0x6F => { self.channels[ch].ops[op].decay_rate    = data & 0x1F; }
            0x70..=0x7F => { self.channels[ch].ops[op].sustain_rate  = data & 0x1F; }
            0x80..=0x8F => {
                self.channels[ch].ops[op].sustain_level = (data >> 4) & 0x0F;
                self.channels[ch].ops[op].release_rate  = data & 0x0F;
            }

            // ── Per-channel ───────────────────────────────────────────────
            0xA0..=0xA2 => {
                // F-Number low byte (written second, after block/FN-MSB)
                self.channels[ch].f_number =
                    (self.channels[ch].f_number & 0x700) | (data as u16);
            }
            0xA4..=0xA6 => {
                // Block[2:0] in bits[5:3], F-Number MSB [10:8] in bits[2:0]
                self.channels[ch].block    = (data >> 3) & 0x07;
                self.channels[ch].f_number =
                    (self.channels[ch].f_number & 0x0FF) | (((data & 0x07) as u16) << 8);
            }
            0xB0..=0xB2 => {
                self.channels[ch].feedback  = (data >> 3) & 0x07;
                self.channels[ch].algorithm = data & 0x07;
            }
            0xB4..=0xB6 => {
                self.channels[ch].stereo_l = data & 0x80 != 0;
                self.channels[ch].stereo_r = data & 0x40 != 0;
            }
            _ => {}
        }
    }

    /// Generate `n` stereo samples at `host_rate` Hz.
    /// Returns interleaved i16 [L0, R0, L1, R1, …].
    pub fn generate_samples(&mut self, host_rate: u32, n: usize) -> Vec<i16> {
        (0..n).flat_map(|_| self.next_sample(host_rate as f64)).collect()
    }

    /// Generate one stereo sample `[L, R]` at `host_rate` Hz.
    pub fn next_sample(&mut self, host_rate: f64) -> [i16; 2] {
        // Per-channel amplitude: leave headroom for 8 channels.
        let scale = i16::MAX as f64 / 8.0;
        let (mut l, mut r) = (0.0f64, 0.0f64);

        for (i, ch) in self.channels.iter_mut().enumerate() {
            let mono = if i == 5 && self.dac_enable {
                self.dac_sample as f64 / 128.0
            } else {
                ch.sample(host_rate)
            };
            if ch.stereo_l { l += mono; }
            if ch.stereo_r { r += mono; }
        }
        // `as` saturates on overflow.
        [(l * scale) as i16, (r * scale) as i16]
    }
}

impl Default for Ym2612 {
    fn default() -> Self { Ym2612::new() }
}

// ─── Timers ──────────────────────────────────────────────────────────────────

/// Timer A/B, clocked by the Z80 as it runs so that drivers polling the status
/// port see overflows at the right moment.
#[derive(Default, Serialize, Deserialize)]
pub struct Timers {
    period_a: u16, // 10-bit
    period_b: u8,
    control:  u8,  // last write to register 0x27
    /// Time until overflow, in 1/15ths of a Z80 cycle.
    left_a: i64,
    left_b: i64,
    /// Overflow flags: bit 0 = A, bit 1 = B.
    status: u8,
}

/// One timer A step = 144 68K clocks = 144 × 7/15 Z80 cycles.
const TIMER_A_STEP: i64 = 144 * 7;

impl Timers {
    fn length_a(&self) -> i64 { (1024 - self.period_a as i64) * TIMER_A_STEP }
    fn length_b(&self) -> i64 { (256 - self.period_b as i64) * 16 * TIMER_A_STEP }

    /// Handle a write to registers 0x24-0x27; other addresses are ignored.
    pub fn write(&mut self, addr: u8, data: u8) {
        match addr {
            0x24 => self.period_a = (self.period_a & 0x003) | ((data as u16) << 2),
            0x25 => self.period_a = (self.period_a & 0x3FC) | (data & 3) as u16,
            0x26 => self.period_b = data,
            0x27 => {
                // Bits 0/1 start the timers; the counter loads on a 0→1 change.
                let started = data & !self.control;
                if started & 0x01 != 0 { self.left_a = self.length_a(); }
                if started & 0x02 != 0 { self.left_b = self.length_b(); }
                // Bits 4/5 clear the overflow flags.
                self.status &= !((data >> 4) & 3);
                self.control = data;
            }
            _ => {}
        }
    }

    /// Advance by `z80_cycles`.
    pub fn tick(&mut self, z80_cycles: u32) {
        let elapsed = z80_cycles as i64 * 15;
        // Bits 2/3 decide whether an overflow is reported in the status.
        if self.control & 0x01 != 0 {
            self.left_a -= elapsed;
            if self.left_a <= 0 {
                self.left_a += self.length_a();
                self.status |= (self.control >> 2) & 1;
            }
        }
        if self.control & 0x02 != 0 {
            self.left_b -= elapsed;
            if self.left_b <= 0 {
                self.left_b += self.length_b();
                self.status |= (self.control >> 2) & 2;
            }
        }
    }

    /// Status port value. The busy flag (bit 7) is never set.
    pub fn status(&self) -> u8 { self.status }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a YM2612 with one tone playing on CH0 at `freq_hz`, algorithm 7,
    /// all operators at max volume, instant attack.
    fn make_tone(freq_hz: f64) -> Ym2612 {
        let mut ym = Ym2612::new();
        let block: u8 = 4;
        let fn_ = (freq_hz * (1u32 << 20) as f64
            / (YM_RATE * (1u32 << (block - 1)) as f64))
            .round() as u16;

        // Frequency
        ym.write(0, 0xA4, (block << 3) | ((fn_ >> 8) as u8 & 0x07));
        ym.write(0, 0xA0, (fn_ & 0xFF) as u8);
        // ALG=7 (all ops → output), FB=0, stereo L+R
        ym.write(0, 0xB0, 0x07);
        ym.write(0, 0xB4, 0xC0);

        // All 4 operators: MULT=1, TL=0, AR=31, everything else = 0
        for slot in 0u8..4 {
            let off = slot * 4; // 0, 4, 8, 12
            ym.write(0, 0x30 + off, 0x01); // DT=0, MULT=1
            ym.write(0, 0x40 + off, 0x00); // TL=0
            ym.write(0, 0x50 + off, 0x1F); // AR=31
            ym.write(0, 0x60 + off, 0x00); // DR=0
            ym.write(0, 0x70 + off, 0x00); // SR=0
            ym.write(0, 0x80 + off, 0x0F); // SL=15, RR=15
        }

        // Key On: all 4 ops of channel 0
        ym.write(0, 0x28, 0xF0);
        ym
    }

    #[test]
    fn key_on_produces_nonzero_samples() {
        let mut ym = make_tone(440.0);
        let s = ym.generate_samples(44100, 64);
        assert!(s.iter().any(|&x| x != 0), "key-on should produce non-zero output");
    }

    #[test]
    fn key_off_fades_to_silence() {
        let mut ym = make_tone(440.0);
        ym.generate_samples(44100, 4410); // 100 ms sustain
        ym.write(0, 0x28, 0x00);          // key off all ops CH0
        let tail = ym.generate_samples(44100, 44100 * 3); // 3 s release
        let max = tail[tail.len() - 2000..].iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(max < 64, "should be near-silent after 3s release, max={max}");
    }

    #[test]
    fn muted_channel_is_silent() {
        // Default TL=127 → attenuation 127*8=1016 ≥ ENV_MAX → silence
        let mut ym = Ym2612::new();
        ym.write(0, 0x28, 0xF0); // key on CH0 with default registers
        let s = ym.generate_samples(44100, 64);
        assert!(s.iter().all(|&x| x == 0), "TL=127 should be completely silent");
    }

    #[test]
    fn dac_mode_passes_positive_sample() {
        let mut ym = Ym2612::new();
        ym.write(1, 0xB6, 0xC0); // CH6 stereo L+R
        ym.write(0, 0x2B, 0x80); // DAC enable
        ym.write(0, 0x2A, 0xC0); // DAC sample = +64 → positive amplitude
        let s = ym.generate_samples(44100, 2);
        assert!(s[0] > 0, "DAC +64 should produce positive L output, got {}", s[0]);
        assert!(s[1] > 0, "DAC +64 should produce positive R output, got {}", s[1]);
    }

    #[test]
    fn dac_negative_sample_is_negative() {
        let mut ym = Ym2612::new();
        ym.write(0, 0xB6, 0xC0);
        ym.write(0, 0x2B, 0x80);
        ym.write(0, 0x2A, 0x00); // -128
        let s = ym.generate_samples(44100, 2);
        assert!(s[0] < 0, "DAC -128 should produce negative output, got {}", s[0]);
    }

    #[test]
    fn stereo_left_only() {
        let mut ym = make_tone(440.0);
        ym.write(0, 0xB4, 0x80); // L only
        let s = ym.generate_samples(44100, 64);
        let r_sum: i64 = s.iter().skip(1).step_by(2).map(|&x| x as i64).sum();
        assert_eq!(r_sum, 0, "R channel should be silent with L-only pan");
    }

    #[test]
    fn stereo_right_only() {
        let mut ym = make_tone(440.0);
        ym.write(0, 0xB4, 0x40); // R only
        let s = ym.generate_samples(44100, 64);
        let l_sum: i64 = s.iter().step_by(2).map(|&x| x as i64).sum();
        assert_eq!(l_sum, 0, "L channel should be silent with R-only pan");
    }

    #[test]
    fn addr_latch_data_path() {
        let mut ym = Ym2612::new();
        ym.write_addr(0, 0xB0);
        ym.write_data(0, 0x07); // ALG=7
        assert_eq!(ym.channels[0].algorithm, 7);
    }

    #[test]
    fn generate_returns_correct_length() {
        let mut ym = Ym2612::new();
        let s = ym.generate_samples(44100, 735);
        assert_eq!(s.len(), 735 * 2);
    }

    #[test]
    fn part1_targets_channels_3_to_5() {
        let mut ym = Ym2612::new();
        // Write ALG=5 to CH4 (part=1, ch offset=1 → global ch index 4)
        ym.write(1, 0xB1, 0x05); // addr=0xB1, ch offset=1, part=1 → ch=4
        assert_eq!(ym.channels[4].algorithm, 5);
    }

    #[test]
    fn dac_midpoint_is_silent() {
        let mut ym = Ym2612::new();
        ym.write(0, 0x2B, 0x80);
        ym.write(0, 0x2A, 0x80);
        assert_eq!(ym.generate_samples(44100, 1), [0, 0]);
    }

    #[test]
    fn timer_a_overflows_after_its_period_and_reloads() {
        let mut t = Timers::default();
        t.write(0x24, 0xFF);
        t.write(0x25, 0x02); // period 0x3FE → 2 steps = 134.4 Z80 cycles
        t.write(0x27, 0x05); // start A, report overflow
        t.tick(134);
        assert_eq!(t.status(), 0);
        t.tick(1);
        assert_eq!(t.status(), 1);
        t.write(0x27, 0x15); // clear flag, keep running (no reload)
        assert_eq!(t.status(), 0);
        t.tick(134);
        assert_eq!(t.status(), 1);
    }

    #[test]
    fn total_level_step_is_three_quarters_of_a_decibel() {
        let peak = |tl: u8| {
            let mut ym = make_tone(440.0);
            for off in [4, 8, 12] { ym.write(0, 0x40 + off, 0x7F); } // OP1 only
            ym.write(0, 0x40, tl);
            ym.generate_samples(44100, 2000).into_iter().max().unwrap() as f64
        };
        let ratio = peak(8) / peak(0); // 8 steps = 6 dB = half amplitude
        assert!((ratio - 0.5).abs() < 0.01, "ratio {ratio}");
    }

    #[test]
    fn decay_time_matches_chip() {
        // DR=20, no key scaling → rate 40 → 0.25 units/tick. SL=4 is 128 units,
        // reached after 512 EG ticks ≈ 28.8 ms.
        let mut op = Operator::new();
        (op.attack_rate, op.decay_rate, op.sustain_level) = (31, 20, 4);
        op.key_on();
        let mut n = 0;
        while op.eg != Eg::Sustain { op.clock(0.01, 0.0, 0, 44100.0); n += 1; }
        let ms = n as f64 / 44.1;
        assert!((ms - 28.8).abs() < 0.5, "decay took {ms} ms");
    }
}
