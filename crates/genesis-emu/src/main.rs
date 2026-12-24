//! Genesis emulator — main entry point: start-up and the window.
//!
//! Usage: genesis [rom.bin or directory] [--scale N] [--region J|U|E] [--debug]
//!                [--config PATH] [--write-config]
//!        genesis <rom.bin> --trace FRAMES [--wav out.wav] [--region J|U|E]   (headless)
//!
//! The region (E = PAL, 50 Hz) comes from the ROM header unless given. Settings
//! come from a configuration file (see `config`), except in headless runs.
//!
//! ROM list (without a ROM on the command line):
//!   Arrows, Page Up/Down, Home/End → Select
//!   Letters         → Search
//!   Enter           → Open
//!   Escape          → Clear the search, or go back; quits from the first folder
//!   Backspace       → Parent folder
//! A ROM or folder dropped onto the window opens too.
//!
//! All keys below can be changed in the configuration file.
//!
//! Controls (Player 1):
//!   Arrow keys      → D-pad
//!   Z / X / C       → A / B / C buttons
//!   A / S / D       → X / Y / Z buttons (6-button)
//!   Q               → Mode (6-button)
//!   Enter           → Start
//!
//! Controls (Player 2 — numpad):
//!   8/2/4/6         → Up/Down/Left/Right
//!   7 / 1 / 3       → A / B / C buttons
//!   0               → Start
//!
//! System:
//!   Escape          → Quit
//!   F3              → Leave the game for the ROM list
//!   F1              → Toggle debug overlay (register dump every VBlank)
//!   F2              → Save screenshot (screenshot.ppm)
//!
//! Save states (files next to the ROM, <rom>.st0 to <rom>.st9):
//!   0-9 (main row)  → Select slot
//!   F5 / F8         → Save / load the selected slot
//!
//! Speed (sound plays only at 100%):
//!   Backspace       → Rewind while held
//!   Tab             → Fast-forward while held (up to 4x)
//!   - / =           → Slower / faster (25%, 50%, 100%, 200%)
//!   P               → Pause
//!   N               → Advance one frame while paused (repeats while held)

mod app;
mod args;
mod audio;
mod browser;
mod config;
mod frontend;
mod keys;
mod screen;
mod slots;
mod speed;
mod trace;

use std::path::{Path, PathBuf};
use std::time::Instant;

use pixels::{Pixels, SurfaceTexture};
use winit::{
    dpi::LogicalSize,
    event::{ElementState, Event, KeyboardInput, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};

use app::{App, GameOptions};
use args::Args;
use config::Region;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = args::parse(&args).and_then(run);
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<(), String> {
    for option in &args.unknown { eprintln!("Unknown option {option} ignored"); }
    if args.help {
        println!("{}", args::USAGE);
        return Ok(());
    }
    if args.write_config {
        let path = config_path(&args).ok_or("No configuration directory found; use --config PATH")?;
        config::write_default(&path)?;
        println!("Wrote {}", path.display());
        return Ok(());
    }
    if let Some(frames) = args.trace { return run_trace(&args, frames) }

    let (config, problems) = match config_path(&args) {
        Some(path) => {
            let (config, problems) = config::load(&path, args.config.is_some());
            let name = |problem| format!("{}: {problem}", path.display());
            for problem in &problems { eprintln!("{}", name(problem)); }
            (config, problems)
        }
        None => Default::default(),
    };

    let region = match args.region {
        Some(code) => Region::try_from(code).map_err(|e| format!("--region: {e}"))?,
        None => config.region,
    };
    let options = GameOptions {
        region: region.code().map(String::from),
        volume: config.volume,
        rewind_budget: (config.rewind_memory_mb as usize) << 20,
        fast_forward: config.fast_forward_limit,
        debug: args.debug,
        diag_dump: args.diag_dump,
    };
    let scale = args.scale.unwrap_or(config.scale);
    let audio = Box::new(genesis_audio::open_default);
    let folder = match args.path {
        // Anything else has to be a ROM, or is an error.
        Some(path) if !Path::new(&path).is_dir() => Err(path),
        Some(dir) => Ok(dir.into()),
        None => Ok(config.rom_dir.unwrap_or_else(|| ".".into())),
    };
    let mut app = match folder {
        Ok(dir) => App::with_folder(&dir, options, config.keys, audio),
        Err(rom) => App::with_rom(Path::new(&rom), options, config.keys, audio)?,
    };
    if let Some(first) = problems.first() {
        let line = first.lines().next().unwrap_or_default();
        app.report(format!("Config: {line}"), Instant::now());
    }
    show(app, scale)
}

fn config_path(args: &Args) -> Option<PathBuf> {
    args.config.clone().or_else(|| config::default_path(|name| std::env::var_os(name)))
}

fn run_trace(args: &Args, frames: u64) -> Result<(), String> {
    let path = Path::new(args.path.as_ref().ok_or(args::USAGE)?);
    let bytes = app::read_rom(path)?;
    let mut emu = app::load_rom(path, &bytes, Box::new(genesis_audio::NullOut))?;
    if let Some(code) = &args.region {
        emu.force_region(code).map_err(|e| format!("--region: {e}"))?;
    }
    emu.diag_dump = args.diag_dump;
    trace::run(&mut emu, frames, args.debug, args.wav.as_deref());
    Ok(())
}

/// Open the window and run until it closes, which ends the process.
fn show(mut app: App, scale: u32) -> Result<(), String> {
    // Initial screen size (may change after ROM writes VDP registers)
    let init_w = 320u32;
    let init_h = 224u32;

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Genesis Emulator")
        .with_inner_size(LogicalSize::new(init_w * scale, init_h * scale))
        .with_resizable(false)
        .build(&event_loop)
        .map_err(|e| format!("Cannot open a window: {e}"))?;

    let sz = window.inner_size();
    let mut pixels = {
        let surface = SurfaceTexture::new(sz.width, sz.height, &window);
        Pixels::new(init_w, init_h, surface).map_err(|e| format!("Cannot draw: {e}"))?
    };
    let mut title = String::new();

    event_loop.run(move |event, _, control_flow| {
        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,
                WindowEvent::Focused(false) => app.focus_lost(),
                WindowEvent::DroppedFile(path) => app.open(&path, Instant::now()),

                // Synthetic presses report keys already down when the window gains
                // focus, such as the Tab of Alt+Tab.
                WindowEvent::KeyboardInput { is_synthetic: true, input: KeyboardInput {
                    state: ElementState::Pressed, ..
                }, .. } => {}

                WindowEvent::KeyboardInput { input: KeyboardInput {
                    virtual_keycode: Some(key), state, ..
                }, .. } => app.key(key, state == ElementState::Pressed, Instant::now()),

                WindowEvent::ReceivedCharacter(c) => app.text(c),
                _ => {}
            },

            Event::MainEventsCleared => {
                if *control_flow == ControlFlow::Exit { return }
                if app.wants_to_quit() {
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                if app.tick(Instant::now()) { window.request_redraw(); }
                let new_title = app.title();
                if new_title != title {
                    window.set_title(&new_title);
                    title = new_title;
                }
                *control_flow = app.deadline().map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
            }

            Event::RedrawRequested(_) => {
                let (w, h, picture) = app.picture((sz.width, sz.height));

                // Resize pixels surface if the picture size changed
                if pixels.texture().width() != w as u32 || pixels.texture().height() != h as u32 {
                    let _ = pixels.resize_buffer(w as u32, h as u32);
                }

                let frame = pixels.frame_mut();
                let copy_len = (w * h * 4).min(picture.len()).min(frame.len());
                frame[..copy_len].copy_from_slice(&picture[..copy_len]);

                if let Err(e) = pixels.render() {
                    eprintln!("Render error: {e}");
                    *control_flow = ControlFlow::Exit;
                }
            }

            // `run` ends the process without returning here, so do not rely on
            // `app` being dropped to save battery-backed memory.
            Event::LoopDestroyed => app.close_game(),

            _ => {}
        }
    });
}
