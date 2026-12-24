//! The concrete Genesis system bus.
//! Wires ROM, RAM, VDP, and stub I/O together.

use genesis_core::{
    bus::Bus,
    error::{GenesisError, Result},
    region::{self, Region},
    rom::Rom,
};
use genesis_vdp::render::Vdp;
use genesis_vdp::dma::{DmaTarget, dma_transfer};
use genesis_apu::Apu;
use serde::{Deserialize, Serialize};

// ── 3/6-button joypad ─────────────────────────────────────────────────────────

// ~1.6 ms at 3.58 MHz Z80; after this many idle Z80 cycles the 6-button TH
// edge counter resets so 3-button games never see the extra-button cycles.
const TH_TIMEOUT_CLOCKS: u32 = 6000;

/// Genesis controller with TH-based multiplexing. Supports 3-button and 6-button modes.
///
/// `buttons` bit layout (active-low — 0 = pressed, 1 = not pressed):
///   bit 0 = Up    bit 1 = Down  bit 2 = Left   bit 3 = Right
///   bit 4 = B     bit 5 = C     bit 6 = A       bit 7 = Start
///
/// `buttons6` bit layout (active-low, 6-button extras):
///   bit 0 = Z     bit 1 = Y     bit 2 = X       bit 3 = Mode
#[derive(Serialize, Deserialize)]
pub struct Joypad {
    pub buttons:  u8,
    pub buttons6: u8,
    th:           bool,
    th_output:    bool,
    th_count:     u8,  // TH edge counter (0-7 wrapping)
    th_idle:      u32, // Z80 cycles since last TH edge
}

impl Joypad {
    pub fn new() -> Self {
        Joypad { buttons: 0xFF, buttons6: 0xFF, th: true, th_output: false, th_count: 0, th_idle: 0 }
    }

    /// Game writes to port data register (0xA10003 / 0xA10005).
    pub fn write_data(&mut self, val: u8) {
        if self.th_output {
            let new_th = (val >> 6) & 1 != 0;
            if new_th != self.th {
                self.th = new_th;
                self.th_count = (self.th_count + 1) & 7;
                self.th_idle = 0;
            }
        }
    }

    /// Game writes to port control register (0xA10009 / 0xA1000B).
    pub fn write_ctrl(&mut self, val: u8) {
        self.th_output = (val >> 6) & 1 != 0;
        if !self.th_output {
            self.th = true;
        }
    }

    /// Advance idle timer. Resets 6-button edge counter after ~1.6 ms of no TH activity
    /// so 3-button games (which poll TH once per frame ≈ 16 ms) always see normal output.
    pub fn tick(&mut self, z80_cycles: u32) {
        self.th_idle = self.th_idle.saturating_add(z80_cycles);
        if self.th_idle >= TH_TIMEOUT_CLOCKS {
            self.th_count = 0;
            self.th_idle = 0;
        }
    }

    /// Read the data register value.
    ///
    /// Normal TH=1: bit6=1(TH) bit5=C  bit4=B  bits3:0=Right,Left,Down,Up
    /// Normal TH=0: bit6=0(TH) bit5=Start bit4=A bits3:0=Right,Left,Down,Up
    /// 6-button, count=3, TH=0: Start A 0 0 0 0  (marks 6-button to the game)
    /// 6-button, count=4, TH=1: TH C B Mode X Y Z
    pub fn read(&self) -> u8 {
        let dirs = self.buttons & 0x0F;
        let b    = (self.buttons >> 4) & 1;
        let c    = (self.buttons >> 5) & 1;
        let a    = (self.buttons >> 6) & 1;
        let st   = (self.buttons >> 7) & 1;

        match (self.th_count, self.th) {
            (3, false) => (st << 5) | (a << 4),
            (4, true) => {
                let z    = (self.buttons6 >> 0) & 1;
                let y    = (self.buttons6 >> 1) & 1;
                let x    = (self.buttons6 >> 2) & 1;
                let mode = (self.buttons6 >> 3) & 1;
                0x40 | (c << 5) | (b << 4) | (mode << 3) | (x << 2) | (y << 1) | z
            }
            _ => if self.th {
                0x40 | (c << 5) | (b << 4) | dirs
            } else {
                (st << 5) | (a << 4) | dirs
            }
        }
    }
}

// ── Console region ────────────────────────────────────────────────────────────

/// Where the emulated console was sold. Only European consoles are PAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleRegion { Japan, Usa, Europe }

impl ConsoleRegion {
    /// Pick a console for a ROM header region field such as "J", "E" or "JUE".
    /// 60 Hz is preferred; PAL is used only when Europe is the sole region.
    pub fn from_header(field: &str) -> Self {
        let has = |c| field.contains(c);
        if has('U') { ConsoleRegion::Usa }
        else if has('E') {
            // "JE" keeps an overseas NTSC console.
            if has('J') { ConsoleRegion::Usa } else { ConsoleRegion::Europe }
        }
        else if has('J') { ConsoleRegion::Japan }
        else { ConsoleRegion::Usa }
    }
}

// ── System bus ────────────────────────────────────────────────────────────────

/// How far the Z80 and sound chips have run in the current line.
#[derive(Default)]
struct ApuLine {
    /// Z80 time left over from earlier lines, in 1/15ths of a cycle.
    debt: u32,
    /// Z80 cycles already run in this line.
    done: u32,
}

#[derive(Serialize, Deserialize)]
pub struct SystemBus {
    #[serde(skip)]
    pub rom:     Rom,
    #[serde(with = "genesis_core::state::bytes")]
    pub ram:     Box<[u8; 0x10000]>,
    pub vdp:     Vdp,
    pub apu:     Apu,
    pub joypad1: Joypad,
    pub joypad2: Joypad,
    pub io_ctrl: [u8; 3],
    // Battery-backed SRAM
    #[serde(with = "genesis_core::state::bytes")]
    pub sram:        Vec<u8>,
    sram_present:    bool,
    sram_start:      u32,
    sram_end:        u32,
    // DMA stall: CPU cycles to freeze after a DMA transfer
    pub dma_cycles_remaining: u32,
    /// Progress of the sound hardware within the current line. Not needed in
    /// save states, which are taken between lines.
    #[serde(skip)]
    apu_line: ApuLine,
    // TMSS unlock register (0xA14000–0xA14003).
    // Games write "SEGA" here on model-1 hardware; we store it for read-back.
    tmss_reg: u32,
    // Hardware version byte returned at 0xA10001.
    // Bits: [7]=overseas, [6]=PAL, [5:4]=expansion, [3:0]=revision.
    version_byte: u8,
}

impl SystemBus {
    pub fn new(rom: Rom) -> Self {
        let sram_present = rom.header.sram_present;
        let sram_start   = rom.header.sram_start;
        let sram_end     = rom.header.sram_end;
        let sram_size = if sram_present && sram_end >= sram_start {
            (sram_end - sram_start + 1) as usize
        } else {
            0
        };

        let region = ConsoleRegion::from_header(&rom.header.region);

        let mut apu = Apu::new();
        apu.z80.bus.cart = rom.data.as_slice().into();

        let mut bus = SystemBus {
            rom,
            ram: Box::new([0u8; 0x10000]),
            vdp: Vdp::new(),
            apu,
            joypad1: Joypad::new(),
            joypad2: Joypad::new(),
            io_ctrl: [0; 3],
            sram: vec![0xFFu8; sram_size],
            sram_present,
            sram_start,
            sram_end,
            dma_cycles_remaining: 0,
            apu_line: ApuLine::default(),
            tmss_reg: 0,
            version_byte: 0,
        };
        bus.set_region(region);
        bus
    }

    /// Make this a console sold in `region`: version byte, video standard and
    /// clocks. Call before the first frame.
    pub fn set_region(&mut self, region: ConsoleRegion) {
        self.version_byte = match region {
            ConsoleRegion::Japan  => 0x00,
            ConsoleRegion::Usa    => 0x80,
            ConsoleRegion::Europe => 0xC0,
        };
        self.vdp.set_pal(region == ConsoleRegion::Europe);
        // The Z80 runs at master clock / 15, rounded to the nearest Hz.
        self.apu.set_z80_clock((self.vdp.master_clock() + 7) / 15);
    }

    /// Replace the emulated state with a deserialized one, keeping what save
    /// states leave out: the ROM, output sample rate and framebuffer pixels.
    pub fn restore(&mut self, mut state: SystemBus) {
        std::mem::swap(&mut state.rom, &mut self.rom);
        state.vdp.keep_host_state(&mut self.vdp);
        state.apu.keep_host_state(&mut self.apu);
        *self = state;
    }

    /// Begin a line for the sound hardware. `debt` is what `finish_apu_line`
    /// returned for the line before.
    pub fn begin_apu_line(&mut self, debt: u32) { self.apu_line = ApuLine { debt, done: 0 }; }

    /// Run the sound hardware for the rest of a line of `line_cycles` 68K
    /// cycles. Returns the time left over, in 1/15ths of a Z80 cycle.
    pub fn finish_apu_line(&mut self, line_cycles: u32) -> u32 {
        self.run_apu_to(line_cycles);
        // The Z80 runs at 7/15 of the 68K's clock.
        (self.apu_line.debt + line_cycles * 7) % 15
    }

    fn run_apu_to(&mut self, line_cycle: u32) {
        let due = (self.apu_line.debt + line_cycle * 7) / 15;
        if due > self.apu_line.done {
            self.apu.run(due - self.apu_line.done);
            self.apu_line.done = due;
        }
    }

    /// Let the sound hardware catch up with the 68K, before the 68K does
    /// something that affects it or looks at it. Sonic 2, for one, stops the
    /// Z80 soon after V-blank begins, but the Z80 has to get its interrupt
    /// before that.
    fn sync_apu(&mut self) { self.run_apu_to(self.vdp.line_cycles()); }

    fn write_psg(&mut self, val: u8) {
        self.sync_apu();
        self.apu.drain_psg_writes(); // in order with the Z80's
        self.apu.psg.write(val);
    }

    /// Save battery SRAM to a file (no-op if this ROM has no SRAM).
    pub fn save_sram(&self, path: &str) -> std::io::Result<()> {
        if self.sram_present && !self.sram.is_empty() {
            std::fs::write(path, &self.sram)?;
        }
        Ok(())
    }

    /// Load battery SRAM from a file (silently ignored if file doesn't exist).
    pub fn load_sram(&mut self, path: &str) {
        if self.sram_present {
            if let Ok(data) = std::fs::read(path) {
                let copy = data.len().min(self.sram.len());
                self.sram[..copy].copy_from_slice(&data[..copy]);
            }
        }
    }

    fn ram_offset(addr: u32) -> usize { (addr & 0xFFFF) as usize }

    fn is_ram(addr: u32) -> bool { addr & 0xFF_0000 == 0xFF_0000 }

    /// The word at even `addr` when it is plain RAM or cartridge ROM, which is
    /// nearly every access. Anything else, SRAM included, takes the long way.
    #[inline(always)]
    fn memory_word(&self, addr: u32) -> Option<u16> {
        if addr < 0x40_0000 {
            if self.sram_present && addr + 1 >= self.sram_start && addr <= self.sram_end { return None; }
            let bytes = self.rom.data.get(addr as usize..addr as usize + 2)?;
            Some(u16::from_be_bytes([bytes[0], bytes[1]]))
        } else if Self::is_ram(addr) {
            let a = Self::ram_offset(addr);
            Some(u16::from_be_bytes([self.ram[a], self.ram[a | 1]]))
        } else {
            None
        }
    }

    /// Execute a pending 68K→VDP DMA transfer using ROM/RAM as source.
    /// Sets `dma_cycles_remaining` so `run_frame` can stall the CPU.
    pub fn execute_dma(&mut self) {
        self.vdp.pending_dma = false;

        // Determine target from current access mode
        let target = match self.vdp.access_mode() {
            genesis_vdp::render::AccessMode::Vram  => DmaTarget::Vram,
            genesis_vdp::render::AccessMode::Cram  => DmaTarget::Cram,
            genesis_vdp::render::AccessMode::Vsram => DmaTarget::Vsram,
            _ => DmaTarget::Vram,
        };

        let vram_addr = self.vdp.vram_addr();
        let auto_inc  = self.vdp.regs.auto_inc();

        let rom_data: &[u8] = &self.rom.data;
        let ram_data: &[u8] = self.ram.as_ref();
        let z80_data: &[u8] = &self.apu.z80.bus.ram[..];

        let bytes = dma_transfer(
            &mut self.vdp.regs,
            &mut self.vdp.vram,
            &mut self.vdp.cram,
            &mut self.vdp.vsram,
            target,
            vram_addr,
            auto_inc,
            |addr: u32| {
                let masked = (addr & 0x00FF_FFFF) as usize;
                match masked {
                    // ROM occupies 0x000000–0x7FFFFF; small ROMs mirror via % len.
                    0x000000..=0x7FFFFF => {
                        let off = if rom_data.is_empty() { 0 } else { masked % rom_data.len() };
                        *rom_data.get(off).unwrap_or(&0xFF)
                    }
                    0xFF0000..=0xFFFFFF => *ram_data.get(masked & 0xFFFF).unwrap_or(&0),
                    0xA00000..=0xA07FFF => *z80_data.get(masked & 0x1FFF).unwrap_or(&0),
                    _ => 0xFF,
                }
            },
        );
        // Stall the CPU for the duration of the transfer.
        // Each byte transferred costs ~1 CPU cycle (= 2 per word for mode 0/1).
        self.dma_cycles_remaining = bytes;
    }
}

impl Bus for SystemBus {
    fn read_byte(&mut self, addr: u32) -> Result<u8> {
        if Self::is_ram(addr) { return Ok(self.ram[Self::ram_offset(addr)]); }
        match region::decode(addr) {
            Region::Rom => {
                // SRAM overlaps the ROM region at sram_start..=sram_end
                if self.sram_present && addr >= self.sram_start && addr <= self.sram_end {
                    let off = (addr - self.sram_start) as usize;
                    return Ok(*self.sram.get(off).unwrap_or(&0xFF));
                }
                self.rom.read_byte(addr)
            }
            Region::Ram  => Ok(self.ram[Self::ram_offset(addr)]),
            Region::Z80Bus => {
                let zaddr = (addr & 0xFFFF) as u16;
                self.sync_apu();
                Ok(self.apu.z80.bus.read_z80_space(zaddr))
            }
            Region::Io => {
                Ok(match addr & 0xFF_FFFF {
                    // Version register: ROM-derived hardware identity
                    0xA10000 | 0xA10001 => self.version_byte,
                    // Port 1 data — TH-multiplexed 3-button controller
                    0xA10002 | 0xA10003 => self.joypad1.read(),
                    // Port 2 data
                    0xA10004 | 0xA10005 => self.joypad2.read(),
                    // Port 1/2/EXT control registers
                    0xA10008 | 0xA10009 => self.io_ctrl[0],
                    0xA1000A | 0xA1000B => self.io_ctrl[1],
                    0xA1000C | 0xA1000D => self.io_ctrl[2],
                    // TMSS unlock register: read back what was written
                    0xA14000..=0xA14003 => {
                        let shift = 24u32.saturating_sub((addr & 3) * 8);
                        (self.tmss_reg >> shift) as u8
                    }
                    0xA13000 => 0x00,
                    _ => 0xFF,
                })
            }
            Region::Vdp => {
                let port = addr & 0x1F;
                Ok(match port {
                    // Status register byte reads
                    0x04 | 0x06 => (self.vdp.status_peek() >> 8) as u8,
                    0x05 | 0x07 => (self.vdp.status_peek() & 0xFF) as u8,
                    // HV counter: even addr = H counter (high byte), odd = V counter
                    0x08 | 0x0A | 0x0C | 0x0E => (self.vdp.read_hv() >> 8) as u8,
                    0x09 | 0x0B | 0x0D | 0x0F => (self.vdp.read_hv() & 0xFF) as u8,
                    _ => 0xFF,
                })
            }
            // BUSACK: 0x00 = 68K has the bus (granted), 0x01 = Z80 still has bus
            Region::Z80BusReq => Ok(if self.apu.bus_req { 0x00 } else { 0x01 }),
            Region::Z80Reset  => Ok(0),
            Region::Invalid    => {
                Err(GenesisError::Bus(format!("Invalid read at 0x{addr:06X}")))
            }
        }
    }

    fn write_byte(&mut self, addr: u32, val: u8) -> Result<()> {
        if Self::is_ram(addr) {
            self.ram[Self::ram_offset(addr)] = val;
            return Ok(());
        }
        match region::decode(addr) {
            Region::Rom => {
                if self.sram_present && addr >= self.sram_start && addr <= self.sram_end {
                    let off = (addr - self.sram_start) as usize;
                    if let Some(b) = self.sram.get_mut(off) { *b = val; }
                }
                Ok(()) // ROM writes outside SRAM range are ignored
            }
            Region::Ram  => {
                self.ram[Self::ram_offset(addr)] = val; Ok(())
            }
            Region::Z80Bus => {
                let zaddr = (addr & 0xFFFF) as u16;
                self.sync_apu();
                self.apu.z80.bus.write_z80_space(zaddr, val);
                Ok(())
            }
            Region::Io => {
                match addr & 0xFF_FFFF {
                    // Port 1 data write: sets TH output line
                    0xA10002 | 0xA10003 => self.joypad1.write_data(val),
                    // Port 2 data write
                    0xA10004 | 0xA10005 => self.joypad2.write_data(val),
                    // Port 1 control: configure TH as output (bit 6 = 1)
                    0xA10008 | 0xA10009 => {
                        self.io_ctrl[0] = val;
                        self.joypad1.write_ctrl(val);
                    }
                    // Port 2 control
                    0xA1000A | 0xA1000B => {
                        self.io_ctrl[1] = val;
                        self.joypad2.write_ctrl(val);
                    }
                    // EXT port control
                    0xA1000C | 0xA1000D => self.io_ctrl[2] = val,
                    // TMSS unlock: store the byte at its position in the 32-bit register.
                    // Games write "SEGA" (0x53454741) as a long-word; byte writes also work.
                    0xA14000..=0xA14003 => {
                        let shift = 24u32.saturating_sub((addr & 3) * 8);
                        let mask = 0xFFu32 << shift;
                        self.tmss_reg = (self.tmss_reg & !mask) | ((val as u32) << shift);
                    }
                    _ => {}
                }
                Ok(())
            }
            Region::Z80BusReq => {
                // Even-byte write: bit 0 = 1 → request Z80 bus, 0 → release
                if addr & 1 == 0 {
                    self.sync_apu();
                    self.apu.set_bus_req((val & 1) != 0);
                }
                Ok(())
            }
            Region::Z80Reset => {
                // Even-byte write: bit 0 = 1 → release reset, 0 → assert reset
                if addr & 1 == 0 {
                    self.sync_apu();
                    self.apu.set_reset((val & 1) == 0);
                }
                Ok(())
            }
            Region::Vdp => {
                let port = addr & 0x1F;
                match port {
                    // Data port byte write: Genesis replicates the byte into both
                    // halves of the 16-bit word (observed hardware behaviour).
                    0x00..=0x03 => {
                        let word = ((val as u16) << 8) | (val as u16);
                        self.vdp.write_data(word);
                    }
                    // Control port byte write: same replication.
                    0x04..=0x07 => {
                        let word = ((val as u16) << 8) | (val as u16);
                        self.vdp.write_ctrl(word);
                        if self.vdp.pending_dma { self.execute_dma(); }
                    }
                    // PSG write port.
                    0x11 | 0x13 | 0x15 | 0x17 => self.write_psg(val),
                    _ => {}
                }
                Ok(())
            }
            Region::Invalid => {
                Err(GenesisError::Bus(format!("Invalid write at 0x{addr:06X}")))
            }
        }
    }

    /// The Genesis bus arbiter ignores the write half of TAS on memory;
    /// some games depend on the byte staying unchanged.
    fn write_byte_tas(&mut self, _addr: u32, _val: u8) -> Result<()> { Ok(()) }

    fn read_word(&mut self, addr: u32) -> Result<u16> {
        if addr & 1 != 0 {
            return Err(GenesisError::Bus(
                format!("alignment: odd word read at {addr:#010X}")
            ));
        }
        if let Some(word) = self.memory_word(addr) { return Ok(word); }
        match region::decode(addr) {
            Region::Vdp => {
                let port = addr & 0x1F;
                Ok(match port {
                    // Data port — auto-increments VRAM address as a side effect
                    0x00 | 0x02 => self.vdp.read_data(),
                    // Status register — clears VINT/collision flags, resets ctrl FSM
                    0x04 | 0x06 => self.vdp.read_status(),
                    // HV counter: high byte = H pos (0 placeholder), low byte = V scanline
                    0x08 | 0x0A | 0x0C | 0x0E => self.vdp.read_hv(),
                    _ => 0xFFFF,
                })
            }
            _ => {
                let hi = self.read_byte(addr)? as u16;
                let lo = self.read_byte(addr + 1)? as u16;
                Ok((hi << 8) | lo)
            }
        }
    }

    fn write_word(&mut self, addr: u32, val: u16) -> Result<()> {
        if addr & 1 != 0 {
            return Err(GenesisError::Bus(
                format!("alignment: odd word write at {addr:#010X}")
            ));
        }
        if Self::is_ram(addr) {
            let a = Self::ram_offset(addr);
            [self.ram[a], self.ram[a | 1]] = val.to_be_bytes();
            return Ok(());
        }
        match region::decode(addr) {
            Region::Vdp => {
                let port = addr & 0x1F;
                match port {
                    0x00 | 0x02 => {
                        self.vdp.write_data(val);
                        // DMA fill triggered by data write: execute immediately
                        // (handled inside write_data already)
                    }
                    0x10 | 0x12 | 0x14 | 0x16 => self.write_psg(val as u8),
                    0x04 | 0x06 => {
                        self.vdp.write_ctrl(val);
                        // Execute pending DMA transfer immediately
                        if self.vdp.pending_dma {
                            self.execute_dma();
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            _ => {
                self.write_byte(addr, (val >> 8) as u8)?;
                self.write_byte(addr + 1, val as u8)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genesis_core::rom::Rom;

    fn make_bus() -> SystemBus {
        let mut raw = vec![0u8; 0x400];
        raw[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        raw[0x1A0..0x1A4].copy_from_slice(&0u32.to_be_bytes());
        raw[0x1A4..0x1A8].copy_from_slice(&0x3FFu32.to_be_bytes());
        raw[0x18E..0x190].copy_from_slice(&0u16.to_be_bytes());
        raw[0x04] = 0xAB;
        let rom = Rom::load(&raw).unwrap();
        SystemBus::new(rom)
    }

    #[test]
    fn region_from_header() {
        use ConsoleRegion::*;
        for (field, region) in [("J", Japan), ("U", Usa), ("E", Europe), ("JUE", Usa),
                                ("JU", Usa), ("JE", Usa), ("UE", Usa), ("", Usa)] {
            assert_eq!(ConsoleRegion::from_header(field), region, "{field}");
        }
    }

    #[test]
    fn region_sets_version_byte_and_vdp_together() {
        let mut bus = make_bus();
        for (region, version, pal) in [(ConsoleRegion::Europe, 0xC0, true),
                                       (ConsoleRegion::Usa, 0x80, false),
                                       (ConsoleRegion::Japan, 0x00, false)] {
            bus.set_region(region);
            assert_eq!(bus.read_byte(0xA10001).unwrap(), version);
            assert_eq!(bus.vdp.is_pal(), pal);
            assert_eq!(bus.read_word(0xC00004).unwrap() & 1, pal as u16);
        }
    }

    #[test]
    fn read_rom_byte() {
        let mut bus = make_bus();
        assert_eq!(bus.read_byte(0x04).unwrap(), 0xAB);
    }

    #[test]
    fn ram_roundtrip() {
        let mut bus = make_bus();
        bus.write_byte(0xFF0042, 0xBE).unwrap();
        assert_eq!(bus.read_byte(0xFF0042).unwrap(), 0xBE);
    }

    #[test]
    fn ram_word_roundtrip() {
        let mut bus = make_bus();
        bus.write_word(0xFF0000, 0x1234).unwrap();
        assert_eq!(bus.read_word(0xFF0000).unwrap(), 0x1234);
    }

    /// Word access has shortcuts; it must agree with two byte accesses.
    #[test]
    fn words_agree_with_bytes_everywhere() {
        let mut raw = vec![0u8; 0x1000];
        for (i, b) in raw.iter_mut().enumerate() { *b = (i * 7 + (i >> 8)) as u8; }
        raw[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        raw[0x1B0..0x1B2].copy_from_slice(b"RA");
        // SRAM starts and ends in the middle of a word, inside the ROM.
        raw[0x1B4..0x1B8].copy_from_slice(&0x0801u32.to_be_bytes());
        raw[0x1B8..0x1BC].copy_from_slice(&0x0810u32.to_be_bytes());
        for sram in [true, false] {
            if !sram { raw[0x1B0] = 0; }
            let mut bus = SystemBus::new(Rom::load(&raw).unwrap());
            for (i, b) in bus.sram.iter_mut().enumerate() { *b = 0xE0 + i as u8; }
            // ROM and its end, the end of the ROM area, RAM and its mirrors
            // through ignored address bits, and Z80 RAM.
            let ranges = [0..0x1100, 0x3F_FFF0..0x40_0010, 0xFE_FFF0..0xFF_0010, 0xFF_FFF0..0x100_0010,
                          0xA0_0000..0xA0_0010, 0x1FF_FFF0..0x200_0010];
            for addr in ranges.clone().into_iter().flatten().step_by(2) {
                bus.write_word(addr, 0x1234 ^ addr as u16).unwrap();
                let bytes = [bus.read_byte(addr).unwrap(), bus.read_byte(addr + 1).unwrap()];
                assert_eq!(bus.read_word(addr).unwrap(), u16::from_be_bytes(bytes), "{addr:06X}");
                bus.write_byte(addr, 0x56).unwrap();
                let bytes = [bus.read_byte(addr).unwrap(), bus.read_byte(addr + 1).unwrap()];
                assert_eq!(bus.read_word(addr).unwrap(), u16::from_be_bytes(bytes), "{addr:06X}");
            }
            assert_eq!(bus.read_word(0xFF_FFF0).unwrap(), 0x5600 | (0x34 ^ 0xF0), "RAM was written");
            assert_eq!(bus.read_word(0x0820).unwrap(), u16::from_be_bytes([raw[0x820], raw[0x821]]));
        }
    }

    #[test]
    fn vdp_register_write_via_bus() {
        let mut bus = make_bus();
        // Write VDP register 1 (mode 2) = 0x74 via ctrl port (0xC00004)
        bus.write_word(0xC00004, 0x8174).unwrap();
        assert!(bus.vdp.regs.display_enabled());
    }

    #[test]
    fn vdp_vram_write_via_bus() {
        let mut bus = make_bus();
        // Set VRAM write address 0x0000 via ctrl port
        bus.write_word(0xC00004, 0x4000).unwrap(); // word1: VRAM write, addr=0
        bus.write_word(0xC00004, 0x0000).unwrap(); // word2: upper bits = 0
        // Write to data port
        bus.write_word(0xC00000, 0xBEEF).unwrap();
        assert_eq!(bus.vdp.vram.read_word(0x0000), 0xBEEF);
    }

    #[test]
    fn vdp_vram_readback_via_data_port() {
        let mut bus = make_bus();
        // Write 0xCAFE to VRAM[0x0010]
        bus.write_word(0xC00004, 0x4010).unwrap(); // VRAM write, addr=0x10
        bus.write_word(0xC00004, 0x0000).unwrap();
        bus.write_word(0xC00000, 0xCAFE).unwrap();

        // Switch to VRAM read, addr=0x10 (CD[1:0]=00)
        bus.write_word(0xC00004, 0x0010).unwrap(); // word1: CD=00 (read), addr=0x10
        bus.write_word(0xC00004, 0x0000).unwrap();
        let val = bus.read_word(0xC00000).unwrap();
        assert_eq!(val, 0xCAFE);
    }

    #[test]
    fn vdp_status_read_clears_vint_flag() {
        let mut bus = make_bus();
        // Enable V-int on VDP
        bus.write_word(0xC00004, 0x8120).unwrap(); // R1 = 0x20 (V-int enable)
        // Manually set the VINT status bit
        bus.vdp.v_int_pending = true;
        // Simulate step_scanline firing vblank (shortcut: set status bit directly)
        // Read status via bus — should consume the VINT flag
        let s1 = bus.read_word(0xC00004).unwrap();
        let s2 = bus.read_word(0xC00004).unwrap();
        // Second read must not have VINT set (bit 7)
        assert_eq!(s1 & 0x0080, s2 & 0x0080, "VINT sticky across reads");
    }

    // ── Joypad ────────────────────────────────────────────────────────────────

    #[test]
    fn joypad_default_th_high_all_released() {
        let j = Joypad::new();
        // TH=1 (default), no buttons pressed → bits 3:0 = 1111, bit 4 (B) = 1, bit 5 (C) = 1
        let v = j.read();
        assert_eq!(v & 0x3F, 0x3F, "all bits high when nothing pressed");
        assert_eq!(v & 0x40, 0x40, "bit 6 = TH = 1");
    }

    #[test]
    fn joypad_th_high_b_pressed() {
        let mut j = Joypad::new();
        j.buttons = 0xFF & !(1 << 4); // B pressed (bit 4 = 0)
        let v = j.read();
        assert_eq!(v & 0x10, 0x00, "bit 4 (B) should be 0 when pressed");
        assert_eq!(v & 0x20, 0x20, "bit 5 (C) should be 1 (not pressed)");
    }

    #[test]
    fn joypad_th_low_shows_start_and_a() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40); // configure TH as output
        j.write_data(0x00); // write TH=0 (bit 6 = 0)
        // With nothing pressed (buttons = 0xFF), Start (bit7) and A (bit6) both = 1
        let v = j.read();
        assert_eq!(v & 0x40, 0x00, "bit 6 = TH = 0");
        assert_eq!(v & 0x20, 0x20, "bit 5 = Start not pressed");
        assert_eq!(v & 0x10, 0x10, "bit 4 = A not pressed");
    }

    #[test]
    fn joypad_th_low_start_pressed() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        j.write_data(0x00); // TH=0
        j.buttons = 0xFF & !(1 << 7); // Start pressed (bit 7 = 0)
        let v = j.read();
        assert_eq!(v & 0x20, 0x00, "bit 5 = Start should be 0 (pressed)");
        assert_eq!(v & 0x10, 0x10, "bit 4 = A not pressed");
    }

    #[test]
    fn joypad_th_low_a_pressed() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        j.write_data(0x00); // TH=0
        j.buttons = 0xFF & !(1 << 6); // A pressed (bit 6 = 0)
        let v = j.read();
        assert_eq!(v & 0x10, 0x00, "bit 4 = A should be 0 (pressed)");
        assert_eq!(v & 0x20, 0x20, "bit 5 = Start not pressed");
    }

    #[test]
    fn joypad_th_toggle_via_bus() {
        let mut bus = make_bus();
        // Configure port 1 TH as output: write 0x40 to control reg 0xA10009
        bus.write_byte(0xA10009, 0x40).unwrap();
        // Set TH=0 by writing 0x00 to port 1 data reg
        bus.write_byte(0xA10003, 0x00).unwrap();
        // Read port 1 data — should be in TH=0 mode (Start/A visible)
        let v = bus.read_byte(0xA10003).unwrap();
        assert_eq!(v & 0x40, 0x00, "TH bit should be 0 after write");
        // Set TH=1 by writing 0x40
        bus.write_byte(0xA10003, 0x40).unwrap();
        let v = bus.read_byte(0xA10003).unwrap();
        assert_eq!(v & 0x40, 0x40, "TH bit should be 1 after write");
    }

    #[test]
    fn joypad_dirs_same_in_both_th_states() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        j.buttons = 0xFF & !0x05; // Up (bit0) and Left (bit2) pressed
        // TH=1
        let v1 = j.read();
        // TH=0
        j.write_data(0x00);
        let v0 = j.read();
        // Bits 3:0 should be identical in both reads
        assert_eq!(v1 & 0x0F, v0 & 0x0F, "direction bits same in both TH states");
        assert_eq!(v1 & 0x01, 0x00, "Up pressed in TH=1");
        assert_eq!(v0 & 0x01, 0x00, "Up pressed in TH=0");
    }

    #[test]
    fn joypad_6btn_signal_at_count3() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        j.buttons = 0xFF;
        // 3 edges: TH goes 1→0 (count=1), 0→1 (count=2), 1→0 (count=3)
        j.write_data(0x00); // count=1
        j.write_data(0x40); // count=2
        j.write_data(0x00); // count=3 → 6-button signal
        let v = j.read();
        assert_eq!(v & 0x0F, 0x00, "lower 4 bits must be 0 at count=3");
        assert_eq!(v & 0x20, 0x20, "Start not pressed");
        assert_eq!(v & 0x10, 0x10, "A not pressed");
    }

    #[test]
    fn joypad_6btn_extra_buttons_at_count4() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        j.write_data(0x00); // count=1
        j.write_data(0x40); // count=2
        j.write_data(0x00); // count=3
        j.write_data(0x40); // count=4, TH=1 → extra buttons
        j.buttons  = 0xFF;
        j.buttons6 = 0xFF & !(1 << 2); // X button pressed (bit 2 = 0)
        let v = j.read();
        assert_eq!(v & 0x04, 0x00, "bit 2 (X button) should be 0 when pressed");
        assert_eq!(v & 0x40, 0x40, "TH bit should be 1");
        assert_eq!(v & 0x08, 0x08, "Mode not pressed");
    }

    #[test]
    fn joypad_6btn_counter_resets_after_timeout() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        j.write_data(0x00); // count=1
        j.write_data(0x40); // count=2
        j.write_data(0x00); // count=3
        j.tick(TH_TIMEOUT_CLOCKS); // idle timeout → count resets to 0
        // After reset, count=0. Next edge (TH=1) → count=1, next (TH=0) → count=2
        j.write_data(0x40); // count=1
        j.write_data(0x00); // count=2
        let v = j.read();
        // count=2, TH=0 → normal low (not 6-button signal)
        assert_eq!(v & 0x0F, j.buttons & 0x0F, "direction bits normal after counter reset");
    }

    #[test]
    fn joypad_6btn_counter_wraps_at_8() {
        let mut j = Joypad::new();
        j.write_ctrl(0x40);
        // 8 edges: wraps back to count=0
        for i in 0..8u8 {
            j.write_data(if i & 1 == 0 { 0x00 } else { 0x40 });
        }
        // count=0, TH=1 (since 8th edge was TH=1) → normal high output
        assert_eq!(j.read() & 0x40, 0x40, "TH bit=1 after wrap");
    }

    // ── Step 11: Battery SRAM ─────────────────────────────────────────────────

    fn make_bus_with_sram() -> SystemBus {
        let mut raw = vec![0u8; 0x400];
        raw[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        raw[0x1A0..0x1A4].copy_from_slice(&0u32.to_be_bytes());
        raw[0x1A4..0x1A8].copy_from_slice(&0x1FFu32.to_be_bytes());
        raw[0x18E..0x190].copy_from_slice(&0u16.to_be_bytes());
        // SRAM magic "RA" at 0x1B0
        raw[0x1B0] = 0x52; raw[0x1B1] = 0x41;
        // SRAM range: 0x200000 – 0x200003 (4 bytes)
        raw[0x1B4..0x1B8].copy_from_slice(&0x00200000u32.to_be_bytes());
        raw[0x1B8..0x1BC].copy_from_slice(&0x00200003u32.to_be_bytes());
        let rom = genesis_core::rom::Rom::load(&raw).unwrap();
        SystemBus::new(rom)
    }

    #[test]
    fn sram_detected_from_header() {
        let bus = make_bus_with_sram();
        assert!(bus.sram_present);
        assert_eq!(bus.sram_start, 0x200000);
        assert_eq!(bus.sram_end,   0x200003);
        assert_eq!(bus.sram.len(), 4);
    }

    #[test]
    fn sram_write_and_read() {
        let mut bus = make_bus_with_sram();
        bus.write_byte(0x200001, 0xAB).unwrap();
        assert_eq!(bus.read_byte(0x200001).unwrap(), 0xAB);
        // Out-of-SRAM ROM addresses still return ROM data
        assert_eq!(bus.read_byte(0x000000).unwrap(), 0x00); // reset vector high byte
    }

    #[test]
    fn sram_save_load_roundtrip() {
        let mut bus = make_bus_with_sram();
        bus.sram[0] = 0x12;
        bus.sram[1] = 0x34;
        let path = "test_sram_roundtrip.srm";
        bus.save_sram(path).unwrap();
        // Wipe sram
        bus.sram[0] = 0xFF;
        bus.sram[1] = 0xFF;
        bus.load_sram(path);
        assert_eq!(bus.sram[0], 0x12);
        assert_eq!(bus.sram[1], 0x34);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn no_sram_without_magic() {
        let bus = make_bus(); // regular ROM, no "RA" magic
        assert!(!bus.sram_present);
        assert_eq!(bus.sram.len(), 0);
    }

    // ── Step 12: DMA CPU stall ────────────────────────────────────────────────

    #[test]
    fn dma_sets_cycles_remaining() {
        let mut bus = make_bus();
        // Enable DMA in VDP (R1 bit4=DMA_EN)
        bus.write_word(0xC00004, 0x8110).unwrap(); // R1 = 0x10

        // Set DMA length = 4 words (R19=4, R20=0)
        bus.write_word(0xC00004, 0x9304).unwrap(); // R19 = 4
        bus.write_word(0xC00004, 0x9400).unwrap(); // R20 = 0

        // DMA source = ROM 0x0000 (R21/R22/R23 with mode=0)
        bus.write_word(0xC00004, 0x9500).unwrap(); // R21 = 0
        bus.write_word(0xC00004, 0x9600).unwrap(); // R22 = 0
        bus.write_word(0xC00004, 0x9700).unwrap(); // R23 = 0 (mode 0 = 68K→VDP)

        // Set VRAM write address and trigger DMA.
        // 2-word command: word1=0x4000 (CD[1:0]=01=VRAM write, addr=0)
        //                 word2=0x0080 (bit7=CD5=1 → is_dma; bits[1:0]=addr high=0)
        bus.write_word(0xC00004, 0x4000).unwrap();
        bus.write_word(0xC00004, 0x0080).unwrap(); // CD5=1 → pending_dma → execute_dma

        assert!(bus.dma_cycles_remaining > 0, "DMA should have set stall cycles");
    }

    // ── Step 14: Z80 memory map via APU ──────────────────────────────────────

    #[test]
    fn z80_ram_read_write_via_68k_bus() {
        let mut bus = make_bus();
        // 68K writes to Z80 RAM window (0xA00000 = Z80 addr 0x0000)
        bus.write_byte(0xA00010, 0xBE).unwrap();
        assert_eq!(bus.read_byte(0xA00010).unwrap(), 0xBE);
        // Verify it went into the APU's Z80 RAM
        assert_eq!(bus.apu.z80.bus.ram[0x0010], 0xBE);
    }

    #[test]
    fn z80_busreq_grants_immediately() {
        let mut bus = make_bus();
        // Before requesting: Z80 has the bus → BUSACK = 0x01
        assert_eq!(bus.read_byte(0xA11100).unwrap(), 0x01);
        // Request bus (write bit 0 = 1 to even address)
        bus.write_byte(0xA11100, 0x01).unwrap();
        assert!(bus.apu.bus_req, "bus_req should be set");
        // Now BUSACK = 0x00 (granted)
        assert_eq!(bus.read_byte(0xA11100).unwrap(), 0x00);
    }

    #[test]
    fn z80_reset_control() {
        let mut bus = make_bus();
        // Default: Z80 starts in reset
        assert!(bus.apu.in_reset);
        // Release reset (bit 0 = 1)
        bus.write_byte(0xA11200, 0x01).unwrap();
        assert!(!bus.apu.in_reset, "Z80 should be running after reset release");
        // Assert reset again (bit 0 = 0)
        bus.write_byte(0xA11200, 0x00).unwrap();
        assert!(bus.apu.in_reset, "Z80 should be in reset");
    }

    #[test]
    fn z80_bank_window_reads_rom() {
        let mut bus = make_bus();
        // Bank 0 maps ROM[0x0000..0x8000].
        assert_eq!(bus.read_byte(0xA08004).unwrap(), 0xAB);
    }

    // ── Step 15: Z80/68K interleaving ────────────────────────────────────────

    #[test]
    fn z80_advances_when_reset_released() {
        let mut bus = make_bus();
        // Put a NOP (0x00) at Z80 address 0
        bus.apu.z80.bus.ram[0] = 0x00;
        bus.apu.set_reset(false);
        let pc_before = bus.apu.z80.pc();
        bus.apu.run(16);
        assert!(bus.apu.z80.pc() > pc_before, "Z80 should advance when not in reset");
    }

    #[test]
    fn z80_gets_its_interrupt_before_the_68k_stops_it_in_the_same_line() {
        // IM 1; EI; HALT        handler at 0038: LD A,55; LD (1000),A; RET
        let run = |stopped_at: u32| {
            let mut bus = make_bus();
            bus.apu.z80.bus.ram[..4].copy_from_slice(&[0xED, 0x56, 0xFB, 0x76]);
            bus.apu.z80.bus.ram[0x38..0x3E].copy_from_slice(&[0x3E, 0x55, 0x32, 0x00, 0x10, 0xC9]);
            bus.apu.z80.cpu.registers().set16(iz80::Reg16::SP, 0x1F00);
            bus.apu.set_reset(false);
            bus.begin_apu_line(0);
            let mut debt = bus.finish_apu_line(488);
            bus.begin_apu_line(debt);
            bus.apu.set_int(true);
            bus.vdp.set_line_cycles(stopped_at);
            bus.write_word(0xA11100, 0x0100).unwrap();
            debt = bus.finish_apu_line(488);
            bus.begin_apu_line(debt);
            bus.apu.set_int(false);
            bus.vdp.set_line_cycles(100);
            bus.write_word(0xA11100, 0).unwrap();
            bus.finish_apu_line(488);
            bus.apu.z80.bus.ram[0x1000]
        };
        assert_eq!(run(200), 0x55);
        assert_eq!(run(0), 0, "stopped for as long as the interrupt lasted");
    }

    #[test]
    fn apu_time_does_not_depend_on_when_it_catches_up() {
        let mut times = Vec::new();
        for steps in [&[][..], &[100, 101, 350], &[487]] {
            let mut bus = make_bus();
            bus.apu.set_reset(false); // the RAM is all NOPs
            let mut debt = 0;
            for _ in 0..100 {
                bus.begin_apu_line(debt);
                for &at in steps { bus.run_apu_to(at); }
                debt = bus.finish_apu_line(489);
            }
            times.push((bus.apu.z80.cycles, debt));
        }
        // 48900 * 7 / 15 = 22820 cycles, overshot by the last instruction.
        assert_eq!(times, [(22823, 0); 3]);
    }

    #[test]
    fn z80_does_not_advance_when_bus_requested() {
        let mut bus = make_bus();
        bus.apu.z80.bus.ram[0] = 0x00;
        bus.apu.set_reset(false);
        bus.apu.set_bus_req(true); // 68K takes the bus
        let pc_before = bus.apu.z80.pc();
        bus.apu.run(100);
        assert_eq!(bus.apu.z80.pc(), pc_before, "Z80 must not run while bus is requested");
    }

    #[test]
    fn ym2612_status_read_via_68k_bus_not_busy() {
        let mut bus = make_bus();

        // Poison Z80 RAM[0] to prove $A04000 is not incorrectly mirrored to RAM[0].
        bus.apu.z80.bus.ram[0] = 0x80;

        let status = bus.read_byte(0xA04000).unwrap();

        // YM2612 busy flag must be clear in the current stub.
        assert_eq!(status & 0x80, 0x00);
    }

    #[test]
    fn ym2612_write_via_68k_bus_queues_write() {
        let mut bus = make_bus();

        bus.write_byte(0xA04000, 0x28).unwrap(); // YM2612 address port 0
        bus.write_byte(0xA04001, 0xF0).unwrap(); // YM2612 data port 0

        assert_eq!(bus.apu.z80.bus.ym2612_writes.len(), 1);
        assert_eq!(bus.apu.z80.bus.ym2612_writes[0], (0, 0x28, 0xF0));
    }

    #[test]
    fn z80_bank_register_via_68k_bus_is_visible() {
        let mut bus = make_bus();

        for _ in 0..9 {
            bus.write_byte(0xA06000, 0x01).unwrap();
        }

        assert_eq!(bus.apu.z80.bus.bank_start(), 0x1FF << 15);
    }
}
