//! A debugging session: the machine, its history and the command language.

use std::collections::VecDeque;
use std::fmt::Write;

use genesis_audio::NullOut;
use genesis_core::bus::Bus;
use genesis_machine::{rewind::RewindBuffer, Emulator, RunEnd};

use crate::{
    interrupt,
    monitor::{Breakpoint, Calls, Goal, Tracker, VdpMemory, VdpWatch, Watch},
    parse::{self, Condition},
    view,
};

macro_rules! line { ($out:expr, $($arg:tt)*) => { let _ = writeln!($out, $($arg)*); } }

/// Memory for the state at the start of every past frame.
const HISTORY_BYTES: usize = 256 << 20;
const MAX_SOURCE_DEPTH: usize = 8;

/// What belongs to one snapshot but is not part of the machine.
struct Past { frame: u64, count: u64, pads: [u8; 2], calls: Calls }

/// Whether to read another command.
#[derive(Debug, PartialEq)]
pub enum Flow { Continue, Quit }

pub struct Debugger {
    pub emu: Emulator,
    rom: Vec<u8>,
    region: Option<String>,
    pub tracker: Tracker,
    /// Completed frames since reset.
    pub frame: u64,
    snapshots: RewindBuffer,
    /// Oldest first, in step with `snapshots`.
    past: VecDeque<Past>,
    /// Frames one command may run; 0 means no limit.
    pub frame_limit: u64,
    /// Output of the current command.
    pub out: String,
    /// Show palettes with terminal colours.
    pub colour: bool,
    /// Takes the output of each finished command of a sourced file; without
    /// it, `out` collects everything.
    pub sink: Option<fn(&str)>,
    source_depth: usize,
}

type Done = Result<(), String>;

impl Debugger {
    pub fn new(rom: &[u8], region: Option<String>) -> Result<Self, String> {
        Ok(Debugger {
            emu: boot(rom, region.as_deref())?,
            rom: rom.to_vec(),
            region,
            tracker: Tracker::default(),
            frame: 0,
            snapshots: RewindBuffer::new(HISTORY_BYTES),
            past: VecDeque::new(),
            frame_limit: 0,
            out: String::new(),
            colour: false,
            sink: None,
            source_depth: 0,
        })
    }

    fn pc(&self) -> u32 { self.emu.cpu.regs.pc & 0xFF_FFFF }

    // ── Running ──────────────────────────────────────────────────────────────

    /// Run until the goal, a breakpoint, watchpoint, error, Ctrl+C, or `frames`
    /// frame ends. Returns why it stopped, or nothing if it met the goal.
    fn drive(&mut self, goal: Goal, frames: Option<u64>, quiet: bool) -> Vec<String> {
        self.tracker.start(goal, quiet);
        interrupt::set_running(true);
        let mut run = 0;
        let reasons = loop {
            if frames == Some(run) { break Vec::new(); }
            if frames.is_none() && self.frame_limit > 0 && run >= self.frame_limit {
                break vec![format!("frame limit of {} reached (see `limit`)", self.frame_limit)];
            }
            if self.emu.between_frames() { self.remember(); }
            match self.emu.run_until(&mut self.tracker) {
                RunEnd::Paused => break self.tracker.take_stops(),
                RunEnd::Frame { .. } => { run += 1; self.frame += 1; }
            }
        };
        interrupt::set_running(false);
        reasons
    }

    fn remember(&mut self) {
        self.snapshots.push(self.emu.save_state());
        self.past.push_back(Past {
            frame: self.frame,
            count: self.tracker.count,
            pads: [self.emu.p1.buttons, self.emu.p2.buttons],
            calls: self.tracker.calls.clone(),
        });
        while self.past.len() > self.snapshots.len() { self.past.pop_front(); }
    }

    /// Return to the newest snapshot that `wanted` accepts, dropping it and all
    /// later ones; the next run records it again.
    fn go_back(&mut self, wanted: impl Fn(&Past) -> bool) -> Result<Past, String> {
        if !self.past.iter().any(&wanted) {
            return Err(match self.past.front() {
                Some(p) => format!("history starts at frame {}, instruction {}", p.frame, p.count),
                None => "no history yet".into(),
            });
        }
        loop {
            let (state, past) = (self.snapshots.pop().unwrap(), self.past.pop_back().unwrap());
            if !wanted(&past) { continue; }
            self.emu.load_state(&state)?;
            self.frame = past.frame;
            self.tracker.count = past.count;
            self.tracker.calls = past.calls.clone();
            self.tracker.trail.clear();
            self.resync();
            return Ok(past);
        }
    }

    fn resync(&mut self) {
        for w in &mut self.tracker.vdp_watches { w.resync(&self.emu.bus.vdp); }
    }

    fn reverse_frames(&mut self, n: u64) -> Done {
        if n == 0 && self.emu.between_frames() { return Ok(()); }
        let target = self.frame.checked_sub(n)
            .ok_or_else(|| format!("only {} frame(s) have run", self.frame))?;
        self.go_back(|p| p.frame == target).map(|_| ())
    }

    fn reverse_steps(&mut self, n: u64) -> Done {
        if n == 0 { return Ok(()); }
        let target = self.tracker.count.checked_sub(n)
            .ok_or_else(|| format!("only {} instruction(s) have run", self.tracker.count))?;
        let past = self.go_back(|p| p.count <= target)?;
        if self.tracker.count == target { return Ok(()); }
        // Replay with the input of that time.
        let pads = [self.emu.p1.buttons, self.emu.p2.buttons];
        [self.emu.p1.buttons, self.emu.p2.buttons] = past.pads;
        let reasons = self.drive(Goal::Count(target), None, true);
        [self.emu.p1.buttons, self.emu.p2.buttons] = pads;
        self.resync();
        if reasons.is_empty() { Ok(()) } else { Err(format!("replay ended early: {}", reasons.join("; "))) }
    }

    fn next_goal(&self) -> Goal {
        let r = &self.emu.cpu.regs;
        let i = view::instruction(&self.emu.bus, r.pc);
        let op = i.bytes.get(..2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
        let call = matches!(op, 0x4E80..=0x4EBF | 0x6100..=0x61FF | 0x4E40..=0x4E4F);
        Goal::Next {
            pc: r.pc, sp: r.read_an(7), supervisor: r.is_supervisor(),
            ret: call.then(|| r.pc.wrapping_add(i.size as u32)),
            begun: false, in_handler: false,
        }
    }

    // ── Reports ──────────────────────────────────────────────────────────────

    fn position(&self) -> String {
        let vdp = &self.emu.bus.vdp;
        let line = if self.emu.between_frames() {
            "at its start".into()
        } else {
            // The VDP already counts the next line.
            format!("line {}", vdp.scanline.checked_sub(1).unwrap_or(vdp.total_lines() - 1))
        };
        format!("frame {} {line}, instruction {}", self.frame, self.tracker.count)
    }

    fn report(&mut self, reasons: Vec<String>, instructions: usize) {
        for r in reasons { line!(self.out, "  Stopped: {r}"); }
        let cpu = &self.emu.cpu;
        let irq = cpu.pending_irq.filter(|&l| l == 7 || l > cpu.regs.sr.interrupt_mask());
        let note = match irq {
            Some(level) => format!("; level {level} interrupt comes first"),
            None if cpu.halted => "; CPU stopped, waiting for an interrupt".into(),
            None => String::new(),
        };
        line!(self.out, "  {}{note}", self.position());
        let pc = self.pc();
        view::disasm(&mut self.out, &self.emu.bus, pc, instructions, pc);
    }

    /// Run towards `goal` and report where that led.
    fn go(&mut self, goal: Goal) {
        let reasons = self.drive(goal, None, false);
        self.report(reasons, 4);
    }

    // ── Commands ─────────────────────────────────────────────────────────────

    /// Execute one command line, appending its output to `out`.
    pub fn exec(&mut self, text: &str) -> Result<Flow, String> {
        let text = text.trim();
        if text.is_empty() || text.starts_with('#') { return Ok(Flow::Continue); }
        let words: Vec<&str> = text.split_whitespace().collect();
        let args = &words[1..];
        let rest = text[words[0].len()..].trim();
        let addr = |i: usize| -> Result<u32, String> {
            parse::address(args.get(i).ok_or("missing address")?, &self.emu.cpu)
        };
        let count = |i: usize, default: u64| args.get(i).map_or(Ok(default), |s| parse::count(s));
        // Listings longer than this are surely mistakes.
        let short = |i: usize, default: u64| count(i, default).map(|n| n.min(0x10000) as usize);

        match words[0] {
            "q" | "quit" | "exit" => return Ok(Flow::Quit),
            "help" | "h" | "?" => self.out.push_str(HELP),

            // Execution
            "s" | "step" => {
                let n = count(0, 1)?;
                if n > 0 {
                    let before = self.tracker.count;
                    let reasons = self.drive(Goal::Count(before + n), None, false);
                    let ran = (self.tracker.count - before).min(10) as usize;
                    if n <= 10 {
                        for pc in self.tracker.trail.last(ran) {
                            let i = view::instruction(&self.emu.bus, pc);
                            line!(self.out, "    {}", view::disasm_line(&i));
                        }
                    }
                    self.report(reasons, 4);
                }
            }
            "n" | "next" => { let goal = self.next_goal(); self.go(goal) }
            "o" | "out" | "finish" => {
                let id = self.tracker.calls.list.last().ok_or("not inside any call")?.id();
                self.go(Goal::Out(id));
            }
            "u" | "until" => { let a = addr(0)?; self.go(Goal::Address(a)) }
            "c" | "continue" | "run" => {
                let limit = self.frame_limit;
                if !args.is_empty() { self.frame_limit = count(0, 0)?; }
                let reasons = self.drive(Goal::None, None, false);
                self.frame_limit = limit;
                self.report(reasons, 6);
                line!(self.out, "");
                view::regs(&mut self.out, &self.emu.cpu);
            }
            "f" | "frame" | "frames" => {
                let n = count(0, 1)?;
                let reasons = self.drive(Goal::None, Some(n), false);
                self.report(reasons, 1);
            }
            "v" | "vblank" => self.go(Goal::VBlank { was: self.emu.bus.vdp.is_v_blank() }),
            "rf" => { let n = count(0, 1)?; self.reverse_frames(n)?; self.report(Vec::new(), 4) }
            "rs" => { let n = count(0, 1)?; self.reverse_steps(n)?; self.report(Vec::new(), 4) }
            "limit" => {
                if !args.is_empty() { self.frame_limit = count(0, 0)?; }
                match self.frame_limit {
                    0 => { line!(self.out, "  No frame limit."); }
                    n => { line!(self.out, "  Commands stop after {n} frames."); }
                }
            }
            "pad" => parse::pad(&mut self.emu, args)?,
            "reset" => {
                self.emu = boot(&self.rom, self.region.as_deref())?;
                self.frame = 0;
                self.tracker.count = 0;
                self.tracker.calls = Calls::default();
                self.tracker.trail.clear();
                self.snapshots.clear();
                self.past.clear();
                self.resync();
                self.report(Vec::new(), 6);
            }

            // Breakpoints and watchpoints
            "b" | "break" => {
                let a = addr(0)?;
                let condition = match args.get(1) {
                    None => None,
                    Some(&"if") => Some(Condition::parse(rest.split_once(" if ").map_or("", |p| p.1))?),
                    Some(other) => return Err(format!("expected 'if', got '{other}'")),
                };
                self.tracker.breakpoints.push(Breakpoint { addr: a, condition });
                line!(self.out, "  Breakpoint {} set at ${a:06X}", self.tracker.breakpoints.len());
            }
            "bl" => {
                if self.tracker.breakpoints.is_empty() { line!(self.out, "  No breakpoints set."); }
                for (i, b) in self.tracker.breakpoints.iter().enumerate() {
                    line!(self.out, "  {} ${:06X}{}", i + 1, b.addr,
                        b.condition.as_ref().map_or(String::new(), |c| format!(" if {}", c.text)));
                }
            }
            "bc" => clear(&mut self.tracker.breakpoints, args, "breakpoint", &mut self.out)?,
            "w" | "watch" => self.add_watch(rest, false, true)?,
            "wr" => self.add_watch(rest, true, false)?,
            "wa" => self.add_watch(rest, true, true)?,
            "wl" => self.list_watches(),
            "wc" => clear(self.tracker.watches(), args, "watchpoint", &mut self.out)?,
            "wv" => {
                let [memory, range, ..] = args else { return Err("usage: wv vram|cram|vsram ADDR[-END]".into()) };
                let memory = VdpMemory::parse(memory).ok_or_else(|| format!("unknown VDP memory '{memory}'"))?;
                let (start, end) = parse::range(range)?;
                if end >= memory.size() {
                    return Err(format!("{} ends at ${:X}", memory.name(), memory.size() - 1));
                }
                self.tracker.vdp_watches.push(VdpWatch::new(memory, start, end, &self.emu.bus.vdp));
                line!(self.out, "  VDP watchpoint {} on {} ${start:04X}-${end:04X}",
                    self.tracker.vdp_watches.len(), memory.name());
            }
            "wvc" => clear(&mut self.tracker.vdp_watches, args, "VDP watchpoint", &mut self.out)?,

            // CPU and memory
            "r" | "regs" => view::regs(&mut self.out, &self.emu.cpu),
            "sr" => {
                let sr = self.emu.cpu.regs.sr;
                line!(self.out, "  SR = ${:04X}  {}", sr.bits(), view::sr_flags(sr));
            }
            "bt" | "backtrace" => view::backtrace(&mut self.out, &self.emu.cpu, &self.emu.bus, &self.tracker),
            "hist" | "history" => {
                for pc in self.tracker.trail.last(short(0, 20)?) {
                    let i = view::instruction(&self.emu.bus, pc);
                    line!(self.out, "    {}", view::disasm_line(&i));
                }
            }
            "d" | "disasm" => {
                let (n, pc) = (short(0, 10)?, self.pc());
                view::disasm(&mut self.out, &self.emu.bus, pc, n, pc);
            }
            "da" => {
                let (a, n, pc) = (addr(0)?, short(1, 16)?, self.pc());
                view::disasm(&mut self.out, &self.emu.bus, a, n, pc);
            }
            "x" | "mem" => {
                let (a, n) = (addr(0)?, short(1, 64)?);
                // Byte reads have no side effects on this bus.
                let bytes: Vec<u8> = (0..n as u32).map(|i| {
                    self.emu.bus.read_byte(a.wrapping_add(i) & 0xFF_FFFF).unwrap_or(0xFF)
                }).collect();
                view::hex_dump(&mut self.out, &bytes, a);
            }
            "info" => view::rom_info(&mut self.out, &self.emu.bus.rom),
            "where" => self.report(Vec::new(), 1),

            // VDP
            "vdp" => view::vdp(&mut self.out, &self.emu.bus.vdp),
            "vram" | "cram" | "vsram" => {
                let memory = VdpMemory::parse(words[0]).unwrap();
                let a = if args.is_empty() { 0 } else { addr(0)? };
                view::vdp_dump(&mut self.out, &self.emu.bus.vdp, memory, a, short(1, 128)?);
            }
            "pal" | "palette" => view::palette(&mut self.out, &self.emu.bus.vdp, self.colour),
            "spr" | "sprites" => view::sprites(&mut self.out, &self.emu.bus.vdp),
            "nt" => {
                let plane = args.first().ok_or("usage: nt a|b|w [X Y [W H]]")?;
                let n = |i, default| count(i, default).map(|n| n.min(128) as u32);
                // A single cell when only its position is given.
                let size = if args.len() == 3 { [1, 1] } else { [n(3, 16)?, n(4, 28)?] };
                let area = [n(1, 0)?, n(2, 0)?, size[0], size[1]];
                view::nametable(&mut self.out, &self.emu.bus.vdp, plane, area)?;
            }
            "png" => self.export_png(rest)?,

            // Z80
            "z" | "z80" => view::z80(&mut self.out, &mut self.emu.bus),
            "zd" => {
                let a = if args.is_empty() { self.emu.bus.apu.z80.pc() } else { addr(0)? as u16 };
                view::z80_disasm(&mut self.out, &mut self.emu.bus, a, short(1, 16)?);
            }
            "zx" => {
                let (a, n) = (addr(0)? as u16, short(1, 64)?);
                let z80 = &mut self.emu.bus.apu.z80.bus;
                let bytes: Vec<u8> = (0..n).map(|i| z80.read_z80_space(a.wrapping_add(i as u16))).collect();
                view::hex_dump(&mut self.out, &bytes, a as u32);
            }

            "source" => return self.source(rest),
            other => return Err(format!("unknown command '{other}'; type 'help'")),
        }
        Ok(Flow::Continue)
    }

    /// Run every line of a file, stopping at the first error.
    fn source(&mut self, path: &str) -> Result<Flow, String> {
        if self.source_depth == MAX_SOURCE_DEPTH { return Err("source files are nested too deeply".into()); }
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        self.source_depth += 1;
        let mut result = Ok(Flow::Continue);
        for (i, command) in text.lines().enumerate() {
            if command.trim().is_empty() || command.trim().starts_with('#') { continue; }
            line!(self.out, "> {}", command.trim());
            self.flush();
            result = self.exec(command).map_err(|e| format!("{path} line {}: {e}", i + 1));
            self.flush();
            if result != Ok(Flow::Continue) { break; }
        }
        self.source_depth -= 1;
        result
    }

    fn flush(&mut self) {
        if let Some(sink) = self.sink { sink(&std::mem::take(&mut self.out)); }
    }

    fn add_watch(&mut self, text: &str, reads: bool, writes: bool) -> Done {
        let (place, value) = match text.split_once('=') {
            Some((place, v)) => (place, Some(parse::hex(v.trim_start_matches('=').trim())?)),
            None => (text, None),
        };
        let words: Vec<&str> = place.split_whitespace().collect();
        let (range, changed_only) = match words[..] {
            [range] => (range, false),
            [range, "changed"] => (range, true),
            _ => return Err("usage: w ADDR[.b|.w|.l] | START-END [changed] [= VALUE]".into()),
        };
        if reads && (value.is_some() || changed_only) {
            return Err("'changed' and '= VALUE' need a write watchpoint (w)".into());
        }
        let (start, end) = parse::range(range)?;
        let (start, end) = (start & 0xFF_FFFF, end & 0xFF_FFFF);
        if end < start { return Err("the range wraps around the address space".into()); }
        if let Some(v) = value {
            let len = end - start + 1;
            if len > 4 { return Err("a value needs a range of at most 4 bytes".into()); }
            if v as u64 >> (8 * len) != 0 {
                return Err(format!("${v:X} does not fit in {len} byte(s); add .w or .l to the address"));
            }
        }
        self.tracker.watches().push(Watch { start, end, reads, writes, value, changed_only });
        line!(self.out, "  Watchpoint {} on {}", self.tracker.watches().len(),
            describe(self.tracker.watches().last().unwrap()));
        Ok(())
    }

    fn list_watches(&mut self) {
        let mut out = String::new();
        for (i, w) in self.tracker.watches().iter().enumerate() { line!(out, "  {} {}", i + 1, describe(w)); }
        for (i, w) in self.tracker.vdp_watches.iter().enumerate() {
            line!(out, "  VDP {} {} ${:04X}-${:04X}", i + 1, w.memory.name(), w.start, w.end);
        }
        self.out.push_str(if out.is_empty() { "  No watchpoints set.\n" } else { &out });
    }

    fn export_png(&mut self, text: &str) -> Done {
        const USAGE: &str = "usage: png screen|tiles|sprites|a|b|w PATH";
        let (what, path) = text.split_once(char::is_whitespace).ok_or(USAGE)?;
        let path = path.trim();
        if !matches!(what, "screen" | "tiles" | "sprites" | "a" | "b" | "w") { return Err(USAGE.into()); }
        // The writers below only print errors, so find out here.
        std::fs::File::create(path).map_err(|e| format!("cannot write {path}: {e}"))?;
        match what {
            "screen" => self.emu.save_png(path),
            "tiles" => self.emu.save_raw_tile_atlas_png(path),
            "sprites" => self.emu.save_sprite_table_png(path),
            plane => {
                let (base, w, h) = view::plane_layout(&self.emu.bus.vdp, plane)?;
                self.emu.save_bg_plane_png(path, base, w, h);
            }
        }
        Ok(())
    }
}

fn boot(rom: &[u8], region: Option<&str>) -> Result<Emulator, String> {
    // No SRAM path: a debugging session must not touch the player's save.
    let mut emu = Emulator::new(rom, None, Box::new(NullOut))?;
    if let Some(r) = region { emu.force_region(r)?; }
    emu.audio_enabled = false;
    Ok(emu)
}

fn describe(w: &Watch) -> String {
    let mut s = format!("${:06X}-${:06X} {}", w.start, w.end,
        match (w.reads, w.writes) { (true, true) => "read or write", (true, false) => "read", _ => "write" });
    if w.changed_only { s.push_str(", changed"); }
    if let Some(v) = w.value { let _ = write!(s, ", becoming ${v:X}"); }
    s
}

/// Remove entry N, counted from 1, or `all`.
fn clear<T>(list: &mut Vec<T>, args: &[&str], what: &str, out: &mut String) -> Done {
    match args {
        ["all"] => { list.clear(); line!(out, "  Every {what} cleared."); }
        [n] => {
            let n = parse::count(n)? as usize;
            if n == 0 || n > list.len() { return Err(format!("there is no {what} {n}")); }
            list.remove(n - 1);
            line!(out, "  {what} {n} cleared; later ones move down by one.");
        }
        _ => return Err(format!("which {what}? give its number or 'all'")),
    }
    Ok(())
}

const HELP: &str = "\
  Addresses are hex ($ or 0x optional) or %REGISTER, plus an optional +HEX or -HEX.
  Counts N are decimal.

  Running
    s, step [N]          execute N instructions (default 1)
    n, next              step over a JSR, BSR or TRAP, and over interrupts
    o, out               run until the current call or interrupt returns
    u, until ADDR        run until ADDR is about to execute
    c, continue [N]      run until something stops it, at most N frames
    f, frame [N]         run to the end of the Nth frame from here
    v, vblank            run to the start of the next V-blank
    rf [N]               go back to the start of the Nth previous frame (0: this one)
    rs [N]               go back N instructions, by replaying from a frame start
    limit [N]            stop any command after N frames; 0 for never
    pad [1|2] KEYS       hold buttons from the next frame, e.g. pad start+a, pad none
    reset                switch the console off and on; breakpoints stay
    Ctrl+C               stop a running command (exits at the prompt)

  Stopping
    b, break ADDR [if COND]    e.g. b 1234 if d0.w >= 10 && a1 != 0 && [fff600] == 8c
    bl, bc N|all               list, clear breakpoints
    w, watch RANGE [changed] [= VALUE]   on write; RANGE is ADDR[.b|.w|.l] or START-END
    wr RANGE, wa RANGE         on data read; on read or write
    wv vram|cram|vsram RANGE   when VDP memory changes, by any means
    wl, wc N|all, wvc N|all    list, clear, clear VDP watchpoints

  68K
    r, regs    sr              registers; status flags
    d, disasm [N]  da ADDR [N] disassemble at PC; at ADDR
    x, mem ADDR [N]            dump N bytes
    bt, backtrace              calls and interrupts seen since reset and not yet returned
    hist [N]                   the last instructions executed (up to 4096)
    where                      frame, scanline and next instruction
    info                       ROM header

  VDP
    vdp                        registers and status in words
    vram|cram|vsram [ADDR [N]] dump N bytes
    pal                        palettes: raw values, then RGB
    spr, sprites               sprites in drawing order
    nt a|b|w [X Y [W H]]       nametable cells
    png screen|tiles|sprites|a|b|w PATH

  Z80
    z, z80                     registers and state
    zd [ADDR [N]]  zx ADDR [N] disassemble; dump

  source FILE                  run commands from a file; # starts a comment
  q, quit
";

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
