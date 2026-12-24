//! Text and rectangles drawn into an RGBA picture.

use font8x8::{UnicodeFonts, BASIC_FONTS, GREEK_FONTS, HIRAGANA_FONTS, LATIN_FONTS};

pub(crate) const FONT_SIZE: usize = 8;

pub(crate) type Color = [u8; 3];

pub(crate) const BACKGROUND: Color = [16, 20, 40];
pub(crate) const BAR: Color = [28, 36, 72];
pub(crate) const HIGHLIGHT: Color = [40, 84, 176];
pub(crate) const TEXT: Color = [214, 220, 236];
pub(crate) const DIM: Color = [136, 146, 176];

/// Width of the ROM list and menus.
pub(crate) const WIDTH: usize = 320;

pub(crate) struct Screen {
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// RGBA rows, top to bottom.
    pub(crate) pixels: Vec<u8>,
}

impl Screen {
    pub(crate) fn new(width: usize, height: usize) -> Self {
        Screen { width, height, pixels: vec![0xFF; width * height * 4] }
    }

    /// A picture at least as wide as the menus, with black borders if needed.
    pub(crate) fn framed(pixels: &[u8], width: usize, height: usize) -> Self {
        let mut s = Screen::new(width.max(WIDTH), height);
        s.fill(0, 0, s.width, height, [0; 3]);
        let left = (s.width - width) / 2 * 4;
        for (to, from) in s.pixels.chunks_exact_mut(s.width * 4).zip(pixels.chunks_exact(width * 4)) {
            to[left..][..from.len()].copy_from_slice(from);
        }
        s
    }

    /// Darken everything, to stand back behind a menu.
    pub(crate) fn dim(&mut self) {
        for pixel in self.pixels.chunks_exact_mut(4) {
            for c in &mut pixel[..3] { *c = (*c as u16 * 2 / 5) as u8; }
        }
    }

    /// Show a line of text in the bottom left corner.
    pub(crate) fn note(&mut self, text: &str) {
        // Tall pictures come enlarged.
        let zoom = (self.width / WIDTH).max(1);
        let text = clip(text, self.width / zoom / FONT_SIZE - 1);
        let mut note = Screen::new(text.chars().count() * FONT_SIZE + 6, FONT_SIZE + 5);
        note.fill(0, 0, note.width, note.height, BAR);
        note.text(3, 3, &text, TEXT);
        let top = self.height.saturating_sub(note.height * zoom);
        for (i, pixel) in note.pixels.chunks_exact(4).enumerate() {
            let (x, y) = (i % note.width * zoom, top + i / note.width * zoom);
            self.fill(x, y, zoom, zoom, [pixel[0], pixel[1], pixel[2]]);
        }
    }

    /// Parts outside the picture are left out.
    pub(crate) fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: Color) {
        for y in y..(y + h).min(self.height) {
            for x in x..(x + w).min(self.width) {
                self.pixels[(y * self.width + x) * 4..][..3].copy_from_slice(&color);
            }
        }
    }

    pub(crate) fn text(&mut self, x: usize, y: usize, text: &str, color: Color) {
        for (i, c) in text.chars().enumerate() {
            for (row, bits) in glyph(c).into_iter().enumerate() {
                for col in (0..FONT_SIZE).filter(|col| bits >> col & 1 != 0) {
                    self.fill(x + i * FONT_SIZE + col, y + row, 1, 1, color);
                }
            }
        }
    }
}

/// Fit a picture with pixels half as high as wide into a window that shows one
/// texture pixel per whole number of its own. The result has the size at which
/// a normal picture would be shown, so that switching modes does not resize it.
pub(crate) fn fit_tall(pixels: &[u8], width: usize, height: usize, window: (u32, u32)) -> Screen {
    let normal_height = height / 2;
    let scale = (window.0 as usize / width).min(window.1 as usize / normal_height).max(1);
    let mut out = Screen::new(width * scale, normal_height * scale);
    let row_bytes = width * 4;
    let row = |y: usize| &pixels[y * row_bytes..][..row_bytes];
    for (y, out_row) in out.pixels.chunks_exact_mut(width * scale * 4).enumerate() {
        // The row covers 2 units of `scale` each; with an odd scale some rows
        // straddle two rows of the picture and get the average.
        let (start, end) = (y * 2, y * 2 + 2);
        let first = row(start / scale);
        let last = row((end - 1) / scale);
        for (x, out_pixels) in out_row.chunks_exact_mut(scale * 4).enumerate() {
            let mut pixel = [0xFF; 4];
            for c in 0..3 {
                pixel[c] = ((first[x * 4 + c] as u16 + last[x * 4 + c] as u16) / 2) as u8;
            }
            for out in out_pixels.chunks_exact_mut(4) { out.copy_from_slice(&pixel); }
        }
    }
    out
}

fn glyph(c: char) -> [u8; FONT_SIZE] {
    BASIC_FONTS.get(c)
        .or_else(|| LATIN_FONTS.get(c))
        .or_else(|| GREEK_FONTS.get(c))
        .or_else(|| HIRAGANA_FONTS.get(c))
        .or_else(|| BASIC_FONTS.get('?'))
        .unwrap_or_default()
}

/// Shorten to `max` characters, keeping the start.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { return text.into() }
    text.chars().take(max.saturating_sub(2)).chain("..".chars()).collect()
}

/// Shorten to `max` characters, keeping the end.
pub(crate) fn clip_start(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max { return text.into() }
    "..".chars().chain(text.chars().skip(count - max.saturating_sub(2))).collect()
}

/// Shorten to `max` characters, keeping both ends: similar file names often
/// differ at the end.
pub(crate) fn clip_middle(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max { return text.into() }
    let end = max / 3;
    let start = max.saturating_sub(end + 2);
    text.chars().take(start).chain("..".chars()).chain(text.chars().skip(count - end)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping() {
        assert_eq!(clip("abcdef", 6), "abcdef");
        assert_eq!(clip("abcdefg", 6), "abcd..");
        assert_eq!(clip_start("abcdefg", 6), "..defg");
        assert_eq!(clip_middle("abcdefghij", 10), "abcdefghij");
        assert_eq!(clip_middle("abcdefghijk", 10), "abcde..ijk");
        assert_eq!(clip_start("\u{e9}\u{e9}\u{e9}\u{e9}", 3), "..\u{e9}");
    }

    #[test]
    fn tall_pictures_keep_the_size_of_normal_ones() {
        // 1x4 pixels, shown as large as a normal 1x2 picture.
        let rows: Vec<u8> = [0u8, 100, 200, 40].iter().flat_map(|&v| [v, v, v, 0xFF]).collect();
        let fit = |w, h| {
            let s = fit_tall(&rows, 1, 4, (w, h));
            assert_eq!(s.pixels.len(), s.width * s.height * 4);
            let column: Vec<u8> = s.pixels.chunks(s.width * 4).map(|row| {
                assert!(row.chunks(4).all(|p| p == [row[0], row[0], row[0], 0xFF]));
                row[0]
            }).collect();
            (s.width, column)
        };
        assert_eq!(fit(2, 4), (2, vec![0, 100, 200, 40]));
        assert_eq!(fit(9, 5), (2, vec![0, 100, 200, 40]), "borders");
        assert_eq!(fit(3, 6), (3, vec![0, 50, 100, 200, 120, 40]));
        assert_eq!(fit(4, 8), (4, vec![0, 0, 100, 100, 200, 200, 40, 40]));
        assert_eq!(fit(1, 2), (1, vec![50, 120]));
        assert_eq!(fit(1, 1), (1, vec![50, 120]), "never smaller");
    }

    #[test]
    fn narrow_pictures_are_centred_behind_menus() {
        let s = Screen::framed(&[9; 256 * 2 * 4], 256, 2);
        assert_eq!((s.width, s.height, s.pixels.len()), (320, 2, 320 * 2 * 4));
        assert_eq!(s.pixels[319 * 4..][..3], [0; 3]);
        assert_eq!((s.pixels[32 * 4], s.pixels[(32 + 255) * 4], s.pixels[(32 + 256) * 4]), (9, 9, 0));
        let mut s = Screen::framed(&[100; 320 * 4], 320, 1);
        s.dim();
        assert_eq!(s.pixels[..3], [40; 3]);
    }

    #[test]
    fn notes_keep_their_size_on_enlarged_pictures() {
        let height = |zoom: usize| {
            let mut s = Screen::new(320 * zoom, 224 * zoom);
            s.note(&"long ".repeat(20));
            s.pixels.chunks_exact(320 * zoom * 4).filter(|row| row[..3] == BAR).count()
        };
        assert_eq!((height(1), height(3)), (13, 39));
        Screen::new(8, 4).note("x");
    }

    #[test]
    fn drawing_stays_inside_the_picture() {
        let mut s = Screen::new(20, 10);
        s.fill(0, 0, 20, 10, [0, 0, 0]);
        s.text(16, 6, "W\u{4e00}", [255, 0, 0]);
        s.fill(19, 9, 5, 5, [0, 255, 0]);
        assert_eq!(s.pixels.len(), 800);
        assert!(s.pixels.chunks(4).any(|p| p == [255, 0, 0, 255]));
        assert_eq!(s.pixels[796..], [0, 255, 0, 255]);
    }
}
