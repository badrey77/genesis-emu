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
//!   F4 / F11        → Menu / full screen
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
//!   Escape          → Menu, which pauses the game; so does the right mouse button
//!   H               → List of shortcuts
//!   F3              → Leave the game for the ROM list
//!   F1              → Toggle debug overlay (register dump every VBlank)
//!   F2              → Save screenshot (<rom>-1.png and so on, next to the ROM)
//!   F11             → Full screen
//!   , / . / M       → Quieter / louder / mute
//!
//! Save states (files next to the ROM, <rom>.st0 to <rom>.st9):
//!   0-9 (main row)  → Select slot
//!   F6 / F7         → Previous / next slot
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
mod menu;
mod screen;
mod slots;
mod speed;
mod trace;

use std::path::{Path, PathBuf};
use std::time::Instant;

use pixels::{wgpu::Backends, Pixels, PixelsBuilder, SurfaceTexture};
use winit::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Event, KeyboardInput, MouseButton, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::{Fullscreen, Window, WindowBuilder},
};

use app::{App, GameOptions, View};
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

    let config_path = config_path(&args);
    let region = match args.region {
        Some(code) => Region::try_from(code).map_err(|e| format!("--region: {e}"))?,
        None => config.region,
    };
    let options = GameOptions {
        region,
        volume: config.volume,
        rewind_budget: (config.rewind_memory_mb as usize) << 20,
        fast_forward: config.fast_forward_limit,
        debug: args.debug,
        diag_dump: args.diag_dump,
    };
    let view = View {
        scale: args.scale.unwrap_or(config.scale),
        // Asking for a size means a window.
        fullscreen: config.fullscreen && args.scale.is_none(),
    };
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
    app.view = view;
    app.config_path = config_path;
    if let Some(first) = problems.first() {
        let line = first.lines().next().unwrap_or_default();
        app.report(format!("Config: {line}"), Instant::now());
    }
    show(app)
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

/// Window size for a `scale` from the settings on a display with a scale factor
/// such as 1.5. Pictures are enlarged by whole numbers only, so other sizes
/// would leave borders.
fn window_size(scale: u32, factor: f64) -> PhysicalSize<u32> {
    let zoom = ((f64::from(scale) * factor) as u32).max(1);
    PhysicalSize::new(320 * zoom, 224 * zoom)
}

/// The largest scale whose window fits the screen, but at least 1. Leaves room
/// for a title bar and a task bar.
fn max_scale(screen: PhysicalSize<u32>, factor: f64) -> u32 {
    let bars = (80.0 * factor) as u32;
    (1..=16).rev().find(|&scale| {
        let size = window_size(scale, factor);
        size.width <= screen.width && size.height + bars <= screen.height
    }).unwrap_or(1)
}

fn open_pixels(width: u32, height: u32, window: &Window) -> Result<Pixels, pixels::Error> {
    let size = window.inner_size();
    let builder = || PixelsBuilder::new(
        width, height, SurfaceTexture::new(size.width, size.height, window));
    // With Vulkan on Windows, screen captures of a full-screen game stand still.
    if cfg!(windows) && std::env::var_os("WGPU_BACKEND").is_none() {
        if let Ok(pixels) = builder().wgpu_backend(Backends::DX12).build() { return Ok(pixels) }
    }
    builder().build()
}

/// Open the window and run until it closes, which ends the process.
fn show(mut app: App) -> Result<(), String> {
    // Initial screen size (may change after ROM writes VDP registers)
    let init_w = 320u32;
    let init_h = 224u32;

    let borderless = |on: bool| on.then_some(Fullscreen::Borderless(None));
    let mut view = app.view;
    let mut pointer_hidden = false;
    let mut pointer = PhysicalPosition::new(-1.0, -1.0);

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Genesis Emulator")
        .with_inner_size(LogicalSize::new(init_w * view.scale, init_h * view.scale))
        .with_fullscreen(borderless(view.fullscreen))
        .with_resizable(false)
        .build(&event_loop)
        .map_err(|e| format!("Cannot open a window: {e}"))?;

    if !view.fullscreen { window.set_inner_size(window_size(view.scale, window.scale_factor())); }
    if let Some(monitor) = window.current_monitor() {
        app.max_scale = max_scale(monitor.size(), monitor.scale_factor());
    }

    let mut sz = window.inner_size();
    let mut pixels =
        open_pixels(init_w, init_h, &window).map_err(|e| format!("Cannot draw: {e}"))?;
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

                WindowEvent::CursorMoved { position, .. } => {
                    pointer = position;
                    if let Ok((x, y)) = pixels.window_pos_to_pixel(position.into()) {
                        app.mouse_moved(x, y);
                    }
                }
                WindowEvent::MouseInput { state: ElementState::Pressed, button, .. } => match button {
                    MouseButton::Left => {
                        app.click(pixels.window_pos_to_pixel(pointer.into()).ok(), Instant::now());
                    }
                    MouseButton::Right => app.toggle_menu(),
                    _ => {}
                },

                // A minimized window has no size.
                WindowEvent::Resized(new) if new.width > 0 && new.height > 0 => {
                    match pixels.resize_surface(new.width, new.height) {
                        Ok(()) => sz = new,
                        Err(e) => eprintln!("Cannot resize: {e}"),
                    }
                    window.request_redraw();
                }
                _ => {}
            },

            Event::MainEventsCleared => {
                if *control_flow == ControlFlow::Exit { return }
                if app.wants_to_quit() {
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                if app.tick(Instant::now()) { window.request_redraw(); }
                if app.view != view {
                    let old = std::mem::replace(&mut view, app.view);
                    if view.fullscreen != old.fullscreen {
                        window.set_fullscreen(borderless(view.fullscreen));
                    }
                    if !view.fullscreen {
                        window.set_inner_size(window_size(view.scale, window.scale_factor()));
                     }
                }
                if app.hides_pointer() != pointer_hidden {
                    pointer_hidden = !pointer_hidden;
                    window.set_cursor_visible(!pointer_hidden);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_fit_the_picture_and_the_screen() {
        let width = |scale, factor| window_size(scale, factor).width / 320;
        assert_eq!([1, 2, 3, 4].map(|scale| width(scale, 1.0)), [1, 2, 3, 4]);
        assert_eq!([1, 2, 3, 4].map(|scale| width(scale, 1.5)), [1, 3, 4, 6]);
        assert_eq!(width(1, 0.5), 1);
        assert_eq!(max_scale(PhysicalSize::new(2560, 1600), 1.5), 4);
        assert_eq!(max_scale(PhysicalSize::new(1920, 1080), 1.0), 4);
        assert_eq!(max_scale(PhysicalSize::new(200, 100), 1.0), 1);
    }
}
