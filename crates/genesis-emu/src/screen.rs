//! Text and rectangles drawn into an RGBA picture.

use font8x8::{UnicodeFonts, BASIC_FONTS, GREEK_FONTS, HIRAGANA_FONTS, LATIN_FONTS};

pub(crate) const FONT_SIZE: usize = 8;

pub(crate) type Color = [u8; 3];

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
