//! VDP top-level struct, port interface, and scanline renderer.

use super::registers::{VdpRegisters, HScrollMode, VScrollMode, Mode1, Mode4};
use super::vram::{Vram, Cram, Vsram};
use super::dma::{dma_fill, DmaTarget, Fifo};
use serde::{Deserialize, Serialize};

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
    /// The previous line used up its sprite pixels, for even and odd frames.
    /// Never carried from one frame to the next, so save states do not need it.
    #[serde(skip)]
    sprite_dot_overflow: [bool; 2],
    pub frame:       u64,
    pub v_int_pending: bool,
    pub h_int_pending: bool,

    // Output framebuffer: screen_w × picture_height() × RGBA
    // Pixels are not in save states: the VDP never reads them back.
    #[serde(skip)]
    pub framebuffer: Vec<u8>,
    /// The picture has two rows per line, for interlace mode 2. Decided at the
    /// start of each frame.
    #[serde(skip)]
    tall: bool,
    screen_w: u32,
    screen_h: u32,

    // Status register
    status: u16,

    // FIFO: 4-entry write buffer between CPU and VDP memory
    fifo_count: u8,
    /// What was written last. Only fills of CRAM and VSRAM read more of it than
    /// they have just written, so save states do without it.
    #[serde(skip)]
    pub fifo: Fifo,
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

/// Draw the first pixels of a tile row wherever they are opaque and belong
/// above what is there. `lo` and `hi` are the layer's PRIO_* values. A
/// high-priority tile ends the shadow even where it is transparent.
#[inline(always)]
fn draw_tile(out: &mut [Pixel], mut row: u32, entry: u16, lo: u8, hi: u8) {
    let high = entry & 0x8000 != 0;
    if row == 0 && !high { return; }
    let prio = if high { hi } else { lo } as Pixel;
    let normal = if high { (SHI_NORMAL as Pixel) << PIXEL_SHI_SHIFT } else { 0 };
    for pixel in out {
        let colour = (row >> 28) as Pixel;
        row <<= 4;
        // Planes only ever see shadow (0) and normal (1).
        *pixel |= normal;
        if colour != 0 && prio > *pixel >> PIXEL_PRIO_SHIFT {
            *pixel = prio << PIXEL_PRIO_SHIFT | *pixel & (3 << PIXEL_SHI_SHIFT)
                | (entry >> 13 & 3) << 4 | colour;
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
            sprite_dot_overflow: [false; 2],
            frame: 0,
            v_int_pending: false,
            h_int_pending: false,
            framebuffer: vec![0u8; screen_w as usize * screen_h as usize * 4],
            tall: false,
            screen_w,
            screen_h,
            status: STATUS_FIFO_EMPTY,
            fifo_count: 0,
            fifo: Fifo::default(),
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
        self.tall = old.tall;
        // Derived again so that a malformed state cannot ask for a huge buffer.
        self.screen_w = self.regs.screen_width();
        self.screen_h = self.regs.screen_height();
        self.resize_framebuffer();
    }

    fn resize_framebuffer(&mut self) {
        self.framebuffer.resize(self.screen_w as usize * self.picture_height() as usize * 4, 0);
    }

    /// Switch between one and two picture rows per line, keeping what is shown.
    fn set_tall(&mut self, tall: bool) {
        if tall == self.tall { return; }
        self.tall = tall;
        let row = self.screen_w as usize * 4;
        self.framebuffer = if tall {
            self.framebuffer.chunks_exact(row).flat_map(|r| [r, r]).flatten().copied().collect()
        } else {
            self.framebuffer.chunks_exact(row).step_by(2).flatten().copied().collect()
        };
        self.resize_framebuffer();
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
    pub fn line_cycles(&self) -> u32 { self.line_cycles }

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
                    self.resize_framebuffer();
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
            // Writes ignore CD4.
            0x01 | 0x11 => AccessMode::Vram,
            0x03 | 0x13 => AccessMode::Cram,
            0x04 => AccessMode::VsramRead,
            0x05 | 0x15 => AccessMode::Vsram,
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

        self.fifo.push(val);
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

        if self.dma_fill_pending {
            self.dma_fill_pending = false;
            let target = match self.access_mode {
                AccessMode::Vram  => Some(DmaTarget::Vram),
                AccessMode::Cram  => Some(DmaTarget::Cram),
                AccessMode::Vsram => Some(DmaTarget::Vsram),
                _ => None,
            };
            self.vram_addr = dma_fill(
                &mut self.regs, &mut self.vram, &mut self.cram, &mut self.vsram,
                &self.fifo, target, self.vram_addr,
            );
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

        if self.scanline == 0 { self.set_tall(self.double_shift() == 1); }

        if self.scanline < active_h {
            // Active display — render this line.
            if self.regs.display_enabled() {
                self.render_scanline(self.scanline);
            } else {
                self.sprite_dot_overflow = [false; 2];
                self.blank_line(self.scanline);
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
    ///
    /// In interlace mode 2 the console shows the even rows of the picture in one
    /// frame and the odd rows in the next. Both are drawn in every frame here,
    /// so that moving objects do not get frayed edges.
    fn render_scanline(&mut self, line: u32) {
        if !self.tall { return self.render_row(line, line); }
        let field = (self.frame & 1) as u32;
        if self.double_shift() == 1 {
            // The console does not draw these rows now, so they must not
            // affect the status flags.
            let status = self.status;
            self.frame ^= 1;
            self.render_row(line, line * 2 + (field ^ 1));
            self.frame ^= 1;
            self.status = status;
            self.render_row(line, line * 2 + field);
        } else {
            // The mode was left in the middle of a frame.
            self.render_row(line, line * 2);
            let row = self.screen_w as usize * 4;
            let start = line as usize * 2 * row;
            if start + row * 2 <= self.framebuffer.len() {
                self.framebuffer.copy_within(start..start + row, start + row);
            }
        }
    }

    fn backdrop(&self) -> [u8; 4] {
        Cram::to_rgba(self.cram.0[self.regs.raw[7] as usize & 63])
    }

    /// Show the backdrop colour, as the VDP does while the display is off.
    fn blank_line(&mut self, line: u32) {
        let colour = self.backdrop();
        let bytes = self.screen_w as usize * 4 << self.tall as u32;
        let start = line as usize * bytes;
        if let Some(rows) = self.framebuffer.get_mut(start..start + bytes) {
            for pixel in rows.chunks_exact_mut(4) { pixel.copy_from_slice(&colour); }
        }
    }

    /// Render `line` of the current field into a row of the framebuffer.
    fn render_row(&mut self, line: u32, out_row: u32) {
        let w = self.screen_w as usize;
        let shi_active = self.regs.mode4().contains(Mode4::SHI);

        // The backdrop colour is shown even when it is colour 0 of its palette.
        let bg_col = self.backdrop();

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

        let start = (out_row as usize * w * 4).min(self.framebuffer.len());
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

    /// 1 in interlace mode 2, which doubles the vertical resolution (tiles are
    /// 8x16 pixels), else 0.
    fn double_shift(&self) -> u32 { (self.regs.interlace_mode() == 2) as u32 }

    /// Picture row shown on `line`. In interlace mode 2 odd and even frames
    /// show alternate rows of a picture twice as high.
    fn picture_row(&self, line: u32) -> u32 {
        if self.double_shift() == 0 { line } else { line * 2 + (self.frame & 1) as u32 }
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

        let double = self.double_shift();
        let picture_row = self.picture_row(line);

        // One tile at a time, also stopping where the vertical scroll can change.
        let mut px = start;
        while px < end {
            let vscroll = self.get_vscroll(plane_a, px as u32);
            let x = (px as u32).wrapping_sub(hscroll) % (plane_w * 8);
            let y = (picture_row + vscroll) % (plane_h * 8 << double);
            let run = (8 - x as usize % 8).min(16 - px % 16).min(end - px);

            let nt_idx = ((y >> (3 + double)) * plane_w + x / 8) as u16;
            let entry = self.vram.read_word(plane_base.wrapping_add(nt_idx * 2));
            let row = self.tile_row(entry, y % (8 << double)) << (x % 8 * 4);
            draw_tile(&mut layer[px..px + run], row, entry, lo, hi);
            px += run;
        }
    }

    /// The 8 pixels of row `y` of the tile named by a nametable entry, flipped
    /// as it asks; leftmost pixel in the top 4 bits. Tiles have 8 rows, or 16
    /// in interlace mode 2.
    fn tile_row(&self, entry: u16, y: u32) -> u32 {
        let double = self.double_shift();
        let y = if entry & 0x1000 != 0 { (8 << double) - 1 - y } else { y };
        let tile = (entry & (0x07FF >> double)) << (5 + double);
        let row = self.vram.read_long(tile + y as u16 * 4);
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
        let y = self.picture_row(line) % (8 << self.double_shift());
        for (cell, out) in layer[x0..x1].chunks_mut(8).enumerate() {
            let entry = self.vram.read_word(row_base.wrapping_add((x0 / 8 + cell) as u16 * 2));
            // Transparent window pixels leave plane B content intact.
            draw_tile(out, self.tile_row(entry, y), entry, PRIO_PLANE_A_LO, PRIO_PLANE_A_HI);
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
                (self.vsram.0[idx] & 0x07FF) as u32
            }

            VScrollMode::Per2Cell => {
                let pair = (col / 16) as usize;
                (self.vsram.get(!plane_a, pair) & 0x07FF) as u32
            }
        }
    }

    /// Render sprites for one scanline. Sprites are first combined among
    /// themselves, where the earliest in the list wins whatever its priority,
    /// and the result is then placed between the planes.
    fn render_sprites(&mut self, line: u32, layer: &mut [Pixel], shi_active: bool) {
        /// Marks a high-priority pixel in the sprite buffer. The low bits are
        /// the CRAM index, which is never 0 for a drawn pixel.
        const HIGH: u16 = 0x100;

        let base = self.regs.sprite_base() as u16;
        let (max_listed, max_on_line, max_dots) =
            if self.regs.is_h40() { (80, 20, 320) } else { (64, 16, 256) };
        let double = self.double_shift();
        let picture_row = self.picture_row(line) as i32;

        let mut buffer = [0u16; MAX_WIDTH];
        let mut on_line = 0;
        let mut dots = 0;
        // A sprite at X=0 hides itself and the rest of the line, but only after
        // a sprite elsewhere, or if the line before ran out of pixels.
        let mut can_mask = line != 0 && self.sprite_dot_overflow[(self.frame & 1) as usize];
        let mut masked = false;

        let mut idx = 0;
        for _ in 0..max_listed {
            let at = base.wrapping_add(idx * 8);
            let size = self.vram.read_word(at.wrapping_add(2));
            let rows = ((size >> 8 & 3) as i32 + 1) * (8 << double);
            let y = (self.vram.read_word(at) & (0x1FF << double | double as u16)) as i32 - (128 << double);

            if (y..y + rows).contains(&picture_row) {
                if on_line == max_on_line {
                    self.status |= STATUS_SOVR;
                    break;
                }
                on_line += 1;

                let attr = self.vram.read_word(at.wrapping_add(4));
                let x = (self.vram.read_word(at.wrapping_add(6)) & 0x1FF) as i32;
                if x != 0 { can_mask = true; } else if can_mask { masked = true; }

                // Hidden and off-screen pixels count towards the limit too.
                let columns = (size >> 10 & 3) as i32 + 1;
                let width = (columns * 8).min(max_dots - dots);
                dots += width;

                if !masked && width > 0 {
                    let row = picture_row - y;
                    let row = if attr & 0x1000 != 0 { rows - 1 - row } else { row } as u32;
                    let tag = (attr >> 13 & 3) << 4 | if attr & 0x8000 != 0 { HIGH } else { 0 };
                    let mut pixels = 0;
                    for px in 0..width {
                        if px % 8 == 0 {
                            // Tiles are stored column by column within a sprite.
                            let column = if attr & 0x0800 != 0 { columns - 1 - px / 8 } else { px / 8 };
                            let tile = attr
                                .wrapping_add((column * (rows >> (3 + double))) as u16)
                                .wrapping_add((row >> (3 + double)) as u16);
                            // The row is already flipped vertically.
                            pixels = self.tile_row(tile & 0x07FF | attr & 0x0800, row % (8 << double));
                        }
                        let colour = (pixels >> 28) as u16;
                        pixels <<= 4;
                        if colour == 0 { continue; }
                        let Some(out) = usize::try_from(x - 128 + px).ok()
                            .filter(|&at| at < layer.len()).map(|at| &mut buffer[at]) else { continue };
                        if *out != 0 { self.status |= STATUS_SCOL; } else { *out = tag | colour; }
                    }
                }
            }

            idx = size & 0x7F;
            if idx == 0 || idx >= max_listed { break; }
        }
        self.sprite_dot_overflow[(self.frame & 1) as usize] = dots >= max_dots;
        if on_line == 0 { return; }

        for (pixel, &sprite) in layer.iter_mut().zip(&buffer) {
            if sprite == 0 { continue; }
            let high = sprite & HIGH != 0;
            let prio = if high { PRIO_SPRITE_HI } else { PRIO_SPRITE_LO } as Pixel;
            if prio <= *pixel >> PIXEL_PRIO_SHIFT { continue; }

            let colour = sprite & 0x3F;
            let state = *pixel >> PIXEL_SHI_SHIFT & 3;
            let with_state = |pixel: Pixel, state: Pixel| {
                pixel & !(3 << PIXEL_SHI_SHIFT) | state << PIXEL_SHI_SHIFT
            };
            *pixel = match colour {
                // Shadow/highlight operators only change what is behind them:
                // one step brighter, or into shadow.
                0x3E if shi_active => with_state(*pixel, state + 1),
                0x3F if shi_active => with_state(*pixel, SHI_SHADOW as Pixel),
                _ => {
                    // Colour 14 of the other palettes is never shadowed.
                    let state = if high || colour & 0xF == 14 { SHI_NORMAL as Pixel } else { state };
                    with_state(prio << PIXEL_PRIO_SHIFT | colour, state)
                }
            };
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    pub fn screen_width(&self)  -> u32 { self.screen_w }
    pub fn screen_height(&self) -> u32 { self.screen_h }
    /// Rows in the framebuffer: twice the screen height in interlace mode 2,
    /// where pixels are half as high.
    pub fn picture_height(&self) -> u32 { self.screen_h << self.tall as u32 }
    pub fn has_half_height_pixels(&self) -> bool { self.tall }
    pub fn is_v_blank(&self)    -> bool { self.status & STATUS_V_BLANK != 0 }
    pub fn is_h_blank(&self)    -> bool { self.h_blank_status() != 0 }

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

    /// H32 with the display on, sprite table at 0xF000, and tiles 1-15 solid in
    /// the colour of their number. Colour n of palette 0 is red level n / 2.
    fn sprite_scene() -> Vdp {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140);
        vdp.write_ctrl(0x8578);
        vdp.write_ctrl(0x8402); // planes away from the tiles
        vdp.write_ctrl(0x8230);
        for c in 1..16 { write_solid_tile(&mut vdp, c, c as u8); }
        for c in 0..64 { vdp.cram.0[c] = (c as u16 % 16) & 0xE; }
        vdp.status = 0;
        vdp
    }

    /// Sprite `i` of a list that ends with it, on line 0. `size` is WWHH.
    fn put_sprite(vdp: &mut Vdp, i: u16, x: u16, size: u16, attr: u16) {
        if i > 0 {
            let before = 0xF000 + (i - 1) * 8 + 2;
            let word = vdp.vram.read_word(before);
            vdp.vram.write_word(before, word | i);
        }
        for (n, word) in [128, size << 8, attr, x].into_iter().enumerate() {
            vdp.vram.write_word(0xF000 + i * 8 + n as u16 * 2, word);
        }
    }

    fn red_at(vdp: &Vdp, x: usize) -> u8 { vdp.framebuffer[x * 4] }

    fn red(level: u16) -> u8 { Cram::to_rgba(level & 0xE)[0] }

    #[test]
    fn x0_sprite_masks_only_after_another_sprite() {
        let mut vdp = sprite_scene();
        put_sprite(&mut vdp, 0, 0, 0, 2);
        put_sprite(&mut vdp, 1, 128, 0, 4);
        put_sprite(&mut vdp, 2, 0, 0, 2);
        put_sprite(&mut vdp, 3, 136, 0, 6);
        vdp.render_scanline(0);
        assert_eq!(red_at(&vdp, 0), red(4), "an X=0 sprite that comes first masks nothing");
        assert_eq!(red_at(&vdp, 8), 0, "a later one does");
    }

    #[test]
    fn x0_sprite_masks_after_a_line_that_ran_out_of_pixels() {
        let mut vdp = sprite_scene();
        put_sprite(&mut vdp, 0, 0, 0, 2);
        put_sprite(&mut vdp, 1, 128, 0, 4);
        vdp.sprite_dot_overflow[0] = true;
        vdp.render_scanline(1);
        assert_eq!(red_at(&vdp, 256), 0);
        vdp.render_scanline(1);
        assert_eq!(red_at(&vdp, 256), red(4), "the line before was not full this time");
    }

    #[test]
    fn collision_needs_two_sprites() {
        let mut vdp = sprite_scene();
        write_nt_entry(&mut vdp, 0x4000, 32, 0, 0, 1);
        put_sprite(&mut vdp, 0, 128, 0, 4);
        vdp.render_scanline(0);
        assert_eq!(vdp.status & STATUS_SCOL, 0, "a plane is not a collision");
        put_sprite(&mut vdp, 1, 135, 0, 6);
        vdp.render_scanline(0);
        assert_eq!(vdp.status & STATUS_SCOL, STATUS_SCOL);
    }

    #[test]
    fn first_sprite_wins_even_against_high_priority() {
        let mut vdp = sprite_scene();
        put_sprite(&mut vdp, 0, 128, 0, 4);
        put_sprite(&mut vdp, 1, 128, 0, 0x8006);
        vdp.render_scanline(0);
        assert_eq!(red_at(&vdp, 0), red(4));
    }

    #[test]
    fn overflow_flag_is_set_by_the_17th_sprite() {
        let mut vdp = sprite_scene();
        for i in 0..16 { put_sprite(&mut vdp, i, 128 + i * 8, 0, 4); }
        vdp.render_scanline(0);
        assert_eq!((vdp.status & STATUS_SOVR, red_at(&vdp, 127)), (0, red(4)));
        put_sprite(&mut vdp, 16, 128 + 16 * 8, 0, 4);
        vdp.render_scanline(0);
        assert_eq!((vdp.status & STATUS_SOVR, red_at(&vdp, 128)), (STATUS_SOVR, 0));
    }

    #[test]
    fn hidden_sprite_pixels_count_towards_the_limit() {
        let mut vdp = sprite_scene();
        // Seven transparent 32-pixel sprites off screen leave 32 of 256 pixels.
        for i in 0..7 { put_sprite(&mut vdp, i, 1, 0b1100, 0x100); }
        put_sprite(&mut vdp, 7, 128, 0, 4);
        put_sprite(&mut vdp, 8, 136, 0, 4);
        put_sprite(&mut vdp, 9, 144, 0, 4);
        put_sprite(&mut vdp, 10, 152, 0, 4);
        put_sprite(&mut vdp, 11, 160, 0, 4);
        vdp.render_scanline(0);
        assert_eq!((red_at(&vdp, 31), red_at(&vdp, 32)), (red(4), 0));
        assert!(vdp.sprite_dot_overflow[0]);
    }

    #[test]
    fn shadow_and_highlight_rules() {
        let mut vdp = sprite_scene();
        vdp.write_ctrl(0x8C08);
        vdp.cram.0[0] = 0x0008; // backdrop
        let (normal, shadow) = (red(8), red(8) >> 1);
        let plane = vdp.regs.plane_b_base() as u16;
        write_nt_entry(&mut vdp, plane, 32, 1, 0, 0x8000 | 0x100); // transparent, high priority
        put_sprite(&mut vdp, 0, 128 + 4, 0, 0x6000 | 14); // highlight pixels 4-11
        put_sprite(&mut vdp, 1, 128 + 12, 0, 0x6000 | 15); // shadow pixels 12-19
        put_sprite(&mut vdp, 2, 128 + 24, 0, 14); // colour 14 is never shadowed
        put_sprite(&mut vdp, 3, 128 + 32, 0, 12);
        vdp.render_scanline(0);
        assert_eq!(red_at(&vdp, 0), shadow);
        assert_eq!(red_at(&vdp, 4), normal, "highlight lifts shadow by one step only");
        assert_eq!(red_at(&vdp, 8), normal.saturating_add(128), "a transparent high-priority tile ends the shadow");
        assert_eq!(red_at(&vdp, 12), shadow);
        assert_eq!(red_at(&vdp, 24), red(14));
        assert_eq!(red_at(&vdp, 32), red(12) >> 1);
        // Operators do not reach pixels in front of them.
        write_nt_entry(&mut vdp, plane, 32, 1, 0, 0x8000 | 8);
        vdp.render_scanline(0);
        assert_eq!((red_at(&vdp, 8), red_at(&vdp, 12)), (red(8), red(8)));
    }

    #[test]
    fn interlace_mode_2_shows_alternate_rows_of_tall_tiles() {
        let mut vdp = sprite_scene();
        vdp.write_ctrl(0x8C06);
        write_solid_tile(&mut vdp, 1, 0); // now the lower half of the empty tile 0
        // Tile 32 is now at 32 * 64: row n has colour n.
        for row in 0..16u16 {
            let word = row * 0x1111;
            vdp.vram.write_word(0x800 + row * 4, word);
            vdp.vram.write_word(0x802 + row * 4, word);
        }
        write_nt_entry(&mut vdp, 0x4000, 32, 0, 0, 32);
        put_sprite(&mut vdp, 0, 136, 0, 32 | 0x1000); // upside down
        vdp.vram.write_word(0xF000, 256);
        for frame in 0..2 {
            vdp.frame = frame;
            for line in 0..8 {
                vdp.render_scanline(line);
                let row = line as u16 * 2 + frame as u16;
                let at = line as usize * 256;
                assert_eq!(red_at(&vdp, at), red(row));
                assert_eq!(red_at(&vdp, at + 8), red(15 - row));
            }
        }
        // Whole frames show both fields at once, in either frame.
        vdp.scanline = 0;
        for _ in 0..2 {
            for _ in 0..262 { vdp.step_scanline(); }
            assert_eq!((vdp.picture_height(), vdp.framebuffer.len()), (448, 256 * 448 * 4));
            for row in 0..16 {
                assert_eq!(red_at(&vdp, row * 256), red(row as u16));
                assert_eq!(red_at(&vdp, row * 256 + 8), red(15 - row as u16));
            }
        }
    }

    #[test]
    fn lines_with_the_display_off_show_the_backdrop() {
        for mode in [0x8C00, 0x8C06] {
            let mut vdp = sprite_scene();
            vdp.cram.0[0x25] = 0x0E0;
            vdp.write_ctrl(0x8725);
            vdp.write_ctrl(mode);
            vdp.framebuffer.fill(0xAB);
            vdp.step_scanline();
            vdp.framebuffer.fill(0xAB);
            vdp.write_ctrl(0x8100);
            for _ in 1..10 { vdp.step_scanline(); }
            let bytes = 1024 * (vdp.picture_height() / 224) as usize;
            let green = Cram::to_rgba(0x0E0);
            assert!(vdp.framebuffer[bytes..bytes * 10].chunks(4).all(|p| p == green));
            assert!(vdp.framebuffer[..bytes].iter().chain(&vdp.framebuffer[bytes * 10..]).all(|&b| b == 0xAB));
        }
    }

    #[test]
    fn leaving_interlace_mode_2_keeps_the_picture() {
        let mut vdp = sprite_scene();
        let frame = |vdp: &mut Vdp| for _ in 0..262 { vdp.step_scanline(); };
        frame(&mut vdp);
        let before = vdp.framebuffer.clone();
        vdp.write_ctrl(0x8C06);
        assert_eq!(vdp.picture_height(), 224, "not before the next frame");
        vdp.set_tall(true);
        assert_eq!(vdp.picture_height(), 448);
        for (y, row) in vdp.framebuffer.chunks(256 * 4).enumerate() {
            assert!(*row == before[y / 2 * 1024..][..1024]);
        }
        vdp.set_tall(false);
        assert!(vdp.framebuffer == before);
        // Left halfway through a frame, the rest is drawn with doubled rows.
        for _ in 0..100 { vdp.step_scanline(); }
        vdp.write_ctrl(0x8C00);
        for _ in 100..262 { vdp.step_scanline(); }
        assert!(vdp.framebuffer[200 * 1024..].chunks(2048).zip(before[100 * 1024..].chunks(1024))
            .all(|(two, one)| two[..1024] == *one && two[1024..] == *one));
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
    fn interlace_mode1_draws_every_line_in_every_frame() {
        let mut vdp = Vdp::new();
        vdp.write_ctrl(0x8140);
        vdp.write_ctrl(0x8C02);
        vdp.framebuffer.fill(0xAB);
        for _ in 0..224 { vdp.step_scanline(); }
        assert!(vdp.framebuffer.iter().all(|&b| b != 0xAB));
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

    // ── DMA fills ─────────────────────────────────────────────────────────────

    /// Ask for a fill through the control port, as games do. `code` is CD5-CD0.
    /// The next data write starts it.
    fn ask_for_fill(vdp: &mut Vdp, code: u16, addr: u16, inc: u8, length: u16) {
        for (reg, value) in [(1, 0x54), (15, inc as u16), (19, length & 0xFF), (20, length >> 8), (23, 0x80)] {
            vdp.write_ctrl(0x8000 | reg << 8 | value);
        }
        vdp.write_ctrl((code & 3) << 14 | addr & 0x3FFF);
        vdp.write_ctrl((code >> 2) << 4 | addr >> 14);
    }

    fn fill_vram(addr: u16, inc: u8, length: u16, word: u16) -> (Vec<u8>, u16) {
        let mut vdp = Vdp::new();
        for i in 0..32 { vdp.vram.write_byte(i, 0x11); }
        ask_for_fill(&mut vdp, 0x21, addr, inc, length);
        vdp.write_data(word);
        assert_eq!(vdp.regs.dma_length(), 0);
        ((0..12).map(|i| vdp.vram.read_byte(i)).collect(), vdp.vram_addr)
    }

    #[test]
    fn fill_covers_a_range() {
        // Games ask for one byte less than the size.
        let (bytes, end) = fill_vram(0, 1, 7, 0xABAB);
        assert_eq!(bytes, [0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0x11, 0x11, 0x11, 0x11]);
        assert_eq!(end, 8);
    }

    #[test]
    fn fill_by_words_writes_the_other_half() {
        let (bytes, end) = fill_vram(0, 2, 3, 0xABCD);
        assert_eq!(bytes, [0xAB, 0xCD, 0x11, 0xAB, 0x11, 0xAB, 0x11, 0xAB, 0x11, 0x11, 0x11, 0x11]);
        assert_eq!(end, 8);
    }

    #[test]
    fn fill_length_zero_means_65536() {
        let mut vdp = Vdp::new();
        ask_for_fill(&mut vdp, 0x21, 0, 1, 0);
        vdp.write_data(0xFFFF);
        assert!((0..=0xFFFF).all(|i| vdp.vram.read_byte(i) == 0xFF));
    }

    /// The word that starts the fill is stored, then come copies of the one
    /// written three before it.
    #[test]
    fn fill_of_colours_and_scroll_uses_the_oldest_word() {
        for code in [0x23, 0x25] {
            let mut vdp = Vdp::new();
            vdp.write_ctrl(0x8F02);
            vdp.write_ctrl(0x4000);
            vdp.write_ctrl(0x0000);
            for word in [0x0222, 0x0444, 0x0666, 0x0888] { vdp.write_data(word); }
            let before = vdp.vram.0.clone();
            ask_for_fill(&mut vdp, code, 4, 2, 3);
            vdp.write_data(0x0AAA);
            let words = if code == 0x23 { &vdp.cram.0[..8] } else { &vdp.vsram.0[..8] };
            assert_eq!(words, [0, 0, 0x0AAA, 0x0444, 0x0444, 0x0444, 0, 0], "code {code:#X}");
            assert!(vdp.vram.0[..] == before[..], "VRAM must not change");
            assert_eq!(vdp.vram_addr, 12);
        }
    }

    #[test]
    fn fill_of_nothing_writes_nothing() {
        let mut vdp = Vdp::new();
        ask_for_fill(&mut vdp, 0x27, 0, 2, 8);
        vdp.write_data(0xFFFF);
        assert!(vdp.vram.0.iter().all(|&b| b == 0));
        assert!(vdp.cram.0.iter().chain(&vdp.vsram.0).all(|&w| w == 0));
        // The fill is over: this is an ordinary write.
        ask_for_fill(&mut vdp, 0x01, 0, 2, 8);
        vdp.write_data(0x1234);
        assert_eq!((vdp.vram.read_word(0), vdp.vram.read_word(2)), (0x1234, 0));
    }

    #[test]
    fn scroll_words_past_the_fortieth_do_not_exist() {
        let mut vdp = Vdp::new();
        ask_for_fill(&mut vdp, 0x05, 78, 2, 0);
        for word in 1..=26 { vdp.write_data(word); }
        assert_eq!((vdp.vsram.0[39], vdp.vsram.0[0], vdp.vsram.0[1]), (1, 26, 0));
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
