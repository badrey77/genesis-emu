//! Headless trace mode: run some frames, print the machine state after each and
//! write the last picture to `trace.*` in the current directory.

use genesis_machine::{output::save_wav, Emulator};

pub(crate) fn run(emu: &mut Emulator, frames: u64, vdp_diag: bool, wav_path: Option<&str>) {
    println!("Running {frames} frames in headless trace mode...");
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

        if vdp_diag {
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
}
