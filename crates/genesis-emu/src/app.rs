//! What the window shows and what keys do: either the ROM list or a game.
//! Works without a window.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use genesis_audio::AudioOut;
use genesis_core::rom::Rom;
use genesis_machine::{Emulator, JoyInput};
use winit::event::VirtualKeyCode;

use crate::audio::with_volume;
use crate::browser::{Browser, Outcome};
use crate::frontend::Frontend;
use crate::keys::{Action, Bindings};
use crate::screen::{fit_tall, Screen};

/// Cartridges are at most a few megabytes. Files picked by hand may be
/// anything, such as a .bin CD image.
const MAX_ROM_SIZE: u64 = 64 << 20;

/// How games are run.
pub(crate) struct GameOptions {
    /// `None` chooses by the ROM header.
    pub(crate) region: Option<String>,
    /// Percent.
    pub(crate) volume: u32,
    /// Bytes.
    pub(crate) rewind_budget: usize,
    pub(crate) fast_forward: u32,
    pub(crate) debug: bool,
    pub(crate) diag_dump: bool,
}

struct Game {
    emu: Emulator,
    frontend: Frontend,
    path: PathBuf,
}

pub(crate) struct App {
    options: GameOptions,
    keys: Bindings,
    open_audio: Box<dyn Fn() -> Box<dyn AudioOut>>,
    /// The ROM list is shown while there is no game.
    game: Option<Game>,
    /// Kept while a game runs, to come back to.
    browser: Option<Browser>,
    /// The ROM list as drawn.
    screen: Screen,
    /// Keys that are down, to tell a new press from keyboard auto-repeat.
    held: HashSet<VirtualKeyCode>,
    /// The next characters come from a key that did something else.
    ignore_text: bool,
    redraw: bool,
    quit: bool,
}

/// Load a ROM file, with its battery-backed memory from the .srm file.
pub(crate) fn load_rom(path: &Path, bytes: &[u8], audio: Box<dyn AudioOut>) -> Result<Emulator, String> {
    check_rom(path, bytes)?;
    let sram_path = path.with_extension("srm").to_string_lossy().into_owned();
    Emulator::new(bytes, Some(sram_path), audio).map_err(|e| format!("ROM load error: {e}"))
}

/// Files for other consoles load without an error but show only a black screen.
/// They give themselves away by a start address outside the file.
fn check_rom(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let rom = Rom::load(bytes).map_err(|e| format!("ROM load error: {e}"))?;
    let start = u32::from_be_bytes(rom.data[4..8].try_into().unwrap()) & 0xFF_FFFF;
    if start & 1 == 0 && (start as usize) < rom.data.len() { return Ok(()); }
    let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase());
    Err(match extension.as_deref() {
        Some("gg") => "Not a Genesis game: .gg files are for the Game Gear",
        Some("sms") => "Not a Genesis game: .sms files are for the Master System",
        _ => "Not a Genesis game, or the file is damaged",
    }.into())
}

pub(crate) fn read_rom(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))
}

impl App {
    fn new(options: GameOptions, keys: Bindings, open_audio: Box<dyn Fn() -> Box<dyn AudioOut>>) -> Self {
        App {
            options, keys, open_audio,
            game: None,
            browser: None,
            screen: Screen::new(0, 0),
            held: HashSet::new(),
            ignore_text: false,
            redraw: true,
            quit: false,
        }
    }

    /// Start with a game.
    pub(crate) fn with_rom(
        rom: &Path, options: GameOptions, keys: Bindings,
        open_audio: Box<dyn Fn() -> Box<dyn AudioOut>>,
    ) -> Result<Self, String> {
        let mut app = App::new(options, keys, open_audio);
        app.start(rom, read_rom(rom)?)?;
        Ok(app)
    }

    /// Start with the ROM list.
    pub(crate) fn with_folder(
        dir: &Path, options: GameOptions, keys: Bindings,
        open_audio: Box<dyn Fn() -> Box<dyn AudioOut>>,
    ) -> Self {
        let mut app = App::new(options, keys, open_audio);
        app.browser = Some(Browser::new(dir));
        app
    }

    /// Replace the running game, if any. After an error that game goes on,
    /// unless it had to be closed already.
    fn start(&mut self, path: &Path, bytes: Vec<u8>) -> Result<(), String> {
        check_rom(path, &bytes)?;
        // Closing first writes the battery-backed memory, which the new game
        // may read, and frees the audio device.
        self.close_game();
        let audio = with_volume((self.open_audio)(), self.options.volume);
        let mut emu = load_rom(path, &bytes, audio)?;
        if let Some(region) = &self.options.region { emu.force_region(region)?; }
        emu.debug = self.options.debug;
        emu.diag_dump = self.options.diag_dump;
        let frontend =
            Frontend::new(path.into(), self.options.rewind_budget, self.options.fast_forward);
        self.game = Some(Game { emu, frontend, path: path.into() });
        self.redraw = true;
        Ok(())
    }

    /// Open a ROM or folder picked by the user, or say why not.
    pub(crate) fn open(&mut self, path: &Path, now: Instant) {
        self.ignore_text = true;
        self.redraw = true;
        if path.is_dir() {
            self.close_game();
            match &mut self.browser {
                Some(browser) => browser.enter(path),
                None => self.browser = Some(Browser::new(path)),
            }
            return;
        }
        let bytes = match std::fs::metadata(path) {
            Ok(m) if m.len() > MAX_ROM_SIZE => {
                Err(format!("{} is too large for a ROM", path.display()))
            }
            _ => read_rom(path),
        };
        if let Err(e) = bytes.and_then(|bytes| self.start(path, bytes)) {
            if self.game.is_none() { self.browser_at(path); }
            eprintln!("{e}");
            self.report(e, now);
        }
    }

    /// Show a problem in the list, or in the title during a game.
    pub(crate) fn report(&mut self, problem: String, now: Instant) {
        self.redraw = true;
        match (&mut self.game, &mut self.browser) {
            (Some(game), _) => game.frontend.show(problem, now),
            (None, Some(browser)) => browser.show(problem),
            (None, None) => {}
        }
    }

    /// Dropping the emulator writes the battery-backed memory.
    pub(crate) fn close_game(&mut self) { self.game = None; }

    /// The list, made now if this run began with the ROM `path`.
    fn browser_at(&mut self, path: &Path) -> &mut Browser {
        self.browser.get_or_insert_with(|| {
            // The parent of a bare file name is empty.
            let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let mut browser = Browser::new(dir);
            browser.select_path(path);
            browser
        })
    }

    fn leave_game(&mut self) {
        let Some(game) = self.game.take() else { return };
        let path = game.path.clone();
        drop(game);
        self.browser_at(&path).refresh();
        self.ignore_text = true;
        self.redraw = true;
    }

    pub(crate) fn key(&mut self, key: VirtualKeyCode, pressed: bool, now: Instant) {
        let first_press = if pressed { self.held.insert(key) } else { self.held.remove(&key); false };
        if first_press { self.ignore_text = false; }

        let Some(game) = &mut self.game else {
            if !pressed { return }
            let Some(browser) = &mut self.browser else { return };
            self.redraw = true;
            match browser.key(key, !first_press) {
                Outcome::None => {}
                Outcome::Open(path) => self.open(&path, now),
                Outcome::Quit => self.quit = true,
            }
            return;
        };

        let Some(action) = self.keys.get(key) else { return };
        // This also keeps the Enter that chose a game from being its Start.
        if pressed && !first_press && action != Action::AdvanceFrame { return }
        let Game { emu, frontend, .. } = game;
        match action {
            Action::Pad { player, bit } => set_bit(&mut pad(emu, player).buttons, bit, pressed),
            Action::Pad6 { player, bit } => set_bit(&mut pad(emu, player).buttons6, bit, pressed),
            Action::Rewind => frontend.speed.rewinding = pressed,
            Action::FastForward => frontend.speed.fast_forward = pressed,
            _ if !pressed => {}
            Action::AdvanceFrame => frontend.advance_frame(),
            Action::Slot(slot) => frontend.select_slot(slot, now),
            Action::Quit => self.quit = true,
            Action::Browser => self.leave_game(),
            Action::Debug => emu.debug = !emu.debug,
            Action::Screenshot => emu.save_screenshot("screenshot.ppm"),
            Action::SaveState => frontend.save_slot(emu, now),
            Action::LoadState => self.redraw |= frontend.load_slot(emu, now),
            Action::Slower => frontend.speed.slower(),
            Action::Faster => frontend.speed.faster(),
            Action::Pause => frontend.speed.toggle_pause(),
        }
    }

    /// A typed character. It arrives after the key press that made it.
    pub(crate) fn text(&mut self, c: char) {
        if self.game.is_some() || self.ignore_text { return }
        if let Some(browser) = &mut self.browser {
            browser.text(c);
            self.redraw = true;
        }
    }

    /// Key releases are not delivered to a window without focus.
    pub(crate) fn focus_lost(&mut self) {
        self.held.clear();
        if let Some(Game { emu, frontend, .. }) = &mut self.game {
            emu.p1 = JoyInput::new();
            emu.p2 = JoyInput::new();
            frontend.speed.fast_forward = false;
            frontend.speed.rewinding = false;
        }
    }

    /// Do whatever is due at `now`. Returns true if there is a new picture.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        if let Some(Game { emu, frontend, .. }) = &mut self.game {
            self.redraw |= frontend.tick(emu, now);
        }
        std::mem::take(&mut self.redraw)
    }

    /// When `tick` next has something to do; `None` until there is input.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.game.as_ref().and_then(|game| game.frontend.deadline())
    }

    pub(crate) fn wants_to_quit(&self) -> bool { self.quit }

    pub(crate) fn title(&self) -> String {
        match &self.game {
            Some(game) => game.frontend.title(),
            None => "Genesis Emulator - Choose a game".into(),
        }
    }

    /// Width, height and RGBA pixels to show in a window of the given size.
    pub(crate) fn picture(&mut self, window: (u32, u32)) -> (usize, usize, &[u8]) {
        if let Some(Game { emu, .. }) = &self.game {
            let vdp = &emu.bus.vdp;
            let (width, height) = (vdp.screen_width() as usize, vdp.picture_height() as usize);
            if !vdp.has_half_height_pixels() { return (width, height, &vdp.framebuffer); }
            self.screen = fit_tall(&vdp.framebuffer, width, height, window);
        } else if let Some(browser) = &self.browser {
            self.screen = browser.draw();
        }
        (self.screen.width, self.screen.height, &self.screen.pixels)
    }
}

fn pad(emu: &mut Emulator, player: u8) -> &mut JoyInput {
    if player == 1 { &mut emu.p1 } else { &mut emu.p2 }
}

/// Joypad bits are 0 while pressed.
fn set_bit(byte: &mut u8, bit: u8, pressed: bool) {
    if pressed { *byte &= !(1 << bit); }
    else       { *byte |=   1 << bit;  }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slots::TestDir;
    use std::cell::Cell;
    use std::fs;
    use std::rc::Rc;
    use VirtualKeyCode as K;

    #[test]
    fn files_for_other_consoles_are_refused() {
        let good = sram_rom();
        assert!(check_rom(Path::new("a.md"), &good).is_ok());
        for start in [0x2C77_2C3Cu32, 0x201, 0x400] {
            let mut bad = good.clone();
            bad[4..8].copy_from_slice(&start.to_be_bytes());
            let error = |name| check_rom(Path::new(name), &bad).unwrap_err();
            assert!(error("a.GG").contains("Game Gear"));
            assert!(error("a.sms").contains("Master System"));
            assert!(error("a.bin").contains("damaged"));
        }
    }

    /// A ROM with battery-backed memory that writes $5A to its first byte.
    fn sram_rom() -> Vec<u8> {
        let mut raw = vec![0u8; 0x400];
        raw[0x00..0x04].copy_from_slice(&0x00FF_FE00u32.to_be_bytes());
        raw[0x04..0x08].copy_from_slice(&0x200u32.to_be_bytes());
        raw[0x100..0x110].copy_from_slice(b"SEGA GENESIS    ");
        raw[0x1A4..0x1A8].copy_from_slice(&0x3FFu32.to_be_bytes());
        raw[0x1B0..0x1B4].copy_from_slice(b"RA\xF8\x20");
        raw[0x1B4..0x1B8].copy_from_slice(&0x20_0001u32.to_be_bytes());
        raw[0x1B8..0x1BC].copy_from_slice(&0x20_03FFu32.to_be_bytes());
        raw[0x1F0..0x1F3].copy_from_slice(b"JUE");
        // MOVE.B #$5A,$200001 / BRA *
        raw[0x200..0x20A].copy_from_slice(
            &[0x13, 0xFC, 0x00, 0x5A, 0x00, 0x20, 0x00, 0x01, 0x60, 0xFE]);
        raw
    }

    fn options() -> GameOptions {
        GameOptions {
            region: Some("E".into()), volume: 50, rewind_budget: 1 << 20, fast_forward: 4,
            debug: false, diag_dump: false,
        }
    }

    fn silent() -> Box<dyn Fn() -> Box<dyn AudioOut>> {
        Box::new(|| Box::new(genesis_audio::NullOut))
    }

    fn press(app: &mut App, key: K) {
        app.key(key, true, Instant::now());
        app.key(key, false, Instant::now());
    }

    fn saved(path: &Path) -> bool {
        fs::read(path).is_ok_and(|data| data.contains(&0x5A))
    }

    #[test]
    fn choosing_playing_and_leaving() {
        let dir = TestDir::new("app");
        fs::write(dir.0.join("game.md"), sram_rom()).unwrap();
        fs::write(dir.0.join("junk.md"), b"junk").unwrap();
        let mut app = App::with_folder(&dir.0, options(), Bindings::default(), silent());
        assert!(app.tick(Instant::now()));
        assert!(!app.tick(Instant::now()), "an unchanged list is not redrawn");
        assert_eq!((app.deadline(), app.picture((640, 448)).0), (None, 320));
        "game".chars().for_each(|c| app.text(c));

        app.key(K::Return, true, Instant::now());
        app.text('\r');
        app.key(K::Return, true, Instant::now()); // auto-repeat
        let game = app.game.as_mut().expect("game started");
        assert_eq!(game.emu.p1.buttons, 0xFF, "Enter is not Start until pressed again");
        assert!(game.emu.bus.vdp.total_lines() > 300, "region E is PAL");
        app.key(K::Return, false, Instant::now());
        app.key(K::Return, true, Instant::now());
        app.key(K::Q, true, Instant::now());
        app.key(K::Numpad8, true, Instant::now());
        let emu = &app.game.as_ref().unwrap().emu;
        assert_eq!((emu.p1.buttons, emu.p1.buttons6, emu.p2.buttons), (0x7F, 0xF7, 0xFE));
        app.focus_lost();
        assert_eq!(app.game.as_ref().unwrap().emu.p1.buttons, 0xFF);

        assert!(app.tick(Instant::now()));
        assert!(app.deadline().is_some());
        assert!(!saved(&dir.0.join("game.srm")));
        press(&mut app, K::F3);
        assert!(app.game.is_none());
        assert!(saved(&dir.0.join("game.srm")), "saved when leaving");
        assert!(app.title().ends_with("Choose a game"));

        // The search is still there; the first Escape clears it.
        press(&mut app, K::Escape);
        assert!(!app.wants_to_quit());
        press(&mut app, K::Escape);
        assert!(app.wants_to_quit());
    }

    #[test]
    fn key_that_opens_the_list_does_not_search() {
        let dir = TestDir::new("app-text");
        let rom = dir.0.join("game.md");
        fs::write(&rom, sram_rom()).unwrap();
        let keys = crate::config::parse("[keys.system]\nbrowser = 'B'").0.keys;
        let mut app = App::with_rom(&rom, options(), keys, silent()).unwrap();
        app.key(K::B, true, Instant::now());
        app.text('b');
        app.key(K::B, true, Instant::now());
        app.text('b');
        // The list is that of the ROM's folder, with the ROM selected.
        press(&mut app, K::Return);
        assert!(app.game.is_some());
    }

    #[test]
    fn opening_files_during_a_game() {
        let dir = TestDir::new("app-drop");
        let (rom, junk) = (dir.0.join("game.md"), dir.0.join("junk.md"));
        fs::write(&rom, sram_rom()).unwrap();
        fs::write(&junk, b"junk").unwrap();
        let devices = Rc::new(Cell::new(0));
        let count = devices.clone();
        let mut app = App::with_rom(&rom, options(), Bindings::default(), Box::new(move || {
            count.set(count.get() + 1);
            Box::new(genesis_audio::NullOut)
        })).unwrap();
        app.tick(Instant::now());

        app.open(&junk, Instant::now());
        assert!(app.game.is_some(), "the game goes on");
        assert!(app.title().contains("ROM load error"));
        assert_eq!(devices.get(), 1);

        // Opening the same game again finds what it saved.
        app.open(&rom, Instant::now());
        assert_eq!(devices.get(), 2);
        assert!(app.game.as_ref().unwrap().emu.bus.sram.contains(&0x5A));

        app.open(&dir.0, Instant::now());
        assert!(app.game.is_none());
        app.open(&dir.0.join("gone.md"), Instant::now());
        assert!(app.game.is_none());
    }

    #[test]
    fn bad_rom_on_the_command_line_is_an_error() {
        let dir = TestDir::new("app-bad");
        let path = dir.0.join("junk.md");
        let start = || App::with_rom(&path, options(), Bindings::default(), silent()).err().unwrap();
        assert!(start().starts_with("Cannot read"));
        fs::write(&path, b"junk").unwrap();
        assert!(start().starts_with("ROM load error"));
    }
}
