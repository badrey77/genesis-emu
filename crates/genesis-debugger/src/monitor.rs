//! What the debugger does around every 68K instruction: breakpoints,
//! watchpoints, call tracking, recent PCs and the goal of the current command.

use std::borrow::Cow;
use std::fmt::Write;

use genesis_core::{bus::Bus, error::Result, region::{self, Region}};
use genesis_cpu::{cpu::Cpu, system_bus::SystemBus};
use genesis_machine::Monitor;
use genesis_vdp::Vdp;

use crate::{interrupt, parse::Condition};

// ── Reading memory without side effects ───────────────────────────────────────

fn peek_byte(bus: &SystemBus, addr: u32) -> Option<u8> {
    let addr = addr & 0xFF_FFFF;
    match region::decode(addr) {
        Region::Ram => Some(bus.ram[addr as usize & 0xFFFF]),
        Region::Rom => {
            let h = &bus.rom.header;
            if h.sram_present && (h.sram_start..=h.sram_end).contains(&addr) {
                return bus.sram.get((addr - h.sram_start) as usize).copied();
            }
            bus.rom.read_byte(addr).ok()
        }
        Region::Z80Bus if addr & 0xFFFF < 0x4000 => Some(bus.apu.z80.bus.ram[addr as usize & 0x1FFF]),
        _ => None,
    }
}

/// Big-endian value of up to 4 bytes, or `None` for hardware ports.
pub fn peek(bus: &SystemBus, addr: u32, size: u32) -> Option<u32> {
    (0..size).try_fold(0, |v, i| Some(v << 8 | peek_byte(bus, addr.wrapping_add(i))? as u32))
}

// ── 68K bus watchpoints ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Access { Read, Write }

#[derive(Debug, Clone)]
pub struct Watch {
    pub start: u32,
    /// Inclusive.
    pub end: u32,
    pub reads: bool,
    pub writes: bool,
    /// Break only when a write leaves this in the range, of at most 4 bytes.
    pub value: Option<u32>,
    /// Break only when a write alters memory.
    pub changed_only: bool,
}

impl Watch {
    fn overlaps(&self, addr: u32, size: u32) -> bool {
        addr <= self.end && addr + size > self.start
    }
}

struct Hit {
    /// Index of the watchpoint.
    watch: usize,
    access: Access,
    addr: u32,
    size: u32,
    value: u32,
    /// Memory before a write; `None` for hardware ports.
    old: Option<u32>,
}

/// A 68K-to-VDP DMA or VRAM copy as programmed when it was triggered.
struct Dma { copy: bool, source: u32, length: u32 }

#[derive(Default)]
struct BusLog {
    watches: Vec<Watch>,
    hits: Vec<Hit>,
    /// Where the next instruction word is fetched from. Reads there are not
    /// data reads. (A data read of exactly the word after the part fetched so
    /// far looks the same and is missed.)
    next_fetch: u32,
    vdp_written: bool,
    dma: Option<Dma>,
}

/// Forwards everything to the real bus and records watched accesses.
struct WatchBus<'a> { bus: &'a mut SystemBus, log: &'a mut BusLog }

impl WatchBus<'_> {
    fn after_read(&mut self, addr: u32, size: u32, value: u32) {
        let addr = addr & 0xFF_FFFF;
        if addr == self.log.next_fetch & 0xFF_FFFF {
            self.log.next_fetch = self.log.next_fetch.wrapping_add(size);
            return;
        }
        for (i, w) in self.log.watches.iter().enumerate() {
            if w.reads && w.overlaps(addr, size) {
                self.log.hits.push(Hit { watch: i, access: Access::Read, addr, size, value, old: None });
            }
        }
    }

    fn write(
        &mut self, addr: u32, size: u32, value: u32,
        forward: impl FnOnce(&mut SystemBus) -> Result<()>,
    ) -> Result<()> {
        let addr = addr & 0xFF_FFFF;
        if region::decode(addr) == Region::Vdp {
            self.log.vdp_written = true;
            let regs = &self.bus.vdp.regs;
            let copy = regs.dma_mode() == 3;
            self.log.dma = Some(Dma {
                copy,
                source: if copy { regs.raw[21] as u32 | (regs.raw[22] as u32) << 8 }
                        else { regs.dma_source() },
                length: match regs.dma_length() { 0 => 0x10000, n => n },
            });
        }
        if !self.log.watches.iter().any(|w| w.writes && w.overlaps(addr, size)) {
            return forward(self.bus);
        }

        let old = peek(self.bus, addr, size);
        forward(self.bus)?;
        // Bits that differ; ports cannot be compared and count as changed.
        let changed = match (old, peek(self.bus, addr, size)) {
            (Some(old), Some(new)) => old ^ new,
            _ => u32::MAX,
        };
        for (i, w) in self.log.watches.iter().enumerate() {
            if !w.writes || !w.overlaps(addr, size) { continue; }
            let changed_here = (0..size).any(|i| {
                (w.start..=w.end).contains(&(addr + i)) && changed >> (8 * (size - 1 - i)) & 0xFF != 0
            });
            if w.changed_only && !changed_here { continue; }
            if let Some(wanted) = w.value {
                let len = w.end - w.start + 1;
                // Ports cannot be read back, so there the write must cover the range.
                let now = peek(self.bus, w.start, len).or_else(|| {
                    let below = (addr + size).checked_sub(w.end + 1)?;
                    if addr > w.start { return None; }
                    Some((value as u64 >> (8 * below) & ((1u64 << (8 * len)) - 1)) as u32)
                });
                if now != Some(wanted) { continue; }
            }
            self.log.hits.push(Hit { watch: i, access: Access::Write, addr, size, value, old });
        }
        Ok(())
    }
}

impl Bus for WatchBus<'_> {
    fn read_byte(&mut self, addr: u32) -> Result<u8> {
        let v = self.bus.read_byte(addr)?;
        self.after_read(addr, 1, v as u32);
        Ok(v)
    }
    fn read_word(&mut self, addr: u32) -> Result<u16> {
        let v = self.bus.read_word(addr)?;
        self.after_read(addr, 2, v as u32);
        Ok(v)
    }
    fn read_long(&mut self, addr: u32) -> Result<u32> {
        let v = self.bus.read_long(addr)?;
        self.after_read(addr, 4, v);
        Ok(v)
    }
    fn write_byte(&mut self, addr: u32, val: u8) -> Result<()> {
        self.write(addr, 1, val as u32, |b| b.write_byte(addr, val))
    }
    fn write_word(&mut self, addr: u32, val: u16) -> Result<()> {
        self.write(addr, 2, val as u32, |b| b.write_word(addr, val))
    }
    fn write_long(&mut self, addr: u32, val: u32) -> Result<()> {
        self.write(addr, 4, val, |b| b.write_long(addr, val))
    }
    /// The Genesis drops this write, so it is not reported.
    fn write_byte_tas(&mut self, addr: u32, val: u8) -> Result<()> {
        self.bus.write_byte_tas(addr, val)
    }
}

// ── VDP memory watchpoints ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VdpMemory { Vram, Cram, Vsram }

impl VdpMemory {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s { "vram" => Self::Vram, "cram" => Self::Cram, "vsram" => Self::Vsram, _ => return None })
    }
    pub fn name(self) -> &'static str {
        match self { Self::Vram => "VRAM", Self::Cram => "CRAM", Self::Vsram => "VSRAM" }
    }
    pub fn size(self) -> u32 {
        match self { Self::Vram => 0x10000, Self::Cram => 128, Self::Vsram => 80 }
    }
    /// All of it, big-endian.
    pub fn bytes(self, vdp: &Vdp) -> Cow<'_, [u8]> {
        let words = |w: &[u16]| Cow::Owned(w.iter().flat_map(|w| w.to_be_bytes()).collect());
        match self {
            Self::Vram => Cow::Borrowed(&vdp.vram.0[..]),
            Self::Cram => words(&vdp.cram.0),
            Self::Vsram => words(&vdp.vsram.0),
        }
    }
}

pub struct VdpWatch {
    pub memory: VdpMemory,
    pub start: u32,
    /// Inclusive.
    pub end: u32,
    /// Contents when last looked at.
    seen: Vec<u8>,
}

impl VdpWatch {
    pub fn new(memory: VdpMemory, start: u32, end: u32, vdp: &Vdp) -> Self {
        let mut w = VdpWatch { memory, start, end, seen: Vec::new() };
        w.resync(vdp);
        w
    }

    pub fn resync(&mut self, vdp: &Vdp) {
        self.seen = self.memory.bytes(vdp)[self.start as usize..=self.end as usize].to_vec();
    }

    /// Describe what changed since the last look, if anything.
    fn check(&mut self, vdp: &Vdp) -> Option<String> {
        let bytes = self.memory.bytes(vdp);
        let now = &bytes[self.start as usize..=self.end as usize];
        if *now == self.seen[..] { return None; }
        let differs = |i: &usize| now[*i] != self.seen[*i];
        let changed = (0..now.len()).filter(differs).count();
        let first = (0..now.len()).find(differs).unwrap();
        // Show whole words.
        let from = first.saturating_sub((self.start as usize + first) & 1);
        let to = (from + 8).min(now.len());
        let show = |b: &[u8]| b.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ");
        let text = format!("{} ${:04X}: {changed} byte(s) changed, was {} now {}",
            self.memory.name(), self.start as usize + from,
            show(&self.seen[from..to]), show(&now[from..to]));
        self.seen = now.to_vec();
        Some(text)
    }
}

// ── Calls and recent PCs ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CallKind { Subroutine, Interrupt(u8), Exception(u32) }

/// A return address the CPU pushed and has not yet popped.
#[derive(Debug, Clone)]
pub struct Call {
    id: u64,
    pub kind: CallKind,
    /// Calling instruction, or the one the interrupt came before.
    pub from: u32,
    pub target: u32,
    pub ret: u32,
    /// Stack pointer just after the push.
    slot: u32,
    supervisor: bool,
}

impl Call {
    pub fn id(&self) -> u64 { self.id }

    /// Whether the return address is still on the stack as pushed.
    pub fn intact(&self, bus: &SystemBus) -> bool {
        // Exception frames start with SR.
        let at = if self.kind == CallKind::Subroutine { self.slot } else { self.slot.wrapping_add(2) };
        peek(bus, at, 4) == Some(self.ret)
    }
}

const MAX_CALLS: usize = 4096;

#[derive(Clone, Default)]
pub struct Calls { pub list: Vec<Call>, next_id: u64 }

impl Calls {
    fn push(&mut self, mut call: Call) {
        if self.list.len() == MAX_CALLS { self.list.remove(0); }
        self.next_id += 1;
        call.id = self.next_id;
        self.list.push(call);
    }

    /// Follow the stack after one instruction at `from`. `ssp` and `sp` are
    /// from before it.
    fn track(&mut self, cpu: &Cpu, bus: &SystemBus, from: u32, ssp: u32, sp: u32, interrupted: bool) {
        let r = &cpu.regs;
        let (now, supervisor) = (r.read_an(7), r.is_supervisor());
        while self.list.last().is_some_and(|c| {
            if c.supervisor == supervisor { now > c.slot } else { c.supervisor }
        }) { self.list.pop(); }

        let is_call = matches!(cpu.current_ir, 0x4E80..=0x4EBF | 0x6100..=0x61FF);
        let (kind, ret_at) = if interrupted {
            (CallKind::Interrupt(r.sr.interrupt_mask()), now.wrapping_add(2))
        } else if is_call && now == sp.wrapping_sub(4) {
            (CallKind::Subroutine, now)
        } else if supervisor && matches!(ssp.wrapping_sub(now), 6 | 14) {
            // Only exceptions push this much and land on a vector's address.
            let Some(v) = (2..48).find(|v| peek(bus, v * 4, 4) == Some(r.pc)) else { return };
            (CallKind::Exception(v), now.wrapping_add(2))
        } else {
            return;
        };
        let ret = peek(bus, ret_at, 4).unwrap_or(0);
        self.push(Call { id: 0, kind, from, target: r.pc, ret, slot: now, supervisor });
    }

    fn top_id(&self) -> u64 { self.list.last().map_or(0, |c| c.id) }
}

const TRAIL: usize = 4096;

/// Ring of the addresses of the last executed instructions.
#[derive(Default)]
pub struct Trail { ring: Vec<u32>, next: usize }

impl Trail {
    fn push(&mut self, pc: u32) {
        if self.ring.len() < TRAIL { self.ring.push(pc) } else { self.ring[self.next] = pc }
        self.next = (self.next + 1) % TRAIL;
    }

    /// The last `n`, oldest first.
    pub fn last(&self, n: usize) -> Vec<u32> {
        let len = self.ring.len();
        let start = if len < TRAIL { 0 } else { self.next };
        (len.saturating_sub(n)..len).map(|i| self.ring[(start + i) % len]).collect()
    }

    pub fn clear(&mut self) { *self = Trail::default(); }
}

// ── The monitor ───────────────────────────────────────────────────────────────

pub struct Breakpoint { pub addr: u32, pub condition: Option<Condition> }

/// When the current command is finished.
#[derive(Debug, Clone, Default)]
pub enum Goal {
    /// Only breakpoints and watchpoints stop.
    #[default]
    None,
    /// Total instruction count reached.
    Count(u64),
    Address(u32),
    VBlank { was: bool },
    /// The instruction at `pc` has executed and, for a call, returned to `ret`.
    /// Interrupts taken before it run to completion first.
    Next { pc: u32, sp: u32, supervisor: bool, ret: Option<u32>, begun: bool, in_handler: bool },
    /// The call with this id has been popped off the stack.
    Out(u64),
}

#[derive(Default)]
pub struct Tracker {
    pub breakpoints: Vec<Breakpoint>,
    pub vdp_watches: Vec<VdpWatch>,
    pub calls: Calls,
    pub trail: Trail,
    /// Instructions executed since reset, counting interrupt entries and each
    /// idle step of a stopped CPU.
    pub count: u64,
    log: BusLog,
    goal: Goal,
    /// Replaying the past: ignore breakpoints and watchpoints.
    quiet: bool,
    /// The instruction a run starts on must not trigger its own breakpoint.
    first: bool,
    interrupting: bool,
    done: bool,
    /// Why the run stopped, other than reaching its goal.
    stops: Vec<String>,
}

impl Tracker {
    pub fn watches(&mut self) -> &mut Vec<Watch> { &mut self.log.watches }

    pub fn start(&mut self, goal: Goal, quiet: bool) {
        self.goal = goal;
        self.quiet = quiet;
        self.first = true;
        self.done = false;
        self.stops.clear();
    }

    pub fn take_stops(&mut self) -> Vec<String> { std::mem::take(&mut self.stops) }

    fn check_goal(&mut self, cpu: &Cpu) {
        let (pc, sp, supervisor) = (cpu.regs.pc, cpu.regs.read_an(7), cpu.regs.is_supervisor());
        self.done |= match &mut self.goal {
            Goal::Count(n) => self.count >= *n,
            Goal::Out(id) => self.calls.top_id() < *id,
            Goal::Next { pc: start, sp: start_sp, supervisor: s, ret, begun, in_handler } => {
                let same_stack = supervisor == *s;
                if !*begun {
                    if self.interrupting {
                        *in_handler = true;
                    } else if *in_handler {
                        *in_handler = !(pc == *start && same_stack && sp == *start_sp);
                    } else {
                        *begun = true;
                    }
                }
                *begun && ret.map_or(true, |ret| pc == ret && same_stack && sp >= *start_sp)
            }
            _ => false,
        };
    }

    fn report_watches(&mut self, bus: &SystemBus, pc: u32) {
        let cause = if self.interrupting { "interrupt entry before" } else { "by" };
        for h in std::mem::take(&mut self.log.hits) {
            let digits = h.size as usize * 2;
            let what = match h.access {
                Access::Read => format!("read ${:0digits$X} from ${:06X}", h.value, h.addr),
                Access::Write => format!("wrote ${:0digits$X} to ${:06X}, was {}", h.value, h.addr,
                    h.old.map_or("unknown (port)".into(), |v| format!("${v:0digits$X}"))),
            };
            self.stops.push(format!("watchpoint {}: {what}, {cause} ${pc:06X}", h.watch + 1));
        }
        if !std::mem::take(&mut self.log.vdp_written) { return; }
        let dma = self.log.dma.take().filter(|_| bus.dma_cycles_remaining > 0);
        for (i, w) in self.vdp_watches.iter_mut().enumerate() {
            let Some(change) = w.check(&bus.vdp) else { continue };
            let mut s = format!("VDP watchpoint {}: {change}, {cause} ${pc:06X}", i + 1);
            if let Some(Dma { copy, source, length }) = dma {
                let _ = if copy { write!(s, " (VRAM copy of ${length:X} bytes from ${source:04X})") }
                    else { write!(s, " (DMA of ${length:X} words from ${source:06X})") };
            }
            self.stops.push(s);
        }
    }

    fn stopping(&self) -> bool { self.done || !self.stops.is_empty() }
}

impl Monitor for Tracker {
    fn pause_before(&mut self, cpu: &Cpu, bus: &SystemBus) -> bool {
        if interrupt::requested() {
            self.stops.push("interrupted".into());
            return true;
        }
        self.interrupting = cpu.pending_irq
            .is_some_and(|level| level == 7 || level > cpu.regs.sr.interrupt_mask());
        let pc = cpu.regs.pc;
        if let Goal::VBlank { was } = &mut self.goal {
            let now = bus.vdp.is_v_blank();
            self.done |= now && !*was;
            *was = now;
        }
        // Before an interrupt, or while stopped, the instruction at PC is not
        // the next thing to run. It is looked at when its turn really comes.
        if !self.interrupting && !cpu.halted && !self.first {
            self.done |= matches!(self.goal, Goal::Address(a) if a == pc);
            let resuming = matches!(self.goal, Goal::Next { pc: p, begun: false, .. } if p == pc);
            if !self.quiet && !resuming {
                for (i, b) in self.breakpoints.iter().enumerate() {
                    if b.addr == pc && b.condition.as_ref().map_or(true, |c| c.holds(cpu, bus)) {
                        self.stops.push(format!("breakpoint {} at ${pc:06X}", i + 1));
                    }
                }
            }
        }
        self.stopping()
    }

    fn step(&mut self, cpu: &mut Cpu, bus: &mut SystemBus) -> Result<u32> {
        let (pc, ssp, sp) = (cpu.regs.pc, cpu.regs.ssp, cpu.regs.read_an(7));
        let idle = cpu.halted && !self.interrupting;
        let watching = !self.quiet && !(self.log.watches.is_empty() && self.vdp_watches.is_empty());
        let result = if watching {
            self.log.next_fetch = if self.interrupting { u32::MAX } else { pc };
            cpu.step(&mut WatchBus { bus, log: &mut self.log })
        } else {
            cpu.step(bus)
        };
        self.count += 1;
        self.first = false;
        if !idle {
            if !self.interrupting { self.trail.push(pc); }
            self.calls.track(cpu, bus, pc, ssp, sp, self.interrupting);
        }
        if watching { self.report_watches(bus, pc); }
        if let Err(e) = &result { self.stops.push(format!("CPU error at ${pc:06X}: {e}")); }
        self.check_goal(cpu);
        result
    }

    fn pause_after(&mut self, _: &Cpu, _: &SystemBus) -> bool { self.stopping() }
}
