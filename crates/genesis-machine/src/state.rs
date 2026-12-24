//! Save states: snapshot and restore of the whole emulated machine.
//!
//! Layout: magic, version, ROM hash, payload checksum, payload. The payload is
//! the machine's structs through serde and bincode with fixed-width integers.
//! ROM contents, framebuffer pixels and host-side state are not included.

use bincode::Options;
use genesis_core::state::hash64;
use genesis_cpu::{cpu::Cpu, system_bus::SystemBus};
use serde::{Deserialize, Serialize};

use crate::emulator::Emulator;

const MAGIC: &[u8; 8] = b"GENSTATE";
/// Increase whenever a serialized struct changes.
const VERSION: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 8 + 8;

#[derive(Serialize)]
struct SnapshotRef<'a> {
    cpu: &'a Cpu,
    bus: &'a SystemBus,
    line_overrun: u32,
    z80_debt: u32,
    frame_count: u64,
}

/// Must match `SnapshotRef` field for field.
#[derive(Deserialize)]
struct Snapshot {
    cpu: Cpu,
    bus: SystemBus,
    line_overrun: u32,
    z80_debt: u32,
    frame_count: u64,
}

/// Fixed-width integers make nearly every struct change alter the total length,
/// so decoding fails even if someone forgets to increase `VERSION`.
fn codec() -> impl Options {
    bincode::DefaultOptions::new().with_fixint_encoding()
}

impl Emulator {
    /// Serialize the machine. Panics while a frame is paused by `run_until`;
    /// `run_frame` never leaves one paused.
    pub fn save_state(&self) -> Vec<u8> {
        self.try_save_state().expect("save_state")
    }

    /// Serialize the machine, or fail if a frame is paused part way through:
    /// snapshots do not record the position within a frame.
    pub fn try_save_state(&self) -> Result<Vec<u8>, String> {
        // Naming every field makes adding one a compile error here, forcing a
        // decision on whether it belongs in save states.
        let Emulator {
            cpu, bus, line_overrun, z80_debt, frame_count,
            // Always `None` in a snapshot; checked below.
            position,
            // Constant, host-side or diagnostic.
            audio: _, audio_enabled: _, wav: _, p1: _, p2: _,
            sram_path: _, debug: _, diag_dump: _, diag_next_dump: _, diag_seq: _,
        } = self;
        if position.is_some() {
            return Err("cannot save a state in the middle of a frame".into());
        }
        let snapshot = SnapshotRef {
            cpu, bus,
            line_overrun: *line_overrun, z80_debt: *z80_debt, frame_count: *frame_count,
        };

        let mut out = Vec::with_capacity(HEADER_LEN + 0x24000 + bus.sram.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&bus.rom.hash.to_le_bytes());
        out.extend_from_slice(&[0; 8]); // checksum, filled in below
        codec().serialize_into(&mut out, &snapshot).expect("writing to a Vec cannot fail");
        let checksum = hash64(&out[HEADER_LEN..]);
        out[HEADER_LEN - 8..HEADER_LEN].copy_from_slice(&checksum.to_le_bytes());
        Ok(out)
    }

    /// Restore a snapshot from `save_state`. On error the machine is unchanged.
    /// A paused frame is abandoned; the next run begins the restored frame.
    ///
    /// The framebuffer keeps its current pixels until the next frame is drawn,
    /// or longer for lines the VDP does not draw (display off, interlace).
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < HEADER_LEN || &data[..8] != MAGIC {
            return Err("not a save state".into());
        }
        let u64_at = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(format!("save state version {version} is not supported (expected {VERSION})"));
        }
        if u64_at(12) != self.bus.rom.hash {
            return Err("save state belongs to a different ROM".into());
        }
        let payload = &data[HEADER_LEN..];
        if u64_at(20) != hash64(payload) {
            return Err("save state is corrupt".into());
        }
        let s: Snapshot = codec().deserialize(payload)
            .map_err(|e| format!("save state is not readable: {e}"))?;

        self.cpu = s.cpu;
        self.bus.restore(s.bus);
        self.line_overrun = s.line_overrun;
        self.z80_debt = s.z80_debt;
        self.frame_count = s.frame_count;
        self.position = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genesis_audio::{AudioOut, NullOut};
    use std::time::Instant;

    struct Out48k;
    impl AudioOut for Out48k {
        fn push_samples(&mut self, _: &[i16]) {}
        fn sample_rate(&self) -> u32 { 48_000 }
        fn channels(&self) -> u16 { 2 }
    }

    /// Z80: play an FM tone, then count at $1000 while the VBlank interrupt
    /// changes the pitch each frame.
    const Z80_CODE: &[u8] = &[
        0x31, 0x00, 0x1F,       // LD SP,1F00
        0xED, 0x56,             // IM 1
        0x21, 0x60, 0x00,       // LD HL,table
        0x7E, 0xFE, 0xFF,       // loop: LD A,(HL); CP FF
        0x28, 0x0B,             // JR Z,done
        0x32, 0x00, 0x40, 0x23, // LD (4000),A; INC HL
        0x7E, 0x32, 0x01, 0x40, 0x23, // LD A,(HL); LD (4001),A; INC HL
        0x18, 0xF0,             // JR loop
        0xFB,                   // done: EI
        0x21, 0x00, 0x10,       // LD HL,1000
        0x34, 0x18, 0xFD,       // INC (HL); JR -3
    ];
    const Z80_IRQ: &[u8] = &[
        0xF5, 0x3A, 0x01, 0x10, 0x3C, 0x32, 0x01, 0x10, // PUSH AF; (1001)++
        0x3E, 0xA0, 0x32, 0x00, 0x40,                   // latch reg A0
        0x3A, 0x01, 0x10, 0x32, 0x01, 0x40,             // write the counter
        0xF1, 0xFB, 0xC9,                               // POP AF; EI; RET
    ];
    const YM_TABLE: &[u8] = &[
        0xA4, 0x22, 0xA0, 0x69, 0xB0, 0x3C, 0xB4, 0xC0,
        0x30, 0x01, 0x34, 0x02, 0x38, 0x01, 0x3C, 0x01,
        0x40, 0x18, 0x44, 0x18, 0x48, 0x08, 0x4C, 0x08,
        0x50, 0x1F, 0x54, 0x1F, 0x58, 0x1F, 0x5C, 0x0C,
        0x60, 0x04, 0x64, 0x04, 0x68, 0x04, 0x6C, 0x04,
        0x80, 0x2F, 0x84, 0x2F, 0x88, 0x2F, 0x8C, 0x2F,
        0x24, 0x10, 0x27, 0x05, 0x28, 0xF0, 0xFF,
    ];

    /// A ROM whose 68K, Z80, VDP, YM2612 and PSG are all busy every frame.
    fn synthetic_rom(sram: bool) -> Vec<u8> {
        let mut rom = vec![0u8; 0x1000];
        let mut put = |at: usize, words: &[u16]| {
            for (i, w) in words.iter().enumerate() {
                rom[at + i * 2..at + i * 2 + 2].copy_from_slice(&w.to_be_bytes());
            }
        };
        put(0x000, &[0x00FF, 0xFE00, 0x0000, 0x0200]); // SSP, PC
        put(0x078, &[0x0000, 0x0300]);                 // level 6 vector
        put(0x200, &[
            0x33FC, 0x0100, 0x00A1, 0x1100, // MOVE.W #$100,$A11100  take the Z80 bus
            0x33FC, 0x0100, 0x00A1, 0x1200, // MOVE.W #$100,$A11200  release reset
            0x41F9, 0x0000, 0x0400,         // LEA $400,A0
            0x43F9, 0x00A0, 0x0000,         // LEA $A00000,A1
            0x303C, 0x00FF,                 // MOVE.W #255,D0
            0x12D8,                         // MOVE.B (A0)+,(A1)+
            0x51C8, 0xFFFC,                 // DBRA D0,*-2
            0x33FC, 0x0000, 0x00A1, 0x1100, // MOVE.W #0,$A11100  start the Z80
            0x33FC, 0x8174, 0x00C0, 0x0004, // display, VInt and DMA on
            0x33FC, 0x8F02, 0x00C0, 0x0004, // auto-increment 2
            0x33FC, 0x8C81, 0x00C0, 0x0004, // H40
            0x13FC, 0x008A, 0x00C0, 0x0011, // PSG channel 0 period
            0x13FC, 0x0005, 0x00C0, 0x0011,
            0x13FC, 0x0092, 0x00C0, 0x0011, // PSG channel 0 volume
            0x46FC, 0x2300,                 // MOVE #$2300,SR
            0x52B9, 0x00FF, 0x0000,         // loop: ADDQ.L #1,$FF0000
            0x2039, 0x00FF, 0x0000,         // MOVE.L $FF0000,D0
            0xD280,                         // ADD.L D0,D1
            0x23C1, 0x00FF, 0x0010,         // MOVE.L D1,$FF0010
            0x33C1, 0x00C0, 0x0000,         // MOVE.W D1,$C00000
            0x60E4,                         // BRA loop
        ]);
        put(0x300, &[
            0x23FC, 0xC000, 0x0000, 0x00C0, 0x0004, // CRAM write, address 0
            0x33C1, 0x00C0, 0x0000,                 // MOVE.W D1,$C00000
            0x33C0, 0x00C0, 0x0000,                 // MOVE.W D0,$C00000
            0x23FC, 0x4000, 0x0000, 0x00C0, 0x0004, // VRAM write, address 0
            0x4E73,                                 // RTE
        ]);
        rom[0x400..0x400 + Z80_CODE.len()].copy_from_slice(Z80_CODE);
        rom[0x438..0x438 + Z80_IRQ.len()].copy_from_slice(Z80_IRQ);
        rom[0x460..0x460 + YM_TABLE.len()].copy_from_slice(YM_TABLE);
        if sram {
            rom[0x1B0..0x1B2].copy_from_slice(b"RA");
            rom[0x1B4..0x1B8].copy_from_slice(&0x20_0000u32.to_be_bytes());
            rom[0x1B8..0x1BC].copy_from_slice(&0x20_1FFFu32.to_be_bytes());
        }
        rom
    }

    fn boot(rom: &[u8]) -> Emulator {
        Emulator::new(rom, None, Box::new(NullOut)).unwrap()
    }

    /// Run `n` frames with changing input; per frame, hash picture, RAM and audio.
    fn run(emu: &mut Emulator, n: u64) -> Vec<[u64; 3]> {
        (0..n).map(|i| {
            emu.p1.buttons = if i % 40 < 20 { 0x7F } else { 0xF7 }; // Start / Right
            emu.wav = Some(Vec::new());
            emu.run_frame();
            let audio: Vec<u8> = emu.wav.take().unwrap().iter()
                .flat_map(|s| s.to_le_bytes()).collect();
            [hash64(&emu.bus.vdp.framebuffer), hash64(&emu.bus.ram[..]), hash64(&audio)]
        }).collect()
    }

    /// Pauses after pseudo-random numbers of instructions, now before and now
    /// after one.
    struct Slicer { rng: u64, left: u64, mask: u64, before: bool }
    impl Slicer {
        fn refill(&mut self) {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            self.left = 1 + (self.rng & self.mask);
            self.before = self.rng >> 60 & 1 != 0;
        }
    }
    impl crate::Monitor for Slicer {
        fn pause_before(&mut self, _: &Cpu, _: &SystemBus) -> bool {
            self.before && self.left == 0
        }
        fn pause_after(&mut self, _: &Cpu, _: &SystemBus) -> bool {
            self.left -= 1;
            !self.before && self.left == 0
        }
    }

    /// Two machines, one run by whole frames and one in slices, must agree on
    /// complete state, picture and sound after every frame.
    fn check_slices(rom: &[u8], frames: u64, mask: u64) {
        let (mut whole, mut sliced) = (boot(rom), boot(rom));
        whole.wav = Some(Vec::new());
        sliced.wav = Some(Vec::new());
        let mut slicer = Slicer { rng: 0x9E37_79B9_7F4A_7C15 ^ mask, left: 0, mask, before: false };
        let mut pauses = 0u64;
        for i in 0..frames {
            let buttons = if i % 40 < 20 { 0x7F } else { 0xF7 };
            whole.p1.buttons = buttons;
            sliced.p1.buttons = buttons;
            let vblank = whole.run_frame();
            loop {
                if slicer.left == 0 { slicer.refill(); }
                match sliced.run_until(&mut slicer) {
                    crate::RunEnd::Frame { vblank: v } => { assert_eq!(v, vblank); break }
                    crate::RunEnd::Paused => {
                        pauses += 1;
                        assert!(!sliced.between_frames());
                        assert!(sliced.try_save_state().is_err());
                        // Input changed mid-frame must wait for the next frame.
                        sliced.p1.buttons = 0;
                    }
                }
            }
            assert!(sliced.save_state() == whole.save_state(), "frame {i}");
            assert!(sliced.bus.vdp.framebuffer == whole.bus.vdp.framebuffer, "frame {i}");
        }
        assert!(sliced.wav == whole.wav);
        assert!(pauses > frames, "{pauses}");
    }

    #[test]
    fn slices_equal_whole_frames() {
        for mask in [0, 15, 1023] { check_slices(&synthetic_rom(false), 60, mask); }
    }

    #[test]
    fn slices_equal_whole_frames_on_a_real_rom() {
        let Some(rom) = real_rom() else { return };
        check_slices(&rom, 600, 255);
    }

    #[test]
    fn frame_can_be_finished_or_abandoned_after_a_pause() {
        let rom = synthetic_rom(false);
        let mut a = boot(&rom);
        run(&mut a, 5);
        let start = a.save_state();
        a.run_frame();
        let end = a.save_state();

        let pause = || Slicer { rng: 1, left: 500, mask: 0, before: false };
        a.load_state(&start).unwrap();
        assert_eq!(a.run_until(&mut pause()), crate::RunEnd::Paused);
        a.run_frame();
        assert!(a.save_state() == end, "run_frame finishes the paused frame");

        a.load_state(&start).unwrap();
        a.run_until(&mut pause());
        a.load_state(&start).unwrap();
        assert!(a.save_state() == start);
        a.run_frame();
        assert!(a.save_state() == end, "loading drops the paused position");
    }

    fn check_determinism(rom: &[u8], warmup: u64, frames: u64) {
        let mut emu = boot(rom);
        run(&mut emu, warmup);
        let state = emu.save_state();
        let expected = run(&mut emu, frames);
        let end = emu.save_state();

        emu.load_state(&state).unwrap();
        assert!(emu.save_state() == state, "load then save must reproduce the state");
        assert_eq!(run(&mut emu, frames), expected, "same emulator");
        assert!(emu.save_state() == end);

        let mut fresh = boot(rom);
        fresh.load_state(&state).unwrap();
        assert_eq!(run(&mut fresh, frames), expected, "fresh emulator");
        assert!(fresh.save_state() == end);
    }

    #[test]
    fn synthetic_rom_exercises_the_machine() {
        let mut emu = boot(&synthetic_rom(false));
        let hashes = run(&mut emu, 30);
        assert!(!emu.cpu.halted);
        assert!(emu.bus.apu.z80.bus.ram[0x1001] > 20, "Z80 interrupts");
        for part in 0..3 {
            let mut h: Vec<u64> = hashes[5..].iter().map(|h| h[part]).collect();
            h.sort();
            h.dedup();
            assert!(h.len() > 20, "part {part} must change from frame to frame: {}", h.len());
        }
    }

    #[test]
    fn synthetic_rom_replays_identically() {
        // Different save points catch the chips at different internal positions.
        for warmup in [1, 7, 30] { check_determinism(&synthetic_rom(false), warmup, 40); }
    }

    /// Lines passed with the display off keep old pixels, which states omit.
    /// Everything else, and the picture once redrawn, must still match.
    #[test]
    fn state_saved_with_display_off_differs_only_in_undrawn_pixels() {
        let mut emu = boot(&synthetic_rom(false));
        assert!(!emu.bus.vdp.regs.display_enabled());
        let state = emu.save_state();
        let mut expected = run(&mut emu, 20);
        let end = emu.save_state();
        emu.load_state(&state).unwrap();
        let mut actual = run(&mut emu, 20);
        expected[0][0] = 0; // the display is switched on during this frame
        actual[0][0] = 0;
        assert_eq!(actual, expected);
        assert!(emu.save_state() == end);
    }

    #[test]
    fn sram_is_restored() {
        let mut emu = boot(&synthetic_rom(true));
        assert_eq!(emu.bus.sram.len(), 0x2000);
        emu.bus.sram[0x123] = 0x42;
        let state = emu.save_state();
        emu.bus.sram[0x123] = 0;
        emu.load_state(&state).unwrap();
        assert_eq!(emu.bus.sram[0x123], 0x42);
    }

    #[test]
    fn host_state_and_rom_survive_loading() {
        let rom = synthetic_rom(false);
        let mut a = boot(&rom);
        run(&mut a, 5);
        let mut b = Emulator::new(&rom, None, Box::new(Out48k)).unwrap();
        b.load_state(&a.save_state()).unwrap();
        assert_eq!(b.bus.rom.data, rom);
        assert_eq!(&b.bus.apu.z80.bus.cart[..], &rom[..]);
        assert_eq!(b.bus.vdp.framebuffer.len(), a.bus.vdp.framebuffer.len());
        b.wav = Some(Vec::new());
        for _ in 0..60 { b.run_frame(); }
        let frames = b.wav.as_ref().unwrap().len() / 2;
        assert!((47_000..49_000).contains(&frames), "still 48 kHz: {frames}");
    }

    #[test]
    fn bad_input_is_rejected_and_changes_nothing() {
        let mut emu = boot(&synthetic_rom(false));
        run(&mut emu, 10);
        let good = emu.save_state();
        run(&mut emu, 3);
        let before = emu.save_state();
        let pixels = emu.bus.vdp.framebuffer.clone();

        let mut bad: Vec<Vec<u8>> = vec![Vec::new(), vec![0xFF; 5000]];
        for len in (0..64).chain((64..good.len()).step_by(4999)) { bad.push(good[..len].to_vec()); }
        for i in (0..64).chain((64..good.len()).step_by(4999)) {
            let mut b = good.clone();
            b[i] ^= 0x81;
            bad.push(b);
        }
        let mut longer = good.clone();
        longer.push(0);
        bad.push(longer);
        for b in &bad { assert!(emu.load_state(b).is_err()); }

        assert!(emu.save_state() == before);
        assert!(emu.bus.vdp.framebuffer == pixels);
        emu.load_state(&good).unwrap();
    }

    /// With the checksum made valid, decoding itself must cope with bad data.
    #[test]
    fn malformed_payload_with_valid_checksum_does_not_panic() {
        let mut emu = boot(&synthetic_rom(false));
        let good = emu.save_state();
        let reseal = |mut s: Vec<u8>| {
            let sum = hash64(&s[HEADER_LEN..]);
            s[HEADER_LEN - 8..HEADER_LEN].copy_from_slice(&sum.to_le_bytes());
            s
        };
        for len in (HEADER_LEN..good.len()).step_by(997) {
            assert!(emu.load_state(&reseal(good[..len].to_vec())).is_err(), "length {len}");
        }
        let mut longer = good.clone();
        longer.extend([0; 4]);
        assert!(emu.load_state(&reseal(longer)).is_err());
        // Huge lengths and invalid tags: an error or a load, but no panic.
        // The ranges are the CPU and I/O fields, and the VDP and sound state after VRAM.
        let after_vram = HEADER_LEN + 2 * 0x10000;
        for at in (HEADER_LEN..HEADER_LEN + 200)
            .chain(after_vram..after_vram + 800)
            .chain(good.len() - 1200..good.len() - 8)
        {
            let mut b = good.clone();
            b[at..at + 8].fill(0xFF);
            let _ = emu.load_state(&reseal(b));
        }
    }

    #[test]
    fn state_from_another_rom_or_version_is_rejected() {
        let rom = synthetic_rom(false);
        let state = boot(&rom).save_state();
        let mut other = rom.clone();
        other[0xFFF] ^= 1;
        assert!(boot(&other).load_state(&state).unwrap_err().contains("different ROM"));
        let mut old = state.clone();
        old[8] = old[8].wrapping_add(1);
        assert!(boot(&rom).load_state(&old).unwrap_err().contains("version"));
    }

    /// Path from GENESIS_TEST_ROM, or the usual place under target/.
    fn real_rom() -> Option<Vec<u8>> {
        let path = std::env::var("GENESIS_TEST_ROM").unwrap_or_else(|_| {
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/roms/sonic.md").into()
        });
        let rom = std::fs::read(&path).ok();
        if rom.is_none() { eprintln!("skipped: no ROM at {path}"); }
        rom
    }

    #[test]
    fn real_rom_replays_identically() {
        let Some(rom) = real_rom() else { return };
        for warmup in [100, 600] { check_determinism(&rom, warmup, 200); }
    }

    /// cargo test --release -p genesis-emu -- --ignored --nocapture state_speed
    #[test]
    #[ignore = "measurement"]
    fn state_speed() {
        let rom = real_rom().unwrap_or_else(|| synthetic_rom(false));
        let mut emu = boot(&rom);
        run(&mut emu, 300);
        let state = emu.save_state();
        fn times(mut f: impl FnMut()) -> [std::time::Duration; 2] {
            let mut t: Vec<_> = (0..1000)
                .map(|_| { let t = Instant::now(); f(); t.elapsed() }).collect();
            t.sort();
            [t[500], t[990]]
        }
        let save = times(|| { std::hint::black_box(emu.save_state()); });
        let load = times(|| emu.load_state(&state).unwrap());
        println!("{} bytes; [median, p99] save {save:?}, load {load:?}", state.len());
    }

    /// The video standard travels with the state, all parts of it together.
    #[test]
    fn pal_state_loads_into_ntsc_machine() {
        let rom = synthetic_rom(false);
        let new = || Emulator::new(&rom, None, Box::new(NullOut)).unwrap();
        let mut pal = new();
        pal.force_region("E").unwrap();
        for _ in 0..20 { pal.run_frame(); }
        let state = pal.save_state();

        let mut other = new();
        assert_ne!(other.frame_duration(), pal.frame_duration());
        other.load_state(&state).unwrap();
        assert_eq!(other.frame_duration(), pal.frame_duration());
        for _ in 0..20 { pal.run_frame(); other.run_frame(); }
        assert!(pal.save_state() == other.save_state());
    }

    /// Rewind history returns the machine's exact past states, and play
    /// continued from any of them repeats what happened the first time.
    #[test]
    fn rewinding_the_real_machine_is_exact() {
        let mut emu = Emulator::new(&synthetic_rom(false), None, Box::new(NullOut)).unwrap();
        let mut history = crate::rewind::RewindBuffer::new(8 << 20);
        let mut states = Vec::new();
        for _ in 0..40 {
            for _ in 0..3 { emu.run_frame(); }
            states.push(emu.save_state());
            history.push(emu.save_state());
        }
        let last = states.last().unwrap().clone();
        for past in states.iter().rev().take(30) {
            assert!(history.step_back().unwrap()[..] == past[..]);
        }
        emu.load_state(&states[10]).unwrap();
        for _ in 0..29 * 3 { emu.run_frame(); }
        assert!(emu.save_state() == last);
    }
}
