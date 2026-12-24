//! The emulated machine: owns the CPU and bus and runs whole frames.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use genesis_audio::AudioOut;
use genesis_core::rom::Rom;
use genesis_cpu::{cpu::Cpu, system_bus::{ConsoleRegion, SystemBus}};
use genesis_vdp::render::MASTER_CLOCKS_PER_LINE;

use crate::output::save_png_from_rgba_fb;

// ── Input state ────────────────────────────────────────────────────────────────

pub struct JoyInput {
    pub buttons:  u8,  // active-low: bit0=Up,1=Down,2=Left,3=Right,4=B,5=C,6=A,7=Start
    pub buttons6: u8,  // active-low extras: bit0=Z,1=Y,2=X,3=Mode
}

impl JoyInput {
    pub fn new() -> Self { JoyInput { buttons: 0xFF, buttons6: 0xFF } }
}

// ── Watching and pausing the frame loop ────────────────────────────────────────

/// Drives and observes the 68K inside `Emulator::run_until`. The default
/// methods run at full speed and never pause.
pub trait Monitor {
    /// Called before each instruction (or interrupt entry) with interrupts
    /// already asserted. Return true to pause without executing it.
    #[inline(always)]
    fn pause_before(&mut self, _cpu: &Cpu, _bus: &SystemBus) -> bool { false }

    /// Execute one instruction. Must call `cpu.step` exactly once, on `bus` or
    /// on a wrapper that forwards every access to it.
    #[inline(always)]
    fn step(&mut self, cpu: &mut Cpu, bus: &mut SystemBus) -> genesis_core::error::Result<u32> {
        cpu.step(bus)
    }

    /// Called after each instruction. Return true to pause.
    #[inline(always)]
    fn pause_after(&mut self, _cpu: &Cpu, _bus: &SystemBus) -> bool { false }
}

/// Runs without watching anything.
pub struct FreeRun;
impl Monitor for FreeRun {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// The frame is complete; `vblank` tells whether V-blank fired in it.
    Frame { vblank: bool },
    /// The monitor paused; the next run continues exactly there.
    Paused,
}

/// Where a paused frame continues: always inside the 68K's part of a line,
/// after that line's VDP step and before its sound.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FramePosition {
    line: u32,
    /// 68K cycles already used on this line.
    line_cycles: u32,
    vblank: bool,
}

// ── Emulator state ─────────────────────────────────────────────────────────────

pub struct Emulator {
    pub cpu:   Cpu,
    pub bus:   SystemBus,
    pub audio: Box<dyn AudioOut>,
    pub p1:    JoyInput,
    pub p2:    JoyInput,
    pub debug: bool,
    /// 68K cycles run past the end of the previous scanline.
    pub line_overrun: u32,
    pub frame_count:     u64,
    /// Set only while a frame is paused part way through.
    pub(crate) position: Option<FramePosition>,
    pub sram_path: Option<String>,
    // Z80 fractional-cycle accumulator.
    // Exact ratio: Z80_clk / 68K_clk = (master/15) / (master/7) = 7/15.
    // Stored in units of 1/15 68K cycles to avoid floating-point.
    pub z80_debt: u32,

    pub diag_dump: bool,
    pub diag_next_dump: Instant,
    pub diag_seq: u64,

    /// Captured audio when `--wav` is given in trace mode.
    pub wav: Option<Vec<i16>>,

    /// When false, generated audio is discarded instead of played.
    pub audio_enabled: bool,
}

impl Drop for Emulator {
    fn drop(&mut self) {
        if let Some(ref path) = self.sram_path {
            let _ = self.bus.save_sram(path);
        }
    }
}

impl Emulator {
    pub fn new(
        rom_bytes: &[u8],
        sram_path: Option<String>,
        audio: Box<dyn AudioOut>,
    ) -> Result<Self, String> {
        let rom = Rom::load(rom_bytes).map_err(|e| e.to_string())?;
        let mut bus = SystemBus::new(rom);
        if let Some(ref path) = sram_path {
            bus.load_sram(path);
        }
        bus.apu.set_sample_rate(audio.sample_rate());
        let cpu = Cpu::new(&mut bus).map_err(|e| e.to_string())?;
        Ok(Emulator {
            cpu, bus, audio,
            p1: JoyInput::new(), p2: JoyInput::new(),
            debug: false,
            line_overrun: 0, frame_count: 0, position: None, sram_path,
            z80_debt: 0,
            diag_dump: false,
            diag_next_dump: Instant::now(),
            diag_seq: 0,
            wav: None,
            audio_enabled: true,
        })
    }

    /// Real-time length of one frame at normal speed.
    pub fn frame_duration(&self) -> Duration {
        let vdp = &self.bus.vdp;
        let clocks = (MASTER_CLOCKS_PER_LINE * vdp.total_lines()) as u64;
        Duration::from_nanos(clocks * 1_000_000_000 / vdp.master_clock() as u64)
    }

    /// Override the console region chosen from the ROM header: "J", "U" or "E"
    /// (PAL), in either case. Call before the first frame.
    pub fn force_region(&mut self, code: &str) -> Result<(), String> {
        let region = match code.to_ascii_uppercase().as_str() {
            "J" => ConsoleRegion::Japan,
            "U" => ConsoleRegion::Usa,
            "E" => ConsoleRegion::Europe,
            _ => return Err(format!("unknown region '{code}' (expected J, U or E)")),
        };
        self.bus.set_region(region);
        Ok(())
    }

    /// Run one full frame, or finish the one that is paused. Returns true if
    /// V-blank fired in it.
    pub fn run_frame(&mut self) -> bool {
        matches!(self.run_until(&mut FreeRun), RunEnd::Frame { vblank: true })
    }

    /// True when the last frame is complete and the next has not begun. Save
    /// states can only be taken here.
    pub fn between_frames(&self) -> bool { self.position.is_none() }

    /// Run until the current frame ends or `monitor` pauses. How a frame is cut
    /// up by pauses has no effect on emulation.
    pub fn run_until<M: Monitor>(&mut self, monitor: &mut M) -> RunEnd {
        let mut paused = self.position.take();
        if paused.is_none() { self.latch_input(); }

        let total_lines = self.bus.vdp.total_lines();
        let first_line = paused.map_or(0, |p| p.line);
        let mut vblank_fired = paused.is_some_and(|p| p.vblank);

        for line in first_line..total_lines {
            let mut line_cycles = match paused.take() {
                Some(p) => p.line_cycles,
                None => {
                    vblank_fired |= self.begin_line();
                    self.line_overrun
                }
            };

            // Run 68K CPU for this scanline's worth of cycles. A line is
            // 488 4/7 cycles (master / 7), so each line gets 488 or 489.
            let clocks = line * MASTER_CLOCKS_PER_LINE;
            let cycles_per_line = (clocks + MASTER_CLOCKS_PER_LINE) / 7 - clocks / 7;
            while line_cycles < cycles_per_line {
                // DMA stall: CPU is frozen while a DMA transfer is in progress
                if self.bus.dma_cycles_remaining > 0 {
                    let stall = self.bus.dma_cycles_remaining
                        .min(cycles_per_line - line_cycles);
                    line_cycles += stall;
                    self.bus.dma_cycles_remaining -= stall;
                    continue;
                }
                if monitor.pause_before(&self.cpu, &self.bus) {
                    self.position = Some(FramePosition { line, line_cycles, vblank: vblank_fired });
                    return RunEnd::Paused;
                }
                self.bus.vdp.set_line_cycles(line_cycles);
                match monitor.step(&mut self.cpu, &mut self.bus) {
                    Ok(c) => line_cycles += c,
                    Err(e) => {
                        eprintln!(
                            "[CPU ERROR] PC=${:06X}: {e}",
                            self.cpu.regs.pc.wrapping_sub(2)
                        );
                        self.cpu.halted = true;
                        // Give up the rest of the line.
                        line_cycles = cycles_per_line;
                    }
                }
                if monitor.pause_after(&self.cpu, &self.bus) {
                    self.position = Some(FramePosition { line, line_cycles, vblank: vblank_fired });
                    return RunEnd::Paused;
                }
            }

            self.line_overrun = line_cycles.saturating_sub(cycles_per_line);

            // Bring the Z80 and sound chips to the end of the line too. The
            // remainder is carried forward so that timing is exact.
            let z80_cycles = (self.z80_debt + cycles_per_line * 7) / 15;
            self.z80_debt = self.bus.finish_apu_line(cycles_per_line);
            self.bus.joypad1.tick(z80_cycles);
            self.bus.joypad2.tick(z80_cycles);
        }

        let stereo = self.bus.apu.take_audio();
        if self.audio_enabled { self.audio.push_samples(&stereo); }
        if let Some(wav) = &mut self.wav { wav.extend_from_slice(&stereo); }

        RunEnd::Frame { vblank: vblank_fired }
    }

    /// Hand the players' input to the controllers, once per frame.
    fn latch_input(&mut self) {
        self.bus.joypad1.buttons  = self.p1.buttons;
        self.bus.joypad1.buttons6 = self.p1.buttons6;
        self.bus.joypad2.buttons  = self.p2.buttons;
        self.bus.joypad2.buttons6 = self.p2.buttons6;
    }

    /// Step the VDP into the next line and assert interrupts. Returns true if
    /// V-blank fired.
    #[inline(always)]
    fn begin_line(&mut self) -> bool {
        // Advance VDP first so the CPU sees current-scanline status when it runs.
        // Previously the CPU ran before step_scanline(), meaning it always read
        // the V_BLANK flag one scanline late — breaking every vblank polling loop.
        // The Z80 gets its VBlank interrupt for exactly one line, whether or
        // not the 68K's is enabled.
        self.bus.apu.set_int(self.bus.vdp.scanline == self.bus.vdp.regs.screen_height());
        self.bus.begin_apu_line(self.z80_debt);
        let (v_int, h_int) = self.bus.vdp.step_scanline();

        // Deliver interrupts before the CPU executes this line's instructions.
        if v_int {
            self.frame_count += 1;

            if self.debug && self.frame_count % 60 == 0 {
                self.print_debug();
            }

            if self.bus.vdp.regs.raw[1] & 0x20 != 0 {
                self.cpu.interrupt(6);
            }
        }

        if h_int {
            self.cpu.interrupt(4); // level 4 = HBlank
        }

        v_int
    }

    pub fn print_debug(&self) {
        let r = &self.cpu.regs;
        println!("--- Frame {} ---", self.frame_count);
        println!("  PC={:06X}  D0={:08X}  D1={:08X}  A0={:08X}",
            r.pc, r.d[0], r.d[1], r.a[0]);
        println!("  VDP scanline={}  display={}",
            self.bus.vdp.scanline,
            self.bus.vdp.regs.display_enabled());
    }

    /// Width, height and RGBA pixels of the picture for saving. Columns are
    /// doubled if pixels are half as high as usual, to keep its proportions.
    fn square_picture(&self) -> (u32, u32, Cow<'_, [u8]>) {
        let vdp = &self.bus.vdp;
        let (w, h) = (vdp.screen_width(), vdp.picture_height());
        if !vdp.has_half_height_pixels() { return (w, h, Cow::Borrowed(&vdp.framebuffer)); }
        let wide = vdp.framebuffer.chunks_exact(4).flat_map(|p| [p, p]).flatten().copied().collect();
        (w * 2, h, Cow::Owned(wide))
    }

    pub fn save_screenshot(&self, path: &str) {
        let (w, h, fb) = self.square_picture();
        let (w, h) = (w as usize, h as usize);
        let out = format!("P6\n{w} {h}\n255\n");
        let mut bytes = out.into_bytes();
        for i in 0..w * h {
            bytes.push(fb[i * 4]);
            bytes.push(fb[i * 4 + 1]);
            bytes.push(fb[i * 4 + 2]);
        }
        if let Err(e) = std::fs::write(path, &bytes) {
            eprintln!("Screenshot failed: {e}");
        } else {
            println!("Screenshot saved to {path}");
        }
    }

    /// The picture as a PNG file.
    pub fn png(&self) -> Vec<u8> {
        let (w, h, fb) = self.square_picture();
        crate::output::encode_png(&fb, w, h)
    }

    pub fn save_png(&self, path: &str) {
        let (w, h, fb) = self.square_picture();
        save_png_from_rgba_fb(path, &fb, w, h);
    }

    pub fn save_bmp(&self, path: &str) {
        let (w, h, fb) = self.square_picture();

        // BMP rows are padded to a multiple of 4 bytes, stored bottom-to-top, BGR.
        let row_bytes = (w * 3 + 3) & !3;
        let pixel_data_size = row_bytes * h;
        let file_size = 54 + pixel_data_size;

        let mut bmp = Vec::with_capacity(file_size as usize);

        // File header (14 bytes)
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&file_size.to_le_bytes());
        bmp.extend_from_slice(&0u16.to_le_bytes()); // reserved1
        bmp.extend_from_slice(&0u16.to_le_bytes()); // reserved2
        bmp.extend_from_slice(&54u32.to_le_bytes()); // pixel data offset

        // DIB header / BITMAPINFOHEADER (40 bytes)
        bmp.extend_from_slice(&40u32.to_le_bytes()); // header size
        bmp.extend_from_slice(&w.to_le_bytes());
        bmp.extend_from_slice(&h.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());  // color planes
        bmp.extend_from_slice(&24u16.to_le_bytes()); // bits per pixel
        bmp.extend_from_slice(&0u32.to_le_bytes()); // compression (none)
        bmp.extend_from_slice(&pixel_data_size.to_le_bytes());
        bmp.extend_from_slice(&2835u32.to_le_bytes()); // h-res (72 dpi)
        bmp.extend_from_slice(&2835u32.to_le_bytes()); // v-res
        bmp.extend_from_slice(&0u32.to_le_bytes()); // colors in table
        bmp.extend_from_slice(&0u32.to_le_bytes()); // important colors

        // Pixel data: bottom row first, BGR, padded
        for row in (0..h).rev() {
            let mut col_bytes = 0u32;
            for col in 0..w {
                let i = (row * w + col) as usize;
                bmp.push(fb[i * 4 + 2]); // B
                bmp.push(fb[i * 4 + 1]); // G
                bmp.push(fb[i * 4]);     // R
                col_bytes += 3;
            }
            while col_bytes % 4 != 0 { bmp.push(0); col_bytes += 1; }
        }

        if let Err(e) = std::fs::write(path, &bmp) {
            eprintln!("BMP save failed: {e}");
        } else {
            println!("BMP saved to {path}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine whose CPU runs `BRA *` forever.
    fn emulator(region: &str) -> Emulator {
        let mut raw = vec![0u8; 0x400];
        raw[0x00..0x04].copy_from_slice(&0x00FF_FE00u32.to_be_bytes());
        raw[0x04..0x08].copy_from_slice(&0x200u32.to_be_bytes());
        raw[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        raw[0x1A4..0x1A8].copy_from_slice(&0x3FFu32.to_be_bytes());
        raw[0x1F0..0x1F3].copy_from_slice(b"JUE");
        raw[0x200..0x202].copy_from_slice(&[0x60, 0xFE]);
        let mut emu = Emulator::new(&raw, None, Box::new(genesis_audio::NullOut)).unwrap();
        emu.force_region(region).unwrap();
        emu
    }

    #[test]
    fn frame_rate_matches_console() {
        for (region, hz) in [("U", 59.9227), ("J", 59.9227), ("e", 49.7015)] {
            let rate = 1.0 / emulator(region).frame_duration().as_secs_f64();
            assert!((rate - hz).abs() < 0.001, "{region}: {rate}");
        }
        assert!(emulator("U").force_region("X").is_err());
    }

    /// Audio generated must fill the real time the frames take.
    #[test]
    fn audio_keeps_up_with_frame_duration() {
        for region in ["U", "E"] {
            let mut emu = emulator(region);
            emu.wav = Some(Vec::new());
            for _ in 0..300 { emu.run_frame(); }
            assert!(!emu.cpu.halted);
            let samples = emu.wav.as_ref().unwrap().len() as f64 / 2.0;
            let seconds = emu.frame_duration().as_secs_f64() * 300.0;
            let rate = emu.audio.sample_rate() as f64;
            assert!((samples / seconds - rate).abs() < 2.0, "{region}: {}", samples / seconds);
        }
    }

    #[test]
    fn ntsc_240_line_mode_keeps_running() {
        let mut emu = emulator("U");
        emu.bus.vdp.write_ctrl(0x8168); // display, V-int, 240 lines
        for _ in 0..5 { assert!(emu.run_frame()); }
        assert_eq!((emu.bus.vdp.frame, emu.bus.vdp.scanline), (5, 0));
    }
}
