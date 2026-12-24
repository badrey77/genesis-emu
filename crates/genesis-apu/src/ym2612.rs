//! Yamaha YM2612 (OPN2) FM synthesizer emulation.
//!
//! 6 channels × 4 FM operators; channel 6 optionally in PCM DAC mode.
//! Native rate: master_clock / 144 ≈ 53 267 Hz (NTSC).
//! Register writes arrive as (part: 0|1, addr, data); part 0 → CH 1-3,
//! part 1 → CH 4-6.

use serde::{Deserialize, Serialize};
use std::f64::consts::TAU;
use std::sync::LazyLock;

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

/// Frequency ratio for each DT value.
static DETUNE_RATIO: LazyLock<[f64; 8]> = LazyLock::new(|| DETUNE_CENTS.map(|c| (c / 1200.0).exp2()));

/// Chip samples per LFO step for each rate setting; 128 steps make one cycle.
/// (The manual lists frequencies for an 8 MHz chip; the Genesis runs at 7.67 MHz.)
const LFO_SAMPLES_PER_STEP: [f64; 8] = [108.0, 77.0, 71.0, 67.0, 62.0, 44.0, 8.0, 5.0];

/// Peak vibrato deviation in cents for each PMS value.
const PMS_CENTS: [f64; 8] = [0.0, 3.4, 6.7, 10.0, 14.0, 20.0, 40.0, 80.0];

/// Peak tremolo attenuation for each AMS value, in envelope units:
/// 0, 1.4, 5.9 and 11.8 dB.
const AMS_DEPTH: [f64; 4] = [0.0, 15.0, 63.0, 126.0];

/// Attenuation at which an SSG-EG cycle ends (half the normal range).
const SSG_LIMIT: f64 = 512.0;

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
    // The power of two is written straight into the exponent; powi is slow.
    let octave = f64::from_bits(((1023 + (r >> 2) - 11) as u64) << 52);
    (4 + (r & 3)) as f64 / 8.0 * octave
}

/// Fractional part of a non-negative number. Without SSE4.1, `f64::fract` is a
/// function call.
#[inline(always)]
fn fraction(x: f64) -> f64 { x - x as i64 as f64 }

// ─── Frequency ───────────────────────────────────────────────────────────────

/// Phase increment (cycles/sample) for an F-number and block.
fn phase_inc(f_number: u16, block: u8, host_rate: f64) -> f64 {
    let block_mult = if block == 0 { 0.5 } else { (1u32 << (block - 1)) as f64 };
    let freq = f_number as f64 * block_mult * YM_RATE / (1u32 << 20) as f64;
    freq / host_rate
}

/// 5-bit key code: block plus a 2-bit note derived from the F-number.
fn key_code(f: u16, block: u8) -> u8 {
    let (f11, f10, f9, f8) = (f >> 10 & 1, f >> 9 & 1, f >> 8 & 1, f >> 7 & 1);
    let n3 = (f11 & (f10 | f9 | f8)) | ((f11 ^ 1) & f10 & f9 & f8);
    (block << 2) | (f11 << 1 | n3) as u8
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
    am_enable:     bool, // LFO tremolo applies to this operator
    ssg:           u8,  // SSG-EG: 8 = enable, 4 = invert, 2 = alternate, 1 = hold

    // State
    keyed:  bool,   // key currently held (retrigger only on off→on)
    phase:  f64,    // fractional cycle [0, 1)
    env:    f64,    // attenuation in [0, ENV_MAX]  (0 = full amplitude)
    eg:     Eg,
    ssg_flip: bool, // SSG-EG alternation currently inverts the output
    output: f64,    // last sample  (used for feedback reads)

    #[serde(skip)]
    amp: AmpCache,
}

/// The last attenuation converted to an amplitude. It repeats while a note is
/// held at a constant level.
#[derive(Clone)]
struct AmpCache { atten: f64, amp: f64 }

impl Default for AmpCache {
    fn default() -> Self { AmpCache { atten: ENV_MAX, amp: 0.0 } }
}

impl AmpCache {
    #[inline(always)]
    fn get(&mut self, atten: f64) -> f64 {
        if atten != self.atten {
            let amp = if atten >= ENV_MAX { 0.0 } else { (-atten / ENV_PER_OCTAVE).exp2() };
            *self = AmpCache { atten, amp };
        }
        self.amp
    }
}

impl Operator {
    fn new() -> Self {
        Operator {
            mult: 1, detune: 0, total_level: 127,
            attack_rate: 0, decay_rate: 0, sustain_rate: 0,
            sustain_level: 15, release_rate: 0, rate_scaling: 0,
            am_enable: false, ssg: 0, ssg_flip: false,
            keyed: false, phase: 0.0, env: ENV_MAX, eg: Eg::Off, output: 0.0,
            amp: AmpCache::default(),
        }
    }

    fn key_on(&mut self) {
        if !self.keyed { self.start(); }
        self.keyed = true;
    }

    /// Start a note, unless one is already held.
    fn start(&mut self) {
        if self.keyed || self.held_by_timer() { return; }
        self.phase = 0.0;
        self.ssg_flip = false;
        self.eg = Eg::Attack;
    }

    /// True during the short key-on that timer A gives in CSM mode: the note
    /// is held, but not by register 0x28.
    fn held_by_timer(&self) -> bool {
        !self.keyed && !matches!(self.eg, Eg::Release | Eg::Off)
    }

    fn key_off(&mut self) {
        self.keyed = false;
        if self.eg == Eg::Off { return; }
        if self.ssg_enabled() {
            // Release continues from the level being heard, not the raw counter.
            self.env = self.level();
            if self.env >= SSG_LIMIT {
                self.env = ENV_MAX;
                self.eg = Eg::Off;
                return;
            }
        }
        self.eg = Eg::Release;
    }

    fn ssg_enabled(&self) -> bool { self.ssg & 8 != 0 }

    /// True while SSG-EG turns the envelope upside down. Never during release.
    fn ssg_inverted(&self) -> bool {
        self.ssg_enabled()
            && !matches!(self.eg, Eg::Release | Eg::Off)
            && self.ssg_flip != (self.ssg & 4 != 0)
    }

    /// Envelope attenuation after SSG-EG inversion.
    fn level(&self) -> f64 {
        // The subtraction wraps on the chip's 10-bit counter.
        if self.ssg_inverted() { (SSG_LIMIT - self.env).rem_euclid(ENV_MAX) } else { self.env }
    }

    /// Envelope increase for `ticks` EG ticks at a 6-bit rate, outside attack.
    /// With SSG-EG it is four times faster and stops at the cycle's end.
    fn fall(&self, rate6: u8, ticks: f64) -> f64 {
        let step = eg_step(rate6) * ticks;
        if !self.ssg_enabled() { step }
        else if self.env < SSG_LIMIT { step * 4.0 }
        else { 0.0 }
    }

    /// Hold or restart the envelope once an SSG-EG cycle is complete.
    /// Unlike the chip, which can flip the inversion on every sample of a slow
    /// attack, this only acts in decay/sustain, so that the resulting shape does
    /// not depend on the host rate. Yamaha specifies AR=31 with SSG-EG anyway.
    fn end_ssg_cycle(&mut self, attack_rate6: u8) {
        if !self.ssg_enabled() || self.env < SSG_LIMIT
            || !matches!(self.eg, Eg::Decay | Eg::Sustain) { return; }
        let alternate = self.ssg & 2 != 0;
        if self.ssg & 1 != 0 {
            self.ssg_flip |= alternate;
            // Inverted, the limit is full volume; otherwise go silent.
            self.env = if self.ssg_inverted() { SSG_LIMIT } else { ENV_MAX };
            return;
        }
        if alternate { self.ssg_flip = !self.ssg_flip; } else { self.phase = 0.0; }
        if attack_rate6 >= 62 {
            // Instant attack. Keep the overshoot so that the period is exact.
            self.env = (self.env - SSG_LIMIT).min(SSG_LIMIT - 1.0);
            self.eg = Eg::Decay;
        } else {
            self.env = SSG_LIMIT;
            self.eg = Eg::Attack;
        }
    }

    /// Advance envelope + phase, compute and return sample output.
    ///
    /// `base_inc` — phase increment (cycles/sample) before MULT/DT.
    /// `mod_in`   — phase offset (cycles) from modulating operators.
    /// `key_code` — 5-bit pitch code used for envelope key scaling.
    /// `am`       — LFO tremolo attenuation, used if enabled for this operator.
    fn clock(&mut self, base_inc: f64, mod_in: f64, key_code: u8, am: f64, host_rate: f64) -> f64 {
        if self.eg == Eg::Off {
            // Silent until the next key-on, which also restarts the phase.
            self.output = 0.0;
            return 0.0;
        }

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
                self.env += self.fall(eg_rate(self.decay_rate, ks), ticks);
                if self.env >= sl { self.eg = Eg::Sustain; }
            }
            Eg::Sustain => {
                self.env = (self.env + self.fall(eg_rate(self.sustain_rate, ks), ticks)).min(ENV_MAX);
            }
            Eg::Release => {
                // RR is 4-bit; the chip appends a 1 to make it a 5-bit rate.
                self.env += self.fall(eg_rate(self.release_rate * 2 + 1, ks), ticks);
                let end = if self.ssg_enabled() { SSG_LIMIT } else { ENV_MAX };
                if self.env >= end { self.env = ENV_MAX; self.eg = Eg::Off; }
            }
        }
        self.end_ssg_cycle(eg_rate(self.attack_rate, ks));

        // ── Phase ───────────────────────────────────────────────────────────
        let mult = if self.mult == 0 { 0.5 } else { self.mult as f64 };
        let inc  = base_inc * mult * DETUNE_RATIO[self.detune as usize];

        self.phase = fraction(self.phase + inc);

        // ── Output ──────────────────────────────────────────────────────────
        let am    = if self.am_enable { am } else { 0.0 };
        let atten = self.level() + self.total_level as f64 * 8.0 + am;
        let amp   = self.amp.get(atten);
        self.output = if amp == 0.0 { 0.0 } else { ((self.phase + mod_in) * TAU).sin() * amp };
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
    ams:       u8,    // 0-3  (LFO tremolo depth)
    pms:       u8,    // 0-7  (LFO vibrato depth)
    ops:       [Operator; 4],  // [OP1, OP2, OP3, OP4]
    fb_buf:    [f64; 2],       // circular feedback history for OP1
}

impl Channel {
    fn new() -> Self {
        Channel {
            f_number: 0, block: 0,
            algorithm: 0, feedback: 0,
            stereo_l: true, stereo_r: true,
            ams: 0, pms: 0,
            ops: std::array::from_fn(|_| Operator::new()),
            fb_buf: [0.0; 2],
        }
    }

    /// Compute one mono sample, applying the selected algorithm.
    /// Returns the mono signal in an amplitude-normalised float range.
    ///
    /// `op_freqs` — (F-number, block) for OP1-OP3 in channel 3 special mode.
    /// `lfo`      — LFO position in cycles [0, 1), or None when it is disabled.
    fn sample(&mut self, op_freqs: Option<&[(u16, u8); 3]>, lfo: Option<f64>, host_rate: f64) -> f64 {
        if self.ops.iter().all(|op| op.eg == Eg::Off) {
            self.fb_buf = [0.0, self.fb_buf[0]];
            return 0.0;
        }
        let fm = MOD_DEPTH;
        let mut pitch = [(self.f_number, self.block); 4];
        if let Some(f) = op_freqs { pitch[..3].copy_from_slice(f); }
        let mut pi = pitch.map(|(f, b)| phase_inc(f, b, host_rate));
        // Vibrato does not affect the key code.
        let kc = pitch.map(|(f, b)| key_code(f, b));

        let mut am = 0.0;
        if let Some(p) = lfo {
            // Tremolo: triangle that starts at full depth, as on the chip.
            am = (1.0 - 2.0 * p).abs() * AMS_DEPTH[self.ams as usize];
            if self.pms != 0 {
                // Vibrato: triangle in [-1, 1] that starts at 0 and rises.
                let tri = if p < 0.25 { 4.0 * p } else if p < 0.75 { 2.0 - 4.0 * p } else { 4.0 * p - 4.0 };
                let bend = (tri * PMS_CENTS[self.pms as usize] / 1200.0).exp2();
                for inc in &mut pi { *inc *= bend; }
            }
        }

        // OP1 feedback: mean of its last two outputs. FB=7 → ±2 cycles (4π),
        // halving with each step down; FB=0 disables it.
        let fb = if self.feedback == 0 {
            0.0
        } else {
            (self.fb_buf[0] + self.fb_buf[1]) * 0.5 * 2.0f64.powi(self.feedback as i32 - 6)
        };

        let ops = &mut self.ops;
        let mut op = |i: usize, mod_in: f64| ops[i].clock(pi[i], mod_in, kc[i], am, host_rate);
        let mix = match self.algorithm {
            // 0: OP1→OP2→OP3→OP4
            0 => {
                let o1 = op(0, fb);
                let o2 = op(1, o1 * fm);
                let o3 = op(2, o2 * fm);
                op(3, o3 * fm)
            }
            // 1: (OP1 + OP2) → OP3 → OP4
            1 => {
                let o1 = op(0, fb);
                let o2 = op(1, 0.0);
                let o3 = op(2, (o1 + o2) * fm);
                op(3, o3 * fm)
            }
            // 2: OP1 + (OP2 → OP3) → OP4
            2 => {
                let o1 = op(0, fb);
                let o2 = op(1, 0.0);
                let o3 = op(2, o2 * fm);
                op(3, (o1 + o3) * fm)
            }
            // 3: (OP1 → OP2 + OP3) → OP4
            3 => {
                let o1 = op(0, fb);
                let o2 = op(1, o1 * fm);
                let o3 = op(2, 0.0);
                op(3, (o2 + o3) * fm)
            }
            // 4: (OP1 → OP2) + (OP3 → OP4)
            4 => {
                let o1 = op(0, fb);
                let o2 = op(1, o1 * fm);
                let o3 = op(2, 0.0);
                let o4 = op(3, o3 * fm);
                o2 + o4
            }
            // 5: OP1 → (OP2 + OP3 + OP4)
            5 => {
                let o1 = op(0, fb);
                let o2 = op(1, o1 * fm);
                let o3 = op(2, o1 * fm);
                let o4 = op(3, o1 * fm);
                o2 + o3 + o4
            }
            // 6: (OP1 → OP2) + OP3 + OP4
            6 => {
                let o1 = op(0, fb);
                let o2 = op(1, o1 * fm);
                let o3 = op(2, 0.0);
                let o4 = op(3, 0.0);
                o2 + o3 + o4
            }
            // 7: OP1 + OP2 + OP3 + OP4
            _ => {
                let o1 = op(0, fb);
                let o2 = op(1, 0.0);
                let o3 = op(2, 0.0);
                let o4 = op(3, 0.0);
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
    lfo_enable: bool,
    lfo_rate:   u8,
    lfo_phase:  f64,         // position in cycles [0, 1)
    /// Last write to 0xA4-0xA6 / 0xAC-0xAE, applied by the next low-byte write.
    /// The chip has one latch of each kind, shared by all channels.
    freq_latch:     u8,
    ch3_freq_latch: u8,
    /// Channel 3 special mode: OP1-OP3 use `ch3_freqs`, OP4 the channel's own.
    ch3_special: bool,
    ch3_freqs:   [(u16, u8); 3], // (F-number, block) of OP1, OP2, OP3
    /// Timer A overflowed in CSM mode since the last sample. Not worth a place
    /// in save states: losing it only shortens one key-on.
    #[serde(skip)]
    csm_key_on: bool,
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
            lfo_enable: false, lfo_rate: 0, lfo_phase: 0.0,
            freq_latch: 0, ch3_freq_latch: 0,
            ch3_special: false, ch3_freqs: [(0, 0); 3], csm_key_on: false,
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
        // Global registers exist only in part 0, and each group of four
        // channel registers has an unused last slot.
        let unused = if addr < 0x30 { part != 0 } else { addr & 3 == 3 };
        if unused { return; }
        // Channel index 0-5 (only meaningful for addr >= 0x30).
        let ch = part as usize * 3 + (addr as usize & 3).min(2);
        // Operator index: addr[3:2] maps 0→OP1, 1→OP3, 2→OP2, 3→OP4.
        let op = match (addr >> 2) & 0x03 {
            0 => 0,
            1 => 2,
            2 => 1,
            _ => 3,
        };

        match addr {
            // ── Global ────────────────────────────────────────────────────
            0x22 if part == 0 => {
                self.lfo_enable = data & 0x08 != 0;
                self.lfo_rate   = data & 0x07;
                if !self.lfo_enable { self.lfo_phase = 0.0; } // held in reset
            }
            // The timer bits of 0x24-0x27 are handled by `Timers`, on the Z80 bus.
            // CSM (mode 2) selects per-operator pitch too.
            0x27 if part == 0 => { self.ch3_special = data & 0xC0 != 0; }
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
            0x60..=0x6F => {
                self.channels[ch].ops[op].am_enable  = data & 0x80 != 0;
                self.channels[ch].ops[op].decay_rate = data & 0x1F;
            }
            0x70..=0x7F => { self.channels[ch].ops[op].sustain_rate  = data & 0x1F; }
            0x80..=0x8F => {
                self.channels[ch].ops[op].sustain_level = (data >> 4) & 0x0F;
                self.channels[ch].ops[op].release_rate  = data & 0x0F;
            }

            0x90..=0x9F if addr & 3 != 3 => { self.channels[ch].ops[op].ssg = data & 0x0F; }

            // ── Per-channel ───────────────────────────────────────────────
            0xA0..=0xA2 => {
                // F-Number low byte; also applies the latched block and MSBs.
                self.channels[ch].f_number = (self.freq_latch as u16 & 7) << 8 | data as u16;
                self.channels[ch].block    = (self.freq_latch >> 3) & 7;
            }
            // Block in bits 5:3, F-Number bits 10:8 in bits 2:0.
            0xA4..=0xA6 => { self.freq_latch = data; }
            0xA8..=0xAA if part == 0 => {
                // A9 = OP1, AA = OP2, A8 = OP3.
                self.ch3_freqs[(addr as usize - 0xA8 + 2) % 3] =
                    ((self.ch3_freq_latch as u16 & 7) << 8 | data as u16, (self.ch3_freq_latch >> 3) & 7);
            }
            0xAC..=0xAE if part == 0 => { self.ch3_freq_latch = data; }
            0xB0..=0xB2 => {
                self.channels[ch].feedback  = (data >> 3) & 0x07;
                self.channels[ch].algorithm = data & 0x07;
            }
            0xB4..=0xB6 => {
                self.channels[ch].stereo_l = data & 0x80 != 0;
                self.channels[ch].stereo_r = data & 0x40 != 0;
                self.channels[ch].ams = (data >> 4) & 0x03;
                self.channels[ch].pms = data & 0x07;
            }
            _ => {}
        }
    }

    /// Timer A overflowed in CSM mode: key on all operators of channel 3 that
    /// are not held already. They are released after one sample, unless the
    /// timer has overflowed again by then.
    pub fn csm_key_on(&mut self) {
        for op in &mut self.channels[2].ops { op.start(); }
        self.csm_key_on = true;
    }

    /// Generate `n` stereo samples at `host_rate` Hz.
    /// Returns interleaved i16 [L0, R0, L1, R1, …].
    pub fn generate_samples(&mut self, host_rate: u32, n: usize) -> Vec<i16> {
        (0..n).flat_map(|_| self.next_sample(host_rate as f64)).collect()
    }

    /// Generate one stereo sample `[L, R]` at `host_rate` Hz.
    pub fn next_sample(&mut self, host_rate: f64) -> [i16; 2] {
        if !std::mem::take(&mut self.csm_key_on) {
            for op in &mut self.channels[2].ops {
                if op.held_by_timer() { op.key_off(); }
            }
        }

        // Per-channel amplitude: leave headroom for 8 channels.
        let scale = i16::MAX as f64 / 8.0;
        let (mut l, mut r) = (0.0f64, 0.0f64);

        let lfo = self.lfo_enable.then_some(self.lfo_phase);
        if self.lfo_enable {
            let hz = YM_RATE / (128.0 * LFO_SAMPLES_PER_STEP[self.lfo_rate as usize]);
            self.lfo_phase = (self.lfo_phase + hz / host_rate).fract();
        }

        for (i, ch) in self.channels.iter_mut().enumerate() {
            let mono = if i == 5 && self.dac_enable {
                self.dac_sample as f64 / 128.0
            } else {
                let op_freqs = (i == 2 && self.ch3_special).then_some(&self.ch3_freqs);
                ch.sample(op_freqs, lfo, host_rate)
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

    /// Advance by `z80_cycles`. Returns true if timer A overflowed in CSM mode,
    /// which keys on channel 3.
    #[must_use]
    pub fn tick(&mut self, z80_cycles: u32) -> bool {
        let mut csm = false;
        let elapsed = z80_cycles as i64 * 15;
        // Bits 2/3 decide whether an overflow is reported in the status.
        if self.control & 0x01 != 0 {
            self.left_a -= elapsed;
            if self.left_a <= 0 {
                self.left_a += self.length_a();
                self.status |= (self.control >> 2) & 1;
                csm = self.control & 0xC0 == 0x80;
            }
        }
        if self.control & 0x02 != 0 {
            self.left_b -= elapsed;
            if self.left_b <= 0 {
                self.left_b += self.length_b();
                self.status |= (self.control >> 2) & 2;
            }
        }
        csm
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
        assert!(!t.tick(134));
        assert_eq!(t.status(), 0);
        assert!(!t.tick(1));
        assert_eq!(t.status(), 1);
        t.write(0x27, 0x15); // clear flag, keep running (no reload)
        assert_eq!(t.status(), 0);
        assert!(!t.tick(134));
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
        while op.eg != Eg::Sustain { op.clock(0.01, 0.0, 0, 0.0, 44100.0); n += 1; }
        let ms = n as f64 / 44.1;
        assert!((ms - 28.8).abs() < 0.5, "decay took {ms} ms");
    }

    /// A fixed sequence using feedback, detune, envelopes, stereo and channel 3,
    /// but no LFO, SSG-EG or special mode.
    fn plain_sequence() -> Vec<i16> {
        let mut ym = Ym2612::new();
        for (part, ch) in [(0u8, 0u8), (0, 2), (1, 1)] {
            for slot in 0u8..4 {
                let off = slot * 4 + ch;
                ym.write(part, 0x30 + off, (slot + 1) << 4 | (slot + 1));
                ym.write(part, 0x40 + off, 0x08 + slot * 6);
                ym.write(part, 0x50 + off, 0x40 | (0x1F - slot * 5));
                ym.write(part, 0x60 + off, 0x0C + slot);
                ym.write(part, 0x70 + off, 0x06);
                ym.write(part, 0x80 + off, 0x37);
            }
            ym.write(part, 0xB0 + ch, 0x20 | (ch * 2 + part));
            ym.write(part, 0xB4 + ch, if ch == 2 { 0x80 } else { 0xC0 });
            ym.write(part, 0xA4 + ch, (3 + ch) << 3 | 2);
            ym.write(part, 0xA0 + ch, 0x69 + ch);
        }
        for key in [0xF0, 0xF2, 0xF5] { ym.write(0, 0x28, key); }
        let mut out = ym.generate_samples(44100, 6000);
        for key in [0x00, 0x02, 0x05] { ym.write(0, 0x28, key); }
        out.extend(ym.generate_samples(44100, 2000));
        out
    }

    #[test]
    fn plain_output_is_unchanged_without_new_features() {
        // Every 997th value, recorded before LFO, SSG-EG and special mode existed.
        let expected = [0, -503, 235, 129, -73, 146, -255, 834, -244, 250, 85, -70, -19, -121, 3, -120, -66];
        let out = plain_sequence();
        for (i, (&got, want)) in out.iter().skip(1).step_by(997).zip(expected).enumerate() {
            assert!((got as i32 - want).abs() <= 1, "point {i}: {got}, expected {want}");
        }
    }

    const HZ: f64 = 44100.0;

    /// The operator as first written, without shortcuts. Silence may come out
    /// as -0.0, which sounds the same.
    fn plain_clock(op: &mut Operator, base_inc: f64, mod_in: f64, key_code: u8, am: f64) -> f64 {
        fn step(rate6: u8) -> f64 {
            if rate6 < 2 { return 0.0; }
            let r = rate6.min(60) as i32;
            (4 + (r & 3)) as f64 / 8.0 * 2.0f64.powi((r >> 2) - 11)
        }
        let ticks = EG_RATE / HZ;
        let ks = key_code >> (3 - op.rate_scaling);
        let sl = if op.sustain_level == 15 { 31.0 } else { op.sustain_level as f64 } * 32.0;
        let fall = |op: &Operator, rate6: u8| {
            let step = step(rate6) * ticks;
            if !op.ssg_enabled() { step } else if op.env < SSG_LIMIT { step * 4.0 } else { 0.0 }
        };
        match op.eg {
            Eg::Off => {}
            Eg::Attack => {
                let rate = eg_rate(op.attack_rate, ks);
                op.env = if rate >= 62 { 0.0 } else { (op.env + 1.0) * (-step(rate) / 16.0 * ticks).exp() - 1.0 };
                if op.env <= 0.0 { op.env = 0.0; op.eg = Eg::Decay; }
            }
            Eg::Decay => {
                op.env += fall(op, eg_rate(op.decay_rate, ks));
                if op.env >= sl { op.eg = Eg::Sustain; }
            }
            Eg::Sustain => op.env = (op.env + fall(op, eg_rate(op.sustain_rate, ks))).min(ENV_MAX),
            Eg::Release => {
                op.env += fall(op, eg_rate(op.release_rate * 2 + 1, ks));
                let end = if op.ssg_enabled() { SSG_LIMIT } else { ENV_MAX };
                if op.env >= end { op.env = ENV_MAX; op.eg = Eg::Off; }
            }
        }
        op.end_ssg_cycle(eg_rate(op.attack_rate, ks));
        let mult = if op.mult == 0 { 0.5 } else { op.mult as f64 };
        op.phase = (op.phase + base_inc * mult * (DETUNE_CENTS[op.detune as usize] / 1200.0).exp2()).fract();
        let atten = op.level() + op.total_level as f64 * 8.0 + if op.am_enable { am } else { 0.0 };
        let amp = if atten >= ENV_MAX { 0.0 } else { (-atten / ENV_PER_OCTAVE).exp2() };
        op.output = ((op.phase + mod_in) * TAU).sin() * amp;
        op.output
    }

    #[test]
    fn operator_shortcuts_do_not_change_the_output() {
        let mut seed = 1u64;
        let mut rand = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut silent = 0;
        for case in 0..600 {
            let mut op = Operator::new();
            op.mult = rand(16) as u8;
            op.detune = rand(8) as u8;
            op.total_level = [0, 20, 127][rand(3) as usize];
            op.attack_rate = [31, rand(32) as u8][rand(2) as usize];
            op.decay_rate = rand(32) as u8;
            op.sustain_rate = rand(32) as u8;
            op.sustain_level = rand(16) as u8;
            op.release_rate = 8 + rand(8) as u8;
            op.rate_scaling = rand(4) as u8;
            op.am_enable = rand(2) == 0;
            op.ssg = rand(16) as u8;
            let mut plain = op.clone();
            let (inc, kc) = (rand(1000) as f64 / 20_000.0, rand(32) as u8);
            for n in 0..4000 {
                // Keyed from the start, released, then keyed again.
                if n == 0 || n == 3500 { op.key_on(); plain.key_on(); }
                if n == 2000 { op.key_off(); plain.key_off(); }
                let (mod_in, am) = (rand(2000) as f64 / 250.0 - 4.0, (n / 100) as f64);
                let (got, want) = (op.clock(inc, mod_in, kc, am, HZ), plain_clock(&mut plain, inc, mod_in, kc, am));
                assert!(got == want, "case {case} sample {n}: {got:e}, expected {want:e}");
                silent += (op.eg == Eg::Off) as u32;
            }
        }
        assert!(silent > 1000);
    }

    /// Mute OP2-OP4 of a `make_tone` chip, leaving a pure sine.
    fn lone_op1(ym: &mut Ym2612) {
        for off in [4, 8, 12] { ym.write(0, 0x40 + off, 0x7F); }
    }

    /// Cycles OP1 of channel 0 advances per second, sampled over `n` samples.
    fn op1_hz(ym: &mut Ym2612, n: usize) -> f64 {
        let mut cycles = 0.0;
        for _ in 0..n {
            let before = ym.channels[0].ops[0].phase;
            ym.next_sample(HZ);
            cycles += (ym.channels[0].ops[0].phase - before).rem_euclid(1.0);
        }
        cycles * HZ / n as f64
    }

    #[test]
    fn vibrato_depth_and_rate() {
        for (pms, cents) in [(1, 3.4), (5, 20.0), (7, 80.0)] {
            let mut ym = make_tone(440.0);
            let centre = op1_hz(&mut ym, 1);
            ym.write(0, 0xB4, 0xC0 | pms);
            ym.write(0, 0x22, 0x08); // rate 0 = 3.98 Hz
            let dev: Vec<f64> = (0..44100)
                .map(|_| 1200.0 * (op1_hz(&mut ym, 1) / centre).log2()).collect();
            let max = dev.iter().cloned().fold(f64::MIN, f64::max);
            let min = dev.iter().cloned().fold(f64::MAX, f64::min);
            assert!((max - cents).abs() < cents * 0.01, "PMS {pms}: +{max} cents");
            assert!((min + cents).abs() < cents * 0.01, "PMS {pms}: {min} cents");
            let rising = dev.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
            assert_eq!(rising, 3, "3.98 cycles hold three upward crossings after the start");
        }
    }

    #[test]
    fn writes_to_unused_registers_are_ignored() {
        let mut ym = Ym2612::new();
        ym.write(0, 0x33, 0x0F); // no channel in slot 3
        assert_eq!(ym.channels[2].ops[0].mult, 1);
        ym.write(1, 0x2B, 0x80); // DAC enable exists in part 0 only
        assert!(!ym.dac_enable);
    }

    #[test]
    fn lfo_rates() {
        for (rate, hz) in [3.85, 5.40, 5.86, 6.21, 6.71, 9.46, 52.0, 83.2].into_iter().enumerate() {
            let mut ym = Ym2612::new();
            ym.write(0, 0x22, 0x08 | rate as u8);
            let mut wraps = 0;
            for _ in 0..44_100 { // 10 s at a tenth of the usual rate
                let before = ym.lfo_phase;
                ym.next_sample(HZ / 10.0);
                wraps += (ym.lfo_phase < before) as u32;
            }
            assert!((wraps as f64 / 10.0 - hz).abs() <= 0.11, "rate {rate}: {wraps} in 10 s");
        }
    }

    /// Output level range in dB (loudest minus quietest) over one LFO period.
    fn tremolo_db(ams: u8, am_enable: u8, lfo: u8) -> f64 {
        let mut ym = make_tone(2000.0);
        lone_op1(&mut ym);
        ym.write(0, 0x60, am_enable);
        ym.write(0, 0xB4, 0xC0 | ams << 4);
        ym.write(0, 0x22, lfo);
        let out = ym.generate_samples(44100, 22050);
        let peaks: Vec<f64> = out.chunks(200)
            .map(|c| c.iter().map(|x| x.unsigned_abs()).max().unwrap() as f64).collect();
        let max = peaks.iter().cloned().fold(f64::MIN, f64::max);
        let min = peaks.iter().cloned().fold(f64::MAX, f64::min);
        20.0 * (max / min).log10()
    }

    #[test]
    fn tremolo_depth() {
        for (ams, db) in [(0, 0.0), (1, 1.4), (2, 5.9), (3, 11.8)] {
            let got = tremolo_db(ams, 0x80, 0x08);
            assert!((got - db).abs() < 0.25, "AMS {ams}: {got} dB");
        }
        assert!(tremolo_db(3, 0x00, 0x08) < 0.1, "needs the operator's AM bit");
    }

    #[test]
    fn disabled_lfo_does_nothing() {
        let run = |setup: &[(u8, u8)]| {
            let mut ym = make_tone(440.0);
            for &(reg, val) in setup { ym.write(0, reg, val); }
            ym.generate_samples(44100, 20000)
        };
        let plain = run(&[]);
        assert_eq!(run(&[(0xB4, 0xF7), (0x60, 0x80), (0x22, 0x07)]), plain);
        assert_eq!(run(&[(0xB4, 0xF7), (0x60, 0x80), (0x22, 0x0F), (0x22, 0x07)]), plain);
    }

    /// Operator with SSG-EG `shape`, keyed on. DR 20 gives rate 40 = 0.25 units
    /// per EG tick, x4 = 1, so a cycle lasts 512 ticks = 1271.7 samples.
    fn ssg_op(shape: u8) -> Operator {
        let mut op = Operator::new();
        (op.total_level, op.attack_rate, op.decay_rate) = (0, 31, 20);
        (op.sustain_level, op.sustain_rate, op.release_rate) = (4, 20, 7);
        op.ssg = shape;
        op.key_on();
        op
    }
    const SSG_CYCLE: f64 = 512.0 / EG_RATE * HZ;

    #[test]
    fn ssg_eg_shapes() {
        // Attenuation at the 1/4 and 3/4 points of the first four cycles.
        let (down, up) = ([128.0, 384.0], [384.0, 128.0]); // fading, swelling
        let (quiet, loud) = ([1024.0; 2], [0.0; 2]);
        for (shape, want) in [
            (0x8, [down, down, down, down]),
            (0x9, [down, quiet, quiet, quiet]),
            (0xA, [down, up, down, up]),
            (0xB, [down, loud, loud, loud]),
            (0xC, [up, up, up, up]),
            (0xD, [up, loud, loud, loud]),
            (0xE, [up, down, up, down]),
            (0xF, [up, quiet, quiet, quiet]),
        ] {
            let mut op = ssg_op(shape);
            let mut n = 0;
            for (i, want) in want.concat().into_iter().enumerate() {
                let at = ((i as f64 + 0.5) / 2.0 * SSG_CYCLE) as usize;
                while n < at { op.clock(0.01, 0.0, 0, 0.0, HZ); n += 1; }
                assert!((op.level() - want).abs() < 2.0,
                    "shape {shape:X}, point {i}: {} instead of {want}", op.level());
            }
        }
    }

    #[test]
    fn ssg_eg_repeat_period() {
        let mut op = ssg_op(0x8);
        let mut restarts = vec![];
        for n in 0..14000 {
            let before = op.env;
            op.clock(0.01, 0.0, 0, 0.0, HZ);
            if op.env < before - 100.0 && n > 0 { restarts.push(n); }
        }
        assert_eq!(restarts.len(), 11);
        let period = (restarts[10] - restarts[0]) as f64 / 10.0;
        assert!((period - SSG_CYCLE).abs() < 0.5, "period {period}, expected {SSG_CYCLE}");
    }

    #[test]
    fn ssg_eg_key_off_releases_from_the_audible_level() {
        // A quarter into an inverted cycle the raw counter is 128, heard as 384.
        let mut op = ssg_op(0xC);
        for _ in 0..(SSG_CYCLE / 4.0) as usize { op.clock(0.01, 0.0, 0, 0.0, HZ); }
        let heard = op.level();
        assert!((heard - 384.0).abs() < 2.0);
        op.key_off();
        assert_eq!(op.level(), heard, "no jump at key-off");
        // RR 7 is rate 30, x4 with SSG-EG; silent at the 0x200 threshold.
        let ticks = (512.0 - heard) / (eg_step(30) * 4.0);
        let mut n = 0;
        while op.eg != Eg::Off { op.clock(0.01, 0.0, 0, 0.0, HZ); n += 1; }
        assert!((n as f64 - ticks / EG_RATE * HZ).abs() < 2.0, "release took {n} samples");
        assert_eq!(op.level(), ENV_MAX);
    }

    #[test]
    fn channel_3_special_mode_gives_each_operator_its_own_pitch() {
        let mut ym = Ym2612::new();
        for slot in 0..4 { ym.write(0, 0x32 + slot * 4, 1); }
        ym.write(0, 0x28, 0xF2); // silent operators do not advance
        // (high register, low register, block)
        for (hi, lo, block) in [(0xA6, 0xA2, 1), (0xAD, 0xA9, 2), (0xAE, 0xAA, 3), (0xAC, 0xA8, 4)] {
            ym.write(0, hi, block << 3 | 4);
            ym.write(0, lo, 0);
        }
        let incs = |ym: &mut Ym2612| {
            for op in &mut ym.channels[2].ops { op.phase = 0.0; }
            ym.next_sample(HZ);
            [0, 1, 2, 3].map(|i| ym.channels[2].ops[i].phase * HZ)
        };
        let hz = |block: i32| 1024.0 * 2.0f64.powi(block - 1) * YM_RATE / (1 << 20) as f64;
        let near = |got: [f64; 4], want: [f64; 4]|
            assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-6), "{got:?} vs {want:?}");

        near(incs(&mut ym), [hz(1); 4]);
        for mode in [0x40, 0x80] {
            ym.write(0, 0x27, mode);
            near(incs(&mut ym), [hz(2), hz(3), hz(4), hz(1)]);
        }
        ym.write(0, 0x27, 0x15); // timer bits only
        near(incs(&mut ym), [hz(1); 4]);
    }

    #[test]
    fn channel_3_special_mode_uses_each_operators_key_code() {
        // Same decay rate, full key scaling: OP1 at block 7 must decay faster.
        let mut ym = Ym2612::new();
        for slot in 0..4 {
            ym.write(0, 0x52 + slot * 4, 0xDF);
            ym.write(0, 0x62 + slot * 4, 10);
        }
        ym.write(0, 0x27, 0x40);
        ym.write(0, 0xAD, 7 << 3);
        ym.write(0, 0xA9, 1);
        ym.write(0, 0x28, 0xF2);
        ym.generate_samples(44100, 500);
        let env = |i: usize| ym.channels[2].ops[i].env;
        // Key code 28 vs 0 → rate 48 vs 20: 2^7 times faster.
        assert!((env(0) / env(3) - 128.0).abs() < 0.5, "{} vs {}", env(0), env(3));
    }

    #[test]
    fn frequency_high_byte_waits_for_the_low_byte() {
        let mut ym = make_tone(440.0);
        let before = op1_hz(&mut ym, 10);
        ym.write(0, 0xA4, 5 << 3 | 1);
        assert!((op1_hz(&mut ym, 10) - before).abs() < 1e-6);
        ym.write(0, 0xA0, 0x23);
        assert_eq!((ym.channels[0].f_number, ym.channels[0].block), (0x123, 5));
        // The operator pitches of channel 3 have a latch of their own.
        ym.write(0, 0xAD, 6 << 3 | 2);
        assert_eq!(ym.ch3_freqs[0], (0, 0));
        ym.write(0, 0xA1, 0x45);
        ym.write(0, 0xA9, 0x67);
        assert_eq!((ym.channels[1].f_number, ym.channels[1].block), (0x145, 5));
        assert_eq!(ym.ch3_freqs[0], (0x267, 6));
    }

    /// Channel 3 with OP4 audible: instant attack, no decay, given release rate.
    fn csm_voice(release: u8) -> Ym2612 {
        let mut ym = Ym2612::new();
        ym.write(0, 0xA6, 4 << 3 | 2);
        ym.write(0, 0xA2, 0);
        ym.write(0, 0xAD, 4 << 3 | 2); // OP1 has a pitch of its own
        ym.write(0, 0xA9, 0);
        ym.write(0, 0xB2, 7);
        for slot in 0..4 {
            ym.write(0, 0x32 + slot * 4, 1);
            ym.write(0, 0x52 + slot * 4, 31);
            ym.write(0, 0x82 + slot * 4, release);
        }
        ym.write(0, 0x4E, 0);
        ym.write(0, 0x27, 0x80);
        ym
    }

    #[test]
    fn csm_overflow_plays_a_note_that_is_released_at_once() {
        let mut ym = csm_voice(15);
        assert!(ym.generate_samples(44100, 50).iter().all(|&s| s == 0));
        ym.csm_key_on();
        ym.next_sample(HZ);
        assert!(ym.channels[2].ops.iter().all(|op| op.env == 0.0 && op.eg != Eg::Release));
        ym.next_sample(HZ);
        assert!(ym.channels[2].ops.iter().all(|op| op.eg == Eg::Release));
        assert!(ym.generate_samples(44100, 100).iter().any(|&s| s != 0));
        ym.generate_samples(44100, 2000);
        assert!(ym.channels[2].ops.iter().all(|op| op.eg == Eg::Off));
        assert!([0, 1, 3, 4, 5].iter().all(|&c| ym.channels[c].ops.iter().all(|op| op.eg == Eg::Off)));
    }

    #[test]
    fn csm_overflow_leaves_held_notes_alone() {
        let mut ym = csm_voice(15);
        ym.write(0, 0x28, 0x82); // OP4 only
        ym.generate_samples(44100, 10);
        let phase = ym.channels[2].ops[3].phase;
        ym.csm_key_on();
        ym.generate_samples(44100, 2);
        let ops = &ym.channels[2].ops;
        assert!(ops[3].phase > phase && ops[3].eg != Eg::Release, "held by the register");
        assert!(ops[..3].iter().all(|op| op.eg == Eg::Release));
        // The register can take over a note the timer started.
        ym.csm_key_on();
        ym.next_sample(HZ);
        let phase = ym.channels[2].ops[0].phase;
        ym.write(0, 0x28, 0x12);
        ym.generate_samples(44100, 5);
        assert!(ym.channels[2].ops[0].phase > phase, "not restarted");
        assert!(ym.channels[2].ops[0].eg != Eg::Release);
    }

    #[test]
    fn repeated_csm_overflows_hold_the_note() {
        let mut ym = csm_voice(15);
        for n in 1..20 {
            ym.csm_key_on();
            ym.next_sample(HZ);
            let op = &ym.channels[2].ops[3];
            assert!(op.eg != Eg::Release);
            let phase = phase_inc(2 << 8, 4, HZ) * n as f64;
            assert!((op.phase - phase).abs() < 1e-9, "restarted");
        }
    }

    #[test]
    fn timer_a_reports_csm_only_in_mode_2() {
        for (mode, csm) in [(0x00, false), (0x40, false), (0x80, true), (0xC0, false)] {
            let mut t = Timers::default();
            t.write(0x24, 0xFF);
            t.write(0x25, 0x02);
            t.write(0x27, mode | 0x01); // the status flag need not be enabled
            assert!(!t.tick(134));
            assert_eq!(t.tick(1), csm);
            assert_eq!(t.status(), 0);
        }
    }
}
