//! Cross-check of the disassembler against the Harte M68000 fixtures.
//!
//! HARTE_TESTS=/path/to/gz cargo test -p genesis-disasm --test harte -- --nocapture
//!
//! Skipped when HARTE_TESTS is unset. Each fixture name spells out the
//! instruction, e.g. `3af7 [MOVE.w (d8, A7, Xn), (A5)+] 7`. The register and PC
//! values are used to check lengths, branch targets and a few operand values.

use genesis_disasm::{disassemble, DisasmResult};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Deserialize)]
struct State {
    d0: u32, d1: u32, d2: u32, d3: u32, d4: u32, d5: u32, d6: u32, d7: u32,
    a0: u32, a1: u32, a2: u32, a3: u32, a4: u32, a5: u32, a6: u32,
    usp: u32,
    ssp: u32,
    sr: u32,
    pc: u32,
    prefetch: Vec<u16>,
    ram: Vec<(u32, u8)>,
}

impl State {
    /// Registers in MOVEM order, D0-D7 then A0-A7.
    fn regs(&self) -> [u32; 16] {
        let a7 = if self.sr & 0x2000 != 0 { self.ssp } else { self.usp };
        [
            self.d0, self.d1, self.d2, self.d3, self.d4, self.d5, self.d6, self.d7,
            self.a0, self.a1, self.a2, self.a3, self.a4, self.a5, self.a6, a7,
        ]
    }

}

#[derive(Deserialize)]
struct Case {
    name: String,
    initial: State,
    #[serde(rename = "final")]
    last: State,
}

/// The instruction stream: the prefetch queue, then RAM. A fixture lists only the
/// RAM the CPU touched, so when a trap cut the instruction short its last words
/// are missing; pad them, as only the names are checked in that case.
fn code(t: &Case) -> Vec<u8> {
    let s = &t.initial;
    let ram: HashMap<u32, u8> = s.ram.iter().copied().collect();
    let mut code: Vec<u8> = s.prefetch.iter().flat_map(|w| w.to_be_bytes()).collect();
    while code.len() < 10 {
        match ram.get(&(s.pc + code.len() as u32)) {
            Some(&b) => code.push(b),
            None => break,
        }
    }
    if HANDLERS.contains(&t.last.pc) {
        code.resize(10, 0);
    }
    code
}

// ── Names ────────────────────────────────────────────────────────────────────

fn split_ops(s: &str) -> Vec<String> {
    let (mut out, mut depth) = (vec![String::new()], 0);
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => { out.push(String::new()); continue; }
            _ => {}
        }
        out.last_mut().unwrap().push(c);
    }
    out.iter().map(|o| o.trim().to_string()).filter(|o| !o.is_empty()).collect()
}

fn split_text(s: &str) -> (String, Vec<String>) {
    let (m, ops) = s.split_once(' ').unwrap_or((s, ""));
    (m.to_string(), split_ops(ops))
}

/// Mnemonic and operands we expect, from the fixture's own naming.
fn expected(name: &str) -> (String, Vec<String>) {
    let (m, mut ops) = split_text(name);
    let (base, size) = match m.split_once('.') {
        Some((b, s)) => (b, format!(".{}", s.to_uppercase())),
        None => (m.as_str(), String::new()),
    };
    if let Some((op, reg)) = base.split_once("to").filter(|_| base != "to") {
        ops.push(reg.to_string());
        return (op.into(), ops);
    }
    if let Some((op, reg)) = base.split_once("from") {
        ops.insert(0, reg.to_string());
        return (op.into(), ops);
    }
    let first = ops.first().map(String::as_str).unwrap_or("");
    let base = match base {
        "MOVE" if size == ".Q" => return ("MOVEQ".into(), ops),
        "UNLINK" => "UNLK",
        "ADD" if first == "Q" => "ADDQ",
        "SUB" if first == "Q" => "SUBQ",
        "CMP" if first.ends_with('+') && ops[1].ends_with('+') => "CMPM",
        b => b,
    };
    (format!("{base}{size}"), ops)
}

/// One operand of our output in the fixture's notation.
fn shape(op: &str, quick: bool) -> String {
    let imm = if quick { "Q" } else { "#" };
    if op.starts_with('#') || op.starts_with('$') {
        return imm.into();
    }
    if op.contains('/') || (op.contains('-') && !op.contains('(')) {
        return "#".into(); // register list
    }
    if op.starts_with("($") || op.starts_with("(-$") {
        if let Some((_, size)) = op.split_once(").") {
            return format!("(xxx).{size}");
        }
        let parts: Vec<_> = op.trim_matches(['(', ')']).split(", ").collect();
        return match parts.len() {
            2 => format!("(d16, {})", parts[1]),
            _ => format!("(d8, {}, Xn)", parts[1]),
        };
    }
    op.into()
}

fn check_name(name: &str, opcode: u16, r: &DisasmResult) -> Result<(), String> {
    let (want_m, want_ops) = expected(name);
    let (got_m, _) = split_text(&r.text);
    let base = got_m.split('.').next().unwrap();

    // The fixtures name these by family; which member it is comes from the opcode.
    let group = opcode >> 12;
    let names_ok = match want_m.as_str() {
        "Bcc" => group == 6 && base.len() == 3 && base != "BSR",
        "Scc" => group == 5 && base.starts_with('S'),
        "DBcc" => group == 5 && base.starts_with("DB"),
        m if group == 0 && ["ADD", "SUB", "CMP", "AND", "OR", "EOR"].contains(&base.trim_end_matches('I'))
            && !m.contains("CCR") => got_m == match m.split_once('.') {
                Some((b, s)) => format!("{b}I.{s}"),
                None => m.to_string(), // ANDI etc. to CCR/SR are already so named
            },
        m => got_m == m,
    };
    let shapes = operand_shapes(opcode, r);
    if names_ok && shapes == want_ops {
        Ok(())
    } else {
        Err(format!("want {want_m} {want_ops:?}, got {got_m} {shapes:?}"))
    }
}

/// Our operands in the fixture's notation.
fn operand_shapes(opcode: u16, r: &DisasmResult) -> Vec<String> {
    let (m, ops) = split_text(&r.text);
    let base = m.split('.').next().unwrap();
    let group = opcode >> 12;
    let quick = matches!(base, "ADDQ" | "SUBQ" | "MOVEQ" | "TRAP")
        || group == 0xE
        || (group == 6 && r.size == 2);
    let mut shapes: Vec<_> = ops.iter().map(|o| shape(o, quick)).collect();
    if base == "MOVEM" {
        // A single-register list looks like a plain register.
        let list = if opcode & 0x0400 != 0 { 1 } else { 0 };
        shapes[list] = "#".into();
    }
    shapes
}

/// Mnemonic and addressing modes, without register numbers.
fn shape_key(opcode: u16, r: &DisasmResult) -> String {
    let ops = operand_shapes(opcode, r).join(", ");
    let ops = ops.replace("d16", "disp16").replace("d8", "disp8");
    let mut key = split_text(&r.text).0 + " ";
    let mut prev = ' ';
    for c in ops.chars() {
        key.push(if c.is_ascii_digit() && matches!(prev, 'A' | 'D') { 'n' } else { c });
        prev = c;
    }
    key
}

// ── Values ───────────────────────────────────────────────────────────────────

fn hex(s: &str) -> u32 {
    let s = s.trim_start_matches('#');
    let neg = s.starts_with('-');
    let v = u32::from_str_radix(s.trim_start_matches(['-', '$']), 16).unwrap();
    if neg { v.wrapping_neg() } else { v }
}

fn reg_no(s: &str) -> usize {
    (if s.starts_with('A') { 8 } else { 0 }) + (s.as_bytes()[1] - b'0') as usize
}

/// Address named by a memory operand, given the register values.
fn address(op: &str, regs: &[u32; 16]) -> u32 {
    if let Some((a, _)) = op.split_once(").") {
        return hex(&a[1..]);
    }
    let mut sum = 0u32;
    for part in op.trim_matches(['(', ')']).split(", ") {
        sum = sum.wrapping_add(match part.split_once('.') {
            _ if part == "PC" => 0, // the displayed address is already resolved
            Some((r, "w")) => regs[reg_no(r)] as i16 as u32,
            Some((r, _)) => regs[reg_no(r)],
            None if part.contains('$') => hex(part),
            None => regs[reg_no(part)],
        });
    }
    sum
}

fn condition(cc: &str, sr: u32) -> bool {
    let (c, v, z, n) = (sr & 1 != 0, sr & 2 != 0, sr & 4 != 0, sr & 8 != 0);
    match cc {
        "RA" | "T" => true, "F" => false,
        "HI" => !c && !z, "LS" => c || z, "CC" => !c, "CS" => c,
        "NE" => !z, "EQ" => z, "VC" => !v, "VS" => v, "PL" => !n, "MI" => n,
        "GE" => n == v, "LT" => n != v, "GT" => !z && n == v, "LE" => z || n != v,
        _ => panic!("condition {cc}"),
    }
}

fn list_mask(list: &str) -> u16 {
    if list.starts_with('#') {
        return 0;
    }
    list.split('/').fold(0, |m, part| {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        (reg_no(a)..=reg_no(b)).fold(m, |m, r| m | 1 << r)
    })
}

#[derive(Default)]
struct Tally {
    cases: usize,
    lengths: usize,
    targets: usize,
    values: usize,
    trapped: usize,
    errors: usize,
    log: Vec<String>,
    opcodes: BTreeSet<u16>,
    /// Instruction shape -> was its length confirmed at least once?
    shapes: BTreeMap<String, bool>,
}

/// Exception handlers in the fixtures all live at or above this address, and
/// the code under test always starts at 0xC00.
const HANDLERS: std::ops::Range<u32> = 0x1400..0x10000;

fn check_case(t: &Case, tally: &mut Tally) -> Result<(), String> {
    let name = t.name.split_once('[').unwrap().1.rsplit_once(']').unwrap().0;
    let opcode = t.initial.prefetch[0];
    let pc = t.initial.pc;
    let r = disassemble(&code(t), pc);
    tally.cases += 1;
    tally.opcodes.insert(opcode);
    check_name(name, opcode, &r)?;

    let (m, ops) = split_text(&r.text);
    let base = m.split('.').next().unwrap();
    let last_pc = t.last.pc;
    let (before, after) = (t.initial.regs(), t.last.regs());
    let eq = |what: &str, got: u32, want: u32| {
        if got == want { Ok(()) } else { Err(format!("{what}: got {got:X}, want {want:X}")) }
    };

    let flow = opcode >> 12 == 6 || base.starts_with("DB")
        || matches!(base, "JMP" | "JSR" | "RTS" | "RTE" | "RTR" | "TRAP");
    let confirmed = tally.shapes.entry(shape_key(opcode, &r)).or_insert(false);

    if !flow {
        if HANDLERS.contains(&last_pc) {
            tally.trapped += 1;
            return Ok(());
        }
        eq("length", r.size as u32, last_pc.wrapping_sub(pc))?;
        *confirmed = true;
        tally.lengths += 1;
    }

    match base {
        "JMP" | "JSR" => {
            let want = address(&ops[0], &before);
            if want & 1 == 0 {
                eq("jump", want & 0xFF_FFFF, last_pc & 0xFF_FFFF)?;
                tally.targets += 1;
            }
            if let Some(target) = r.target {
                eq("target", target, want & 0xFF_FFFF)?;
            }
            // JSR pushes its return address, which confirms the length.
            if base == "JSR" && want & 1 == 0 {
                eq("return address", pc + r.size as u32, pushed(t))?;
                *confirmed = true;
                tally.lengths += 1;
            }
        }
        _ if opcode >> 12 == 6 || base.starts_with("DB") => {
            let target = r.target.ok_or("no target")?;
            eq("shown target", hex(ops.last().unwrap()), target)?;
            let taken = if base == "BSR" {
                true
            } else if let Some(cc) = base.strip_prefix("DB") {
                !condition(cc, t.initial.sr) && before[reg_no(&ops[0])] as u16 != 0
            } else {
                condition(&base[1..], t.initial.sr)
            };
            if taken && target & 1 == 0 {
                eq("branch", target, last_pc & 0xFF_FFFF)?;
                tally.targets += 1;
                if base == "BSR" {
                    eq("return address", pc + r.size as u32, pushed(t))?;
                    *confirmed = true;
                    tally.lengths += 1;
                }
            } else if !taken && !HANDLERS.contains(&last_pc) {
                eq("length", r.size as u32, last_pc.wrapping_sub(pc))?;
                *confirmed = true;
                tally.lengths += 1;
            }
        }
        "LEA" => {
            let got = address(&ops[0], &before) & 0xFF_FFFF; // PC-relative text is 24-bit
            eq("LEA", got, after[reg_no(&ops[1])] & 0xFF_FFFF)?;
            tally.values += 1;
        }
        "MOVEQ" => {
            eq("MOVEQ", hex(&ops[0]), after[reg_no(&ops[1])])?;
            tally.values += 1;
        }
        "LINK" => {
            let sp = before[15].wrapping_sub(4).wrapping_add(hex(&ops[1]));
            eq("LINK", sp, after[15])?;
            tally.values += 1;
        }
        "MOVE" if m.contains('.') && ops[0].starts_with('#') && ops[1].starts_with('D') => {
            let mask = match m.as_str() { "MOVE.B" => 0xFF, "MOVE.W" => 0xFFFF, _ => !0 };
            eq("immediate", hex(&ops[0]), after[reg_no(&ops[1])] & mask)?;
            tally.values += 1;
        }
        "MOVEM" if opcode & 0x0400 != 0 => {
            // Loads may only change the listed registers and a post-incremented An.
            let mut may_change = list_mask(&ops[1]);
            if ops[0].ends_with('+') {
                may_change |= 1 << (8 + (opcode & 7));
            }
            for i in (0..16).filter(|i| may_change & (1 << i) == 0) {
                eq("unlisted register", after[i], before[i])?;
            }
            tally.values += 1;
        }
        _ => {}
    }
    Ok(())
}

/// Long word on top of the final stack.
fn pushed(t: &Case) -> u32 {
    let sp = t.last.regs()[15];
    (0..4).fold(0, |v, i| {
        let addr = sp.wrapping_add(i) & 0xFF_FFFF;
        let byte = t.last.ram.iter().find(|(a, _)| *a & 0xFF_FFFF == addr).map_or(0, |x| x.1);
        v << 8 | byte as u32
    })
}

fn run_file(path: &Path) -> Tally {
    let file = std::fs::File::open(path).unwrap();
    let gz = std::io::BufReader::new(flate2::read::GzDecoder::new(file));
    let mut text = String::new();
    std::io::Read::read_to_string(&mut { gz }, &mut text).expect("decompress");
    let cases: Vec<Case> = serde_json::from_str(&text).expect("parse");
    let mut tally = Tally::default();
    for t in &cases {
        if let Err(e) = check_case(t, &mut tally) {
            tally.errors += 1;
            if tally.log.len() < 4 {
                let r = disassemble(&code(t), t.initial.pc);
                tally.log.push(format!(
                    "{}: {} => {} (size {}): {e}",
                    path.file_name().unwrap().to_string_lossy(), t.name, r.text, r.size,
                ));
            }
        }
    }
    tally
}

#[test]
fn fixtures_agree() {
    let Ok(dir) = std::env::var("HARTE_TESTS") else {
        println!("SKIP: HARTE_TESTS is not set");
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{dir}: {e}"))
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".json.gz"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no fixtures in {dir}");

    let next = AtomicUsize::new(0);
    let all = Mutex::new(Tally::default());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let t = run_file(path);
                    let mut a = all.lock().unwrap();
                    a.cases += t.cases;
                    a.lengths += t.lengths;
                    a.targets += t.targets;
                    a.values += t.values;
                    a.trapped += t.trapped;
                    a.errors += t.errors;
                    a.log.extend(t.log);
                    a.opcodes.extend(t.opcodes);
                    for (k, v) in t.shapes {
                        *a.shapes.entry(k).or_insert(false) |= v;
                    }
                }
            });
        }
    });
    let all = all.into_inner().unwrap();

    println!(
        "{} files, {} cases, {} errors; {} lengths, {} branch targets, {} values checked; {} trapped",
        files.len(), all.cases, all.errors, all.lengths, all.targets, all.values, all.trapped,
    );
    let unsure: Vec<_> = all.shapes.iter().filter(|(_, ok)| !**ok).map(|(k, _)| k).collect();
    println!("{} instruction shapes, length unconfirmed for: {unsure:?}", all.shapes.len());

    let legal: Vec<u16> = (0..=0xFFFFu16)
        .filter(|op| {
            let mut data = op.to_be_bytes().to_vec();
            data.resize(10, 0);
            !disassemble(&data, 0).text.starts_with("DC.W")
        })
        .collect();
    // Random sampling misses some opcodes, but every kind of instruction we call
    // legal should occur; one that never does points to an illegal mode let through.
    let unseen: BTreeSet<String> = legal
        .iter()
        .map(|op| {
            let mut data = op.to_be_bytes().to_vec();
            data.resize(10, 0);
            shape_key(*op, &disassemble(&data, 0))
        })
        .filter(|key| !all.shapes.contains_key(key))
        .collect();
    println!(
        "{} legal opcodes, {} distinct in fixtures; shapes not in fixtures: {unseen:?}",
        legal.len(), all.opcodes.len(),
    );

    for l in &all.log {
        eprintln!("{l}");
    }
    assert_eq!(all.errors, 0);
    if files.len() >= 124 {
        // The full set has no STOP or ILLEGAL, and happens to miss three legal
        // shapes that only one opcode has.
        assert_eq!(unseen.into_iter().collect::<Vec<_>>(), [
            "BMI #", "ILLEGAL ", "MOVE.W (xxx).l, (xxx).w", "MOVE.W (xxx).w, (xxx).l", "STOP #",
        ]);
    }
}
