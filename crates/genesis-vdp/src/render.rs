//! VDP top-level struct, port interface, and scanline renderer.

use super::registers::{VdpRegisters, HScrollMode, VScrollMode, Mode1, Mode4};
use super::vram::{Vram, Cram, Vsram};
use super::dma::dma_fill;
use serde::{Deserialize, Serialize};

const PRIO_BG:          u8 = 0;
const PRIO_PLANE_B_LO:  u8 = 1;
const PRIO_PLANE_A_LO:  u8 = 2;
const PRIO_SPRITE_LO:   u8 = 3;
const PRIO_PLANE_B_HI:  u8 = 4;
const PRIO_PLANE_A_HI:  u8 = 5;
const PRIO_SPRITE_HI:   u8 = 6;

// ── Control port state machine ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum CtrlState { Lo, Hi }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode { Vram, VramRead, Cram, CramRead, Vsram, VsramRead, Invalid }

// ── Status register bits ──────────────────────────────────────────────────────

const STATUS_PAL:       u16 = 0x0001;
const STATUS_DMA:       u16 = 0x0002;
const STATUS_H_BLANK:   u16 = 0x0004;
const STATUS_V_BLANK:   u16 = 0x0008;
const STATUS_ODD_FRAME: u16 = 0x0010;
const STATUS_SOVR:      u16 = 0x0040; // sprite overflow
const STATUS_SCOL:      u16 = 0x0020; // sprite collision
const STATUS_VINT:      u16 = 0x0080;
const STATUS_FIFO_FULL: u16 = 0x0100;
const STATUS_FIFO_EMPTY:u16 = 0x0200;

/// Master clock ticks per scanline, on both systems.
pub const MASTER_CLOCKS_PER_LINE: u32 = 3420;

// ── VDP struct ────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
pub struct Vdp {
    pub regs:    VdpRegisters,
    pub vram:    Vram,
    pub cram:    Cram,
    pub vsram:   Vsram,

    // Control port state
    ctrl_state:  CtrlState,
    ctrl_word:   u16,            // first word of a 2-word command
    vram_addr:   u16,            // current VRAM/CRAM/VSRAM address
    pub access_mode: AccessMode,
    pub pending_dma: bool,
    dma_fill_pending: bool,
    dma_fill_byte:    u8,

    /// PAL console (50 Hz). A property of the machine, not of any register.
    pal: bool,

    // Timing
    pub scanline:    u32,
    h_int_counter:   u8,
    /// 68K cycles into the current line. Set before each instruction, so save
    /// states do not need it.
    #[serde(skip)]
    line_cycles:     u32,
    pub frame:       u64,
    pub v_int_pending: bool,
    pub h_int_pending: bool,

    // Output framebuffer: SCREEN_W × SCREEN_H × RGBA
    // Pixels are not in save states: the VDP never reads them back.
    #[serde(skip)]
    pub framebuffer: Vec<u8>,
    screen_w: u32,
    screen_h: u32,

    // Status register
    status: u16,

    // FIFO: 4-entry write buffer between CPU and VDP memory
    fifo_count: u8,
}

impl Default for Vdp {
    fn default() -> Self { Vdp::new() }
}

// ── Shadow/highlight helpers ──────────────────────────────────────────────────

// shi_state values: 0 = shadow, 1 = normal, 2 = highlight
const SHI_SHADOW:    u8 = 0;
const SHI_NORMAL:    u8 = 1;
const SHI_HIGHLIGHT: u8 = 2;

/// Apply shadow/highlight transformation to an RGBA8 colour.
fn apply_shi(rgba: [u8; 4], state: u8) -> [u8; 4] {
    match state {
        SHI_NORMAL    => rgba,
        SHI_HIGHLIGHT => [
            rgba[0].saturating_add(128),
            rgba[1].saturating_add(128),
            rgba[2].saturating_add(128),
            rgba[3],
        ],
        _ => [rgba[0] >> 1, rgba[1] >> 1, rgba[2] >> 1, rgba[3]], // shadow
    }
}

// ── Layer buffer ──────────────────────────────────────────────────────────────

/// A composited pixel: CRAM index in bits 0-5, shadow/highlight state in bits
/// 6-7 (always normal while that mode is off), PRIO_* layer in bits 8 and up.
type Pixel = u16;
const PIXEL_SHI_SHIFT:  u32 = 6;
const PIXEL_PRIO_SHIFT: u32 = 8;

const MAX_WIDTH: usize = 320;

/// Pixel for colour `colour` of the palette in `entry`, drawn over `under`.
/// High-priority pixels end the shadow, others leave the state as it was.
#[inline(always)]
fn draw_pixel(under: Pixel, colour: u32, entry: u16, prio: u8) -> Pixel {
    let shi = if entry & 0x8000 != 0 {
        (SHI_NORMAL as Pixel) << PIXEL_SHI_SHIFT
    } else {
        under & (3 << PIXEL_SHI_SHIFT)
    };
    (prio as Pixel) << PIXEL_PRIO_SHIFT | shi | (entry >> 13 & 3) << 4 | colour as Pixel
}

/// Draw the first pixels of a tile row wherever they are opaque and belong
/// above what is there. `lo` and `hi` are the layer's PRIO_* values.
#[inline(always)]
fn draw_tile(out: &mut [Pixel], mut row: u32, entry: u16, lo: u8, hi: u8) {
    if row == 0 { return; }
    let prio = if entry & 0x8000 != 0 { hi } else { lo };
    for pixel in out {
        let colour = row >> 28;
        row <<= 4;
        if colour != 0 && prio as Pixel > *pixel >> PIXEL_PRIO_SHIFT {
            *pixel = draw_pixel(*pixel, colour, entry, prio);
        }
    }
}

/// Reverse the order of the 8 pixels in a tile row.
fn mirror(row: u32) -> u32 {
    let row = row.swap_bytes();
    (row & 0x0F0F_0F0F) << 4 | row >> 4 & 0x0F0F_0F0F
}

impl Vdp {
    pub fn new() -> Self {
        let regs = VdpRegisters::default();
        let screen_w = regs.screen_width();
        let screen_h = regs.screen_height();
        let mut vdp = Vdp {
            regs,
            vram: Vram::default(),
            cram: Cram::default(),
            vsram: Vsram::default(),
            ctrl_state: CtrlState::Lo,
            ctrl_word: 0,
            vram_addr: 0,
            access_mode: AccessMode::Vram,
            pending_dma: false,
            dma_fill_pending: false,
            dma_fill_byte: 0,
            pal: false,
            scanline: 0,
            h_int_counter: 0,
            line_cycles: 0,
            frame: 0,
            v_int_pending: false,
            h_int_pending: false,
            framebuffer: vec![0u8; screen_w as usize * screen_h as usize * 4],
            screen_w,
            screen_h,
            status: STATUS_FIFO_EMPTY,
            fifo_count: 0,
        };
        // Reset H-interrupt counter
        vdp.h_int_counter = vdp.regs.h_int_counter();
        vdp
    }

    // ── Video standard ────────────────────────────────────────────────────────

    /// Select PAL or NTSC. Call before the first frame.
    pub fn set_pal(&mut self, pal: bool) { self.pal = pal; }
    pub fn is_pal(&self) -> bool { self.pal }

    /// Scanlines per frame, including blanking.
    pub fn total_lines(&self) -> u32 { if self.pal { 313 } else { 262 } }

    /// Console master clock in Hz.
    pub fn master_clock(&self) -> u32 { if self.pal { 53_203_424 } else { 53_693_175 } }

    fn pal_status(&self) -> u16 { if self.pal { STATUS_PAL } else { 0 } }

    /// Take over what save states leave out from the VDP being replaced.
    pub fn keep_host_state(&mut self, old: &mut Vdp) {
        self.framebuffer = std::mem::take(&mut old.framebuffer);
        // Derived again so that a malformed state cannot ask for a huge buffer.
        self.screen_w = self.regs.screen_width();
        self.screen_h = self.regs.screen_height();
        self.framebuffer.resize(self.screen_w as usize * self.screen_h as usize * 4, 0);
    }

    // ── Port interface ────────────────────────────────────────────────────────

    /// Read the status register (16-bit, also resets ctrl state)
    pub fn read_status(&mut self) -> u16 {
        self.ctrl_state = CtrlState::Lo;
        let s = self.status | self.pal_status() | self.h_blank_status();
        // Clear VINT and collision flags on read
        self.v_int_pending = false;
        self.status &= !(STATUS_VINT | STATUS_SCOL | STATUS_SOVR);
        s
    }

    /// Non-consuming status peek (for bus read_word which takes &self)
    pub fn status_peek(&self) -> u16 {
        self.status | self.pal_status() | self.h_blank_status() | STATUS_FIFO_EMPTY
    }

    /// Tell the VDP how far into the line the 68K is, in 68K cycles.
    #[inline(always)]
    pub fn set_line_cycles(&mut self, cycles: u32) { self.line_cycles = cycles; }

    /// Horizontal beam position in pixels, as the 9-bit hardware counter shows
    /// it. A line here starts where the H interrupt is raised, just after the
    /// last visible pixel; the counter then runs on through H-blank, jumping
    /// once, and wraps to 0 near the left edge of the next line.
    fn h_position(&self) -> u32 {
        let (pixels, start, last_before_jump, after_jump) =
            if self.screen_w == 320 { (420, 0x14C, 0x16C, 0x1C9) } else { (342, 0x10A, 0x127, 0x1D2) };
        let elapsed = (self.line_cycles * 7 * pixels / MASTER_CLOCKS_PER_LINE).min(pixels - 1);
        let h = start + elapsed;
        if h <= last_before_jump { return h; }
        (h - last_before_jump - 1 + after_jump) & 0x1FF
    }

    fn h_blank_status(&self) -> u16 {
        let (set, clear) = if self.screen_w == 320 { (0xB3, 0x06) } else { (0x93, 0x05) };
        let h = self.h_position() >> 1;
        if h >= set || h < clear { STATUS_H_BLANK } else { 0 }
    }

    /// Read HV counter: high byte = V counter, low byte = H counter (in steps
    /// of 2 pixels). The 9-bit counter jumps once during blanking so
    /// that it ends each frame at 0x1FF; only its low 8 bits are readable.
    pub fn read_hv(&self) -> u16 {
        let last_before_jump = match (self.pal, self.regs.is_v30()) {
            (false, false) => 0xEA,
            (true,  false) => 0x102,
            (true,  true)  => 0x10A,
            // Not a valid mode: the counter never reaches its jump in 262 lines.
            (false, true)  => 0x106,
        };
        let vc = if self.scanline > last_before_jump {
            (0x200 + self.scanline - self.total_lines()) as u8
        } else {
            self.scanline as u8
        };
        (vc as u16) << 8 | (self.h_position() >> 1) as u16
    }

    /// Write to control port — handles both register writes and VRAM address setup
    pub fn write_ctrl(&mut self, val: u16) {
        match self.ctrl_state {
            CtrlState::Lo => {
                if val & 0xC000 == 0x8000 {
                    // Register write: bits [12:8] = register, bits [7:0] = value
                    let reg = ((val >> 8) & 0x1F) as usize;
                    let data = (val & 0xFF) as u8;
                    self.regs.write(reg, data);
                    // Update screen size on mode change
                    self.screen_w = self.regs.screen_width();
                    self.screen_h = self.regs.screen_height();
                    let fb_size = self.screen_w as usize * self.screen_h as usize * 4;
                    if self.framebuffer.len() != fb_size {
                        self.framebuffer.resize(fb_size, 0);
                    }
                    // Reg 1 bit 6 = display enable
                } else {
                    // First word of a 2-word address command
                    self.ctrl_word = val;
                    self.ctrl_state = CtrlState::Hi;
                }
            }
            CtrlState::Hi => {
                // Second word: assemble full command
                let cmd = ((val as u32) << 16) | self.ctrl_word as u32;
                self.ctrl_state = CtrlState::Lo;
                self.decode_access_cmd(cmd);
            }
        }
    }

    fn decode_access_cmd(&mut self, cmd: u32) {
        // cmd = (word2 << 16) | word1
        // Address: bits[13:0] from word1, bits[15:14] from word2 bits[1:0]
        let addr = (cmd & 0x3FFF) | (((cmd >> 16) & 3) << 14);
        self.vram_addr = addr as u16;

        // word2 format: bit7=CD5, bit6=CD4, bit5=CD3, bit4=CD2, bit3=A17, bit2=A16, bits1:0=A15:A14
        // word1 format: bit15=CD1, bit14=CD0, bits13:0=A13:A0
        // CD[1:0] = cmd[15:14], CD[5:2] = cmd[23:20]
        let code = ((cmd >> 14) & 3) | (((cmd >> 20) & 0xF) << 2);

        // CD5=1 means DMA-initiated transfer
        let is_dma = (code >> 5) & 1 != 0;

        self.access_mode = match code & 0x1F {  // mask out DMA bit
            0x00 => AccessMode::VramRead,
            0x01 => AccessMode::Vram,
            0x03 => AccessMode::Cram,
            0x04 => AccessMode::VsramRead,
            0x05 => AccessMode::Vsram,
            0x08 => AccessMode::CramRead,
            _    => AccessMode::Invalid,
        };

        if is_dma && self.regs.dma_enabled() {
            let dma_mode = self.regs.dma_mode();
            if dma_mode == 2 {
                self.dma_fill_pending = true;
            } else {
                self.pending_dma = true;
            }
        }
    }

    /// Write to data port (VRAM/CRAM/VSRAM)
    pub fn write_data(&mut self, val: u16) {
        self.ctrl_state = CtrlState::Lo;

        if self.dma_fill_pending {
            // DMA fill: write the word, then fill from high byte
            self.dma_fill_pending = false;
            let fill_byte = (val >> 8) as u8;
            self.vram.write_word(self.vram_addr, val);
            let inc = self.regs.auto_inc();
            let addr = self.vram_addr;
            dma_fill(&mut self.regs, &mut self.vram, addr, inc, fill_byte);
            self.vram_addr = addr.wrapping_add(inc as u16);
            return;
        }

        let inc = self.regs.auto_inc() as u16;
        match self.access_mode {
            AccessMode::Vram => {
                self.vram.write_word(self.vram_addr, val);
                self.vram_addr = self.vram_addr.wrapping_add(inc);
            }
            AccessMode::Cram => {
                self.cram.write_word(self.vram_addr as u8, val);
                self.vram_addr = self.vram_addr.wrapping_add(inc);
            }
            AccessMode::Vsram => {
                self.vsram.write_word(self.vram_addr as u8, val);
                self.vram_addr = self.vram_addr.wrapping_add(inc);
            }
            _ => {}
        }

        // Each CPU write occupies one FIFO slot; update status flags.
        if self.fifo_count < 4 {
            self.fifo_count += 1;
        }
        self.status &= !STATUS_FIFO_EMPTY;
        if self.fifo_count >= 4 {
            self.status |= STATUS_FIFO_FULL;
        }
    }

    /// Read from data port
    pub fn read_data(&mut self) -> u16 {
        self.ctrl_state = CtrlState::Lo;
        let inc = self.regs.auto_inc() as u16;
        let val = match self.access_mode {
            AccessMode::VramRead => {
                let v = self.vram.read_word(self.vram_addr);
                self.vram_addr = self.vram_addr.wrapping_add(inc);
                v
            }
            AccessMode::CramRead => {
                let v = self.cram.read_word(self.vram_addr as u8);
                self.vram_addr = self.vram_addr.wrapping_add(inc);
                v
            }
            AccessMode::VsramRead => {
                let v = self.vsram.read_word(self.vram_addr as u8);
                self.vram_addr = self.vram_addr.wrapping_add(inc);
                v
            }
            _ => 0,
        };
        val
    }

    // ── Timing / scanline step ────────────────────────────────────────────────

    /// Advance VDP by one scanline. Returns (v_int, h_int) interrupt signals.
    pub fn step_scanline(&mut self) -> (bool, bool) {
        // Drain FIFO at every scanline boundary — the VDP processes ~30 words/line,
        // far exceeding the 4-entry depth, so the FIFO is always empty by the next line.
        if self.fifo_count > 0 {
            self.fifo_count = 0;
            self.status &= !STATUS_FIFO_FULL;
            self.status |= STATUS_FIFO_EMPTY;
        }

        let active_h = self.regs.screen_height();
        let total    = self.total_lines();
        let mut v_int = false;
        let mut h_int = false;

        if self.scanline < active_h {
            // Active display — render this line.
            // In interlace mode 1 each frame renders only its field (even or odd lines).
            // Non-rendered lines retain the previous frame's content (persistence effect).
            if self.regs.display_enabled() {
                let should_render = match self.regs.interlace_mode() {
                    1 | 2 => (self.scanline % 2) == (self.frame % 2) as u32,
                    _     => true,
                };
                if should_render {
                    self.render_scanline(self.scanline);
                }
            }

            // H-interrupt
            if self.regs.h_int_enabled() {
                if self.h_int_counter == 0 {
                    self.h_int_counter = self.regs.h_int_counter();
                    h_int = true;
                    self.h_int_pending = true;
                } else {
                    self.h_int_counter -= 1;
                }
            }

            // Update status
            self.status &= !STATUS_V_BLANK;
        } else {
            // V-blank region
            self.status |= STATUS_V_BLANK;
            self.h_int_counter = self.regs.h_int_counter();

            if self.scanline == active_h {
                // First V-blank line — trigger V-interrupt
                if self.regs.v_int_enabled() {
                    v_int = true;
                    self.v_int_pending = true;
                    self.status |= STATUS_VINT;
                }
            }
        }

        self.scanline += 1;
        if self.scanline >= total {
            self.scanline = 0;
            self.frame += 1;
            self.status ^= STATUS_ODD_FRAME; // toggle odd/even frame
        }

        (v_int, h_int)
    }

    // ── Scanline renderer ─────────────────────────────────────────────────────

    /// Render one active line into the framebuffer. Only called with the display on.
    fn render_scanline(&mut self, line: u32) {
        let w = self.screen_w as usize;
        let shi_active = self.regs.mode4().contains(Mode4::SHI);

        // The backdrop colour is shown even when it is colour 0 of its palette.
        let bg_idx = (self.regs.bg_palette() as usize * 16 + self.regs.bg_colour() as usize) & 63;
        let bg_col = Cram::to_rgba(self.cram.0[bg_idx]);

        // Shadow is the default state while shadow/highlight mode is on.
        let empty = if shi_active { SHI_SHADOW } else { SHI_NORMAL };
        let mut buffer = [(empty as Pixel) << PIXEL_SHI_SHIFT; MAX_WIDTH];
        let layer = &mut buffer[..w];

        self.render_plane(line, false, layer, None);
        let win = self.window_coverage(line);
        self.render_plane(line, true, layer, win);
        if let Some((x0, x1)) = win {
            self.render_window(line, layer, x0, x1);
        }
        self.render_sprites(line, layer, shi_active);

        // Output colour for every shadow/highlight state and CRAM entry.
        // Planes and sprites never use colour 0, so entry 0 is the backdrop.
        let mut colours = [[0u8; 4]; 256];
        let states = if shi_active { SHI_SHADOW..=SHI_HIGHLIGHT } else { SHI_NORMAL..=SHI_NORMAL };
        for state in states {
            let table = &mut colours[(state as usize) << PIXEL_SHI_SHIFT..][..64];
            for (out, &word) in table.iter_mut().zip(&self.cram.0) {
                *out = apply_shi(Cram::to_rgba(word), state);
            }
            table[0] = apply_shi(bg_col, state);
        }

        let start = (line as usize * w * 4).min(self.framebuffer.len());
        let row = &mut self.framebuffer[start..];
        for (out, &pixel) in row.chunks_exact_mut(4).zip(&*layer) {
            out.copy_from_slice(&colours[(pixel & 0xFF) as usize]);
        }

        // Column-0 blanking: leftmost 8 pixels show the backdrop, shadowed if SHI.
        if self.regs.mode1().contains(Mode1::COL0_BLANK) {
            for out in row.chunks_exact_mut(4).take(8) {
                out.copy_from_slice(&colours[(empty as usize) << PIXEL_SHI_SHIFT]);
            }
        }
    }

    /// Render one scroll plane (A or B) for one scanline into the layer buffer.
    /// `skip`: optional pixel range `[x0, x1)` to leave untouched (used to exclude
    /// the window region when rendering plane A).
    fn render_plane(&self, line: u32, plane_a: bool, layer: &mut [Pixel], skip: Option<(usize, usize)>) {
        // The window touches one screen edge, so one range remains.
        let (start, end) = match skip {
            None                => (0, layer.len()),
            Some((0, x1))       => (x1, layer.len()),
            Some((x0, _))       => (0, x0),
        };

        let plane_base = if plane_a { self.regs.plane_a_base() } else { self.regs.plane_b_base() } as u16;
        let plane_w = self.regs.plane_w().cells();
        let plane_h = self.regs.plane_h().cells();
        let hscroll = self.get_hscroll(plane_a, line);
        let (lo, hi) = if plane_a { (PRIO_PLANE_A_LO, PRIO_PLANE_A_HI) } else { (PRIO_PLANE_B_LO, PRIO_PLANE_B_HI) };

        // One tile at a time, also stopping where the vertical scroll can change.
        let mut px = start;
        while px < end {
            let vscroll = self.get_vscroll(plane_a, px as u32);
            let x = (px as u32).wrapping_sub(hscroll) % (plane_w * 8);
            let y = line.wrapping_add(vscroll) % (plane_h * 8);
            let run = (8 - x as usize % 8).min(16 - px % 16).min(end - px);

            let nt_idx = (y / 8 * plane_w + x / 8) as u16;
            let entry = self.vram.read_word(plane_base.wrapping_add(nt_idx * 2));
            let row = self.tile_row(entry, y % 8) << (x % 8 * 4);
            draw_tile(&mut layer[px..px + run], row, entry, lo, hi);
            px += run;
        }
    }

    /// The 8 pixels of row `y` (0-7) of the tile named by a nametable entry,
    /// flipped as it asks; leftmost pixel in the top 4 bits.
    fn tile_row(&self, entry: u16, y: u32) -> u32 {
        let y = if entry & 0x1000 != 0 { 7 - y } else { y };
        let row = self.vram.read_long((entry & 0x07FF) * 32 + y as u16 * 4);
        if entry & 0x0800 != 0 { mirror(row) } else { row }
    }

    /// Return the pixel x-range `[x0, x1)` covered by the window on `line`,
    /// or `None` if there is no window on it. The window fills the lines in its
    /// vertical range; its horizontal range applies to all the others.
    fn window_coverage(&self, line: u32) -> Option<(usize, usize)> {
        let (down, vp) = self.regs.window_v_pos();
        let vp_px = vp * 8;
        // DOWN=0: window covers lines 0 .. vp_px (disabled when vp_px == 0)
        // DOWN=1: window covers lines vp_px .. end
        let in_v = if down { line >= vp_px } else { vp_px > 0 && line < vp_px };
        let (rigt, hp) = self.regs.window_h_pos();
        let hp_px = hp as usize * 16; // each step is 2 cells = 16 px
        let w = self.screen_w as usize;
        if in_v { return Some((0, w)); }
        // RIGT=0: window covers x  0 .. hp_px (disabled when hp_px == 0)
        // RIGT=1: window covers x  hp_px .. w
        let (x0, x1) = if rigt { (hp_px, w) } else { (0, hp_px.min(w)) };
        if x0 >= x1 { return None; }
        Some((x0, x1))
    }

    /// Render the window plane into `layer` for the pixel range `[x0, x1)`.
    /// The window is non-scrolling: pixel `px` maps directly to cell `px/8`.
    /// Both ends of the range are on cell boundaries.
    fn render_window(&self, line: u32, layer: &mut [Pixel], x0: usize, x1: usize) {
        let row_base = (self.regs.window_base() as u16)
            .wrapping_add((line / 8 * self.regs.window_width_cells() * 2) as u16);
        for (cell, out) in layer[x0..x1].chunks_mut(8).enumerate() {
            let entry = self.vram.read_word(row_base.wrapping_add((x0 / 8 + cell) as u16 * 2));
            // Transparent window pixels leave plane B content intact.
            draw_tile(out, self.tile_row(entry, line % 8), entry, PRIO_PLANE_A_LO, PRIO_PLANE_A_HI);
        }
    }

    fn get_hscroll(&self, plane_a: bool, line: u32) -> u32 {
        let base = self.regs.hscroll_base() as u16;

        let offset = match self.regs.hscroll_mode() {
            HScrollMode::FullScreen => 0u16,

            // Mode 01: use line entries 0..7, then repeat them.
            HScrollMode::Repeat8Lines => ((line & 7) * 4) as u16,

            // Mode 10: one value per 8-line row.
            HScrollMode::PerCell => ((line & !7) * 4) as u16,

            // Mode 11: one value per scanline.
            HScrollMode::PerLine => (line * 4) as u16,
        };

        let plane_offset = if plane_a { 0 } else { 2 };
        let addr = base.wrapping_add(offset).wrapping_add(plane_offset);

        (self.vram.read_word(addr) & 0x03FF) as u32
    }

    fn get_vscroll(&self, plane_a: bool, col: u32) -> u32 {
        match self.regs.vscroll_mode() {
            VScrollMode::FullScreen => {
                let idx = if plane_a { 0 } else { 1 };
                (self.vsram.0[idx] & 0x03FF) as u32
            }

            VScrollMode::Per2Cell => {
                let pair = (col / 16) as usize;
                (self.vsram.get(!plane_a, pair) & 0x03FF) as u32
            }
        }
    }

    /// Render sprites for one scanline.
    fn render_sprites(&mut self, line: u32, layer: &mut [Pixel], shi_active: bool) {
        let sprite_base = self.regs.sprite_base() as u16;
        let w = self.screen_w as usize;
        let mut sprites_this_line = 0u32;
        let mut pixels_this_line  = 0u32;
        let max_sprites = if self.regs.is_h40() { 20 } else { 16 };
        let max_pixels  = if self.regs.is_h40() { 320 } else { 256 };

        // Walk sprite list (max 80 sprites, terminated by link=0 or after 80)
        let mut idx = 0usize;
        let mut visited = [false; 80];

        loop {
            if idx >= 80 || visited[idx] { break; }
            visited[idx] = true;

            let entry_addr = sprite_base.wrapping_add(idx as u16 * 8);
            // Word 0: Y pos (top of sprite − 128)
            let y_raw  = self.vram.read_word(entry_addr) & 0x1FF;
            let y_top  = y_raw as i32 - 128;
            // Word 1: size & link
            let word1  = self.vram.read_word(entry_addr + 2);
            let h_cells = ((word1 >> 8) & 3) as i32 + 1; // 1–4 cells
            let w_cells = ((word1 >> 10) & 3) as i32 + 1;
            let link    = (word1 & 0x7F) as usize;
            // Word 2: attributes (priority, palette, flip, tile)
            let attr   = self.vram.read_word(entry_addr + 4);
            let priority = ((attr >> 15) & 1) as u8;
            let palette  = ((attr >> 13) & 3) as u8;
            let vflip    = (attr >> 12) & 1 != 0;
            let hflip    = (attr >> 11) & 1 != 0;
            let tile_idx = (attr & 0x07FF) as u32;
            // Word 3: X pos − 128
            let x_raw  = self.vram.read_word(entry_addr + 6) & 0x1FF;
            let x_left = x_raw as i32 - 128;

            let y_bottom = y_top + h_cells * 8;
            let line_i = line as i32;

            if line_i >= y_top && line_i < y_bottom {
                // Sprite masking: the first sprite visible on this line with X=0
                // suppresses all sprites for the remainder of the line.
                if sprites_this_line == 0 && x_raw == 0 {
                    return;
                }

                sprites_this_line += 1;
                if sprites_this_line > 64 {
                    self.status |= STATUS_SOVR; // sprite overflow
                }

                let sprite_row = if vflip {
                    h_cells * 8 - 1 - (line_i - y_top)
                } else {
                    line_i - y_top
                };
                let tile_row_in_sprite = (sprite_row / 8) as u32;
                let pixel_y = (sprite_row % 8) as u8;

                for cw in 0..w_cells as u32 {
                    let tile_col = if hflip { w_cells as u32 - 1 - cw } else { cw };
                    // Tiles are stored column-major within a sprite
                    let tile_offset = tile_col * h_cells as u32 + tile_row_in_sprite;
                    let tile = tile_idx + tile_offset;
                    let tile_addr = (tile * 32) as u16;
                    let mut row = self.vram.read_long(tile_addr + pixel_y as u16 * 4);
                    if hflip { row = mirror(row); }

                    for px in 0..8 {
                        let colour = row >> 28;
                        row <<= 4;
                        let screen_x = x_left + (cw as i32) * 8 + px;
                        if colour == 0 || screen_x < 0 || screen_x >= w as i32 { continue; }

                        pixels_this_line += 1;
                        if pixels_this_line > max_pixels {
                            self.status |= STATUS_SOVR;
                            continue;
                        }

                        let pixel = &mut layer[screen_x as usize];

                        // SHI operator sprites (palette 3, colour 14/15): modify
                        // shadow state for the underlying pixel but are not drawn.
                        if shi_active && palette == 3 && colour >= 14 {
                            let state = if colour == 14 { SHI_HIGHLIGHT } else { SHI_SHADOW };
                            *pixel = *pixel & !(3 << PIXEL_SHI_SHIFT) | (state as Pixel) << PIXEL_SHI_SHIFT;
                            continue;
                        }

                        let existing = *pixel >> PIXEL_PRIO_SHIFT;
                        if existing != PRIO_BG as Pixel {
                            self.status |= STATUS_SCOL;
                        }

                        let prio = if priority != 0 { PRIO_SPRITE_HI } else { PRIO_SPRITE_LO };
                        if prio as Pixel > existing {
                            *pixel = draw_pixel(*pixel, colour, attr, prio);
                        }
                    }
                }
            }

            if sprites_this_line >= max_sprites as u32 { break; }
            if link == 0 { break; }
            idx = link;
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    pub fn screen_width(&self)  -> u32 { self.screen_w }
    pub fn screen_height(&self) -> u32 { self.screen_h }
    pub fn is_v_blank(&self)    -> bool { self.status & STATUS_V_BLANK != 0 }
    pub fn is_h_blank(&self)    -> bool { false } // simplified

    pub fn vram_addr(&self) -> u16 { self.vram_addr }
    pub fn access_mode(&self) -> AccessMode { self.access_mode }

    pub fn vint_asserted(&self) -> bool {
        self.v_int_pending && self.regs.v_int_enabled()
    }

    /// Print a one-frame diagnostic: VDP registers, CRAM population, VRAM population, VSRAM.
    pub fn print_diag(&self) {
        let r = &self.regs.raw;
        let display_en = r[1] & 0x40 != 0;
        let dma_mode   = (r[23] >> 6) & 3;
        let dma_len    = self.regs.dma_length();
        let dma_src    = self.regs.dma_source();
        eprintln!(
            "  VDP regs: R1={:02X}(display={}) | PlnA@{:04X} PlnB@{:04X} Spr@{:04X} HScr@{:04X} | autoinc={} R16={:02X}",
            r[1], if display_en { "ON" } else { "off" },
            self.regs.plane_a_base(),
            self.regs.plane_b_base(),
            self.regs.sprite_base(),
            self.regs.hscroll_base(),
            r[15], r[16]
        );
        eprintln!(
            "  DMA: mode={dma_mode} len={dma_len} src={dma_src:06X} (R19={:02X} R20={:02X} R21={:02X} R22={:02X} R23={:02X})",
            r[19], r[20], r[21], r[22], r[23]
        );
        let cram_nz = self.cram.0.iter().filter(|&&v| v != 0).count();
        eprintln!(
            "  CRAM: {cram_nz}/64 non-zero  pal0=[{:04X} {:04X} {:04X} {:04X}]  pal1=[{:04X} {:04X} {:04X} {:04X}]",
            self.cram.0[0], self.cram.0[1], self.cram.0[2], self.cram.0[3],
            self.cram.0[16], self.cram.0[17], self.cram.0[18], self.cram.0[19],
        );
        let vram_nz = self.vram.0.iter().filter(|&&v| v != 0).count();
        let first_nz = self.vram.0.iter().enumerate().find(|(_, &v)| v != 0).map(|(a, _)| a);
        let last_nz  = self.vram.0.iter().enumerate().rfind(|(_, &v)| v != 0).map(|(a, _)| a);
        eprintln!(
            "  VRAM: {vram_nz}/65536 non-zero bytes  range=[{} .. {}]",
            first_nz.map_or("none".into(), |a| format!("{a:04X}")),
            last_nz .map_or("none".into(), |a| format!("{a:04X}")),
        );
        eprintln!(
            "  VSRAM[0..8]: {:04X} {:04X} {:04X} {:04X} {:04X} {:04X} {:04X} {:04X}",
            self.vsram.0[0], self.vsram.0[1], self.vsram.0[2], self.vsram.0[3],
            self.vsram.0[4], self.vsram.0[5], self.vsram.0[6], self.vsram.0[7],
        );

        eprintln!("  CRAM raw:");
        for pal in 0..4 {
            eprint!("    PAL{pal}:");
            for col in 0..16 {
                let idx = pal * 16 + col;
                eprint!(" {:04X}", self.cram.0[idx]);
            }
            eprintln!();
        }
    }

    pub fn print_scroll_diag(&self) {
        let base = self.regs.hscroll_base() as u16;

        eprintln!(
            "SCROLL: R11={:02X} hmode={:?} vmode={:?} hbase={:04X} size={}x{}",
            self.regs.raw[11],
            self.regs.hscroll_mode(),
            self.regs.vscroll_mode(),
            base,
            self.regs.plane_w().cells(),
            self.regs.plane_h().cells(),
        );

        for line in [0u32, 1, 2, 7, 8, 16, 32, 64, 96, 128, 160, 192, 223] {
            let offset = match self.regs.hscroll_mode() {
                HScrollMode::FullScreen => 0u16,
                HScrollMode::Repeat8Lines => ((line & 7) * 4) as u16,
                HScrollMode::PerCell => ((line & !7) * 4) as u16,
                HScrollMode::PerLine => (line * 4) as u16,
            };

            let a = self.vram.read_word(base.wrapping_add(offset)) & 0x03FF;
            let b = self.vram.read_word(base.wrapping_add(offset).wrapping_add(2)) & 0x03FF;

            eprintln!(
                "  line {:03}: addr={:04X} A={:04X} B={:04X}",
                line,
                base.wrapping_add(offset),
                a,
                b
            );
        }

        eprintln!("VSRAM:");
        for i in 0..20 {
            eprintln!("  {:02}: {:04X}", i, self.vsram.0[i] & 0x03FF);
        }
    }}

#[cfg(test)]
mod reference;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_screen_dimensions_ntsc_h32() {
        let vdp = Vdp::new();
        // Default registers: H40=0 → 256px wide, V30=0 → 224 lines (NTSC)
        assert_eq!(vdp.screen_width(),  256);
        assert_eq!(vdp.screen_height(), 224);
        assert_eq!(vdp.framebuffer.len(), 256 * 224 * 4);
    }

    #[test]
    fn h40_mode_expands_width() {
        let mut vdp = Vdp::new();
        // R12 bit0 = H40
        vdp.write_ctrl(0x8C81); // R12 = 0x81 (H40 set)
        assert_eq!(vdp.screen_width(), 320);
        assert_eq!(vdp.framebuffer.len(), 320 * 224 * 4);
    }

    #[test]
    fn pal_mode_expands_height() {
        let mut vdp = Vdp::new();
        // R1 bit3 = V30 (PAL 240 lines)
        vdp.write_ctrl(0x8108); // R1 = 0x08
        assert_eq!(vdp.screen_height(), 240);
        assert_eq!(vdp.framebuffer.len(), 256 * 240 * 4);
    }

    /// V counter for every line of one frame.
    fn v_counters(pal: bool, v30: bool) -> Vec<u8> {
        let mut vdp = Vdp::new();
        vdp.set_pal(pal);
        if v30 { vdp.write_ctrl(0x8108); }
        let mut seq = Vec::new();
        loop {
            seq.push((vdp.read_hv() >> 8) as u8);
            vdp.step_scanline();
            if vdp.scanline == 0 { return seq; }
        }
    }

    /// Counter values 0..=last, then `resume`..=0x1FF.
    fn jump_sequence(last: u32, resume: u32) -> Vec<u8> {
        (0..=last).chain(resume..=0x1FF).map(|v| v as u8).collect()
    }

    #[test]
    fn v_counter_ntsc() {
        let seq = v_counters(false, false);
        assert_eq!(seq.len(), 262);
        assert_eq!(seq, jump_sequence(0xEA, 0x1E5));
    }

    #[test]
    fn v_counter_pal_224_lines() {
        let seq = v_counters(true, false);
        assert_eq!(seq.len(), 313);
        assert_eq!(seq, jump_sequence(0x102, 0x1CA));
    }

    #[test]
    fn v_counter_pal_240_lines() {
        let seq = v_counters(true, true);
        assert_eq!(seq.len(), 313);
        assert_eq!(seq, jump_sequence(0x10A, 0x1D2));
    }

    #[test]
    fn ntsc_240_lines_still_completes_frames() {
        let seq = v_counters(false, true);
        assert_eq!(seq, (0..262).map(|v| v as u8).collect::<Vec<_>>());
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8168); // display, V-int, V30
        let v_ints = (0..262 * 3).filter(|_| vdp.step_scanline().0).count();
        assert_eq!((v_ints, vdp.frame, vdp.scanline), (3, 3, 0));
    }

    #[test]
    fn status_bit_0_reports_pal() {
        let mut vdp = Vdp::new();
        assert_eq!((vdp.read_status() & 1, vdp.status_peek() & 1), (0, 0));
        vdp.set_pal(true);
        assert_eq!((vdp.read_status() & 1, vdp.status_peek() & 1), (1, 1));
        // The 240-line register bit does not change the console type.
        vdp.set_pal(false);
        vdp.write_ctrl(0x8108);
        assert_eq!(vdp.read_status() & 1, 0);
    }

    #[test]
    fn register_write_via_ctrl() {
        let mut vdp = Vdp::new();
        // Write register 1 (mode 2) = 0x74 (display enable + V-int enable)
        vdp.write_ctrl(0x8174);
        assert!(vdp.regs.display_enabled());
        assert!(vdp.regs.v_int_enabled());
    }

    #[test]
    fn vram_write_read() {
        let mut vdp = Vdp::new();
        // VRAM write address 0x0000: word1=0x4000 (CD1:CD0=01, addr=0), word2=0x0000
        vdp.write_ctrl(0x4000); // first: CD1:CD0=01 -> VRAM write
        vdp.write_ctrl(0x0000); // second: upper addr and CD bits = 0
        vdp.write_data(0xDEAD);
        assert_eq!(vdp.vram.read_word(0x0000), 0xDEAD);
    }

    #[test]
    fn cram_write() {
        let mut vdp = Vdp::new();
        // CRAM write address 0: word1=0xC000 (CD1:CD0=11), word2=0x0000
        vdp.write_ctrl(0xC000); // CD1:CD0=11 -> CRAM write, addr=0
        vdp.write_ctrl(0x0000);
        vdp.write_data(0x0EEE); // white
        assert_eq!(vdp.cram.0[0], 0x0EEE);
    }

    #[test]
    fn vblank_fires_at_correct_line() {
        let mut vdp = Vdp::new();
        // Enable display and V-int
        vdp.write_ctrl(0x8174);
        // Step through active display
        let active = vdp.regs.screen_height();
        let mut v_int_line = None;
        for line in 0..300 {
            let (v, _) = vdp.step_scanline();
            if v && v_int_line.is_none() { v_int_line = Some(line); }
        }
        assert_eq!(v_int_line, Some(active));
    }

    #[test]
    fn status_read_resets_ctrl() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x1234); // partial command
        vdp.read_status();       // should reset ctrl state
        // After reset, a register write should be interpreted as first word
        vdp.write_ctrl(0x8100); // R1 = 0
        assert!(!vdp.regs.display_enabled());
    }

    #[test]
    fn auto_increment() {
        let mut vdp = Vdp::new();
        // Set auto-inc = 2 (register 15)
        vdp.write_ctrl(0x8F02);
        // VRAM write address 0x0000
        vdp.write_ctrl(0x4000);
        vdp.write_ctrl(0x0000);
        vdp.write_data(0x1111);
        vdp.write_data(0x2222);
        assert_eq!(vdp.vram.read_word(0x0000), 0x1111);
        assert_eq!(vdp.vram.read_word(0x0002), 0x2222);
    }

    #[test]
    fn col0_blank_overwrites_leftmost_8_pixels() {
        let mut vdp = Vdp::new();
        // auto-inc=2 so sequential CRAM writes advance one entry each time
        vdp.write_ctrl(0x8F02); // R15 = 2
        // CRAM write starting at addr 0: entry 0 = black, entry 1 = pure red
        vdp.write_ctrl(0xC000); // word1: CRAM write, addr=0
        vdp.write_ctrl(0x0000); // word2
        vdp.write_data(0x0000); // CRAM[0] = black;  addr → 2
        vdp.write_data(0x000E); // CRAM[1] = red;    addr → 4
        // Background = palette 0, colour 1 (red); display enable; COL0_BLANK
        vdp.write_ctrl(0x8701); // R7  = 0x01
        vdp.write_ctrl(0x8020); // R0  = 0x20 (COL0_BLANK)
        vdp.write_ctrl(0x8140); // R1  = 0x40 (display enable)

        vdp.render_scanline(0);

        // Pixels 0–7 must be background colour (red = [0xFF, 0x00, 0x00, 0xFF])
        for px in 0..8usize {
            let i = px * 4;
            assert_eq!(vdp.framebuffer[i],   0xFF, "px {px}: R");
            assert_eq!(vdp.framebuffer[i+1], 0x00, "px {px}: G");
            assert_eq!(vdp.framebuffer[i+2], 0x00, "px {px}: B");
        }
    }

    #[test]
    fn col0_blank_inactive_when_bit_clear() {
        let mut vdp = Vdp::new();
        // auto-inc=2 so CRAM[0] and CRAM[1] both get written
        vdp.write_ctrl(0x8F02); // R15 = 2
        // CRAM[0]=black, CRAM[1]=pure green
        vdp.write_ctrl(0xC000);
        vdp.write_ctrl(0x0000);
        vdp.write_data(0x0000); // CRAM[0] = black
        vdp.write_data(0x00E0); // CRAM[1] = green
        // Background = colour 1 (green); display enable; NO COL0_BLANK
        vdp.write_ctrl(0x8701); // R7 = 0x01
        vdp.write_ctrl(0x8000); // R0 = 0x00 (no COL0_BLANK)
        vdp.write_ctrl(0x8140); // R1 = 0x40

        vdp.render_scanline(0);

        // Pixel 0 stays as background green [0x00, 0xFF, 0x00, 0xFF]
        assert_eq!(vdp.framebuffer[0], 0x00, "R must be 0 for green");
        assert_eq!(vdp.framebuffer[1], 0xFF, "G must be 0xFF for green");
    }

    // ── Window plane ─────────────────────────────────────────────────────────────

    /// Write a solid-colour tile at tile index `tile_idx` in VRAM.
    /// All 8 rows of the tile are filled with `colour` (4-bit nibble, repeated).
    fn write_solid_tile(vdp: &mut Vdp, tile_idx: u16, colour: u8) {
        // Each tile row = 4 bytes, each byte = two 4-bit colour indices
        let byte = (colour << 4) | colour;
        let base = tile_idx * 32;
        // Use direct VRAM write to avoid ctrl-port state machine complexity
        for i in 0..32u16 {
            vdp.vram.write_byte(base + i, byte);
        }
    }

    /// Write nametable entry at cell (cell_x, cell_y) in a nametable at `nt_base`.
    fn write_nt_entry(vdp: &mut Vdp, nt_base: u16, nt_width: u16, cell_x: u16, cell_y: u16, entry: u16) {
        let addr = nt_base + (cell_y * nt_width + cell_x) * 2;
        vdp.vram.write_word(addr, entry);
    }

    #[test]
    fn h_blank_and_h_counter_follow_the_line() {
        for (mode, set, clear) in [(0x8C81, 30..36, 112..122), (0x8C00, 38..46, 118..130)] {
            let mut vdp = Vdp::new();
            vdp.write_ctrl(mode);
            let mut blank = Vec::new();
            for cycle in 0..489 {
                vdp.set_line_cycles(cycle);
                let bit = vdp.read_status() & STATUS_H_BLANK != 0;
                assert_eq!(vdp.status_peek() & STATUS_H_BLANK != 0, bit);
                if bit { blank.push(cycle); }
            }
            let (first, last) = (blank[0], *blank.last().unwrap());
            assert!(set.contains(&first) && clear.contains(&last), "{first} {last}");
            assert_eq!(blank.len() as u32, last - first + 1, "one H-blank per line");
            // An instruction can start late and run past the end of the line.
            vdp.set_line_cycles(700);
            assert_eq!(vdp.read_status() & STATUS_H_BLANK, 0);
        }
    }

    #[test]
    fn hv_counter_has_the_line_in_the_high_byte() {
        let mut vdp = Vdp::new();
        vdp.scanline = 100;
        assert_eq!(vdp.read_hv(), 100 << 8 | 0x85);
    }

    #[test]
    fn window_coverage_disabled_by_default() {
        let vdp = Vdp::new();
        // Default R17=0 (RIGT=0, HP=0) → zero-width left window → None
        assert_eq!(vdp.window_coverage(0),   None);
        assert_eq!(vdp.window_coverage(100), None);
    }

    #[test]
    fn window_coverage_right_half() {
        let mut vdp = Vdp::new();
        // R17 = 0x85: RIGT=1, HP=5 → window from pixel 80 to screen_w (256)
        vdp.write_ctrl(0x9185); // R17 = 0x85
        // R18 = 0x04: DOWN=0, VP=4 → lines 0..32 are all window
        vdp.write_ctrl(0x9204);
        assert_eq!(vdp.window_coverage(31), Some((0, 256)));
        assert_eq!(vdp.window_coverage(32), Some((80, 256)));
    }

    #[test]
    fn window_coverage_top_rows() {
        let mut vdp = Vdp::new();
        // R18 = 0x04: DOWN=0, VP=4 → window covers lines 0..32 (4 cells × 8)
        vdp.write_ctrl(0x9204); // R18 = 0x04
        // R17 stays 0: no window on other lines (Streets of Rage 2 status bar)
        assert_eq!(vdp.window_coverage(0),  Some((0, 256)));
        assert_eq!(vdp.window_coverage(31), Some((0, 256)));
        assert_eq!(vdp.window_coverage(32), None); // line 32 is outside VP=4 range
    }

    #[test]
    fn window_renders_tile_in_its_region() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // R1: display enable
        vdp.write_ctrl(0x8F02); // R15: auto-inc=2

        // CRAM[0]=black, CRAM[4]=blue (palette 0 colour 4)
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        for _ in 0..4 { vdp.write_data(0x0000); }  // entries 0-3 = black
        vdp.write_data(0x0E00);                     // entry 4 = blue

        // Window base: R3 bits[5:1] × 0x800. R3=0x04 → base = (4 & 0x3E) << 10 = 0x1000
        vdp.write_ctrl(0x8304); // R3 = 0x04 → window_base = 0x1000
        // Window tile: tile 1, colour index 4 (blue from CRAM[4])
        write_solid_tile(&mut vdp, 1, 4);
        write_nt_entry(&mut vdp, 0x1000, 32, 0, 0, 0x0001); // cell(0,0) = tile 1

        // Window: RIGT=1, HP=0 → full width; DOWN=1, VP=0 → full height
        vdp.write_ctrl(0x9180); // R17 = 0x80
        vdp.write_ctrl(0x9280); // R18 = 0x80

        vdp.render_scanline(0);

        // Pixel 0 should show blue from the window tile (not background black)
        // Blue in Genesis CRAM: 0x0E00 → B channel = 7 → 0xFF
        assert_eq!(vdp.framebuffer[2], 0xFF, "B channel should be 0xFF (blue)");
        assert_eq!(vdp.framebuffer[0], 0x00, "R channel should be 0 (blue tile)");
    }

    #[test]
    fn plane_a_hidden_in_window_region() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // display enable

        // Put a red tile in plane A at cell (0,0)
        // Plane A base: R2=0x18 → (0x18 & 0x38) << 10 = 0x6000
        vdp.write_ctrl(0x8218); // R2 = 0x18
        write_solid_tile(&mut vdp, 2, 1); // tile 2, colour 1 (palette entry 1)
        // CRAM[1] = red
        vdp.write_ctrl(0x8F02);
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        vdp.write_data(0x0000); vdp.write_data(0x000E); // CRAM[1]=red
        write_nt_entry(&mut vdp, 0x6000, 32, 0, 0, 0x0002); // cell(0,0) = tile 2

        // Window covers full screen (no tile set → transparent window)
        // Window base: R3=0x02 → 0x1000 (empty nametable, all zeros)
        vdp.write_ctrl(0x8302);
        vdp.write_ctrl(0x9180); // R17: full-width right
        vdp.write_ctrl(0x9280); // R18: full-height bottom

        vdp.render_scanline(0);

        // Plane A's red tile should NOT appear — window region skips plane A.
        // Transparent window + no plane B → background (black = 0,0,0).
        assert_eq!(vdp.framebuffer[0], 0x00, "plane A must be hidden by window");
        assert_eq!(vdp.framebuffer[1], 0x00);
        assert_eq!(vdp.framebuffer[2], 0x00);
    }

    // ── Shadow/Highlight ──────────────────────────────────────────────────────

    #[test]
    fn apply_shi_shadow_halves_channels() {
        let rgba = [0xC0, 0x80, 0x40, 0xFF];
        let out = apply_shi(rgba, SHI_SHADOW);
        assert_eq!(out, [0x60, 0x40, 0x20, 0xFF]);
    }

    #[test]
    fn apply_shi_normal_unchanged() {
        let rgba = [0xAA, 0xBB, 0xCC, 0xFF];
        assert_eq!(apply_shi(rgba, SHI_NORMAL), rgba);
    }

    #[test]
    fn apply_shi_highlight_saturates() {
        // Small value: 0x10 + 128 = 0x90
        let out = apply_shi([0x10, 0x20, 0x30, 0xFF], SHI_HIGHLIGHT);
        assert_eq!(out[0], 0x90);
        assert_eq!(out[1], 0xA0);
        // Large value: 0xC0 + 128 = 0x140 → saturates to 0xFF
        let out2 = apply_shi([0xC0, 0xFF, 0x00, 0xFF], SHI_HIGHLIGHT);
        assert_eq!(out2[0], 0xFF);
        assert_eq!(out2[1], 0xFF);
        assert_eq!(out2[2], 0x80);
    }

    #[test]
    fn shi_background_displayed_in_shadow() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // display enable
        // R12 bit 3 = SHI
        vdp.write_ctrl(0x8C08); // R12 = 0x08 (SHI set)
        // CRAM[1] = pure white (0x0EEE)
        vdp.write_ctrl(0x8F02);
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        vdp.write_data(0x0000); // CRAM[0]
        vdp.write_data(0x0EEE); // CRAM[1] = white
        vdp.write_ctrl(0x8701); // background = palette 0, colour 1 (white)

        vdp.render_scanline(0);

        // Background should appear at half brightness (shadowed white → grey)
        let r = vdp.framebuffer[0];
        assert!(r < 0x90, "shadowed bg should be darker than half (got {r:#04X})");
    }

    #[test]
    fn shi_high_priority_plane_renders_normal() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // display enable
        vdp.write_ctrl(0x8C08); // SHI active
        vdp.write_ctrl(0x8F02); // auto-inc=2

        // CRAM[4] = white (palette 0, colour 4)
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        for _ in 0..4 { vdp.write_data(0x0000); }
        vdp.write_data(0x0EEE); // CRAM[4] = white

        // Plane A base = 0x6000: R2=0x18 → (0x18 & 0x38) << 10 = 0x6000
        vdp.write_ctrl(0x8218);
        // High-priority tile at cell(0,0): entry bit15=1, tile 1, colour 4
        write_solid_tile(&mut vdp, 1, 4); // tile 1 at VRAM 0x0020
        write_nt_entry(&mut vdp, 0x6000, 32, 0, 0, 0x8001); // bit15=high-priority

        vdp.render_scanline(0);

        // High-priority plane pixel → SHI_NORMAL → full brightness white (0xFF)
        assert_eq!(vdp.framebuffer[0], 0xFF, "high-pri plane must be at full brightness");
    }

    #[test]
    fn shi_highlight_operator_sprite_boosts_brightness() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // display enable
        vdp.write_ctrl(0x8C08); // SHI active
        vdp.write_ctrl(0x8F02); // auto-inc=2

        // CRAM[1] = white (palette 0, colour 1)
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        vdp.write_data(0x0000);
        vdp.write_data(0x0EEE); // CRAM[1] = white

        // Background = white (starts shadowed in SHI)
        vdp.write_ctrl(0x8701);

        // Place a highlight-operator sprite at screen X=0, Y=0.
        // palette=3, colour=14 → SHI highlight operator.
        // Use tile 32 (VRAM 0x0400) to avoid overlap with sprite table at 0x0000.
        write_solid_tile(&mut vdp, 32, 14); // tile 32 = colour 14 (pal 3)
        // Sprite table base: R5=0x00 → base=0. Sprite 0:
        // word0: Y = 128 (screen Y=0)
        // word1: size=1×1, link=0
        // word2: priority=0, palette=3, tile=32 → 0x6020
        // word3: X = 128 (screen X=0)
        vdp.vram.write_word(0x0000, 128);       // Y
        vdp.vram.write_word(0x0002, 0x0000);    // size 1×1, link=0
        vdp.vram.write_word(0x0004, 0x6020);    // pal=3, tile=32
        vdp.vram.write_word(0x0006, 128);       // X

        vdp.render_scanline(0);

        // Pixel 0: background was shadowed white, operator sets HIGHLIGHT
        // → apply_shi(white, HIGHLIGHT) → 0xFF (saturated)
        assert_eq!(vdp.framebuffer[0], 0xFF, "highlight operator should boost to max");
    }

    // ── Step 7: Sprite masking ────────────────────────────────────────────────

    #[test]
    fn sprite_mask_at_x0_suppresses_all_sprites() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // display enable
        vdp.write_ctrl(0x8F02); // auto-inc=2

        // CRAM[1]=red
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        vdp.write_data(0x0000); vdp.write_data(0x000E);

        // Sprite 0: masking sprite — Y=128 (line 0), X=0 (mask trigger), link→1
        // Sprite 1: normal sprite  — Y=128, X=128 (screen X=0), red tile
        write_solid_tile(&mut vdp, 1, 1); // tile 1 = colour 1 (red)

        // Sprite 0 at table offset 0
        vdp.vram.write_word(0x0000, 128);    // Y=0
        vdp.vram.write_word(0x0002, 0x0101); // h=1,w=1 link→sprite 1
        vdp.vram.write_word(0x0004, 0x6000); // pal=3,tile=0 (irrelevant)
        vdp.vram.write_word(0x0006, 0x0000); // X=0 → MASK

        // Sprite 1 at table offset 8
        vdp.vram.write_word(0x0008, 128);    // Y=0
        vdp.vram.write_word(0x000A, 0x0100); // h=1,w=1 link=0
        vdp.vram.write_word(0x000C, 0x0021); // pal=0, tile=1 (red)
        vdp.vram.write_word(0x000E, 128);    // X=128 → screen X=0

        vdp.render_scanline(0);

        // Because sprite 0 is a mask (x_raw=0), sprite 1 must not draw.
        // Pixel 0 stays background (black = 0).
        assert_eq!(vdp.framebuffer[0], 0x00, "masked: no sprite should draw");
        assert_eq!(vdp.framebuffer[1], 0x00);
    }

    #[test]
    fn sprite_no_mask_when_x_nonzero() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140);
        vdp.write_ctrl(0x8F02);

        // CRAM[1]=red
        vdp.write_ctrl(0xC000); vdp.write_ctrl(0x0000);
        vdp.write_data(0x0000); vdp.write_data(0x000E);

        // Single sprite at screen X=0 but x_raw=128 (not 0) — should NOT mask
        write_solid_tile(&mut vdp, 1, 1);
        vdp.vram.write_word(0x0000, 128);    // Y=0
        vdp.vram.write_word(0x0002, 0x0100); // 1×1, link=0
        vdp.vram.write_word(0x0004, 0x0001); // pal=0, tile=1 (red)
        vdp.vram.write_word(0x0006, 128);    // x_raw=128 → screen X=0 (not a mask)

        vdp.render_scanline(0);

        // Sprite IS drawn (red pixel at screen position 0)
        assert_eq!(vdp.framebuffer[0], 0xFF, "red sprite R should be 0xFF");
    }

    // ── Step 8: Interlace mode ────────────────────────────────────────────────

    #[test]
    fn interlace_mode_accessor() {
        let mut regs = VdpRegisters::default();
        assert_eq!(regs.interlace_mode(), 0); // default: progressive
        regs.write(12, 0x02);
        assert_eq!(regs.interlace_mode(), 1); // mode 1
        regs.write(12, 0x06);
        assert_eq!(regs.interlace_mode(), 2); // mode 2
    }

    #[test]
    fn interlace_mode1_skips_wrong_field() {
        let mut vdp = Vdp::new();
        // Enable display + interlace mode 1 (R12 bit1)
        vdp.write_ctrl(0x8140); // R1 = display enable
        vdp.write_ctrl(0x8C02); // R12 = 0x02 (interlace mode 1)

        // Paint framebuffer line 0 with a sentinel colour so we can detect overwrites
        vdp.framebuffer[0] = 0xAB;

        // frame=0 → renders even lines (scanline % 2 == 0)
        // scanline=0 is even → should render (overwrite sentinel)
        vdp.step_scanline(); // scanline 0 in frame 0
        // Framebuffer line 0 was overwritten (background = black = 0x00)
        assert_eq!(vdp.framebuffer[0], 0x00, "even line in even frame must render");

        // Advance to scanline 1 — odd line, frame 0 → should NOT render
        vdp.framebuffer[256 * 4] = 0xCD; // sentinel at row 1
        vdp.step_scanline(); // scanline 1 in frame 0
        assert_eq!(vdp.framebuffer[256 * 4], 0xCD, "odd line in even frame must not render");
    }

    // ── Step 9: FIFO timing ───────────────────────────────────────────────────

    #[test]
    fn fifo_empty_after_scanline_drain() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140);
        // Set up VRAM write address
        vdp.write_ctrl(0x4000); vdp.write_ctrl(0x0000);
        // Write 4 words (fills FIFO)
        for _ in 0..4 { vdp.write_data(0x1234); }
        // FIFO should now be full
        assert_eq!(vdp.status & STATUS_FIFO_FULL,  STATUS_FIFO_FULL,  "FIFO should be full");
        assert_eq!(vdp.status & STATUS_FIFO_EMPTY, 0,                  "FIFO should not be empty");
        // Advance one scanline → drain
        vdp.step_scanline();
        assert_eq!(vdp.status & STATUS_FIFO_EMPTY, STATUS_FIFO_EMPTY, "FIFO should be empty after drain");
        assert_eq!(vdp.status & STATUS_FIFO_FULL,  0,                  "FIFO should not be full after drain");
    }

    #[test]
    fn fifo_empty_set_on_startup() {
        let vdp = Vdp::new();
        assert_eq!(vdp.status & STATUS_FIFO_EMPTY, STATUS_FIFO_EMPTY);
        assert_eq!(vdp.status & STATUS_FIFO_FULL,  0);
    }

    #[test]
    fn sprite_partly_off_top_left_is_still_drawn() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140); // display enable
        vdp.cram.0[1] = 0x000E; // red
        for t in 32..36 { write_solid_tile(&mut vdp, t, 1); }
        vdp.vram.write_word(0x0000, 120);    // Y = -8
        vdp.vram.write_word(0x0002, 0x0500); // 2×2 cells, link=0
        vdp.vram.write_word(0x0004, 0x0020); // tile 32
        vdp.vram.write_word(0x0006, 120);    // X = -8

        vdp.render_scanline(0);

        assert_eq!(vdp.framebuffer[0], 0xFF, "right half of sprite is visible");
        assert_eq!(vdp.framebuffer[7 * 4], 0xFF);
        assert_eq!(vdp.framebuffer[8 * 4], 0x00, "sprite ends at x=8");
    }

    #[test]
    fn per_column_vscroll_uses_even_entries_for_plane_a() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8B04); // R11: per-2-cell vertical scroll
        vdp.vsram.0[2] = 11; // column pair 1, plane A
        vdp.vsram.0[3] = 22; // column pair 1, plane B
        assert_eq!(vdp.get_vscroll(true, 16), 11);
        assert_eq!(vdp.get_vscroll(false, 16), 22);
    }
}
