//! geodbg: a debugger for Genesis / Mega Drive games.
//!
//! It runs the complete machine of `genesis-machine`, so games behave exactly
//! as they do in the emulator. Type `help` at the prompt for the commands.

mod interrupt;
mod monitor;
mod parse;
mod session;
mod view;

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

use genesis_core::rom::Rom;
use genesis_disasm::decode::disassemble_range;

use session::{Debugger, Flow};

const USAGE: &str = "\
Usage: geodbg ROM [options]
  (none)             read commands from the keyboard, or from piped input
  --script FILE      run the commands in FILE, then exit
  -e COMMAND         run COMMAND, then exit; may be repeated
  --limit N          stop any command after N frames (default: no limit at the
                     keyboard, 3600 otherwise; 0 for no limit)
  --region J|U|E     console region, instead of the one in the ROM header
  --info             print the ROM header and vectors
  --disasm           disassemble from the entry point
  --disasm-at ADDR   disassemble at a hex address
Without a keyboard, the exit code is 1 if any command failed.";

/// So that a script that never reaches its breakpoint still ends.
const SCRIPT_FRAME_LIMIT: u64 = 3600;

enum Mode { Prompt, Script(String), Commands(Vec<String>), Info, Disasm(Option<u32>) }

struct Options { rom: String, mode: Mode, limit: Option<u64>, region: Option<String> }

fn options(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut args = args;
    let (mut rom, mut mode, mut limit, mut region) = (None, Mode::Prompt, None, None);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--script" => mode = Mode::Script(value()?),
            "-e" => {
                let command = value()?;
                match &mut mode {
                    Mode::Commands(list) => list.push(command),
                    _ => mode = Mode::Commands(vec![command]),
                }
            }
            "--limit" => limit = Some(parse::count(&value()?)?),
            "--region" => region = Some(value()?),
            "--info" => mode = Mode::Info,
            "--disasm" => mode = Mode::Disasm(None),
            "--disasm-at" => mode = Mode::Disasm(Some(parse::hex(&value()?)?)),
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ if rom.is_none() => rom = Some(arg),
            _ => return Err(format!("unexpected argument {arg}")),
        }
    }
    Ok(Options { rom: rom.ok_or("no ROM given")?, mode, limit, region })
}

fn main() -> ExitCode {
    let options = match options(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match run(options) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("geodbg: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Returns whether every command succeeded.
fn run(o: Options) -> Result<bool, String> {
    let bytes = std::fs::read(&o.rom).map_err(|e| format!("cannot read {}: {e}", o.rom))?;
    match o.mode {
        Mode::Info => {
            let mut out = String::new();
            view::rom_info(&mut out, &Rom::load(&bytes).map_err(|e| e.to_string())?);
            print(&out);
            return Ok(true);
        }
        Mode::Disasm(at) => {
            let rom = Rom::load(&bytes).map_err(|e| e.to_string())?;
            let at = at.unwrap_or_else(|| rom.data.get(4..8)
                .map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap())));
            let code = rom.data.get(at as usize..).ok_or("address is outside the ROM")?;
            let lines: Vec<_> = disassemble_range(code, at, 32).iter().map(view::disasm_line).collect();
            print(&format!("{}\n", lines.join("\n")));
            return Ok(true);
        }
        _ => {}
    }

    let mut dbg = Debugger::new(&bytes, o.region)?;
    let interactive = matches!(o.mode, Mode::Prompt) && io::stdin().is_terminal();
    dbg.frame_limit = o.limit.unwrap_or(if interactive { 0 } else { SCRIPT_FRAME_LIMIT });
    dbg.colour = io::stdout().is_terminal();
    dbg.sink = Some(print);
    interrupt::install();

    Ok(match o.mode {
        Mode::Script(path) => execute(&mut dbg, &format!("source {path}")).0,
        Mode::Commands(list) => {
            let mut ok = true;
            for command in list {
                print(&format!("> {command}\n"));
                let (succeeded, flow) = execute(&mut dbg, &command);
                ok &= succeeded;
                if flow == Flow::Quit { break; }
            }
            ok
        }
        _ => prompt(&mut dbg, interactive) || interactive,
    })
}

/// Execute one command and print its output.
fn execute(dbg: &mut Debugger, command: &str) -> (bool, Flow) {
    let result = dbg.exec(command);
    print(&std::mem::take(&mut dbg.out));
    result.map_or_else(
        |e| { print(&format!("  Error: {e}\n")); (false, Flow::Continue) },
        |flow| (true, flow),
    )
}

/// Returns whether every command succeeded.
fn prompt(dbg: &mut Debugger, interactive: bool) -> bool {
    print(&format!("geodbg: {}. Type 'help' for commands.\n", dbg.emu.bus.rom.header.overseas_name.trim()));
    execute(dbg, "d 6");
    let mut last = String::new();
    let mut ok = true;
    loop {
        print("geodbg> ");
        let mut line = String::new();
        match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = line.trim();
        if !interactive { print(&format!("{line}\n")); }
        // An empty line repeats the last command, but only for a person.
        if !line.is_empty() { last = line.to_string(); } else if !interactive { continue; }
        let (succeeded, flow) = execute(dbg, &last);
        ok &= succeeded;
        if flow == Flow::Quit { break; }
    }
    print("\n");
    ok
}

/// Unlike `print!`, does not panic when the reader has gone away.
fn print(text: &str) {
    let mut out = io::stdout().lock();
    if out.write_all(text.as_bytes()).and_then(|()| out.flush()).is_err() { std::process::exit(1); }
}
