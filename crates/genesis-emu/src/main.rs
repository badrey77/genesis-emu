//! Genesis emulator — main entry point.
//!
//! Usage: genesis <rom.bin> [--scale N] [--debug]
//!
//! Controls (Player 1):
//!   Arrow keys      → D-pad
//!   Z / X / C       → A / B / C buttons
//!   A / S / D       → X / Y / Z buttons (6-button)
//!   Q               → Mode (6-button)
//!   Enter           → Start
//!
//! Controls (Player 2 — numpad):
//!   8/2/4/6         → Up/Down/Left/Right
//!   7 / 1 / 3       → A / B / C buttons
//!   0               → Start
//!
//! System:
//!   Escape          → Quit
//!   F1              → Toggle debug overlay (register dump every VBlank)
//!   F2              → Save screenshot (screenshot.ppm)

use std::{fs, time::{Duration, Instant}};

use genesis_vdp::Cram;

// ── Minimal PNG encoder (no external deps) ─────────────────────────────────────

fn png_crc32(data: &[u8]) -> u32 {
    static mut TABLE: [u32; 256] = [0u32; 256];
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| unsafe {
        for n in 0usize..256 {
            let mut c = n as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 }; }
            TABLE[n] = c;
        }
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data { unsafe { crc = TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8); } }
    crc ^ 0xFFFF_FFFF
}

fn png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(tag);
    crc_buf.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(&crc_buf).to_be_bytes());
}

fn save_png_from_rgba_fb(path: &str, fb: &[u8], w: u32, h: u32) {
    // Build filtered rows (filter=0, RGB triples)
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for row in 0..h as usize {
        raw.push(0u8);
        for col in 0..w as usize {
            let i = (row * w as usize + col) * 4;
            raw.push(fb[i]);     // R
            raw.push(fb[i + 1]); // G
            raw.push(fb[i + 2]); // B
        }
    }

    let adler = {
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in &raw { s1 = (s1 + b as u32) % 65521; s2 = (s2 + s1) % 65521; }
        (s2 << 16) | s1
    };
    let mut zlib = Vec::new();
    zlib.extend_from_slice(&[0x78, 0x01]);
    let chunk_max = 65535usize;
    let mut pos = 0usize;
    while pos < raw.len() {
        let end = (pos + chunk_max).min(raw.len());
        let is_last = end == raw.len();
        let len = (end - pos) as u16;
        zlib.push(if is_last { 0x01 } else { 0x00 });
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
    }
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8bpc RGB
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);

    if let Err(e) = std::fs::write(path, &png) {
        eprintln!("PNG save failed: {e}");
    } else {
        println!("PNG saved to {path}");
    }
}

use pixels::{Pixels, SurfaceTexture};
use winit::{
    dpi::LogicalSize,
    event::{ElementState, Event, KeyboardInput, VirtualKeyCode, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};

use genesis_audio::AudioOut;
use genesis_core::rom::Rom;
use genesis_core::bus::Bus;
use genesis_cpu::{cpu::Cpu, system_bus::SystemBus};

// ── Input state ────────────────────────────────────────────────────────────────

struct JoyInput {
    buttons:  u8,  // active-low: bit0=Up,1=Down,2=Left,3=Right,4=B,5=C,6=A,7=Start
    buttons6: u8,  // active-low extras: bit0=Z,1=Y,2=X,3=Mode
}

impl JoyInput {
    fn new() -> Self { JoyInput { buttons: 0xFF, buttons6: 0xFF } }
}

fn set_bit(byte: &mut u8, bit: u8, pressed: bool) {
    if pressed { *byte &= !(1 << bit); }
    else       { *byte |=   1 << bit;  }
}

const DIAG_INTERVAL: Duration = Duration::from_secs(10);

fn put_rgba(buf: &mut [u8], w: u32, x: u32, y: u32, rgba: [u8; 4]) {
    let i = ((y * w + x) * 4) as usize;
    if i + 3 < buf.len() {
        buf[i..i + 4].copy_from_slice(&rgba);
    }
}

fn checker_rgba(x: u32, y: u32) -> [u8; 4] {
    if ((x / 8) ^ (y / 8)) & 1 == 0 {
        [32, 32, 32, 255]
    } else {
        [56, 56, 56, 255]
    }
}

fn raw_tile_debug_colour(idx: u8) -> [u8; 4] {
    // Synthetic diagnostic palette: shows raw 4-bit tile data even if CRAM is wrong.
    match idx & 0x0F {
        0x0 => [8,   8,   8,   255],
        0x1 => [255, 255, 255, 255],
        0x2 => [255, 0,   0,   255],
        0x3 => [0,   255, 0,   255],
        0x4 => [0,   0,   255, 255],
        0x5 => [255, 255, 0,   255],
        0x6 => [255, 0,   255, 255],
        0x7 => [0,   255, 255, 255],
        0x8 => [160, 160, 160, 255],
        0x9 => [255, 128, 0,   255],
        0xA => [128, 255, 0,   255],
        0xB => [0,   128, 255, 255],
        0xC => [128, 0,   255, 255],
        0xD => [255, 0,   128, 255],
        0xE => [0,   255, 128, 255],
        _   => [128, 128, 255, 255],
    }
}

// ── Emulator state ─────────────────────────────────────────────────────────────

struct Emulator {
    cpu:   Cpu,
    bus:   SystemBus,
    audio: Box<dyn AudioOut>,
    p1:    JoyInput,
    p2:    JoyInput,
    debug: bool,
    cycles_per_line: u32,
    frame_count:     u64,
    sram_path: Option<String>,
    // Z80 fractional-cycle accumulator.
    // Exact ratio: Z80_clk / 68K_clk = (master/15) / (master/7) = 7/15.
    // Stored in units of 1/15 68K cycles to avoid floating-point.
    z80_debt: u32,

    diag_dump: bool,
    diag_next_dump: Instant,
    diag_seq: u64,
}

impl Drop for Emulator {
    fn drop(&mut self) {
        if let Some(ref path) = self.sram_path {
            let _ = self.bus.save_sram(path);
        }
    }
}

impl Emulator {
    fn new(
        rom_bytes: &[u8],
        sram_path: Option<String>,
        audio: Box<dyn AudioOut>,
    ) -> Result<Self, String> {
        let rom = Rom::load(rom_bytes).map_err(|e| e.to_string())?;
        let mut bus = SystemBus::new(rom);
        if let Some(ref path) = sram_path {
            bus.load_sram(path);
        }
        let cpu = Cpu::new(&mut bus).map_err(|e| e.to_string())?;
        let cycles_per_line = 488;
        Ok(Emulator {
            cpu, bus, audio,
            p1: JoyInput::new(), p2: JoyInput::new(),
            debug: false,
            cycles_per_line, frame_count: 0, sram_path,
            z80_debt: 0,
            diag_dump: false,
            diag_next_dump: Instant::now(),
            diag_seq: 0,
        })
    }

    /// Run one full frame. Returns true if V-blank fired.
    fn run_frame(&mut self) -> bool {
        self.bus.joypad1.buttons  = self.p1.buttons;
        self.bus.joypad1.buttons6 = self.p1.buttons6;
        self.bus.joypad2.buttons  = self.p2.buttons;
        self.bus.joypad2.buttons6 = self.p2.buttons6;

        let total_lines = self.bus.vdp.regs.total_lines();
        let mut vblank_fired = false;

        for _line in 0..total_lines {
            // 1. Advance VDP first so the CPU sees current-scanline status when it runs.
            //    Previously the CPU ran before step_scanline(), meaning it always read
            //    the V_BLANK flag one scanline late — breaking every vblank polling loop.
            let (v_int, h_int) = self.bus.vdp.step_scanline();

            // 2. Deliver interrupts before the CPU executes this line's instructions.
            if v_int {
                vblank_fired = true;
                self.frame_count += 1;

                if self.debug && self.frame_count % 60 == 0 {
                    self.print_debug();
                }

                if self.bus.vdp.regs.raw[1] & 0x20 != 0 {
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "[VINT QUEUE] frame={} PC=${:06X} SR=${:04X} R1=${:02X}",
                        self.frame_count,
                        self.cpu.regs.pc,
                        self.cpu.regs.sr.bits(),
                        self.bus.vdp.regs.raw[1]
                    );

                    self.cpu.interrupt(6);
                }
            }

            if h_int {
                self.cpu.interrupt(4); // level 4 = HBlank
            }

            // 3. Run 68K CPU for this scanline's worth of cycles.
            let mut line_cycles = 0u32;
            while line_cycles < self.cycles_per_line {
                // DMA stall: CPU is frozen while a DMA transfer is in progress
                if self.bus.dma_cycles_remaining > 0 {
                    let stall = self.bus.dma_cycles_remaining
                        .min(self.cycles_per_line - line_cycles);
                    line_cycles += stall;
                    self.bus.dma_cycles_remaining -= stall;
                    continue;
                }
                match self.cpu.step(&mut self.bus) {
                    Ok(c) => line_cycles += c,
                    Err(e) => {
                        eprintln!(
                            "[CPU ERROR] PC=${:06X}: {e}",
                            self.cpu.regs.pc.wrapping_sub(2)
                        );
                        self.cpu.halted = true;
                        break;
                    }
                }
            }

            // 4. Run Z80 proportional to actual 68K cycles consumed this line.
            //    Ratio: Z80_clk/68K_clk = 7/15. Fractional remainder carried
            //    forward in z80_debt so timing is exact across scanlines.
            self.z80_debt += line_cycles * 7;
            let z80_cycles = self.z80_debt / 15;
            self.z80_debt  = self.z80_debt % 15;
            self.bus.apu.run(z80_cycles);
            self.bus.joypad1.tick(z80_cycles);
            self.bus.joypad2.tick(z80_cycles);

            // 5. If the Z80 changed its bank register, refresh the window from
            //    68K ROM/RAM so the Z80 sees correct data on its next access.
            if self.bus.apu.z80.bus.bank_changed {
                self.bus.refresh_z80_bank();
            }
        }

        // Generate and push one frame of PSG + YM2612 stereo audio.
        let stereo = self.bus.apu.generate_audio_frame(self.audio.sample_rate());
        self.audio.push_samples(&stereo);

        vblank_fired
    }

    fn print_debug(&self) {
        let r = &self.cpu.regs;
        println!("--- Frame {} ---", self.frame_count);
        println!("  PC={:06X}  D0={:08X}  D1={:08X}  A0={:08X}",
            r.pc, r.d[0], r.d[1], r.a[0]);
        println!("  VDP scanline={}  display={}",
            self.bus.vdp.scanline,
            self.bus.vdp.regs.display_enabled());
    }

    fn save_screenshot(&self, path: &str) {
        let w = self.bus.vdp.screen_width() as usize;
        let h = self.bus.vdp.screen_height() as usize;
        let fb = &self.bus.vdp.framebuffer;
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

    fn save_png(&self, path: &str) {
        let w = self.bus.vdp.screen_width() as u32;
        let h = self.bus.vdp.screen_height() as u32;
        save_png_from_rgba_fb(path, &self.bus.vdp.framebuffer, w, h);
    }

    fn save_bmp(&self, path: &str) {
        let w = self.bus.vdp.screen_width() as u32;
        let h = self.bus.vdp.screen_height() as u32;
        let fb = &self.bus.vdp.framebuffer;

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

    fn maybe_dump_diagnostics(&mut self) {
        if !self.diag_dump {
            return;
        }

        let now = Instant::now();
        if now >= self.diag_next_dump {
            self.dump_vdp_diagnostics();
            self.diag_next_dump = now + DIAG_INTERVAL;
        }
    }

    fn dump_vdp_diagnostics(&mut self) {
        if let Err(e) = fs::create_dir_all("diag") {
            eprintln!("[DIAG] failed to create diag directory: {e}");
            return;
        }

        let n = self.diag_seq;
        self.diag_seq += 1;

        let prefix = format!("diag/diag_{n:06}");

        self.save_png(&format!("{prefix}_screen.png"));
        self.save_raw_tile_atlas_png(&format!("{prefix}_tiles_raw.png"));
        self.save_bg_plane_png(
            &format!("{prefix}_plane_a.png"),
            self.bus.vdp.regs.plane_a_base(),
            self.bus.vdp.regs.plane_w().cells(),
            self.bus.vdp.regs.plane_h().cells(),
        );
        self.save_bg_plane_png(
            &format!("{prefix}_plane_b.png"),
            self.bus.vdp.regs.plane_b_base(),
            self.bus.vdp.regs.plane_w().cells(),
            self.bus.vdp.regs.plane_h().cells(),
        );
        self.save_bg_plane_png(
            &format!("{prefix}_window.png"),
            self.bus.vdp.regs.window_base(),
            self.bus.vdp.regs.window_width_cells(),
            32,
        );
        self.save_sprite_table_png(&format!("{prefix}_sprites.png"));

        eprintln!("[DIAG] dumped VDP diagnostics: {prefix}_*.png");
    }

    fn nametable_entry_pixel_rgba(&self, entry: u16, pixel_x: u8, pixel_y: u8) -> [u8; 4] {
        let priority = (entry >> 15) & 1;
        let palette  = ((entry >> 13) & 3) as usize;
        let vflip    = (entry >> 12) & 1 != 0;
        let hflip    = (entry >> 11) & 1 != 0;
        let tile_idx = (entry & 0x07FF) as u32;

        let tile_addr = (tile_idx * 32) as u16;
        let colour = self.bus.vdp.vram.tile_pixel(tile_addr, pixel_y, pixel_x, hflip, vflip);

        if colour == 0 {
            return [0, 0, 0, 255];
        }

        let cram_idx = palette * 16 + colour as usize;
        let mut rgba = Cram::to_rgba(self.bus.vdp.cram.0[cram_idx & 63]);

        // Tiny priority hint for diagnostics:
        // high-priority BG pixels get full alpha-equivalent brightness,
        // low-priority remains normal. Since PNG writer ignores alpha, keep RGB unchanged.
        if priority != 0 {
            rgba[3] = 255;
        }

        rgba
    }

    fn save_bg_plane_png(&self, path: &str, nt_base: u32, cells_w: u32, cells_h: u32) {
        let w = cells_w * 8;
        let h = cells_h * 8;

        let mut img = vec![0u8; (w * h * 4) as usize];

        for y in 0..h {
            for x in 0..w {
                put_rgba(&mut img, w, x, y, checker_rgba(x, y));
            }
        }

        for cell_y in 0..cells_h {
            for cell_x in 0..cells_w {
                let nt_addr = nt_base
                    .wrapping_add((cell_y * cells_w + cell_x) * 2) as u16;

                let entry = self.bus.vdp.vram.read_word(nt_addr);

                for py in 0..8u32 {
                    for px in 0..8u32 {
                        let rgba = self.nametable_entry_pixel_rgba(entry, px as u8, py as u8);
                        let dst_x = cell_x * 8 + px;
                        let dst_y = cell_y * 8 + py;
                        put_rgba(&mut img, w, dst_x, dst_y, rgba);
                    }
                }
            }
        }

        save_png_from_rgba_fb(path, &img, w, h);
    }

    fn save_raw_tile_atlas_png(&self, path: &str) {
        // Genesis VRAM has 64 KiB. Each 4bpp tile is 32 bytes.
        // 65536 / 32 = 2048 tiles.
        let tiles = 2048u32;
        let cols = 64u32;
        let rows = (tiles + cols - 1) / cols;

        let w = cols * 8;
        let h = rows * 8;
        let mut img = vec![0u8; (w * h * 4) as usize];

        for tile in 0..tiles {
            let tile_x = (tile % cols) * 8;
            let tile_y = (tile / cols) * 8;
            let tile_addr = (tile * 32) as u16;

            for py in 0..8u32 {
                for px in 0..8u32 {
                    let colour = self.bus.vdp.vram.tile_pixel(
                        tile_addr,
                        py as u8,
                        px as u8,
                        false,
                        false,
                    );

                    let rgba = raw_tile_debug_colour(colour);
                    put_rgba(&mut img, w, tile_x + px, tile_y + py, rgba);
                }
            }
        }

        save_png_from_rgba_fb(path, &img, w, h);
    }

    fn save_sprite_table_png(&self, path: &str) {
        let sprite_base = self.bus.vdp.regs.sprite_base() as u16;

        let cols = 10u32;
        let rows = 8u32;
        let slot_w = 40u32;
        let slot_h = 40u32;

        let w = cols * slot_w;
        let h = rows * slot_h;

        let mut img = vec![0u8; (w * h * 4) as usize];

        for y in 0..h {
            for x in 0..w {
                put_rgba(&mut img, w, x, y, checker_rgba(x, y));
            }
        }

        let mut idx = 0usize;
        let mut visible_slot = 0u32;
        let mut visited = [false; 80];

        loop {
            if idx >= 80 || visited[idx] {
                break;
            }

            visited[idx] = true;

            let entry_addr = sprite_base.wrapping_add(idx as u16 * 8);

            let word1 = self.bus.vdp.vram.read_word(entry_addr + 2);
            let attr  = self.bus.vdp.vram.read_word(entry_addr + 4);

            let h_cells = ((word1 >> 8) & 3) as u32 + 1;
            let w_cells = ((word1 >> 10) & 3) as u32 + 1;
            let link = (word1 & 0x7F) as usize;

            let palette  = ((attr >> 13) & 3) as usize;
            let vflip    = (attr >> 12) & 1 != 0;
            let hflip    = (attr >> 11) & 1 != 0;
            let tile_idx = (attr & 0x07FF) as u32;

            let slot_x = (visible_slot % cols) * slot_w + 4;
            let slot_y = (visible_slot / cols) * slot_h + 4;

            for cell_y in 0..h_cells {
                for cell_x in 0..w_cells {
                    let src_cell_x = if hflip { w_cells - 1 - cell_x } else { cell_x };
                    let src_cell_y = if vflip { h_cells - 1 - cell_y } else { cell_y };

                    let tile_offset = src_cell_x * h_cells + src_cell_y;
                    let tile_addr = ((tile_idx + tile_offset) * 32) as u16;

                    for py in 0..8u32 {
                        for px in 0..8u32 {
                            let src_px = if hflip { 7 - px } else { px };
                            let src_py = if vflip { 7 - py } else { py };

                            let colour = self.bus.vdp.vram.tile_pixel(
                                tile_addr,
                                src_py as u8,
                                src_px as u8,
                                false,
                                false,
                            );

                            if colour == 0 {
                                continue;
                            }

                            let cram_idx = palette * 16 + colour as usize;
                            let rgba = Cram::to_rgba(self.bus.vdp.cram.0[cram_idx & 63]);

                            let dst_x = slot_x + cell_x * 8 + px;
                            let dst_y = slot_y + cell_y * 8 + py;

                            if dst_x < w && dst_y < h {
                                put_rgba(&mut img, w, dst_x, dst_y, rgba);
                            }
                        }
                    }
                }
            }

            visible_slot += 1;

            if link == 0 || visible_slot >= 80 {
                break;
            }

            idx = link;
        }

        save_png_from_rgba_fb(path, &img, w, h);
    }
}

// ── Main ───────────────────────────────────────────────────────────────────────

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: genesis <rom.bin> [--scale N] [--debug]");
        std::process::exit(1);
    }

    let rom_path = &args[1];
    let scale    = args.iter().position(|a| a == "--scale")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(2);
    let debug_flag = args.contains(&"--debug".to_string());

    let diag_dump_flag = args.contains(&"--diag-dump".to_string());

    let rom_bytes = std::fs::read(rom_path).unwrap_or_else(|e| {
        eprintln!("Cannot read {rom_path}: {e}");
        std::process::exit(1);
    });

    // Derive SRAM save path: same as ROM path with .srm extension
    let sram_path = {
        let p = std::path::Path::new(rom_path);
        Some(p.with_extension("srm").to_string_lossy().into_owned())
    };

    // Choose audio backend: silence for headless trace, real device otherwise.
    let audio: Box<dyn AudioOut> = if args.contains(&"--trace".to_string()) {
        Box::new(genesis_audio::NullOut)
    } else {
        genesis_audio::open_default()
    };

    let mut emu = Emulator::new(&rom_bytes, sram_path, audio).unwrap_or_else(|e| {
        eprintln!("ROM load error: {e}");
        std::process::exit(1);
    });
    emu.debug = debug_flag;

    emu.diag_dump = diag_dump_flag;

    // Headless trace mode: run N frames and dump state
    if args.contains(&"--trace".to_string()) {
        let frames = args.iter().position(|a| a == "--trace")
            .and_then(|i| args.get(i+1))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(10);
        println!("Running {frames} frames in headless trace mode...");
        emu.debug = true; // surface CPU errors in trace mode

        #[derive(Clone, Copy, PartialEq, Eq)]
        struct CpuProgressSignature {
            pc: u32,
            d0: u32,
            d1: u32,
            a0: u32,
            sr: u16,
        }

        let mut last_cpu_signature: Option<CpuProgressSignature> = None;
        let mut stuck_count = 0u32;

        for f in 0..frames {
            #[cfg(debug_assertions)]
            {
                genesis_cpu::system_bus::trace::FRAME.store(f, std::sync::atomic::Ordering::Relaxed);
                genesis_cpu::system_bus::trace::DATAW_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
            }
            emu.run_frame();

            let r = &emu.cpu.regs;
            let pc = r.pc;

            let cpu_signature = CpuProgressSignature {
                pc,
                d0: r.d[0],
                d1: r.d[1],
                a0: r.a[0],
                sr: r.sr.bits(),
            };

            if Some(cpu_signature) == last_cpu_signature {
                stuck_count += 1;
            } else {
                stuck_count = 0;
                last_cpu_signature = Some(cpu_signature);
            }

            if stuck_count == 60 {
                println!(
                    "  [WARN] CPU execution state unchanged for {stuck_count} frames at ${pc:06X}"
                );
            }

            emu.bus.vdp.print_diag();
            emu.bus.vdp.print_scroll_diag();
            {
                let vram_sum: u64 = emu.bus.vdp.vram.0.iter().map(|&b| b as u64).sum();
                let cram_sum: u64 = emu.bus.vdp.cram.0.iter().map(|&w| w as u64).sum();
                #[cfg(debug_assertions)]
                {
                    let decomp_hits = genesis_cpu::system_bus::trace::DECOMP_HITS.swap(0, std::sync::atomic::Ordering::Relaxed);
                    let game_mode = emu.bus.read_byte(0xFFF600).unwrap_or(0xFF);
                    println!("  [CHK] vram_sum={vram_sum} cram_sum={cram_sum} vram_writes={} decomp_hits={decomp_hits} game_mode={game_mode:02X}", emu.bus.vdp.vram_write_count);
                    emu.bus.vdp.vram_write_count = 0;
                }
                #[cfg(not(debug_assertions))]
                println!("  [CHK] vram_sum={vram_sum} cram_sum={cram_sum}");
            }
            println!("Frame {f:4}: PC={pc:06X} D0={:08X} D1={:08X} SR={:04X}  \
          VDP_scan={:3} display={} halted={}  \
          VDP_R0={:02X} R1={:02X} R12={:02X} STATUS={:04X}  \
          Z80_busreq={} Z80_reset={} Z80_PC={:04X}",
                     r.d[0], r.d[1], r.sr.bits(),
                     emu.bus.vdp.scanline,
                     emu.bus.vdp.regs.display_enabled(),
                     emu.cpu.halted,
                     emu.bus.vdp.regs.raw[0],
                     emu.bus.vdp.regs.raw[1],
                     emu.bus.vdp.regs.raw[12],
                     emu.bus.vdp.status_peek(),
                     emu.bus.apu.bus_req,
                     emu.bus.apu.in_reset,
                     emu.bus.apu.z80.pc());
        }

        #[cfg(debug_assertions)]
        {
            let guard = genesis_cpu::system_bus::trace::PC_SET.lock().unwrap();
            if let Some(set) = guard.as_ref() {
                let pcs: Vec<String> = set.iter().map(|pc| format!("{pc:06X}")).collect();
                println!("[PCSET] {} unique PCs in frames 293-296: {}", pcs.len(), pcs.join(" "));
            }
        }
        #[cfg(debug_assertions)]
        {
            let nt_base = emu.bus.vdp.regs.plane_a_base();
            println!("[NTDUMP] plane_a_base=${nt_base:04X}");
            for row in [2u32, 8, 14, 20] {
                let mut line = String::new();
                for col in 0..40u32 {
                    let addr = (nt_base + (row * 40 + col) * 2) as u16;
                    let entry = emu.bus.vdp.vram.read_word(addr);
                    line.push_str(&format!("{entry:04X} "));
                }
                println!("[NTDUMP] row={row} (full entry): {line}");
            }
            // Survey distinct tile pattern content in the VRAM pattern table
            // to see if the decompressor wrote varied tile data anywhere.
            let mut distinct = std::collections::HashSet::new();
            let mut nonzero_tiles = 0u32;
            for tile in 0u32..0x100 {
                let pat_addr = (tile * 32) as usize;
                let bytes = &emu.bus.vdp.vram.0[pat_addr..pat_addr + 32];
                if bytes.iter().any(|&b| b != 0) {
                    nonzero_tiles += 1;
                }
                distinct.insert(bytes.to_vec());
            }
            println!("[NTDUMP] tiles 0..0x100: nonzero={nonzero_tiles} distinct_patterns={}", distinct.len());
            // Dump pattern bytes for a tile from the glitched left area vs the correct right area
            for &(row, col, label) in &[(8u32, 3u32, "left"), (8u32, 30u32, "right")] {
                let addr = (nt_base + (row * 40 + col) * 2) as u16;
                let entry = emu.bus.vdp.vram.read_word(addr);
                let tile = (entry & 0x07FF) as u32;
                let pat_addr = tile * 32;
                let mut bytes = Vec::new();
                for i in 0..32u32 {
                    bytes.push(emu.bus.vdp.vram.0[(pat_addr + i) as usize & 0xFFFF]);
                }
                println!("[NTDUMP] {label} row={row} col={col} entry={entry:04X} tile={tile:04X} pat@{pat_addr:04X}={bytes:02X?}");
            }
        }

        #[cfg(debug_assertions)]
        {
            let hits = genesis_cpu::system_bus::trace::ENTRY_HITS.lock().unwrap();
            println!("[ENTRY1E52] count={} frames={:?}", hits.len(), &hits[..]);
            let loop_hits = genesis_cpu::system_bus::trace::LOOP_HITS.lock().unwrap();
            println!("[LOOP1E5C] count={} first20={:?} last20={:?}", loop_hits.len(),
                &loop_hits[..loop_hits.len().min(20)],
                &loop_hits[loop_hits.len().saturating_sub(20)..]);
            let ring_dump = genesis_cpu::system_bus::trace::RING_DUMP.lock().unwrap();
            let pcs: Vec<String> = ring_dump.iter().map(|pc| format!("{pc:06X}")).collect();
            println!("[RINGDUMP before 1E5C] {}", pcs.join(" "));
        }
        #[cfg(debug_assertions)]
        {
            let f626 = emu.bus.read_byte(0xFFF626).unwrap_or(0xFF);
            let f627 = emu.bus.read_byte(0xFFF627).unwrap_or(0xFF);
            let f6f8 = emu.bus.read_word(0xFFF6F8).unwrap_or(0xFFFF);
            let f684 = emu.bus.read_word(0xFFF684).unwrap_or(0xFFFF);
            let f600 = emu.bus.read_byte(0xFFF600).unwrap_or(0xFF);
            let f605 = emu.bus.read_byte(0xFFF605).unwrap_or(0xFF);
            let f614 = emu.bus.read_word(0xFFF614).unwrap_or(0xFFFF);
            let f62a = emu.bus.read_byte(0xFFF62A).unwrap_or(0xFF);
            println!("[RAMDUMP] f600={f600:02X} f605={f605:02X} f614={f614:04X} f626={f626:02X} f627={f627:02X} f62a={f62a:02X} f684={f684:04X} f6f8={f6f8:04X}");
            for base in [0xFFFB00u32, 0xFFFA80, 0xFFFA00] {
                let mut line = String::new();
                for i in 0..0x20u32 {
                    let b = emu.bus.read_byte(base + i).unwrap_or(0xFF);
                    line.push_str(&format!("{b:02X} "));
                }
                println!("[RAMDUMP] @{base:06X}: {line}");
            }
        }

        emu.save_screenshot("trace.ppm");
        emu.save_bmp("trace.bmp");
        emu.save_png("trace.png");
        return;
    }

    // Initial screen size (may change after ROM writes VDP registers)
    let init_w = 320u32;
    let init_h = 224u32;

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Genesis Emulator")
        .with_inner_size(LogicalSize::new(init_w * scale, init_h * scale))
        .with_resizable(false)
        .build(&event_loop)
        .unwrap();

    let mut pixels = {
        let sz = window.inner_size();
        let surface = SurfaceTexture::new(sz.width, sz.height, &window);
        Pixels::new(init_w, init_h, surface).unwrap()
    };

    // Target ~60 fps
    let frame_duration = Duration::from_nanos(1_000_000_000 / 60);
    let mut last_frame = Instant::now();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Poll;

        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,

                WindowEvent::KeyboardInput { input: KeyboardInput {
                    virtual_keycode: Some(key),
                    state,
                    ..
                }, .. } => {
                    let pressed = state == ElementState::Pressed;
                    match key {
                        // Player 1 — D-pad (arrow keys)
                        VirtualKeyCode::Up    => set_bit(&mut emu.p1.buttons, 0, pressed),
                        VirtualKeyCode::Down  => set_bit(&mut emu.p1.buttons, 1, pressed),
                        VirtualKeyCode::Left  => set_bit(&mut emu.p1.buttons, 2, pressed),
                        VirtualKeyCode::Right => set_bit(&mut emu.p1.buttons, 3, pressed),
                        // Player 1 — face buttons
                        VirtualKeyCode::X     => set_bit(&mut emu.p1.buttons, 4, pressed), // B
                        VirtualKeyCode::C     => set_bit(&mut emu.p1.buttons, 5, pressed), // C
                        VirtualKeyCode::Z     => set_bit(&mut emu.p1.buttons, 6, pressed), // A
                        VirtualKeyCode::Return => set_bit(&mut emu.p1.buttons, 7, pressed), // Start
                        // Player 1 — 6-button extras
                        VirtualKeyCode::D     => set_bit(&mut emu.p1.buttons6, 0, pressed), // Z-btn
                        VirtualKeyCode::S     => set_bit(&mut emu.p1.buttons6, 1, pressed), // Y
                        VirtualKeyCode::A     => set_bit(&mut emu.p1.buttons6, 2, pressed), // X
                        VirtualKeyCode::Q     => set_bit(&mut emu.p1.buttons6, 3, pressed), // Mode
                        // Player 2 — numpad D-pad
                        VirtualKeyCode::Numpad8 => set_bit(&mut emu.p2.buttons, 0, pressed),
                        VirtualKeyCode::Numpad2 => set_bit(&mut emu.p2.buttons, 1, pressed),
                        VirtualKeyCode::Numpad4 => set_bit(&mut emu.p2.buttons, 2, pressed),
                        VirtualKeyCode::Numpad6 => set_bit(&mut emu.p2.buttons, 3, pressed),
                        // Player 2 — face buttons
                        VirtualKeyCode::Numpad1 => set_bit(&mut emu.p2.buttons, 4, pressed), // B
                        VirtualKeyCode::Numpad3 => set_bit(&mut emu.p2.buttons, 5, pressed), // C
                        VirtualKeyCode::Numpad7 => set_bit(&mut emu.p2.buttons, 6, pressed), // A
                        VirtualKeyCode::Numpad0 => set_bit(&mut emu.p2.buttons, 7, pressed), // Start
                        // System
                        VirtualKeyCode::Escape => *control_flow = ControlFlow::Exit,
                        VirtualKeyCode::F1 => emu.debug = !emu.debug,
                        VirtualKeyCode::F2 => emu.save_screenshot("screenshot.ppm"),
                        _ => {}
                    }
                }
                _ => {}
            },

            Event::MainEventsCleared => {
                let now = Instant::now();
                if now.duration_since(last_frame) >= frame_duration {
                    last_frame = now;

                    // Run one frame
                    emu.run_frame();

                    emu.maybe_dump_diagnostics();

                    // Copy VDP framebuffer → pixels buffer
                    let vdp_w = emu.bus.vdp.screen_width() as usize;
                    let vdp_h = emu.bus.vdp.screen_height() as usize;
                    let vdp_fb = &emu.bus.vdp.framebuffer;

                    // Resize pixels surface if VDP dimensions changed
                    if pixels.texture().width()  != vdp_w as u32
                    || pixels.texture().height() != vdp_h as u32 {
                        let _ = pixels.resize_buffer(vdp_w as u32, vdp_h as u32);
                    }

                    let frame = pixels.frame_mut();
                    let copy_len = (vdp_w * vdp_h * 4).min(vdp_fb.len()).min(frame.len());
                    frame[..copy_len].copy_from_slice(&vdp_fb[..copy_len]);

                    // Render to window
                    if let Err(e) = pixels.render() {
                        eprintln!("Render error: {e}");
                        *control_flow = ControlFlow::Exit;
                    }

                    window.request_redraw();
                }
            }

            _ => {}
        }
    });
}
