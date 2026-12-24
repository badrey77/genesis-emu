use super::*;
use genesis_cpu::cpu::Cpu;

fn rom(parts: &[(usize, &[u16])]) -> Vec<u8> {
    let mut rom = vec![0u8; 0x1000];
    for (at, words) in parts {
        for (i, w) in words.iter().enumerate() {
            rom[at + i * 2..at + i * 2 + 2].copy_from_slice(&w.to_be_bytes());
        }
    }
    rom
}

/// Nested calls, a trap, RAM traffic and a V-blank handler.
fn program() -> Vec<u8> {
    rom(&[
        (0x000, &[0x00FF, 0xFE00, 0x0000, 0x0200]),
        (0x078, &[0x0000, 0x0280]),
        (0x084, &[0x0000, 0x0260]),
        (0x200, &[
            0x46FC, 0x2300,                 // 200 MOVE #$2300,SR
            0x33FC, 0x8174, 0x00C0, 0x0004, // 204 display, V interrupt and DMA on
            0x33FC, 0x8F02, 0x00C0, 0x0004, // 20C auto-increment 2
            0x7000,                         // 214 MOVEQ #0,D0
            0x6100, 0x0028,                 // 216 BSR $240
            0x13C0, 0x00FF, 0x0010,         // 21A MOVE.B D0,$FF0010
            0x3439, 0x00FF, 0x0010,         // 220 MOVE.W $FF0010,D2
            0x4E41,                         // 226 TRAP #1
            0x60EC,                         // 228 BRA $216
        ]),
        (0x240, &[
            0x5280,                         // 240 ADDQ.L #1,D0
            0x4EB9, 0x0000, 0x0250,         // 242 JSR $250
            0x4E75,                         // 248 RTS
        ]),
        (0x250, &[0x23C0, 0x00FF, 0x0020, 0x4E75]), // MOVE.L D0,$FF0020; RTS
        (0x260, &[0x4E71, 0x4E73]),                 // NOP; RTE
        (0x280, &[0x5279, 0x00FF, 0x0030, 0x4E73]), // ADDQ.W #1,$FF0030; RTE
    ])
}

fn debugger(rom: &[u8]) -> Debugger { Debugger::new(rom, None).unwrap() }

/// Run commands and return the output of the last one.
fn run(d: &mut Debugger, commands: &str) -> String {
    for c in commands.split(';') {
        d.out.clear();
        d.exec(c).unwrap_or_else(|e| panic!("{c}: {e}"));
    }
    std::mem::take(&mut d.out)
}

fn error(d: &mut Debugger, command: &str) -> String { d.exec(command).unwrap_err() }

#[track_caller]
fn check(output: &str, wanted: &str) { assert!(output.contains(wanted), "no {wanted:?} in:\n{output}"); }

fn real_rom() -> Option<Vec<u8>> {
    let path = std::env::var("GENESIS_TEST_ROM").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/roms/sonic.md").into()
    });
    let rom = std::fs::read(&path).ok();
    if rom.is_none() { eprintln!("skipped: no ROM at {path}"); }
    rom
}

// ── Parsing ───────────────────────────────────────────────────────────────────

#[test]
fn numbers_addresses_and_ranges() {
    let d = {
        let mut d = debugger(&program());
        d.emu.cpu.regs.a[0] = 0xFFFF_F600;
        d
    };
    let cpu = &d.emu.cpu;
    for (text, value) in [("$1F", 0x1F), ("0x1f", 0x1F), ("a0", 0xA0), ("FFFFF600", 0xFFF600),
                          ("%a0", 0xFFF600), ("%A0+10", 0xFFF610), ("$100-1", 0xFF), ("%pc", 0x200)] {
        assert_eq!(parse::address(text, cpu), Ok(value), "{text}");
    }
    for bad in ["", "$", "xyz", "+5", "%zz", "100+", "1+-2", "123456789"] {
        assert!(parse::address(bad, cpu).is_err(), "{bad}");
    }
    assert_eq!(parse::range("fff600.w"), Ok((0xFFF600, 0xFFF601)));
    assert_eq!(parse::range("$10-$1f"), Ok((0x10, 0x1F)));
    for bad in ["20-10", "10.x", "10-", ""] { assert!(parse::range(bad).is_err(), "{bad}"); }
}

#[test]
fn conditions() {
    let mut d = debugger(&program());
    d.emu.cpu.regs.d[0] = 0x1234_5678;
    d.emu.bus.ram[0x10] = 0x42;
    let holds = |t: &str| Condition::parse(t).unwrap().holds(&d.emu.cpu, &d.emu.bus);
    for t in ["d0 == 12345678", "d0.w=5678", "d0.b == $78", "d0 > 1 && a0 == 0", "pc<=200",
              "[ff0010] == 42", "[ff0010].w != 42", "sp == fffe00", "$d0 == 0xd0"] {
        assert!(holds(t), "{t}");
    }
    for t in ["d0 != 12345678", "d0.w > 5678", "d0 == 12345678 && a0 == 1", "[c00004] == 0"] {
        assert!(!holds(t), "{t}");
    }
    for bad in ["", "d0", "d0 == ", "d8 == 1x", "[10 == 1", "d0.q == 1", "d0 == 1 &&"] {
        assert!(Condition::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn bad_commands_are_errors_and_do_nothing() {
    let mut d = debugger(&program());
    for c in ["nonsense", "b", "b xyz", "b 200 when d0", "b 200 if", "bc 1", "bc", "wc 0", "s x", "u",
              "w", "w 10-5", "w ff0000 = 100", "w ff0000-ff0010 = 1", "wr ff0000 = 1", "wa ff0000 changed",
              "wv vram", "wv xram 0", "wv cram 80", "wv vsram 0-50", "o", "nt q", "nt a 200 0", "pad fly", "pad",
              "png", "png screen", "png frog x.png", "source no/such/file", "rf 1", "rs 1"] {
        error(&mut d, c);
    }
    assert_eq!((d.tracker.count, d.tracker.breakpoints.len(), d.tracker.watches().len()), (0, 0, 0));
}

#[test]
fn old_commands_still_work() {
    let mut d = debugger(&program());
    check(&run(&mut d, "s"), "▶ $000204");
    check(&run(&mut d, "step 3"), "▶ $000216");
    check(&run(&mut d, "break 0x240; bl"), "1 $000240");
    check(&run(&mut d, "c"), "breakpoint 1 at $000240");
    check(&run(&mut d, "bc 1; bl"), "No breakpoints");
    check(&run(&mut d, "r"), "PC=00000240");
    check(&run(&mut d, "sr"), "SR = $23");
    check(&run(&mut d, "d 2"), "$000242");
    check(&run(&mut d, "da $250 2"), "$000256");
    check(&run(&mut d, "x 200 4"), "46 FC 23 00");
    check(&run(&mut d, "mem 204"), "33 FC 81 74");
    check(&run(&mut d, "info"), "VBlank     $00000280");
    check(&run(&mut d, "reset"), "▶ $000200");
    assert_eq!(d.exec("q"), Ok(Flow::Quit));
}

// ── Execution ─────────────────────────────────────────────────────────────────

#[test]
fn step_over_and_out() {
    let mut d = debugger(&program());
    run(&mut d, "u 216");
    check(&run(&mut d, "n"), "▶ $00021A"); // over BSR and the JSR inside it
    assert_eq!(d.emu.cpu.regs.d[0], 1);
    check(&run(&mut d, "n;n"), "▶ $000226");
    check(&run(&mut d, "n"), "▶ $000228"); // over TRAP
    check(&run(&mut d, "n"), "▶ $000216");
    check(&run(&mut d, "u 250; o"), "▶ $000248");
    check(&run(&mut d, "o"), "▶ $00021A");
    check(&run(&mut d, "u 260; o"), "▶ $000228");
    // A breakpoint inside the call still stops.
    check(&run(&mut d, "u 216; b 250; n"), "breakpoint 1");
    assert_eq!(d.emu.cpu.regs.pc, 0x250);
}

#[test]
fn stepping_over_runs_a_pending_interrupt_first() {
    let mut d = debugger(&program());
    check(&run(&mut d, "f 2; v"), "level 6 interrupt comes first");
    let (pc, handled) = (d.pc(), d.emu.bus.ram[0x31]);
    let next = view::instruction(&d.emu.bus, pc);
    // The plain step enters the handler instead.
    check(&run(&mut d, "s"), "▶ $000280");
    check(&run(&mut d, "bt"), &format!("level 6 interrupt before ${pc:06X}"));
    check(&run(&mut d, "o"), &format!("▶ ${pc:06X}"));
    run(&mut d, &format!("rs {}; b {pc:x}; n", 3)); // back before the interrupt
    assert_eq!(d.emu.bus.ram[0x31], handled + 1);
    let r = &d.emu.cpu.regs;
    assert!(r.pc == next.addr + next.size as u32 || Some(r.pc) == next.target, "{:X}", r.pc);
}

#[test]
fn backtrace_and_history() {
    let mut d = debugger(&program());
    let bt = run(&mut d, "u 256; bt");
    let lines: Vec<&str> = bt.lines().collect();
    assert_eq!(lines.len(), 3, "{bt}");
    check(lines[1], "#1  $000250 called from $000242, returns to $000248");
    check(lines[2], "#2  $000240 called from $000216, returns to $00021A");
    d.emu.bus.ram[0xFDFF] ^= 1;
    check(&run(&mut d, "bt"), "$00021A  (return address since overwritten)");
    d.emu.bus.ram[0xFDFF] ^= 1;
    check(&run(&mut d, "u 260; bt"), "TRAP #1 at $000226");
    let hist = run(&mut d, "hist 3");
    let at: Vec<&str> = hist.lines().map(|l| &l.trim()[1..7]).collect();
    assert_eq!(at, ["00021A", "000220", "000226"]);
}

#[test]
fn conditional_breakpoints() {
    let mut d = debugger(&program());
    check(&run(&mut d, "b 250 if d0 == 5 && [ff0010] == 4; c"), "breakpoint 1");
    assert_eq!(d.emu.cpu.regs.d[0], 5);
    // It neither repeats at once nor ever again.
    check(&run(&mut d, "c 3"), "frame limit of 3");
    assert_eq!(d.frame_limit, 0);
}

#[test]
fn frames_vblank_and_limit() {
    let mut d = debugger(&program());
    check(&run(&mut d, "f 3"), "frame 3 at its start");
    check(&run(&mut d, "v"), "frame 3 line 224");
    check(&run(&mut d, "v"), "frame 4 line 224");
    check(&run(&mut d, "f"), "frame 5 at its start");
    check(&run(&mut d, "limit 2; u 999998"), "frame limit of 2");
    assert_eq!(d.frame, 7);
}

#[test]
fn cpu_errors_stop() {
    let mut p = program();
    p[0x214..0x216].copy_from_slice(&[0x4E, 0x80]); // JSR D0, which does not exist
    let mut d = debugger(&p);
    check(&run(&mut d, "c 3"), "CPU error at $000214");
}

#[test]
fn stopped_cpu_is_reported() {
    let mut p = program();
    p[0x214..0x218].copy_from_slice(&[0x4E, 0x72, 0x27, 0x00]); // STOP #$2700
    let mut d = debugger(&p);
    check(&run(&mut d, "c 3"), "CPU stopped, waiting for an interrupt");
}

#[test]
fn pad_applies_from_the_next_frame() {
    let mut d = debugger(&program());
    run(&mut d, "f; s; pad start+a");
    assert_eq!(d.emu.bus.joypad1.buttons, 0xFF);
    run(&mut d, "f 2; pad 2 up");
    assert_eq!((d.emu.bus.joypad1.buttons, d.emu.p2.buttons), (0x3F, 0xFE));
    run(&mut d, "pad none");
    assert_eq!(d.emu.p1.buttons, 0xFF);
}

// ── Watchpoints ───────────────────────────────────────────────────────────────

#[test]
fn write_watchpoints() {
    let mut d = debugger(&program());
    check(&run(&mut d, "w ff0010; c"), "watchpoint 1: wrote $01 to $FF0010, was $00, by $00021A");
    assert_eq!(d.emu.cpu.regs.pc, 0x220); // stopped right after the write
    check(&run(&mut d, "wc 1; w ff0010 = 7; c"), "wrote $07 to $FF0010, was $06");
    // One byte of a long write counts, and the value is that of the byte.
    check(&run(&mut d, "wc 1; w ff0023 = 9; c"), "wrote $00000009 to $FF0020, was $00000008, by $000250");
    check(&run(&mut d, "wc 1; w ff0022.w = a; c"), "wrote $0000000A to $FF0020");
    // The upper bytes are written every time but never change.
    check(&run(&mut d, "wc 1; w ff0020-ff0021 changed; c 2"), "frame limit");
    check(&run(&mut d, "wc 1; w ff0020-ff0021; c 2"), "by $000250");
    check(&run(&mut d, "wl"), "$FF0020-$FF0021 write");
}

#[test]
fn read_watchpoints_ignore_instruction_fetches() {
    let mut d = debugger(&program());
    check(&run(&mut d, "wr 200-28f; c 2"), "frame limit");
    let out = run(&mut d, "wc all; reset; wr ff0011; c");
    check(&out, "read $0100 from $FF0010, by $000220");
    check(&run(&mut d, "wc all; wa ff0010; c"), "wrote $02 to $FF0010");
    check(&run(&mut d, "c"), "read $0200 from $FF0010");
}

#[test]
fn interrupt_pushes_are_attributed_to_the_interrupt() {
    let mut d = debugger(&program());
    // Deeper than calls or the trap reach when interrupted at the loop's top level.
    check(&run(&mut d, "f; w ff0030.w; c"), "by $000280");
    check(&run(&mut d, "wc all; f; v; w fff000-fffdff; s"), "interrupt entry before");
}

fn vdp_program() -> Vec<u8> {
    let mut code: Vec<u16> = vec![0x46FC, 0x2700]; // MOVE #$2700,SR
    // DMA of 4 words from $400; auto-increment 2.
    for r in [0x8114, 0x8F02, 0x9304, 0x9400, 0x9500, 0x9602, 0x9700] {
        code.extend([0x33FC, r, 0x00C0, 0x0004]);
    }
    code.extend([0x23FC, 0xC000, 0x0080, 0x00C0, 0x0004]); // 23C start it, to CRAM 0
    code.extend([0x23FC, 0x4100, 0x0000, 0x00C0, 0x0004]); // 246 VRAM $100
    code.extend([0x33FC, 0x1234, 0x00C0, 0x0000]);         // 250
    code.extend([0x23FC, 0x4000, 0x0010, 0x00C0, 0x0004]); // 258 VSRAM 0
    code.extend([0x33FC, 0x0055, 0x00C0, 0x0000]);         // 262
    code.push(0x60FE);
    rom(&[(0, &[0x00FF, 0xFE00, 0, 0x0200]), (0x200, &code), (0x400, &[0x0EEE, 0x000E, 0, 0x0E00])])
}

#[test]
fn vdp_watchpoints() {
    let mut d = debugger(&vdp_program());
    let out = run(&mut d, "wv vram 0-ffff; wv cram 2-3; wv vsram 0-1; c");
    check(&out, "VDP watchpoint 2: CRAM $0002: 1 byte(s) changed, was 00 00 now 00 0E, by $00023C (DMA of $4 words from $000400)");
    let out = run(&mut d, "c");
    check(&out, "VDP watchpoint 1: VRAM $0100: 2 byte(s) changed, was 00 00 00 00 00 00 00 00 now 12 34");
    check(&out, "by $000250");
    assert!(!out.contains("DMA"), "{out}");
    check(&run(&mut d, "c"), "VSRAM $0000: 1 byte(s) changed, was 00 00 now 00 55, by $000262");
    check(&run(&mut d, "c 2"), "frame limit");
    // Going back must not look like a change, and it all happens again.
    let all = d.frame;
    check(&run(&mut d, &format!("rf {all}")), "frame 0 at its start");
    check(&run(&mut d, "c"), "VDP watchpoint 2");
}

#[test]
fn port_watchpoints_use_the_written_value() {
    let mut d = debugger(&vdp_program());
    check(&run(&mut d, "w c00004.w = 9304; c"), "wrote $9304 to $C00004, was unknown (port), by $000214");
    check(&run(&mut d, "wc 1; w c00006.w = 80; c"), "frame");
}

// ── Exactness and history ─────────────────────────────────────────────────────

/// Watching everything, at any stopping points, must not change the machine.
fn check_transparent(rom: &[u8], frames: u64) {
    let mut plain = boot(rom, None).unwrap();
    for _ in 0..frames { plain.run_frame(); }
    let mut d = debugger(rom);
    run(&mut d, "w 0-ffffff changed");
    d.tracker.watches()[0].reads = true;
    run(&mut d, "s 5; wc all; wa fff000-fff00f; wv vram 8000-80ff; b 200 if d7 == 12345678; w ff0040 = 77");
    while d.frame < frames {
        let left = frames - d.frame;
        d.drive(Goal::None, Some(left), false);
    }
    assert!(d.emu.save_state() == plain.save_state());
    assert!(d.emu.bus.vdp.framebuffer == plain.bus.vdp.framebuffer);
}

#[test]
fn debugging_does_not_change_the_machine() { check_transparent(&program(), 20); }

#[test]
fn debugging_does_not_change_a_real_game() {
    if let Some(rom) = real_rom() { check_transparent(&rom, 400); }
}

#[test]
fn views_do_not_change_the_machine() {
    let mut d = debugger(&program());
    run(&mut d, "f 3");
    let before = d.emu.save_state();
    let dump = std::env::temp_dir().join(format!("geodbg-test-{}.png", std::process::id()));
    let png = dump.to_str().unwrap();
    for c in ["r", "sr", "bt", "hist", "d", "da ff0000 4", "x c00000 32", "x a10000 32", "x a04000", "vdp",
              "x fffff8 16", "vram", "cram", "vsram", "vram fff0 64", "pal", "spr", "nt a", "nt b 1 1", "nt w 0 0 4 4",
              "z", "zd 0 8", "zx fff0 32", "help", "bl", "wl", "where", "info"] {
        assert!(!run(&mut d, c).is_empty(), "{c}");
    }
    for what in ["screen", "tiles", "sprites", "a", "b", "w"] {
        run(&mut d, &format!("png {what} {png}"));
        assert!(std::fs::read(&dump).unwrap().starts_with(b"\x89PNG"), "{what}");
    }
    std::fs::remove_file(&dump).unwrap();
    assert!(d.emu.save_state() == before);
}

fn registers(cpu: &Cpu) -> String { format!("{:?} {} {:?}", cpu.regs, cpu.cycles, cpu.pending_irq) }

fn check_reverse(rom: &[u8], warmup: u64) {
    let mut d = debugger(rom);
    run(&mut d, &format!("f {warmup}; pad start; f 2; s 777"));
    let (count, bt) = (d.tracker.count, run(&mut d, "bt"));
    let regs = registers(&d.emu.cpu);
    let ram = d.emu.bus.ram.clone();
    // Different input now must not affect the replay.
    run(&mut d, "s 5000; pad none; f 3; s 9");
    let n = d.tracker.count - count;
    run(&mut d, &format!("rs {n}"));
    assert_eq!(d.tracker.count, count);
    assert_eq!(registers(&d.emu.cpu), regs);
    assert!(d.emu.bus.ram == ram);
    assert_eq!(run(&mut d, "bt"), bt);
    assert_eq!(d.emu.p1.buttons, 0xFF);

    // From there the same frame ends in the same state as without debugging.
    run(&mut d, "f");
    let mut plain = boot(rom, None).unwrap();
    for _ in 0..warmup { plain.run_frame(); }
    plain.p1.buttons = 0x7F;
    for _ in 0..3 { plain.run_frame(); }
    assert!(d.emu.save_state() == plain.save_state());
    run(&mut d, "f 2; rf 2");
    assert!(d.emu.save_state() == plain.save_state());
    run(&mut d, "s 3; rf 0");
    assert!(d.emu.save_state() == plain.save_state());
}

#[test]
fn reverse_steps_and_frames_are_exact() { check_reverse(&program(), 4); }

#[test]
fn reverse_is_exact_on_a_real_game() {
    if let Some(rom) = real_rom() { check_reverse(&rom, 330); }
}

// ── Scripts, VDP and Z80 views ────────────────────────────────────────────────

#[test]
fn sourced_files_run_until_an_error() {
    let path = std::env::temp_dir().join(format!("geodbg-test-{}.txt", std::process::id()));
    let name = path.to_str().unwrap().to_string();
    std::fs::write(&path, "# comment\n\nu 216\nn\nbogus\ns\n").unwrap();
    let mut d = debugger(&program());
    let e = error(&mut d, &format!("source {name}"));
    check(&e, "line 5: unknown command 'bogus'");
    check(&d.out, "> u 216");
    assert_eq!(d.emu.cpu.regs.pc, 0x21A);
    std::fs::write(&path, format!("source {name}\n")).unwrap();
    check(&error(&mut d, &format!("source {name}")), "nested too deeply");
    std::fs::write(&path, "s\nq\ns\n").unwrap();
    assert_eq!(d.exec(&format!("source {name}")), Ok(Flow::Quit));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn vdp_views_decode() {
    let mut d = debugger(&vdp_program());
    run(&mut d, "f");
    let vdp = &mut d.emu.bus.vdp;
    for r in [0x8230, 0x8407, 0x857C, 0x8C81, 0x8D3F, 0x9001, 0x8B03] { vdp.write_ctrl(r); }
    vdp.vram.write_word(0xC000 + (2 * 64 + 3) * 2, 0xE8AB);
    for (i, w) in [0x0090, 0x0601, 0xF123, 0x00A0, 0x0080, 0x0000, 0x0001, 0x0080].iter().enumerate() {
        vdp.vram.write_word(0xF800 + i as u16 * 2, *w);
    }
    let v = run(&mut d, "vdp");
    for s in ["320x224, NTSC", "Plane A        $C000, 64x32", "Plane B        $E000", "Sprite table   $F800",
              "$FC00, per line", "auto-increment 2"] { check(&v, s); }
    check(&run(&mut d, "nt a 3 2"), "cell 3,2 at $C106 = $E8AB: tile $0AB (VRAM $1560), pal 3 P-H");
    check(&run(&mut d, "nt a 2 2 2 1"), "000:0--- 0AB:3P-H");
    let s = run(&mut d, "spr");
    check(&s, "   0     32    16  2x3   $123  pal 3 PV-");
    check(&s, "   1      0     0  1x1   $001  pal 0 ---");
    let p = run(&mut d, "pal");
    check(&p, "0EEE   000E   0000   0E00");
    check(&p, "FFFFFF FF0000 000000 0000FF");
    check(&run(&mut d, "cram 0 4"), "0E EE 00 0E");
}

#[test]
fn z80_disassembly_includes_operands() {
    let mut d = debugger(&program());
    let code = [0x31, 0x00, 0x1F, 0x3E, 0x05, 0x18, 0xFC, 0xDD, 0x36, 0x02, 0x7F, 0xC9,
                0x35, 0x00, 0x77, 0xDD, 0x7E, 0x05, 0xED, 0xB0, 0xC3, 0x34, 0x12, 0xCB, 0x46, 0xC7];
    d.emu.bus.apu.z80.bus.ram[..code.len()].copy_from_slice(&code);
    let out = run(&mut d, "zd 0 14");
    let lines: Vec<&str> = out.lines().collect();
    check(lines[0], "0000   31 00 1F     LD SP, 1f00h");
    check(lines[1], "0003   3E 05        LD A, 05h");
    check(lines[2], "0005   18 FC");
    check(lines[2], "; 0003");
    check(lines[3], "0007   DD 36 02 7F");
    check(lines[4], "000B   C9           RET");
    let starts: Vec<&str> = lines[4..].iter().map(|l| &l[4..8]).collect();
    assert_eq!(starts, ["000B", "000C", "000D", "000E", "000F", "0012", "0014", "0017", "0019", "001A"], "{out}");
    check(&run(&mut d, "z"), "held in reset");
}
