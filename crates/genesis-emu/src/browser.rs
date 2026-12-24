//! The list of folders and ROMs shown when no game is running.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use genesis_core::rom::Rom;
use winit::event::VirtualKeyCode;

use crate::screen::{clip, clip_middle, clip_start, Color, Screen, FONT_SIZE};

const EXTENSIONS: [&str; 4] = ["bin", "md", "gen", "smd"];
/// Enough of a file for its header: a .smd file has 512 bytes of its own, then
/// blocks of 16 KiB with even and odd bytes apart.
const HEADER_BYTES: u64 = 512 + 16 * 1024;

const WIDTH: usize = 320;
const HEIGHT: usize = 224;
const MARGIN: usize = 4;
const COLUMNS: usize = (WIDTH - 2 * MARGIN) / FONT_SIZE;
const LIST_TOP: usize = 18;
const ROW_HEIGHT: usize = 10;
/// Rows of the list visible at once.
pub(crate) const ROWS: usize = 15;
/// Characters for the region at the right of a row.
const REGION_COLUMNS: usize = 4;

const BACKGROUND: Color = [16, 20, 40];
const BAR: Color = [28, 36, 72];
const HIGHLIGHT: Color = [40, 84, 176];
const TEXT: Color = [214, 220, 236];
const DIM: Color = [136, 146, 176];
const FOLDER: Color = [240, 200, 96];
const ERROR: Color = [255, 136, 120];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind { Parent, Folder, Rom }

#[derive(Debug)]
struct Entry {
    kind: Kind,
    name: String,
    path: PathBuf,
    /// Read from the file when it is first shown.
    info: Option<Info>,
}

#[derive(Clone, Debug, PartialEq)]
struct Info {
    title: String,
    region: String,
    /// Bytes.
    size: u64,
    problem: Option<String>,
}

/// What the program has to do after a key.
#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    None,
    Open(PathBuf),
    Quit,
}

pub(crate) struct Browser {
    dir: PathBuf,
    entries: Vec<Entry>,
    search: String,
    /// Indices of the entries matching the search.
    visible: Vec<usize>,
    /// Index into `visible`.
    selected: usize,
    /// First row on screen.
    top: usize,
    /// Folders visited before this one.
    history: Vec<PathBuf>,
    message: Option<String>,
}

impl Browser {
    /// An unreadable folder gives a list without ROMs and a message.
    pub(crate) fn new(dir: &Path) -> Self {
        let dir = full_path(dir);
        let (entries, message) = match list(&dir) {
            Ok(entries) => (entries, None),
            Err(e) => (parent_entry(&dir).into_iter().collect(), Some(cannot_open(&dir, &e))),
        };
        let mut browser = Browser {
            dir, entries, message,
            search: String::new(), visible: Vec::new(), selected: 0, top: 0, history: Vec::new(),
        };
        browser.apply_search(None);
        browser
    }

    /// Text shown until the next key.
    pub(crate) fn show(&mut self, message: String) { self.message = Some(message); }

    /// Handle a key press; `repeat` tells keyboard auto-repeat.
    pub(crate) fn key(&mut self, key: VirtualKeyCode, repeat: bool) -> Outcome {
        use VirtualKeyCode as K;
        if !repeat { self.message = None; }
        let last = self.visible.len().saturating_sub(1);
        match key {
            K::Up => self.select(self.selected.saturating_sub(1)),
            K::Down => self.select(self.selected + 1),
            K::PageUp => self.select(self.selected.saturating_sub(ROWS)),
            K::PageDown => self.select(self.selected + ROWS),
            K::Home => self.select(0),
            K::End => self.select(last),
            K::Back if !self.search.is_empty() => {
                let current = self.current().map(|e| e.path.clone());
                self.search.pop();
                self.apply_search(current.as_deref());
            }
            _ if repeat => {}
            K::Back => if let Some(parent) = self.dir.parent() {
                self.enter(&parent.to_path_buf());
            },
            K::Return | K::NumpadEnter => if let Some(entry) = self.current() {
                let path = entry.path.clone();
                if entry.kind == Kind::Rom { return Outcome::Open(path) }
                self.enter(&path);
            },
            K::Escape => {
                if !self.search.is_empty() {
                    let current = self.current().map(|e| e.path.clone());
                    self.search.clear();
                    self.apply_search(current.as_deref());
                } else if let Some(dir) = self.history.pop() {
                    self.show_folder(&dir);
                } else {
                    return Outcome::Quit;
                }
            }
            _ => {}
        }
        Outcome::None
    }

    /// Handle a typed character: add it to the search.
    pub(crate) fn text(&mut self, c: char) {
        if c.is_control() || (c == ' ' && self.search.is_empty()) { return }
        self.search.push(c);
        self.apply_search(None);
    }

    /// Go to a folder, remembering this one for Escape.
    pub(crate) fn enter(&mut self, dir: &Path) {
        let old = self.dir.clone();
        if self.show_folder(&full_path(dir)) { self.history.push(old); }
    }

    /// Read the folder again, for changes made since. The selection stays.
    pub(crate) fn refresh(&mut self) {
        let current = self.current().map(|e| e.path.clone());
        match list(&self.dir) {
            Ok(entries) => {
                self.entries = entries;
                self.apply_search(current.as_deref());
            }
            Err(e) => self.message = Some(cannot_open(&self.dir, &e)),
        }
    }

    /// Select a file of this folder.
    pub(crate) fn select_path(&mut self, path: &Path) {
        self.apply_search(Some(&full_path(path)));
    }

    /// Returns false, changing nothing, if the folder cannot be read.
    fn show_folder(&mut self, dir: &Path) -> bool {
        match list(dir) {
            Ok(entries) => {
                self.entries = entries;
                let old = std::mem::replace(&mut self.dir, dir.into());
                self.search.clear();
                // Coming out of a folder selects it.
                self.apply_search(Some(&old));
                true
            }
            Err(e) => {
                self.message = Some(cannot_open(dir, &e));
                false
            }
        }
    }

    fn current(&self) -> Option<&Entry> {
        self.visible.get(self.selected).map(|&i| &self.entries[i])
    }

    /// Find the matching entries and select `wanted`, or else the first match.
    fn apply_search(&mut self, wanted: Option<&Path>) {
        let search = self.search.to_lowercase();
        self.visible = (0..self.entries.len())
            .filter(|&i| {
                let entry = &self.entries[i];
                search.is_empty()
                    || entry.kind != Kind::Parent && entry.name.to_lowercase().contains(&search)
            })
            .collect();
        let found = wanted.and_then(|path| {
            self.visible.iter().position(|&i| self.entries[i].path == path)
        });
        self.top = 0;
        self.select(found.unwrap_or(0));
    }

    /// Select a row, or the last one if there are fewer. Scrolls to it and
    /// reads the ROM headers that come into view.
    fn select(&mut self, row: usize) {
        self.selected = row.min(self.visible.len().saturating_sub(1));
        self.top = self.top.clamp((self.selected + 1).saturating_sub(ROWS), self.selected);
        for &i in self.visible.iter().skip(self.top).take(ROWS) {
            let entry = &mut self.entries[i];
            if entry.kind == Kind::Rom && entry.info.is_none() {
                entry.info = Some(read_info(&entry.path));
            }
        }
    }

    pub(crate) fn draw(&self) -> Screen {
        let mut s = Screen::new(WIDTH, HEIGHT);
        s.fill(0, 0, WIDTH, HEIGHT, BACKGROUND);
        s.fill(0, 0, WIDTH, 14, BAR);
        s.text(MARGIN, 3, &clip_start(&self.dir.display().to_string(), COLUMNS), TEXT);

        for (row, &i) in self.visible.iter().enumerate().skip(self.top).take(ROWS) {
            let y = LIST_TOP + (row - self.top) * ROW_HEIGHT;
            let entry = &self.entries[i];
            if row == self.selected { s.fill(0, y - 1, WIDTH, ROW_HEIGHT, HIGHLIGHT); }
            if entry.kind == Kind::Rom {
                let info = entry.info.as_ref();
                let bad = info.is_some_and(|i| i.problem.is_some());
                let color = if bad && row != self.selected { DIM } else { TEXT };
                s.text(MARGIN, y, &clip_middle(&entry.name, COLUMNS - REGION_COLUMNS), color);
                let region = info.map_or("", |i| &i.region);
                let x = WIDTH - MARGIN - region.chars().count() * FONT_SIZE;
                s.text(x, y, region, color);
            } else {
                s.text(MARGIN, y, &clip(&format!("{}/", entry.name), COLUMNS), FOLDER);
            }
        }
        if !self.visible.iter().any(|&i| self.entries[i].kind != Kind::Parent) {
            let text = if self.search.is_empty() { "No ROMs or folders here" } else { "No match" };
            s.text(MARGIN, LIST_TOP + self.visible.len() * ROW_HEIGHT, text, DIM);
        }
        self.draw_scroll_bar(&mut s);

        s.fill(0, 172, WIDTH, HEIGHT - 172, BAR);
        let (first, second) = self.details();
        if let Some(message) = &self.message {
            let chars: Vec<char> = message.chars().collect();
            for (line, part) in chars.chunks(COLUMNS).take(2).enumerate() {
                s.text(MARGIN, 177 + line * 10, &part.iter().collect::<String>(), ERROR);
            }
        } else {
            s.text(MARGIN, 177, &clip(&first, COLUMNS), TEXT);
            s.text(MARGIN, 187, &clip(&second, COLUMNS), DIM);
        }
        if self.search.is_empty() {
            s.text(MARGIN, 200, "Type to search", DIM);
        } else {
            s.text(MARGIN, 200, &format!("Search: {}_", clip_start(&self.search, COLUMNS - 9)), FOLDER);
        }
        s.text(MARGIN, 212, "Enter:open  Esc:back  Backspace:up", DIM);
        s
    }

    fn draw_scroll_bar(&self, s: &mut Screen) {
        let count = self.visible.len();
        if count <= ROWS { return }
        let height = ROWS * ROW_HEIGHT;
        let bar = (height * ROWS / count).max(6);
        let y = (height - bar) * self.top / (count - ROWS);
        s.fill(WIDTH - 2, LIST_TOP - 1 + y, 2, bar, DIM);
    }

    /// Two lines about the selected entry.
    fn details(&self) -> (String, String) {
        let Some(entry) = self.current() else { return Default::default() };
        match (entry.kind, &entry.info) {
            (Kind::Parent, _) => ("Parent folder".into(), String::new()),
            (Kind::Folder, _) => (entry.name.clone(), "Folder".into()),
            (Kind::Rom, None) => Default::default(),
            (Kind::Rom, Some(info)) => (
                if info.title.is_empty() { entry.name.clone() } else { info.title.clone() },
                info.problem.clone().unwrap_or_else(|| {
                    let region = if info.region.is_empty() { "unknown" } else { &info.region };
                    format!("Region: {region}  Size: {} KB", info.size.div_ceil(1024))
                }),
            ),
        }
    }
}

fn cannot_open(path: &Path, e: &io::Error) -> String {
    format!("Cannot open {}: {e}", path.display())
}

/// Absolute path without `..`, so that parent folders can be found.
fn full_path(path: &Path) -> PathBuf {
    // On Windows, canonicalize gives hard to read \\?\ paths.
    let full = if cfg!(windows) { std::path::absolute(path) } else { path.canonicalize() };
    full.unwrap_or_else(|_| path.into())
}

fn parent_entry(dir: &Path) -> Option<Entry> {
    dir.parent().map(|parent| Entry {
        kind: Kind::Parent, name: "..".into(), path: parent.into(), info: None,
    })
}

/// Folders, then ROMs, each by name. Opens no files.
fn list(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = parent_entry(dir).into_iter().collect();
    // One bad entry should not hide the others.
    for item in fs::read_dir(dir)?.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with(['.', '$']) { continue } // hidden and system folders
        let path = item.path();
        let is_rom_name = path.extension().and_then(|e| e.to_str())
            .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)));
        let Ok(mut file_type) = item.file_type() else { continue };
        if file_type.is_symlink() {
            let Ok(target) = fs::metadata(&path) else { continue };
            file_type = target.file_type();
        }
        let kind = if file_type.is_dir() { Kind::Folder }
            else if file_type.is_file() && is_rom_name { Kind::Rom }
            else { continue };
        entries.push(Entry { kind, name, path, info: None });
    }
    entries.sort_by_cached_key(|e| (e.kind, e.name.to_lowercase(), e.name.clone()));
    Ok(entries)
}

fn read_info(path: &Path) -> Info {
    let mut info = Info { title: String::new(), region: String::new(), size: 0, problem: None };
    let mut start = Vec::new();
    let read = File::open(path).and_then(|file| {
        info.size = file.metadata()?.len();
        file.take(HEADER_BYTES).read_to_end(&mut start)
    });
    if let Err(e) = read {
        info.problem = Some(format!("Cannot read: {e}"));
        return info;
    }
    match Rom::load(&start) {
        Ok(rom) if rom.header.system_name.contains("SEGA") => {
            let h = &rom.header;
            info.title = tidy(&h.overseas_name);
            if info.title.is_empty() { info.title = tidy(&h.domestic_name); }
            info.region = tidy(&h.region).replace(' ', "");
        }
        _ => info.problem = Some("No Genesis header, may not be a ROM".into()),
    }
    info
}

/// Header text is padded with spaces, inside too, and may hold any bytes.
fn tidy(text: &str) -> String {
    let printable: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    printable.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slots::TestDir;
    use VirtualKeyCode as K;

    fn rom(title: &str, region: &str) -> Vec<u8> {
        let mut data = vec![0u8; 0x8000];
        data[0x100..0x110].copy_from_slice(b"SEGA GENESIS    ");
        data[0x120..0x180].fill(b' ');
        data[0x150..0x150 + title.len()].copy_from_slice(title.as_bytes());
        data[0x1F0..0x1F0 + region.len()].copy_from_slice(region.as_bytes());
        data
    }

    fn smd(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; 512];
        (out[1], out[8], out[9]) = (3, 0xAA, 0xBB);
        for block in data.chunks(0x4000) {
            out.extend(block.iter().skip(1).step_by(2));
            out.extend(block.iter().step_by(2));
        }
        out
    }

    fn names(b: &Browser) -> Vec<&str> {
        b.visible.iter().map(|&i| b.entries[i].name.as_str()).collect()
    }

    fn current(b: &Browser) -> &str { b.current().map_or("", |e| &e.name) }

    fn sample(name: &str) -> TestDir {
        let dir = TestDir::new(name);
        let write = |name: &str, data: &[u8]| fs::write(dir.0.join(name), data).unwrap();
        write("sonic.md", &rom("SONIC THE               HEDGEHOG", "JUE"));
        write("Alpha.BIN", &rom("ALPHA", "E"));
        write("copier.smd", &smd(&rom("INTERLEAVED", "U")));
        write("tiny.gen", b"abc");
        write("empty.gen", b"");
        write("noise.bin", &[0xFF; 0x400]);
        write("notes.txt", b"");
        write("sonic.srm", b"");
        write(".hidden.md", b"");
        fs::create_dir_all(dir.0.join("Zone").join("inner")).unwrap();
        fs::create_dir(dir.0.join("folder.md")).unwrap();
        fs::write(dir.0.join("Zone").join("z.gen"), rom("Z", "J")).unwrap();
        dir
    }

    #[test]
    fn lists_folders_then_roms() {
        let dir = sample("list");
        let b = Browser::new(&dir.0);
        assert_eq!(names(&b), ["..", "folder.md", "Zone", "Alpha.BIN", "copier.smd", "empty.gen",
                               "noise.bin", "sonic.md", "tiny.gen"]);
        let info = |name| b.entries.iter().find(|e| e.name == name).unwrap().info.clone().unwrap();
        assert_eq!(info("sonic.md"), Info {
            title: "SONIC THE HEDGEHOG".into(), region: "JUE".into(), size: 0x8000, problem: None,
        });
        assert_eq!((info("copier.smd").title.as_str(), info("copier.smd").region.as_str()),
                   ("INTERLEAVED", "U"));
        for bad in ["tiny.gen", "empty.gen", "noise.bin"] {
            assert!(info(bad).problem.is_some(), "{bad}");
        }
        assert!(read_info(&dir.0.join("gone.md")).problem.unwrap().starts_with("Cannot read"));
    }

    #[test]
    fn folders_and_going_back() {
        let dir = sample("folders");
        let mut b = Browser::new(&dir.0);
        b.key(K::Down, false);
        b.key(K::Down, true);
        assert_eq!(current(&b), "Zone");
        assert_eq!(b.key(K::Return, false), Outcome::None);
        assert_eq!(names(&b), ["..", "inner", "z.gen"]);
        // Holding Enter must not run on through the folders.
        assert_eq!(b.key(K::Return, true), Outcome::None);
        assert_eq!(names(&b).len(), 3);
        b.key(K::End, false);
        assert_eq!(b.key(K::Return, false), Outcome::Open(full_path(&dir.0).join("Zone").join("z.gen")));

        assert_eq!(b.key(K::Escape, false), Outcome::None);
        assert_eq!(current(&b), "Zone", "the folder left is selected");
        b.key(K::Back, false);
        assert_eq!(b.dir, full_path(&dir.0).parent().unwrap());
        b.key(K::Escape, false);
        assert_eq!(b.dir, full_path(&dir.0));
        assert_eq!(b.key(K::Escape, true), Outcome::None);
        assert_eq!(b.key(K::Escape, false), Outcome::Quit);
    }

    #[test]
    fn search() {
        let dir = sample("search");
        let mut b = Browser::new(&dir.0);
        b.text(' ');
        for c in "ON".chars() { b.text(c); }
        assert_eq!(names(&b), ["Zone", "sonic.md"]);
        b.key(K::End, false);
        b.key(K::Back, true);
        assert_eq!((b.search.as_str(), current(&b)), ("O", "sonic.md"));
        b.text('\u{8}');
        b.text('\r');
        b.text('q');
        assert_eq!(names(&b), [""; 0]);
        assert_eq!(b.key(K::Return, false), Outcome::None);
        b.key(K::Down, false);
        b.draw();
        assert_eq!(b.key(K::Escape, false), Outcome::None);
        assert_eq!((names(&b).len(), current(&b)), (9, ".."));
        // A folder opened from a search shows everything.
        b.text('z');
        b.key(K::Return, false);
        assert_eq!((b.search.as_str(), names(&b).len()), ("", 3));
    }

    #[test]
    fn scrolling_reads_only_headers_in_view() {
        let dir = TestDir::new("scroll");
        for i in 0..100 { fs::write(dir.0.join(format!("{i:02}.md")), rom("X", "J")).unwrap(); }
        let mut b = Browser::new(&dir.0);
        let read = |b: &Browser| b.entries.iter().filter(|e| e.info.is_some()).count();
        assert_eq!((b.visible.len(), read(&b)), (101, ROWS - 1));
        for _ in 1..ROWS { b.key(K::Down, true); }
        assert_eq!((b.selected, b.top), (ROWS - 1, 0));
        b.key(K::Down, true);
        assert_eq!((b.selected, b.top, read(&b)), (ROWS, 1, ROWS));
        b.key(K::PageDown, false);
        assert_eq!((b.selected, b.top), (2 * ROWS, ROWS + 1));
        b.key(K::PageUp, false);
        assert_eq!((b.selected, b.top), (ROWS, ROWS));
        b.key(K::End, false);
        b.key(K::Down, false);
        assert_eq!((b.selected, b.top), (100, 101 - ROWS));
        b.key(K::PageUp, false);
        assert_eq!((b.selected, b.top), (100 - ROWS, 100 - ROWS));
        b.key(K::Home, false);
        b.key(K::Up, false);
        assert_eq!((b.selected, b.top), (0, 0));
        assert!(read(&b) < 70, "{}", read(&b));
    }

    #[test]
    fn unreadable_folders() {
        let dir = sample("unreadable");
        let mut b = Browser::new(&dir.0.join("missing"));
        assert_eq!(names(&b), [".."]);
        assert!(b.message.as_ref().unwrap().starts_with("Cannot open"));
        b.draw();
        b.key(K::Return, false);
        assert_eq!((names(&b).len(), &b.message), (9, &None));
        // A folder deleted while shown keeps the list.
        fs::remove_dir_all(dir.0.join("Zone")).unwrap();
        b.text('z');
        b.key(K::Return, false);
        assert!(b.message.is_some());
        b.key(K::Escape, false);
        b.refresh();
        assert_eq!(names(&b).len(), 8);
    }

    #[test]
    fn refresh_keeps_the_selection() {
        let dir = sample("refresh");
        let mut b = Browser::new(&dir.0);
        b.select_path(&dir.0.join("sonic.md"));
        fs::write(dir.0.join("aaa.md"), rom("A", "J")).unwrap();
        b.refresh();
        assert_eq!((current(&b), b.selected), ("sonic.md", 8));
    }

    /// Set GENESIS_TEST_PICTURES to a directory to look at the pictures.
    #[test]
    fn pictures() {
        let dir = sample("pictures");
        for i in 0..20 {
            fs::write(dir.0.join(format!("Game with quite a long name, number {i}.md")),
                      rom("LONG GAME", "JU")).unwrap();
        }
        fs::write(dir.0.join("Pok\u{e9}mon \u{4e00}.md"), rom("ACCENTS", "U")).unwrap();
        let mut b = Browser::new(&dir.0);
        let save = |name: &str, b: &Browser| {
            let s = b.draw();
            assert_eq!(s.pixels.len(), WIDTH * HEIGHT * 4);
            if let Some(out) = std::env::var_os("GENESIS_TEST_PICTURES") {
                let path = Path::new(&out).join(name);
                genesis_machine::output::save_png_from_rgba_fb(
                    path.to_str().unwrap(), &s.pixels, s.width as u32, s.height as u32);
            }
            s.pixels
        };
        let first = save("top.png", &b);
        b.key(K::End, false);
        b.key(K::Up, false);
        let bottom = save("bottom.png", &b);
        assert_ne!(first, bottom);
        "on".chars().for_each(|c| b.text(c));
        save("search.png", &b);
        b.show("Cannot open D:\\Games\\A rather long folder name: Access is denied. (os error 5)".into());
        assert_ne!(save("message.png", &b), bottom);
    }
}
