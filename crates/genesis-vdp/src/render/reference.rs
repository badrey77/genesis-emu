//! The original pixel-by-pixel renderer, kept to check the optimized one against.

use super::*;

impl Vdp {
    pub(super) fn reference_render_scanline(&mut self, line: u32) {
        let w = self.screen_w as usize;
        let row_start = line as usize * w;
        let shi_active = self.regs.mode4().contains(Mode4::SHI);

        // 1. Fill with background colour (overwritten in step 6 when SHI active)
        // Use to_rgba directly — backdrop colour index 0 is NOT transparent.
        let bg_idx = (self.regs.bg_palette() as usize * 16 + self.regs.bg_colour() as usize) & 63;
        let bg_col = Cram::to_rgba(self.cram.0[bg_idx]);
        for px in 0..w {
            let i = (row_start + px) * 4;
            if i + 3 < self.framebuffer.len() {
                self.framebuffer[i..i+4].copy_from_slice(&bg_col);
            }
        }

        if !self.regs.display_enabled() { return; }

        // Layer buffer: (priority, palette, colour_idx)
        // priority: 0 = bg, 1 = low-priority, 2 = high-priority
        let mut layer: Vec<(u8, u8, u8)> = vec![(0, 0, 0); w];
        // Shadow/highlight state per pixel (empty slice when SHI inactive = zero overhead)
        // Values: SHI_SHADOW=0 (default), SHI_NORMAL=1, SHI_HIGHLIGHT=2
        let mut shi: Vec<u8> = if shi_active { vec![SHI_SHADOW; w] } else { Vec::new() };

        // 2. Plane B — always full width
        self.reference_render_plane(line, false, &mut layer, None, &mut shi);
        // 3. Plane A — skip window region
        let win = self.window_coverage(line);
        self.reference_render_plane(line, true, &mut layer, win, &mut shi);
        // 4. Window
        if let Some((x0, x1)) = win {
            self.reference_render_window(line, &mut layer, x0, x1, &mut shi);
        }
        // 5. Sprites
        self.reference_render_sprites(line, &mut layer, &mut shi);

        // 6. Write layer to framebuffer (with SHI brightness transform when active)
        for px in 0..w {
            let (_, pal, col) = layer[px];
            let rgba = if col != 0 {
                self.cram.get_rgba(pal, col)
            } else if shi_active {
                bg_col  // background pixel: still gets SHI treatment
            } else {
                continue; // background already filled in step 1
            };
            let final_rgba = if shi_active { apply_shi(rgba, shi[px]) } else { rgba };
            let i = (row_start + px) * 4;
            if i + 3 < self.framebuffer.len() {
                self.framebuffer[i..i+4].copy_from_slice(&final_rgba);
            }
        }

        // 7. Column-0 blanking: leftmost 8 pixels → background (shadow-adjusted if SHI)
        if self.regs.mode1().contains(Mode1::COL0_BLANK) {
            let col0 = if shi_active { apply_shi(bg_col, SHI_SHADOW) } else { bg_col };
            for px in 0..8usize {
                let i = (row_start + px) * 4;
                if i + 3 < self.framebuffer.len() {
                    self.framebuffer[i..i+4].copy_from_slice(&col0);
                }
            }
        }
    }

    /// Render one scroll plane (A or B) for one scanline into layer buffer.
    /// `skip`: optional pixel range `[x0, x1)` to leave untouched (used to exclude
    /// the window region when rendering plane A).

    fn reference_render_plane(
        &self,
        line: u32,
        plane_a: bool,
        layer: &mut [(u8, u8, u8)],
        skip: Option<(usize, usize)>,
        shi: &mut [u8],
    ) {
        let w = self.screen_w as usize;

        let plane_base = if plane_a {
            self.regs.plane_a_base()
        } else {
            self.regs.plane_b_base()
        };

        let plane_w = self.regs.plane_w().cells();
        let plane_h = self.regs.plane_h().cells();

        for px in 0..w {
            if let Some((sx0, sx1)) = skip {
                if px >= sx0 && px < sx1 {
                    continue;
                }
            }

            let hscroll = self.get_hscroll(plane_a, line);
            let vscroll = self.get_vscroll(plane_a, px as u32);

            let scrolled_x =
                ((px as u32).wrapping_sub(hscroll)) % (plane_w * 8);

            let scrolled_y =
                (line.wrapping_add(vscroll)) % (plane_h * 8);

            let cell_x = scrolled_x / 8;
            let cell_y = scrolled_y / 8;
            let pixel_x = (scrolled_x % 8) as u8;
            let pixel_y = (scrolled_y % 8) as u8;

            let nt_idx = cell_y * plane_w + cell_x;
            let nt_addr = (plane_base as u16).wrapping_add((nt_idx as u16) * 2);
            let entry = self.vram.read_word(nt_addr);

            let priority = ((entry >> 15) & 1) as u8;
            let palette  = ((entry >> 13) & 3) as u8;
            let vflip    = (entry >> 12) & 1 != 0;
            let hflip    = (entry >> 11) & 1 != 0;
            let tile_idx = (entry & 0x07FF) as u32;

            let tile_addr = (tile_idx * 32) as u16;
            let colour = self.vram.tile_pixel(tile_addr, pixel_y, pixel_x, hflip, vflip);

            if colour != 0 {
                let new_prio = match (plane_a, priority != 0) {
                    (false, false) => PRIO_PLANE_B_LO,
                    (true,  false) => PRIO_PLANE_A_LO,
                    (false, true)  => PRIO_PLANE_B_HI,
                    (true,  true)  => PRIO_PLANE_A_HI,
                };

                if new_prio > layer[px].0 {
                    layer[px] = (new_prio, palette, colour);

                    if priority != 0 && !shi.is_empty() {
                        shi[px] = SHI_NORMAL;
                    }
                }
            }
        }
    }

    /// Render the window plane into `layer` for the pixel range `[x0, x1)`.
    /// The window is non-scrolling: pixel `px` maps directly to cell `px/8`.
    fn reference_render_window(&self, line: u32, layer: &mut [(u8, u8, u8)], x0: usize, x1: usize, shi: &mut [u8]) {
        let win_base = self.regs.window_base() as u16;
        let win_w    = self.regs.window_width_cells();
        let cell_y   = line / 8;
        let pixel_y  = (line % 8) as u8;

        for px in x0..x1 {
            let cell_x  = (px as u32) / 8;
            let pixel_x = (px % 8) as u8;

            let nt_idx  = (cell_y * win_w + cell_x) as u16;
            let nt_addr = win_base.wrapping_add(nt_idx * 2);
            let entry   = self.vram.read_word(nt_addr);

            let priority = ((entry >> 15) & 1) as u8;
            let palette  = ((entry >> 13) & 3) as u8;
            let vflip    = (entry >> 12) & 1 != 0;
            let hflip    = (entry >> 11) & 1 != 0;
            let tile_idx = (entry & 0x07FF) as u32;

            let colour = self.vram.tile_pixel((tile_idx * 32) as u16, pixel_y, pixel_x, hflip, vflip);

            // Same priority logic as reference_render_plane: only overwrite lower-priority content.
            // Transparent window pixels leave plane B content intact.
            if colour != 0 {
                let new_prio = if priority != 0 {
                    PRIO_PLANE_A_HI
                } else {
                    PRIO_PLANE_A_LO
                };

                if new_prio > layer[px].0 {
                    layer[px] = (new_prio, palette, colour);

                    if priority != 0 && !shi.is_empty() {
                        shi[px] = SHI_NORMAL;
                    }
                }
            }
        }
    }

    /// Render sprites for one scanline.
    fn reference_render_sprites(&mut self, line: u32, layer: &mut [(u8, u8, u8)], shi: &mut [u8]) {
        let sprite_base = self.regs.sprite_base() as u16;
        let w = self.screen_w as usize;
        let mut sprites_this_line = 0u32;
        let mut pixels_this_line  = 0u32;
        let max_sprites = if self.regs.is_h40() { 20 } else { 16 };
        let max_pixels  = if self.regs.is_h40() { 320 } else { 256 };

        // Walk sprite list (max 80 sprites, terminated by link=0 or after 80)
        let mut idx = 0usize;
        let mut visited = [false; 80];

        loop {
            if idx >= 80 || visited[idx] { break; }
            visited[idx] = true;

            let entry_addr = sprite_base.wrapping_add(idx as u16 * 8);
            // Word 0: Y pos (top of sprite − 128)
            let y_raw  = self.vram.read_word(entry_addr) & 0x1FF;
            let y_top  = y_raw as i32 - 128;
            // Word 1: size & link
            let word1  = self.vram.read_word(entry_addr + 2);
            let h_cells = ((word1 >> 8) & 3) as i32 + 1; // 1–4 cells
            let w_cells = ((word1 >> 10) & 3) as i32 + 1;
            let link    = (word1 & 0x7F) as usize;
            // Word 2: attributes (priority, palette, flip, tile)
            let attr   = self.vram.read_word(entry_addr + 4);
            let priority = ((attr >> 15) & 1) as u8;
            let palette  = ((attr >> 13) & 3) as u8;
            let vflip    = (attr >> 12) & 1 != 0;
            let hflip    = (attr >> 11) & 1 != 0;
            let tile_idx = (attr & 0x07FF) as u32;
            // Word 3: X pos − 128
            let x_raw  = self.vram.read_word(entry_addr + 6) & 0x1FF;
            let x_left = x_raw as i32 - 128;

            let y_bottom = y_top + h_cells * 8;
            let line_i = line as i32;

            if line_i >= y_top && line_i < y_bottom {
                // Sprite masking: the first sprite visible on this line with X=0
                // suppresses all sprites for the remainder of the line.
                if sprites_this_line == 0 && x_raw == 0 {
                    return;
                }

                sprites_this_line += 1;
                if sprites_this_line > 64 {
                    self.status |= STATUS_SOVR; // sprite overflow
                }

                let sprite_row = if vflip {
                    h_cells * 8 - 1 - (line_i - y_top)
                } else {
                    line_i - y_top
                };
                let tile_row_in_sprite = (sprite_row / 8) as u32;
                let pixel_y = (sprite_row % 8) as u8;

                for cw in 0..w_cells as u32 {
                    let tile_col = if hflip { w_cells as u32 - 1 - cw } else { cw };
                    // Tiles are stored column-major within a sprite
                    let tile_offset = tile_col * h_cells as u32 + tile_row_in_sprite;
                    let tile = tile_idx + tile_offset;
                    let tile_addr = (tile * 32) as u16;

                    for px in 0..8u32 {
                        let screen_x = x_left + (cw as i32) * 8 + px as i32;
                        if screen_x < 0 || screen_x >= w as i32 { continue; }

                        let pixel_x = if hflip { 7 - px as u8 } else { px as u8 };
                        let colour = self.vram.tile_pixel(tile_addr, pixel_y, pixel_x, false, false);

                        if colour != 0 {
                            pixels_this_line += 1;
                            if pixels_this_line > max_pixels {
                                self.status |= STATUS_SOVR;
                                continue;
                            }

                            let sx = screen_x as usize;

                            // SHI operator sprites (palette 3, colour 14/15): modify
                            // shadow state for the underlying pixel but are not drawn.
                            if !shi.is_empty() && palette == 3 && (colour == 14 || colour == 15) {
                                shi[sx] = if colour == 14 { SHI_HIGHLIGHT } else { SHI_SHADOW };
                                continue;
                            }

                            let existing = layer[sx];

                            if existing.0 != PRIO_BG && existing.2 != 0 {
                                self.status |= STATUS_SCOL;
                            }

                            let new_prio = if priority != 0 {
                                PRIO_SPRITE_HI
                            } else {
                                PRIO_SPRITE_LO
                            };

                            if new_prio > existing.0 {
                                layer[sx] = (new_prio, palette, colour);

                                if priority != 0 && !shi.is_empty() {
                                    shi[sx] = SHI_NORMAL;
                                }
                            }
                        }
                    }
                }
            }

            if sprites_this_line >= max_sprites as u32 { break; }
            if link == 0 { break; }
            idx = link;
        }
    }
}

/// xorshift64*, so that failures repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }
    fn chance(&mut self, one_in: u64) -> bool { self.next() % one_in == 0 }
}

/// Random memories and registers. Some scenes get blank tiles, crowded sprites
/// or a complete sprite list, which plain noise would hardly ever contain.
fn random_scene(rng: &mut Rng) -> Vdp {
    let mut vdp = Vdp::new();
    for r in 0..=18 { vdp.write_ctrl(0x8000 | r << 8 | rng.next() as u16 & 0xFF); }
    vdp.regs.raw[1] |= 0x40; // display on
    // Any mode, but even odds of shadow/highlight and of an interlace mode.
    if rng.chance(2) { vdp.write_ctrl(0x8C00 | [0x00, 0x01, 0x08, 0x09, 0x89][rng.next() as usize % 5]); }
    vdp.frame = rng.next() & 1;
    vdp.status = 0;

    for b in vdp.vram.0.iter_mut() { *b = rng.next() as u8; }
    for w in vdp.cram.0.iter_mut() { *w = rng.next() as u16 & 0x0EEE; }
    for w in vdp.vsram.0.iter_mut() { *w = rng.next() as u16; }
    if rng.chance(2) {
        // Mostly transparent pixels.
        for b in vdp.vram.0.iter_mut() { if rng.next() % 4 != 0 { *b &= [0x00, 0x0F, 0xF0][rng.next() as usize % 3]; } }
    }
    if rng.chance(2) {
        for tile in vdp.vram.0.chunks_mut(32) { if rng.chance(2) { tile.fill(0); } }
    }
    if rng.chance(2) {
        let base = vdp.regs.sprite_base() as u16;
        let spread = [64, 256][rng.next() as usize % 2];
        for i in 0..80u16 {
            let at = base.wrapping_add(i * 8);
            vdp.vram.write_word(at, 128 - 16 + (rng.next() % spread) as u16);
            vdp.vram.write_word(at + 2, (rng.next() as u16 & 0x0F00) | (i + 1) % 80);
            // Palette 3 holds the shadow/highlight operators.
            if rng.chance(2) { vdp.vram.write_word(at + 4, rng.next() as u16 | 0x6000); }
            let x = if rng.chance(40) { 0 } else { 128 - 32 + (rng.next() % 384) as u16 };
            vdp.vram.write_word(at + 6, x);
        }
    }
    vdp
}

#[test]
fn renderer_matches_reference() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut seen_status = 0;
    let mut seen_modes = std::collections::HashSet::new();
    for scene in 0..150 {
        let mut vdp = random_scene(&mut rng);
        let height = vdp.regs.screen_height();
        let regs = vdp.regs.raw;
        seen_modes.insert((regs[11] & 7, regs[12] & 0x0F, regs[16] & 0x33));

        let mut lines = Vec::new();
        for line in 0..height {
            vdp.status = 0;
            vdp.reference_render_scanline(line);
            lines.push(vdp.status);
            seen_status |= vdp.status;
        }
        let expected = std::mem::take(&mut vdp.framebuffer);
        vdp.framebuffer = vec![0; expected.len()];
        for line in 0..height {
            vdp.status = 0;
            vdp.render_scanline(line);
            assert_eq!(vdp.status, lines[line as usize], "status, scene {scene} line {line} regs {regs:02X?}");
            let row = line as usize * vdp.screen_w as usize * 4..(line as usize + 1) * vdp.screen_w as usize * 4;
            assert!(vdp.framebuffer[row.clone()] == expected[row], "scene {scene} line {line} regs {regs:02X?}");
        }
    }
    assert_eq!(seen_status, STATUS_SOVR | STATUS_SCOL);
    // Every scroll mode, display mode and plane size came up.
    for mode in 0..8 { assert!(seen_modes.iter().any(|m| m.0 == mode), "R11 {mode}"); }
    for mode in 0..16 { assert!(seen_modes.iter().any(|m| m.1 == mode), "R12 {mode}"); }
    for w in 0..4 { for h in 0..4 { assert!(seen_modes.iter().any(|m| m.2 == h << 4 | w), "R16 {h}{w}"); } }
}
