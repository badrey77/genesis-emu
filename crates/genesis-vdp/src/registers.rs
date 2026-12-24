//! VDP register file and control port state machine.

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Mode1: u8 {
        /// Enable H-interrupt
        const H_INT_EN    = 0x10;
        /// Blank leftmost 8 pixels (border)
        const COL0_BLANK  = 0x20;
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Mode2: u8 {
        /// PAL mode (V30 = 30 cells)
        const V30         = 0x08;
        /// Enable display
        const DISPLAY_EN  = 0x40;
        /// Enable V-blank interrupt
        const V_INT_EN    = 0x20;
        /// Enable DMA
        const DMA_EN      = 0x10;
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Mode4: u8 {
        /// H40 (320px) vs H32 (256px)
        const H40         = 0x01;
        /// Shadow/highlight mode
        const SHI         = 0x08;
        /// Interlace mode 1
        const INTERLACE1  = 0x02;
        /// Interlace mode 2 (double resolution)
        const INTERLACE2  = 0x06;
    }
}

/// H-scroll mode (register 11 bits [1:0])
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HScrollMode {
    #[default]
    FullScreen,
    Repeat8Lines,
    PerCell,
    PerLine,
}
/// V-scroll mode (register 11 bit 2)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VScrollMode {
    #[default]
    FullScreen,   // 0: one value for whole screen
    Per2Cell,     // 1: one per 2-cell (16px) column pair
}

/// Scroll plane size (register 16)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollSize {
    #[default]
    S32,   // 32 cells
    S64,   // 64 cells
    S128,  // 128 cells (V-scroll only)
}

impl ScrollSize {
    pub fn from_bits(b: u8) -> Self {
        match b & 3 {
            0 => ScrollSize::S32,
            1 => ScrollSize::S64,
            3 => ScrollSize::S128,
            _ => ScrollSize::S32, // invalid
        }
    }
    pub fn cells(self) -> u32 {
        match self { ScrollSize::S32 => 32, ScrollSize::S64 => 64, ScrollSize::S128 => 128 }
    }
}

/// The 32 VDP registers
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VdpRegisters {
    pub raw: [u8; 32],
}

impl Default for VdpRegisters {
    fn default() -> Self { VdpRegisters { raw: [0u8; 32] } }
}

impl VdpRegisters {
    pub fn write(&mut self, reg: usize, val: u8) {
        if reg < 32 { self.raw[reg] = val; }
    }

    pub fn mode1(&self)   -> Mode1   { Mode1::from_bits_truncate(self.raw[0]) }
    pub fn mode2(&self)   -> Mode2   { Mode2::from_bits_truncate(self.raw[1]) }
    pub fn mode4(&self)   -> Mode4   { Mode4::from_bits_truncate(self.raw[12]) }

    pub fn plane_a_base(&self) -> u32  { ((self.raw[2] & 0x38) as u32) << 10 }
    pub fn window_base(&self) -> u32 {
        if self.is_h40() {
            ((self.raw[3] & 0x3C) as u32) << 10
        } else {
            ((self.raw[3] & 0x3E) as u32) << 10
        }
    }    pub fn plane_b_base(&self) -> u32  { ((self.raw[4] & 0x07) as u32) << 13 }
    pub fn sprite_base(&self) -> u32 {
        if self.is_h40() {
            ((self.raw[5] & 0x7E) as u32) << 9
        } else {
            ((self.raw[5] & 0x7F) as u32) << 9
        }
    }    pub fn hscroll_base(&self) -> u32  { ((self.raw[13] & 0x3F) as u32) << 10 }

    pub fn bg_palette(&self) -> u8 { (self.raw[7] >> 4) & 3 }
    pub fn bg_colour(&self)  -> u8 { self.raw[7] & 0xF }

    pub fn h_int_counter(&self) -> u8 { self.raw[10] }
    pub fn auto_inc(&self)     -> u8  { self.raw[15] }

    pub fn plane_w(&self) -> ScrollSize { ScrollSize::from_bits(self.raw[16]) }
    pub fn plane_h(&self) -> ScrollSize { ScrollSize::from_bits(self.raw[16] >> 4) }

    pub fn hscroll_mode(&self) -> HScrollMode {
        match self.raw[11] & 3 {
            0 => HScrollMode::FullScreen,
            1 => HScrollMode::Repeat8Lines,
            2 => HScrollMode::PerCell,
            3 => HScrollMode::PerLine,
            _ => unreachable!(),
        }
    }

    pub fn vscroll_mode(&self) -> VScrollMode {
        if self.raw[11] & 4 != 0 { VScrollMode::Per2Cell } else { VScrollMode::FullScreen }
    }

    /// R17 window horizontal position.
    /// Returns (rigt, hp) where rigt=true means the window occupies the RIGHT side
    /// starting at pixel hp*16; rigt=false means it occupies the LEFT side up to hp*16.
    pub fn window_h_pos(&self) -> (bool, u32) {
        let rigt = self.raw[17] & 0x80 != 0;
        let hp   = (self.raw[17] & 0x1F) as u32;
        (rigt, hp)
    }

    /// R18 window vertical position.
    /// Returns (down, vp) where down=true means the window occupies the BOTTOM
    /// starting at line vp*8; down=false means it occupies the TOP up to vp*8.
    pub fn window_v_pos(&self) -> (bool, u32) {
        let down = self.raw[18] & 0x80 != 0;
        let vp   = (self.raw[18] & 0x1F) as u32;
        (down, vp)
    }

    /// Width of the window nametable in cells (64 for H40, 32 for H32).
    pub fn window_width_cells(&self) -> u32 { if self.is_h40() { 64 } else { 32 } }

    /// R12 bits [2:1]: 0=progressive, 1=interlace mode 1, 2=interlace mode 2
    pub fn interlace_mode(&self) -> u8 {
        match self.raw[12] & 0x06 {
            0x02 => 1,
            0x06 => 2,
            _    => 0,
        }
    }

    pub fn display_enabled(&self) -> bool { self.mode2().contains(Mode2::DISPLAY_EN) }
    pub fn is_h40(&self)          -> bool { self.mode4().contains(Mode4::H40) }
    pub fn is_v30(&self) -> bool {
        self.mode2().contains(Mode2::V30)
    }

    pub fn screen_height(&self) -> u32 {
        if self.is_v30() { 240 } else { 224 }
    }

    // Temporary compatibility alias.
    // render.rs still calls is_pal().
    pub fn total_lines(&self) -> u32 {
        262
    }

    pub fn is_pal(&self) -> bool {
        false
    }
    pub fn v_int_enabled(&self)   -> bool { self.mode2().contains(Mode2::V_INT_EN) }
    pub fn h_int_enabled(&self)   -> bool { self.mode1().contains(Mode1::H_INT_EN) }
    pub fn dma_enabled(&self)     -> bool { self.mode2().contains(Mode2::DMA_EN) }

    pub fn screen_width(&self)  -> u32 { if self.is_h40() { 320 } else { 256 } }
    pub fn dma_length(&self) -> u32 {
        (self.raw[19] as u32) | ((self.raw[20] as u32) << 8)
    }
    pub fn dma_mode(&self) -> u8 {
        let r23 = self.raw[23];

        if r23 & 0x80 == 0 {
            0 // 68K memory -> VDP memory
        } else if r23 & 0x40 == 0 {
            2 // VRAM fill
        } else {
            3 // VRAM copy
        }
    }

    pub fn dma_source(&self) -> u32 {
        // For 68K -> VDP DMA, R23 bit 6 is part of the source address.
        // Only bit 7 selects fill/copy mode.
        //
        // Source register stores address >> 1:
        // R21 = bits 1..8
        // R22 = bits 9..16
        // R23 bits 0..6 = bits 17..23
        let src_word_addr =
            (self.raw[21] as u32)
                | ((self.raw[22] as u32) << 8)
                | (((self.raw[23] & 0x7F) as u32) << 16);

        src_word_addr << 1
    }
}
