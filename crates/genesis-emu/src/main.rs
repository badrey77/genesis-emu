//! Genesis emulator — main entry point.
//!
//! Usage: genesis <rom.bin> [--scale N] [--debug]
//!        genesis <rom.bin> --trace FRAMES [--wav out.wav]   (headless)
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
//!   F1              → Toggle debug overlay (register dump every VBlank)
//!   F2              → Save screenshot (screenshot.ppm)

mod diag;
mod emulator;
mod output;
mod state;

use std::time::Instant;

use genesis_audio::AudioOut;
use pixels::{Pixels, SurfaceTexture};
use winit::{
    dpi::LogicalSize,
    event::{ElementState, Event, KeyboardInput, VirtualKeyCode, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};

use emulator::Emulator;
use output::save_wav;

fn set_bit(byte: &mut u8, bit: u8, pressed: bool) {
    if pressed { *byte &= !(1 << bit); }
    else       { *byte |=   1 << bit;  }
}

// ── Main ───────────────────────────────────────────────────────────────────────

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: genesis <rom.bin> [--scale N] [--debug]");
        std::process::exit(1);
    }

    let rom_path = &args[1];
    let scale    = args.iter().position(|a| a == "--scale")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(2);
    let debug_flag = args.contains(&"--debug".to_string());

    let diag_dump_flag = args.contains(&"--diag-dump".to_string());

    let rom_bytes = std::fs::read(rom_path).unwrap_or_else(|e| {
        eprintln!("Cannot read {rom_path}: {e}");
        std::process::exit(1);
    });

    // Derive SRAM save path: same as ROM path with .srm extension
    let sram_path = {
        let p = std::path::Path::new(rom_path);
        Some(p.with_extension("srm").to_string_lossy().into_owned())
    };

    // Choose audio backend: silence for headless trace, real device otherwise.
    let audio: Box<dyn AudioOut> = if args.contains(&"--trace".to_string()) {
        Box::new(genesis_audio::NullOut)
    } else {
        genesis_audio::open_default()
    };

    let mut emu = Emulator::new(&rom_bytes, sram_path, audio).unwrap_or_else(|e| {
        eprintln!("ROM load error: {e}");
        std::process::exit(1);
    });
    emu.debug = debug_flag;

    emu.diag_dump = diag_dump_flag;

    // Headless trace mode: run N frames and dump state
    if args.contains(&"--trace".to_string()) {
        let frames = args.iter().position(|a| a == "--trace")
            .and_then(|i| args.get(i+1))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(10);
        println!("Running {frames} frames in headless trace mode...");
        let wav_path = args.iter().position(|a| a == "--wav").and_then(|i| args.get(i + 1));
        emu.wav = wav_path.map(|_| Vec::new());
        emu.debug = true; // surface CPU errors in trace mode

        #[derive(Clone, Copy, PartialEq, Eq)]
        struct CpuProgressSignature {
            pc: u32,
            d0: u32,
            d1: u32,
            a0: u32,
            sr: u16,
        }

        let mut last_cpu_signature: Option<CpuProgressSignature> = None;
        let mut stuck_count = 0u32;

        for f in 0..frames {
            emu.run_frame();

            let r = &emu.cpu.regs;
            let pc = r.pc;

            let cpu_signature = CpuProgressSignature {
                pc,
                d0: r.d[0],
                d1: r.d[1],
                a0: r.a[0],
                sr: r.sr.bits(),
            };

            if Some(cpu_signature) == last_cpu_signature {
                stuck_count += 1;
            } else {
                stuck_count = 0;
                last_cpu_signature = Some(cpu_signature);
            }

            if stuck_count == 60 {
                println!(
                    "  [WARN] CPU execution state unchanged for {stuck_count} frames at ${pc:06X}"
                );
            }

            if debug_flag {
                emu.bus.vdp.print_diag();
                emu.bus.vdp.print_scroll_diag();
            }
            let vram_sum: u64 = emu.bus.vdp.vram.0.iter().map(|&b| b as u64).sum();
            let cram_sum: u64 = emu.bus.vdp.cram.0.iter().map(|&w| w as u64).sum();
            println!("  [CHK] vram_sum={vram_sum} cram_sum={cram_sum}");
            println!("Frame {f:4}: PC={pc:06X} D0={:08X} D1={:08X} SR={:04X}  \
          VDP_scan={:3} display={} halted={}  \
          VDP_R0={:02X} R1={:02X} R12={:02X} STATUS={:04X}  \
          Z80_busreq={} Z80_reset={} Z80_PC={:04X}",
                     r.d[0], r.d[1], r.sr.bits(),
                     emu.bus.vdp.scanline,
                     emu.bus.vdp.regs.display_enabled(),
                     emu.cpu.halted,
                     emu.bus.vdp.regs.raw[0],
                     emu.bus.vdp.regs.raw[1],
                     emu.bus.vdp.regs.raw[12],
                     emu.bus.vdp.status_peek(),
                     emu.bus.apu.bus_req,
                     emu.bus.apu.in_reset,
                     emu.bus.apu.z80.pc());
        }

        emu.save_screenshot("trace.ppm");
        emu.save_bmp("trace.bmp");
        emu.save_png("trace.png");
        if let (Some(path), Some(samples)) = (wav_path, &emu.wav) {
            if let Err(e) = save_wav(path, samples, emu.audio.sample_rate()) {
                eprintln!("WAV save failed: {e}");
            }
        }
        return;
    }

    // Initial screen size (may change after ROM writes VDP registers)
    let init_w = 320u32;
    let init_h = 224u32;

    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Genesis Emulator")
        .with_inner_size(LogicalSize::new(init_w * scale, init_h * scale))
        .with_resizable(false)
        .build(&event_loop)
        .unwrap();

    let mut pixels = {
        let sz = window.inner_size();
        let surface = SurfaceTexture::new(sz.width, sz.height, &window);
        Pixels::new(init_w, init_h, surface).unwrap()
    };

    let mut last_frame = Instant::now();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Poll;

        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => *control_flow = ControlFlow::Exit,

                WindowEvent::KeyboardInput { input: KeyboardInput {
                    virtual_keycode: Some(key),
                    state,
                    ..
                }, .. } => {
                    let pressed = state == ElementState::Pressed;
                    match key {
                        // Player 1 — D-pad (arrow keys)
                        VirtualKeyCode::Up    => set_bit(&mut emu.p1.buttons, 0, pressed),
                        VirtualKeyCode::Down  => set_bit(&mut emu.p1.buttons, 1, pressed),
                        VirtualKeyCode::Left  => set_bit(&mut emu.p1.buttons, 2, pressed),
                        VirtualKeyCode::Right => set_bit(&mut emu.p1.buttons, 3, pressed),
                        // Player 1 — face buttons
                        VirtualKeyCode::X     => set_bit(&mut emu.p1.buttons, 4, pressed), // B
                        VirtualKeyCode::C     => set_bit(&mut emu.p1.buttons, 5, pressed), // C
                        VirtualKeyCode::Z     => set_bit(&mut emu.p1.buttons, 6, pressed), // A
                        VirtualKeyCode::Return => set_bit(&mut emu.p1.buttons, 7, pressed), // Start
                        // Player 1 — 6-button extras
                        VirtualKeyCode::D     => set_bit(&mut emu.p1.buttons6, 0, pressed), // Z-btn
                        VirtualKeyCode::S     => set_bit(&mut emu.p1.buttons6, 1, pressed), // Y
                        VirtualKeyCode::A     => set_bit(&mut emu.p1.buttons6, 2, pressed), // X
                        VirtualKeyCode::Q     => set_bit(&mut emu.p1.buttons6, 3, pressed), // Mode
                        // Player 2 — numpad D-pad
                        VirtualKeyCode::Numpad8 => set_bit(&mut emu.p2.buttons, 0, pressed),
                        VirtualKeyCode::Numpad2 => set_bit(&mut emu.p2.buttons, 1, pressed),
                        VirtualKeyCode::Numpad4 => set_bit(&mut emu.p2.buttons, 2, pressed),
                        VirtualKeyCode::Numpad6 => set_bit(&mut emu.p2.buttons, 3, pressed),
                        // Player 2 — face buttons
                        VirtualKeyCode::Numpad1 => set_bit(&mut emu.p2.buttons, 4, pressed), // B
                        VirtualKeyCode::Numpad3 => set_bit(&mut emu.p2.buttons, 5, pressed), // C
                        VirtualKeyCode::Numpad7 => set_bit(&mut emu.p2.buttons, 6, pressed), // A
                        VirtualKeyCode::Numpad0 => set_bit(&mut emu.p2.buttons, 7, pressed), // Start
                        // System
                        VirtualKeyCode::Escape => *control_flow = ControlFlow::Exit,
                        VirtualKeyCode::F1 => emu.debug = !emu.debug,
                        VirtualKeyCode::F2 => emu.save_screenshot("screenshot.ppm"),
                        _ => {}
                    }
                }
                _ => {}
            },

            Event::MainEventsCleared => {
                let now = Instant::now();
                if now.duration_since(last_frame) >= emu.frame_duration() {
                    last_frame = now;

                    // Run one frame
                    emu.run_frame();

                    emu.maybe_dump_diagnostics();

                    // Copy VDP framebuffer → pixels buffer
                    let vdp_w = emu.bus.vdp.screen_width() as usize;
                    let vdp_h = emu.bus.vdp.screen_height() as usize;
                    let vdp_fb = &emu.bus.vdp.framebuffer;

                    // Resize pixels surface if VDP dimensions changed
                    if pixels.texture().width()  != vdp_w as u32
                    || pixels.texture().height() != vdp_h as u32 {
                        let _ = pixels.resize_buffer(vdp_w as u32, vdp_h as u32);
                    }

                    let frame = pixels.frame_mut();
                    let copy_len = (vdp_w * vdp_h * 4).min(vdp_fb.len()).min(frame.len());
                    frame[..copy_len].copy_from_slice(&vdp_fb[..copy_len]);

                    // Render to window
                    if let Err(e) = pixels.render() {
                        eprintln!("Render error: {e}");
                        *control_flow = ControlFlow::Exit;
                    }

                    window.request_redraw();
                }
            }

            _ => {}
        }
    });
}
