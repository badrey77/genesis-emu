//! `--diag-dump`: periodic PNG dumps of planes, tiles and sprites.

use std::{fs, time::{Duration, Instant}};

use genesis_vdp::Cram;

use crate::{emulator::Emulator, output::save_png_from_rgba_fb};

const DIAG_INTERVAL: Duration = Duration::from_secs(10);

fn put_rgba(buf: &mut [u8], w: u32, x: u32, y: u32, rgba: [u8; 4]) {
    let i = ((y * w + x) * 4) as usize;
    if i + 3 < buf.len() {
        buf[i..i + 4].copy_from_slice(&rgba);
    }
}

fn checker_rgba(x: u32, y: u32) -> [u8; 4] {
    if ((x / 8) ^ (y / 8)) & 1 == 0 {
        [32, 32, 32, 255]
    } else {
        [56, 56, 56, 255]
    }
}

fn raw_tile_debug_colour(idx: u8) -> [u8; 4] {
    // Synthetic diagnostic palette: shows raw 4-bit tile data even if CRAM is wrong.
    match idx & 0x0F {
        0x0 => [8,   8,   8,   255],
        0x1 => [255, 255, 255, 255],
        0x2 => [255, 0,   0,   255],
        0x3 => [0,   255, 0,   255],
        0x4 => [0,   0,   255, 255],
        0x5 => [255, 255, 0,   255],
        0x6 => [255, 0,   255, 255],
        0x7 => [0,   255, 255, 255],
        0x8 => [160, 160, 160, 255],
        0x9 => [255, 128, 0,   255],
        0xA => [128, 255, 0,   255],
        0xB => [0,   128, 255, 255],
        0xC => [128, 0,   255, 255],
        0xD => [255, 0,   128, 255],
        0xE => [0,   255, 128, 255],
        _   => [128, 128, 255, 255],
    }
}

impl Emulator {
    pub(crate) fn maybe_dump_diagnostics(&mut self) {
        if !self.diag_dump {
            return;
        }

        let now = Instant::now();
        if now >= self.diag_next_dump {
            self.dump_vdp_diagnostics();
            self.diag_next_dump = now + DIAG_INTERVAL;
        }
    }

    pub(crate) fn dump_vdp_diagnostics(&mut self) {
        if let Err(e) = fs::create_dir_all("diag") {
            eprintln!("[DIAG] failed to create diag directory: {e}");
            return;
        }

        let n = self.diag_seq;
        self.diag_seq += 1;

        let prefix = format!("diag/diag_{n:06}");

        self.save_png(&format!("{prefix}_screen.png"));
        self.save_raw_tile_atlas_png(&format!("{prefix}_tiles_raw.png"));
        self.save_bg_plane_png(
            &format!("{prefix}_plane_a.png"),
            self.bus.vdp.regs.plane_a_base(),
            self.bus.vdp.regs.plane_w().cells(),
            self.bus.vdp.regs.plane_h().cells(),
        );
        self.save_bg_plane_png(
            &format!("{prefix}_plane_b.png"),
            self.bus.vdp.regs.plane_b_base(),
            self.bus.vdp.regs.plane_w().cells(),
            self.bus.vdp.regs.plane_h().cells(),
        );
        self.save_bg_plane_png(
            &format!("{prefix}_window.png"),
            self.bus.vdp.regs.window_base(),
            self.bus.vdp.regs.window_width_cells(),
            32,
        );
        self.save_sprite_table_png(&format!("{prefix}_sprites.png"));

        eprintln!("[DIAG] dumped VDP diagnostics: {prefix}_*.png");
    }

    pub(crate) fn nametable_entry_pixel_rgba(&self, entry: u16, pixel_x: u8, pixel_y: u8) -> [u8; 4] {
        let priority = (entry >> 15) & 1;
        let palette  = ((entry >> 13) & 3) as usize;
        let vflip    = (entry >> 12) & 1 != 0;
        let hflip    = (entry >> 11) & 1 != 0;
        let tile_idx = (entry & 0x07FF) as u32;

        let tile_addr = (tile_idx * 32) as u16;
        let colour = self.bus.vdp.vram.tile_pixel(tile_addr, pixel_y, pixel_x, hflip, vflip);

        if colour == 0 {
            return [0, 0, 0, 255];
        }

        let cram_idx = palette * 16 + colour as usize;
        let mut rgba = Cram::to_rgba(self.bus.vdp.cram.0[cram_idx & 63]);

        // Tiny priority hint for diagnostics:
        // high-priority BG pixels get full alpha-equivalent brightness,
        // low-priority remains normal. Since PNG writer ignores alpha, keep RGB unchanged.
        if priority != 0 {
            rgba[3] = 255;
        }

        rgba
    }

    pub(crate) fn save_bg_plane_png(&self, path: &str, nt_base: u32, cells_w: u32, cells_h: u32) {
        let w = cells_w * 8;
        let h = cells_h * 8;

        let mut img = vec![0u8; (w * h * 4) as usize];

        for y in 0..h {
            for x in 0..w {
                put_rgba(&mut img, w, x, y, checker_rgba(x, y));
            }
        }

        for cell_y in 0..cells_h {
            for cell_x in 0..cells_w {
                let nt_addr = nt_base
                    .wrapping_add((cell_y * cells_w + cell_x) * 2) as u16;

                let entry = self.bus.vdp.vram.read_word(nt_addr);

                for py in 0..8u32 {
                    for px in 0..8u32 {
                        let rgba = self.nametable_entry_pixel_rgba(entry, px as u8, py as u8);
                        let dst_x = cell_x * 8 + px;
                        let dst_y = cell_y * 8 + py;
                        put_rgba(&mut img, w, dst_x, dst_y, rgba);
                    }
                }
            }
        }

        save_png_from_rgba_fb(path, &img, w, h);
    }

    pub(crate) fn save_raw_tile_atlas_png(&self, path: &str) {
        // Genesis VRAM has 64 KiB. Each 4bpp tile is 32 bytes.
        // 65536 / 32 = 2048 tiles.
        let tiles = 2048u32;
        let cols = 64u32;
        let rows = (tiles + cols - 1) / cols;

        let w = cols * 8;
        let h = rows * 8;
        let mut img = vec![0u8; (w * h * 4) as usize];

        for tile in 0..tiles {
            let tile_x = (tile % cols) * 8;
            let tile_y = (tile / cols) * 8;
            let tile_addr = (tile * 32) as u16;

            for py in 0..8u32 {
                for px in 0..8u32 {
                    let colour = self.bus.vdp.vram.tile_pixel(
                        tile_addr,
                        py as u8,
                        px as u8,
                        false,
                        false,
                    );

                    let rgba = raw_tile_debug_colour(colour);
                    put_rgba(&mut img, w, tile_x + px, tile_y + py, rgba);
                }
            }
        }

        save_png_from_rgba_fb(path, &img, w, h);
    }

    pub(crate) fn save_sprite_table_png(&self, path: &str) {
        let sprite_base = self.bus.vdp.regs.sprite_base() as u16;

        let cols = 10u32;
        let rows = 8u32;
        let slot_w = 40u32;
        let slot_h = 40u32;

        let w = cols * slot_w;
        let h = rows * slot_h;

        let mut img = vec![0u8; (w * h * 4) as usize];

        for y in 0..h {
            for x in 0..w {
                put_rgba(&mut img, w, x, y, checker_rgba(x, y));
            }
        }

        let mut idx = 0usize;
        let mut visible_slot = 0u32;
        let mut visited = [false; 80];

        loop {
            if idx >= 80 || visited[idx] {
                break;
            }

            visited[idx] = true;

            let entry_addr = sprite_base.wrapping_add(idx as u16 * 8);

            let word1 = self.bus.vdp.vram.read_word(entry_addr + 2);
            let attr  = self.bus.vdp.vram.read_word(entry_addr + 4);

            let h_cells = ((word1 >> 8) & 3) as u32 + 1;
            let w_cells = ((word1 >> 10) & 3) as u32 + 1;
            let link = (word1 & 0x7F) as usize;

            let palette  = ((attr >> 13) & 3) as usize;
            let vflip    = (attr >> 12) & 1 != 0;
            let hflip    = (attr >> 11) & 1 != 0;
            let tile_idx = (attr & 0x07FF) as u32;

            let slot_x = (visible_slot % cols) * slot_w + 4;
            let slot_y = (visible_slot / cols) * slot_h + 4;

            for cell_y in 0..h_cells {
                for cell_x in 0..w_cells {
                    let src_cell_x = if hflip { w_cells - 1 - cell_x } else { cell_x };
                    let src_cell_y = if vflip { h_cells - 1 - cell_y } else { cell_y };

                    let tile_offset = src_cell_x * h_cells + src_cell_y;
                    let tile_addr = ((tile_idx + tile_offset) * 32) as u16;

                    for py in 0..8u32 {
                        for px in 0..8u32 {
                            let src_px = if hflip { 7 - px } else { px };
                            let src_py = if vflip { 7 - py } else { py };

                            let colour = self.bus.vdp.vram.tile_pixel(
                                tile_addr,
                                src_py as u8,
                                src_px as u8,
                                false,
                                false,
                            );

                            if colour == 0 {
                                continue;
                            }

                            let cram_idx = palette * 16 + colour as usize;
                            let rgba = Cram::to_rgba(self.bus.vdp.cram.0[cram_idx & 63]);

                            let dst_x = slot_x + cell_x * 8 + px;
                            let dst_y = slot_y + cell_y * 8 + py;

                            if dst_x < w && dst_y < h {
                                put_rgba(&mut img, w, dst_x, dst_y, rgba);
                            }
                        }
                    }
                }
            }

            visible_slot += 1;

            if link == 0 || visible_slot >= 80 {
                break;
            }

            idx = link;
        }

        save_png_from_rgba_fb(path, &img, w, h);
    }
}
