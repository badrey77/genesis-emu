//! Frame-rate benchmark for the emulation core, without a window or sound card.
//!
//!   cargo run --release -p genesis-cpu --example bench -- ROM [FRAMES] [ROUNDS]
//!   cargo run --release -p genesis-cpu --example bench -- ROM FRAMES hash
//!
//! Every round runs three times from reset: untimed inside, for the frame rate;
//! with a clock around each component; and again with almost no audio output,
//! which separates the Z80 from sound synthesis. The best round is reported,
//! as other load on the machine can only make a round slower.
//!
//! `hash` prints a hash of all video, all audio and the final memories
//! instead, to check that a change left the output alone.

use std::hash::{DefaultHasher, Hasher};
use std::time::{Duration, Instant};

use genesis_core::rom::Rom;
use genesis_cpu::{cpu::Cpu, system_bus::SystemBus};
use genesis_vdp::render::MASTER_CLOCKS_PER_LINE;

struct Machine { cpu: Cpu, bus: SystemBus, overrun: u32, z80_debt: u32 }

#[derive(Default, Clone, Copy)]
struct Split { cpu: Duration, vdp: Duration, apu: Duration }

impl Machine {
    fn new(rom: &[u8], sample_rate: u32) -> Self {
        let mut bus = SystemBus::new(Rom::load(rom).expect("load ROM"));
        bus.apu.set_sample_rate(sample_rate);
        let cpu = Cpu::new(&mut bus).expect("reset CPU");
        Machine { cpu, bus, overrun: 0, z80_debt: 0 }
    }

    /// The frame loop of genesis-machine, which this crate cannot depend on.
    fn run_frame<const TIMED: bool>(&mut self, split: &mut Split) -> Vec<i16> {
        let now = || TIMED.then(Instant::now);
        let add = |total: &mut Duration, from: Option<Instant>, to: Option<Instant>| {
            if let (Some(from), Some(to)) = (from, to) { *total += to - from; }
        };
        for line in 0..self.bus.vdp.total_lines() {
            let t0 = now();
            self.bus.apu.set_int(self.bus.vdp.scanline == self.bus.vdp.regs.screen_height());
            self.bus.begin_apu_line(self.z80_debt);
            let (v_int, h_int) = self.bus.vdp.step_scanline();
            let t1 = now();
            if v_int && self.bus.vdp.regs.v_int_enabled() { self.cpu.interrupt(6); }
            if h_int { self.cpu.interrupt(4); }

            let clocks = line * MASTER_CLOCKS_PER_LINE;
            let budget = (clocks + MASTER_CLOCKS_PER_LINE) / 7 - clocks / 7;
            let mut used = self.overrun;
            while used < budget {
                let stall = self.bus.dma_cycles_remaining.min(budget - used);
                if stall > 0 {
                    used += stall;
                    self.bus.dma_cycles_remaining -= stall;
                    continue;
                }
                self.bus.vdp.set_line_cycles(used);
                used += self.cpu.step(&mut self.bus).expect("68K error");
            }
            self.overrun = used - budget;
            let t2 = now();

            let z80_cycles = (self.z80_debt + budget * 7) / 15;
            self.z80_debt = self.bus.finish_apu_line(budget);
            self.bus.joypad1.tick(z80_cycles);
            self.bus.joypad2.tick(z80_cycles);
            let t3 = now();
            add(&mut split.vdp, t0, t1);
            add(&mut split.cpu, t1, t2);
            add(&mut split.apu, t2, t3);
        }
        self.bus.apu.take_audio()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: bench ROM [FRAMES] [ROUNDS | hash]");
        std::process::exit(2);
    };
    let rom = std::fs::read(path).expect("read ROM");
    let frames: u32 = args.get(1).map_or(1200, |a| a.parse().expect("FRAMES"));

    if args.get(2).is_some_and(|a| a == "hash") {
        let mut m = Machine::new(&rom, 44_100);
        let (mut video, mut audio) = (DefaultHasher::new(), DefaultHasher::new());
        for _ in 0..frames {
            for s in m.run_frame::<false>(&mut Split::default()) { audio.write_i16(s); }
            video.write(&m.bus.vdp.framebuffer);
        }
        let mut state = DefaultHasher::new();
        state.write(&m.bus.ram[..]);
        state.write(&m.bus.vdp.vram.0[..]);
        state.write(&m.bus.apu.z80.bus.ram[..]);
        state.write_u64(m.cpu.cycles);
        state.write_u64(m.bus.apu.z80.cycles);
        println!("{frames} frames: video {:016x} audio {:016x} state {:016x}",
            video.finish(), audio.finish(), state.finish());
        return;
    }

    let rounds: u32 = args.get(2).map_or(3, |a| a.parse().expect("ROUNDS"));
    let mut best = [Duration::MAX; 5]; // whole frame, 68K, VDP, Z80 + sound, Z80
    for _ in 0..rounds {
        let mut split = Split::default();
        let mut m = Machine::new(&rom, 44_100);
        let start = Instant::now();
        for _ in 0..frames { m.run_frame::<false>(&mut split); }
        let whole = start.elapsed();

        let mut m = Machine::new(&rom, 44_100);
        for _ in 0..frames { m.run_frame::<true>(&mut split); }
        let mut quiet = Split::default();
        let mut m = Machine::new(&rom, 1);
        for _ in 0..frames { m.run_frame::<true>(&mut quiet); }

        for (b, t) in best.iter_mut().zip([whole, split.cpu, split.vdp, split.apu, quiet.apu]) {
            *b = (*b).min(t);
        }
    }
    let us = best.map(|t| t.as_secs_f64() * 1e6 / frames as f64);
    println!("{:.0} fps, {:.0} us/frame: 68K {:.0}, VDP {:.0}, Z80 {:.0}, synthesis {:.0}",
        1e6 / us[0], us[0], us[1], us[2], us[4], us[3] - us[4]);
}
