//! A slow renderer that works out each pixel on its own, straight from the
//! rules, to check the real one against.

use super::*;

/// One layer's pixel: CRAM index (low 4 bits 0 = transparent) and priority.
#[derive(Clone, Copy, Default)]
struct Dot { cram: u8, high: bool }

impl Dot {
    fn opaque(self) -> bool { self.cram & 15 != 0 }
}

struct Sprite { x: i32, y: i32, cols: i32, rows: i32, attr: u16, width: i32 }

impl Vdp {
    fn ref_double(&self) -> bool { self.regs.raw[12] & 6 == 6 }

    fn ref_row(&self, line: u32) -> u32 {
        if self.ref_double() { line * 2 + (self.frame % 2) as u32 } else { line }
    }

    /// Pixel (x, y) of a tile, y counting to 16 in interlace mode 2.
    fn ref_tile(&self, attr: u16, x: u32, y: u32) -> Dot {
        let (index, height) = if self.ref_double() { ((attr & 0x3FF) * 2, 16) } else { (attr & 0x7FF, 8) };
        let y = if attr & 0x1000 != 0 { height - 1 - y } else { y };
        // The lower half of a 16-row tile is the next 8-row tile.
        let addr = (index + (y / 8) as u16) * 32;
        let colour = self.vram.tile_pixel(addr, (y % 8) as u8, x as u8, attr & 0x0800 != 0, false);
        Dot { cram: (attr >> 13 & 3) as u8 * 16 + colour, high: attr & 0x8000 != 0 }
    }

    fn ref_plane(&self, plane_a: bool, line: u32, px: u32) -> Dot {
        let cell = if self.ref_double() { 16 } else { 8 };
        let base = if plane_a { self.regs.plane_a_base() } else { self.regs.plane_b_base() };
        let (w, h) = (self.regs.plane_w().cells(), self.regs.plane_h().cells());
        let x = (px + 1024 - self.get_hscroll(plane_a, line)) % (w * 8);
        let y = (self.ref_row(line) + self.get_vscroll(plane_a, px)) % (h * cell);
        let at = base + (y / cell * w + x / 8) * 2;
        self.ref_tile(self.vram.read_word(at as u16), x % 8, y % cell)
    }

    fn ref_window(&self, line: u32, px: u32) -> Dot {
        let at = self.regs.window_base() + (line / 8 * self.regs.window_width_cells() + px / 8) * 2;
        let cell = if self.ref_double() { 16 } else { 8 };
        self.ref_tile(self.vram.read_word(at as u16), px % 8, self.ref_row(line) % cell)
    }

    /// The sprites that reach the screen on a line, cut to the pixel limit.
    fn ref_sprites(&mut self, line: u32) -> Vec<Sprite> {
        let h40 = self.regs.is_h40();
        let double = self.ref_double();
        let row = self.ref_row(line) as i32;
        let word = |i: usize, n: usize| self.vram.read_word((self.regs.sprite_base() as usize + i * 8 + n * 2) as u16);

        let mut order = vec![0usize];
        while order.len() < if h40 { 80 } else { 64 } {
            let next = (word(*order.last().unwrap(), 1) & 0x7F) as usize;
            if next == 0 || next >= if h40 { 80 } else { 64 } { break; }
            order.push(next);
        }
        let mut found: Vec<Sprite> = order.into_iter().map(|i| {
            let size = word(i, 1);
            let (cols, rows) = ((size >> 10 & 3) as i32 + 1, (size >> 8 & 3) as i32 + 1);
            let y = if double { (word(i, 0) & 0x3FF) as i32 - 256 } else { (word(i, 0) & 0x1FF) as i32 - 128 };
            Sprite { x: (word(i, 3) & 0x1FF) as i32, y, cols, rows, attr: word(i, 2), width: cols * 8 }
        }).filter(|s| row >= s.y && row < s.y + s.rows * if double { 16 } else { 8 }).collect();

        let limit = if h40 { 20 } else { 16 };
        if found.len() > limit { self.status |= STATUS_SOVR; }
        found.truncate(limit);

        let mut left = if h40 { 320 } else { 256 };
        for s in &mut found {
            s.width = s.width.min(left);
            left -= s.width;
        }
        let carried = line > 0 && self.sprite_dot_overflow[(self.frame % 2) as usize];
        self.sprite_dot_overflow[(self.frame % 2) as usize] = left == 0;
        let mask = (0..found.len()).find(|&i| found[i].x == 0 && (carried || found[..i].iter().any(|s| s.x != 0)));
        if let Some(i) = mask { found.truncate(i); }
        found
    }

    fn ref_sprite_pixel(&self, s: &Sprite, line: u32, px: u32) -> Dot {
        let cell = if self.ref_double() { 16 } else { 8 };
        let (mut x, mut y) = (px as i32 + 128 - s.x, self.ref_row(line) as i32 - s.y);
        if x < 0 || x >= s.width { return Dot::default(); }
        if s.attr & 0x0800 != 0 { x = s.cols * 8 - 1 - x; }
        if s.attr & 0x1000 != 0 { y = s.rows * cell - 1 - y; }
        let tile = (s.attr as i32 + x / 8 * s.rows + y / cell) as u16 & 0x7FF;
        self.ref_tile(s.attr & 0xE000 | tile, (x % 8) as u32, (y % cell) as u32)
    }

    pub(super) fn reference_render_scanline(&mut self, line: u32) {
        let w = self.screen_w;
        let shi = self.regs.mode4().contains(Mode4::SHI);
        let backdrop = self.regs.raw[7] & 63;
        let window = self.window_coverage(line).map_or(0..0, |(x0, x1)| x0 as u32..x1 as u32);
        let sprites = self.ref_sprites(line);

        for px in 0..w {
            let b = self.ref_plane(false, line, px);
            let a = if window.contains(&px) { self.ref_window(line, px) } else { self.ref_plane(true, line, px) };
            let mut hits = sprites.iter().map(|s| self.ref_sprite_pixel(s, line, px)).filter(|d| d.opaque());
            let s = hits.next().unwrap_or_default();
            let collision = hits.next().is_some();
            drop(hits);
            if collision { self.status |= STATUS_SCOL; }

            // -1 shadow, 0 normal, 1 highlight
            let mut light = if shi && !a.high && !b.high { -1 } else { 0 };
            // Front to back.
            let order = [(s, true, true), (a, true, false), (b, true, false), (s, false, true), (a, false, false), (b, false, false)];
            let mut cram = backdrop;
            for (dot, high, is_sprite) in order {
                if !dot.opaque() || dot.high != high { continue; }
                if shi && is_sprite {
                    match dot.cram {
                        0x3E => { light += 1; continue; }
                        0x3F => { light = -1; continue; }
                        c if high || c % 16 == 14 => light = 0,
                        _ => {}
                    }
                }
                cram = dot.cram;
                break;
            }
            if px < 8 && self.regs.mode1().contains(Mode1::COL0_BLANK) {
                (cram, light) = (backdrop, if shi { -1 } else { 0 });
            }
            let rgba = apply_shi(Cram::to_rgba(self.cram.0[cram as usize]), (light + 1) as u8);
            let at = ((line * w + px) * 4) as usize;
            self.framebuffer[at..at + 4].copy_from_slice(&rgba);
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
    let mut tall_scenes = 0;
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
        if vdp.double_shift() == 0 { continue; }
        tall_scenes += 1;

        // The tall picture: both fields, but only the status of the real one.
        let mut fields = [expected, vec![]];
        vdp.frame ^= 1;
        for line in 0..height { vdp.reference_render_scanline(line); }
        fields[1] = std::mem::take(&mut vdp.framebuffer);
        vdp.frame ^= 1;
        if vdp.frame & 1 == 1 { fields.swap(0, 1); }
        vdp.tall = true;
        vdp.resize_framebuffer();
        for line in 0..height {
            vdp.status = 0;
            vdp.render_scanline(line);
            assert_eq!(vdp.status, lines[line as usize], "status, tall scene {scene} line {line}");
        }
        let bytes = vdp.screen_w as usize * 4;
        for (y, row) in vdp.framebuffer.chunks(bytes).enumerate() {
            assert!(*row == fields[y % 2][y / 2 * bytes..][..bytes], "tall scene {scene} row {y}");
        }
    }
    assert_eq!(seen_status, STATUS_SOVR | STATUS_SCOL);
    assert!(tall_scenes > 10, "{tall_scenes}");
    // Every scroll mode, display mode and plane size came up.
    for mode in 0..8 { assert!(seen_modes.iter().any(|m| m.0 == mode), "R11 {mode}"); }
    for mode in 0..16 { assert!(seen_modes.iter().any(|m| m.1 == mode), "R12 {mode}"); }
    for w in 0..4 { for h in 0..4 { assert!(seen_modes.iter().any(|m| m.2 == h << 4 | w), "R16 {h}{w}"); } }
}
