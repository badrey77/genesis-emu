//! Numbers, addresses, register names and conditions typed by the user.

use genesis_cpu::{cpu::Cpu, system_bus::SystemBus};
use genesis_machine::Emulator;

use crate::monitor::peek;

/// Hexadecimal, with an optional `$` or `0x`.
pub fn hex(s: &str) -> Result<u32, String> {
    let digits = s.strip_prefix('$')
        .or_else(|| s.strip_prefix("0x"))
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    // from_str_radix alone would accept a sign.
    if digits.starts_with('+') { return Err(format!("not a hex number: '{s}'")); }
    u32::from_str_radix(digits, 16).map_err(|_| format!("not a hex number: '{s}'"))
}

/// Decimal count.
pub fn count(s: &str) -> Result<u64, String> {
    s.parse().map_err(|_| format!("not a decimal count: '{s}'"))
}

/// A 24-bit address: hex or `%register`, optionally followed by `+hex` or `-hex`.
pub fn address(s: &str, cpu: &Cpu) -> Result<u32, String> {
    let split = s.char_indices().skip(1).find(|(_, c)| matches!(c, '+' | '-')).map(|(i, _)| i);
    let (base, offset) = s.split_at(split.unwrap_or(s.len()));
    let base = match base.strip_prefix('%') {
        Some(name) => Reg::parse(&name.to_ascii_lowercase()).ok_or_else(|| format!("unknown register '{base}'"))?.read(cpu),
        None => hex(base)?,
    };
    let value = match offset.chars().next() {
        None => base,
        Some('+') => base.wrapping_add(hex(&offset[1..])?),
        Some(_) => base.wrapping_sub(hex(&offset[1..])?),
    };
    Ok(value & 0xFF_FFFF)
}

/// `ADDR`, `ADDR.b|.w|.l` or `START-END` (inclusive), all plain hex.
pub fn range(s: &str) -> Result<(u32, u32), String> {
    let (start, end) = if let Some((a, b)) = s.split_once('-') {
        (hex(a)?, hex(b)?)
    } else {
        let (a, size) = split_size(s)?;
        let a = hex(a)?;
        (a, a.saturating_add(size.unwrap_or(1) - 1))
    };
    if end < start { return Err(format!("range '{s}' ends before it starts")); }
    Ok((start, end))
}

/// Split a trailing `.b`, `.w` or `.l`, giving its size in bytes.
fn split_size(s: &str) -> Result<(&str, Option<u32>), String> {
    match s.rsplit_once('.') {
        None => Ok((s, None)),
        Some((rest, "b")) => Ok((rest, Some(1))),
        Some((rest, "w")) => Ok((rest, Some(2))),
        Some((rest, "l")) => Ok((rest, Some(4))),
        Some((_, other)) => Err(format!("unknown size '.{other}' (use .b, .w or .l)")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reg { D(usize), A(usize), Pc, Usp, Ssp, Sr, Ccr }

impl Reg {
    pub fn parse(s: &str) -> Option<Reg> {
        Some(match (s, s.as_bytes()) {
            ("pc", _) => Reg::Pc,
            ("sp", _) => Reg::A(7),
            ("usp", _) => Reg::Usp,
            ("ssp", _) => Reg::Ssp,
            ("sr", _) => Reg::Sr,
            ("ccr", _) => Reg::Ccr,
            (_, [b'd', n @ b'0'..=b'7']) => Reg::D((n - b'0') as usize),
            (_, [b'a', n @ b'0'..=b'7']) => Reg::A((n - b'0') as usize),
            _ => return None,
        })
    }

    pub fn read(self, cpu: &Cpu) -> u32 {
        let r = &cpu.regs;
        match self {
            Reg::D(n) => r.d[n],
            Reg::A(n) => r.read_an(n),
            Reg::Pc => r.pc,
            Reg::Usp => r.usp,
            Reg::Ssp => r.ssp,
            Reg::Sr => r.sr.bits() as u32,
            Reg::Ccr => r.sr.bits() as u32 & 0x1F,
        }
    }
}

#[derive(Clone)]
enum Operand { Number(u32), Register(Reg, u32), Memory(u32, u32) }

impl Operand {
    fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if let Some(inner) = s.strip_prefix('[') {
            let (addr, size) = inner.split_once(']')
                .ok_or_else(|| format!("missing ']' in '{s}'"))?;
            let bytes = match size {
                "" | ".b" => 1, ".w" => 2, ".l" => 4,
                _ => return Err(format!("unknown size '{size}'")),
            };
            return Ok(Operand::Memory(hex(addr.trim())? & 0xFF_FFFF, bytes));
        }
        // d0 and a0 mean registers here; $d0 is the number.
        let (name, size) = split_size(s)?;
        if let Some(reg) = Reg::parse(name.strip_prefix('%').unwrap_or(name)) {
            let mask = match size { Some(1) => 0xFF, Some(2) => 0xFFFF, _ => u32::MAX };
            return Ok(Operand::Register(reg, mask));
        }
        hex(s).map(Operand::Number)
            .map_err(|_| format!("'{s}' is not a register, hex number or [address]"))
    }

    /// `None` for memory that cannot be read without side effects.
    fn value(&self, cpu: &Cpu, bus: &SystemBus) -> Option<u32> {
        match *self {
            Operand::Number(n) => Some(n),
            Operand::Register(r, mask) => Some(r.read(cpu) & mask),
            Operand::Memory(a, size) => peek(bus, a, size),
        }
    }
}

type Compare = fn(&u32, &u32) -> bool;
const COMPARISONS: [(&str, Compare); 7] = [
    ("==", u32::eq), ("!=", u32::ne), ("<=", u32::le), (">=", u32::ge),
    ("<", u32::lt), (">", u32::gt), ("=", u32::eq),
];

/// Unsigned comparisons joined by `&&`.
#[derive(Clone)]
pub struct Condition {
    pub text: String,
    terms: Vec<(Operand, Compare, Operand)>,
}

impl Condition {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim().to_ascii_lowercase();
        let terms = text.split("&&").map(|term| {
            let (at, op, compare) = COMPARISONS.iter()
                .find_map(|&(op, f)| term.find(op).map(|at| (at, op, f)))
                .ok_or_else(|| format!("no comparison in '{}'", term.trim()))?;
            Ok((Operand::parse(&term[..at])?, compare, Operand::parse(&term[at + op.len()..])?))
        }).collect::<Result<_, String>>()?;
        Ok(Condition { text, terms })
    }

    pub fn holds(&self, cpu: &Cpu, bus: &SystemBus) -> bool {
        self.terms.iter().all(|(a, compare, b)| {
            matches!((a.value(cpu, bus), b.value(cpu, bus)), (Some(a), Some(b)) if compare(&a, &b))
        })
    }
}

/// Apply `pad` words such as `start+a` or `none` to a player's input.
pub fn pad(emu: &mut Emulator, args: &[&str]) -> Result<(), String> {
    let (second, names) = match args {
        ["1", rest @ ..] => (false, rest),
        ["2", rest @ ..] => (true, rest),
        rest => (false, rest),
    };
    if names.is_empty() { return Err("usage: pad [1|2] none | up+down+left+right+a+b+c+start".into()); }
    let mut buttons = 0xFFu8;
    for name in names.iter().flat_map(|n| n.split('+')).filter(|n| !n.is_empty()) {
        let bit = match name.to_ascii_lowercase().as_str() {
            "none" => continue,
            "up" => 0, "down" => 1, "left" => 2, "right" => 3,
            "b" => 4, "c" => 5, "a" => 6, "start" => 7,
            _ => return Err(format!("unknown button '{name}'")),
        };
        buttons &= !(1 << bit);
    }
    if second { emu.p2.buttons = buttons } else { emu.p1.buttons = buttons }
    Ok(())
}
