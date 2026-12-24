//! What the window shows and what keys do: either the ROM list or a game.
//! Works without a window.

use std::cell::Cell;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use genesis_audio::AudioOut;
use genesis_core::rom::Rom;
use genesis_machine::{Emulator, JoyInput};
use winit::event::VirtualKeyCode;

use crate::audio::with_volume;
use crate::browser::{Browser, Outcome};
use crate::config::{self, MenuSettings, Region};
use crate::frontend::Frontend;
use crate::keys::{Action, Bindings};
use crate::menu::{Command, Item, Menu, MenuBar, Page, Reply};
use crate::screen::{fit_tall, Screen, WIDTH};
use crate::slots::SLOT_COUNT;
use crate::speed::SPEEDS;

/// Cartridges are at most a few megabytes. Files picked by hand may be
/// anything, such as a .bin CD image.
const MAX_ROM_SIZE: u64 = 64 << 20;

const VOLUME_STEP: u32 = 10;
/// Window sizes in the menu.
const SCALES: [u32; 6] = [1, 2, 3, 4, 5, 6];

// The ROM list has its own keys, since letters search.
const LIST_MENU_KEY: VirtualKeyCode = VirtualKeyCode::F4;
const LIST_FULLSCREEN_KEY: VirtualKeyCode = VirtualKeyCode::F11;

/// How games are run.
pub(crate) struct GameOptions {
    pub(crate) region: Region,
    /// Percent.
    pub(crate) volume: u32,
    /// Bytes.
    pub(crate) rewind_budget: usize,
    pub(crate) fast_forward: u32,
    pub(crate) debug: bool,
    pub(crate) diag_dump: bool,
}

/// How the window should look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct View {
    /// Window size, in multiples of 320x224.
    pub(crate) scale: u32,
    pub(crate) fullscreen: bool,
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
    /// Open menu. The game stands still meanwhile.
    menu: Option<MenuBar>,
    pub(crate) view: View,
    /// The largest window size that fits the screen.
    pub(crate) max_scale: u32,
    /// Percent; 0 while muted. Shared with the audio output.
    volume: Rc<Cell<u32>>,
    muted: bool,
    /// Where the menu saves settings.
    pub(crate) config_path: Option<PathBuf>,
    /// The picture, when it is not simply that of the game.
    screen: Screen,
    /// Text over the picture when it was last drawn.
    overlay: Option<String>,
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
            volume: Rc::new(Cell::new(options.volume)),
            options, keys, open_audio,
            game: None,
            browser: None,
            menu: None,
            view: View { scale: 2, fullscreen: false },
            max_scale: u32::MAX,
            muted: false,
            config_path: None,
            overlay: None,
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
        let audio = with_volume((self.open_audio)(), self.volume.clone());
        let mut emu = load_rom(path, &bytes, audio)?;
        if let Some(region) = self.options.region.code() { emu.force_region(region)?; }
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
        self.close_menu();
        self.ignore_text = true;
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

    // ── Menu ──────────────────────────────────────────────────────────────────

    /// Show the menu, or only a page of help.
    fn open_menu(&mut self, page: Option<Page>) {
        self.release_buttons();
        self.menu = Some(MenuBar::new(page, &self.menus()));
        self.redraw = true;
    }

    fn close_menu(&mut self) {
        self.menu = None;
        // The key that closed it is not to be typed into the ROM list.
        self.ignore_text = true;
        self.redraw = true;
    }

    /// What is in the menus now.
    fn menus(&self) -> Vec<Menu> {
        let keys = &self.keys;
        let action = |text: &str, action| Item::action(text, action, keys);
        let game = self.game.as_ref().map(|game| &game.frontend);
        let playing = game.is_some();
        let paused = game.is_some_and(|f| f.speed.paused());

        let mut in_game = vec![
            Item::new("Resume", Command::Resume).enabled(playing),
            action("Choose game", Action::Browser).enabled(playing),
            action("Restart game", Action::Restart).enabled(playing),
            action("Screenshot", Action::Screenshot).enabled(playing),
        ];
        for (i, (name, region)) in [
            ("Region: automatic", Region::Auto), ("Region: Japan", Region::J),
            ("Region: USA", Region::U), ("Region: Europe", Region::E),
        ].into_iter().enumerate() {
            let item = Item::new(name, Command::Region(region))
                .marked(self.options.region == region);
            in_game.push(if i == 0 { item.begins_group() } else { item });
        }
        in_game.push(Item::new("Save settings", Command::SaveSettings)
            .enabled(self.config_path.is_some()).begins_group());
        in_game.push(action("Quit", Action::Quit));

        let mut state = vec![
            action("Save", Action::SaveState).enabled(playing),
            action("Load", Action::LoadState)
                .enabled(game.is_some_and(|f| f.slot_used(f.slot()))),
        ];
        for slot in 0..SLOT_COUNT {
            let used = game.is_some_and(|f| f.slot_used(slot));
            let text = format!("Slot {slot}{}", if used || !playing { "" } else { " (empty)" });
            let item = action(&text, Action::Slot(slot))
                .enabled(playing).marked(game.is_some_and(|f| f.slot() == slot));
            state.push(if slot == 0 { item.begins_group() } else { item });
        }

        let mut speed = vec![
            action(if paused { "Continue" } else { "Pause" }, Action::Pause).enabled(playing),
            action("Next frame", Action::AdvanceFrame).enabled(paused),
        ];
        for (i, percent) in SPEEDS.into_iter().enumerate() {
            let text = if percent == 100 { "100% (normal)".into() } else { format!("{percent}%") };
            let item = Item::new(text, Command::Speed(percent))
                .enabled(playing).marked(game.is_some_and(|f| f.speed.percent() == percent));
            speed.push(if i == 0 { item.begins_group() } else { item });
        }

        let sound = vec![
            action("Mute", Action::Mute).marked(self.muted),
            action("Louder", Action::VolumeUp),
            action("Quieter", Action::VolumeDown),
            Item::new(format!("Volume: {}%", self.options.volume), Command::Resume)
                .enabled(false).begins_group(),
        ];

        let mut view: Vec<Item> = SCALES.into_iter().map(|scale| {
            Item::new(format!("Window size {scale}x"), Command::Scale(scale))
                .marked(!self.view.fullscreen && self.view.scale == scale)
                .enabled(scale <= self.max_scale)
        }).collect();
        view.push(action("Full screen", Action::Fullscreen)
            .marked(self.view.fullscreen).begins_group());

        let help = vec![
            action("Shortcuts", Action::Help),
            Item::new("Controller keys", Command::Show(Page::Controllers)),
        ];
        vec![
            Menu { name: "Game", items: in_game },
            Menu { name: "State", items: state },
            Menu { name: "Speed", items: speed },
            Menu { name: "Sound", items: sound },
            Menu { name: "View", items: view },
            Menu { name: "Help", items: help },
        ]
    }

    fn menu_key(&mut self, key: VirtualKeyCode, repeat: bool, now: Instant) {
        let menus = self.menus();
        let Some(menu) = &mut self.menu else { return };
        self.redraw = true;
        let command = match menu.key(key, repeat, &menus) {
            Reply::Done => None,
            Reply::Command(command) => Some(command),
            Reply::Unused if repeat => None,
            Reply::Unused if key == LIST_MENU_KEY && self.game.is_none() => Some(Command::Resume),
            // The keys shown in the menus work there too.
            Reply::Unused => self.keys.get(key).and_then(|action| {
                if action == Action::Menu { return Some(Command::Resume) }
                let command = Command::Do(action);
                let item = menus.iter().flat_map(|menu| &menu.items).find(|i| i.command == command);
                let works = item.map_or_else(
                    || self.game.is_some() && matches!(action, Action::PreviousSlot
                        | Action::NextSlot | Action::Slower | Action::Faster),
                    |item| item.enabled);
                works.then_some(command)
            }),
        };
        if let Some(command) = command { self.command(command, now); }
    }

    /// The mouse moved to this place in the picture.
    pub(crate) fn mouse_moved(&mut self, x: usize, y: usize) {
        if self.menu.is_none() { return }
        let menus = self.menus();
        if let Some(menu) = &mut self.menu {
            menu.hover(x, y, &menus);
            self.redraw = true;
        }
    }

    /// Left mouse button. `None` is outside of the picture.
    pub(crate) fn click(&mut self, place: Option<(usize, usize)>, now: Instant) {
        let menus = self.menus();
        let Some(menu) = &mut self.menu else { return };
        self.redraw = true;
        let reply = match place {
            Some((x, y)) => menu.click(x, y, &menus),
            None => Reply::Command(Command::Resume),
        };
        if let Reply::Command(command) = reply { self.command(command, now); }
    }

    /// Right mouse button.
    pub(crate) fn toggle_menu(&mut self) {
        if self.menu.is_some() { self.close_menu() } else { self.open_menu(None) }
    }

    /// Something was chosen in the menu. It stays open after settings that one
    /// may want to change again.
    fn command(&mut self, command: Command, now: Instant) {
        self.redraw = true;
        match command {
            Command::Resume => self.close_menu(),
            Command::Do(action) => {
                if !matches!(action, Action::Slot(_) | Action::PreviousSlot | Action::NextSlot
                    | Action::VolumeDown | Action::VolumeUp | Action::Mute | Action::Fullscreen
                    | Action::Slower | Action::Faster | Action::Help) { self.close_menu(); }
                self.perform(action, now);
            }
            Command::Speed(percent) => if let Some(game) = &mut self.game {
                game.frontend.speed.set_percent(percent);
            },
            Command::Region(region) => {
                self.options.region = region;
                self.say("Region changes when the game restarts", now);
            }
            Command::Scale(scale) => self.view = View { scale, fullscreen: false },
            Command::SaveSettings => {
                self.close_menu();
                self.save_settings(now);
            }
            Command::Show(page) => if let Some(menu) = &mut self.menu { menu.show_page(page); },
        }
    }

    fn save_settings(&mut self, now: Instant) {
        let Some(path) = &self.config_path else { return };
        let settings = MenuSettings {
            scale: self.view.scale, fullscreen: self.view.fullscreen,
            region: self.options.region, volume: self.options.volume,
        };
        let message = match config::save(path, settings) {
            Ok(()) => "Settings saved".into(),
            Err(e) => {
                eprintln!("{e}");
                e
            }
        };
        self.report(message, now);
    }

    fn set_volume(&mut self, percent: u32, muted: bool, now: Instant) {
        self.options.volume = percent;
        self.muted = muted;
        self.volume.set(if muted { 0 } else { percent });
        self.say(if muted { "Muted".into() } else { format!("Volume {percent}%") }, now);
    }

    /// Show a message over the game, if there is one.
    fn say(&mut self, message: impl Into<String>, now: Instant) {
        if let Some(game) = &mut self.game { game.frontend.show(message.into(), now); }
    }

    fn screenshot(&mut self, now: Instant) {
        let Some(game) = &self.game else { return };
        let message = match save_new_png(&game.path, &game.emu.png()) {
            Ok(name) => format!("Saved {name}"),
            Err(e) => format!("Screenshot failed: {e}"),
        };
        self.say(message, now);
    }

    // ── Keys ──────────────────────────────────────────────────────────────────

    pub(crate) fn key(&mut self, key: VirtualKeyCode, pressed: bool, now: Instant) {
        let first_press = if pressed { self.held.insert(key) } else { self.held.remove(&key); false };
        if first_press { self.ignore_text = false; }

        if self.menu.is_some() {
            if pressed { self.menu_key(key, !first_press, now); }
            return;
        }

        let Some(game) = &mut self.game else {
            if !pressed { return }
            if first_press && key == LIST_MENU_KEY { return self.open_menu(None) }
            if first_press && key == LIST_FULLSCREEN_KEY {
                return self.perform(Action::Fullscreen, now);
            }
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
        let repeats = matches!(action,
            Action::AdvanceFrame | Action::VolumeDown | Action::VolumeUp);
        if pressed && !first_press && !repeats { return }
        let Game { emu, frontend, .. } = game;
        match action {
            Action::Pad { player, bit } => set_bit(&mut pad(emu, player).buttons, bit, pressed),
            Action::Pad6 { player, bit } => set_bit(&mut pad(emu, player).buttons6, bit, pressed),
            Action::Rewind => frontend.speed.rewinding = pressed,
            Action::FastForward => frontend.speed.fast_forward = pressed,
            _ => if pressed { self.perform(action, now) },
        }
    }

    /// Do what takes a single key press.
    fn perform(&mut self, action: Action, now: Instant) {
        let volume = self.options.volume;
        match action {
            Action::Quit => self.quit = true,
            Action::Menu => self.open_menu(None),
            Action::Help => match &mut self.menu {
                Some(menu) => menu.show_page(Page::Shortcuts),
                None => self.open_menu(Some(Page::Shortcuts)),
            },
            Action::Fullscreen => self.view.fullscreen = !self.view.fullscreen,
            Action::VolumeDown => self.set_volume(volume.saturating_sub(VOLUME_STEP), false, now),
            Action::VolumeUp => self.set_volume((volume + VOLUME_STEP).min(100), false, now),
            Action::Mute => self.set_volume(volume, !self.muted, now),
            Action::Browser => self.leave_game(),
            Action::Restart => if let Some(path) = self.game.as_ref().map(|game| game.path.clone()) {
                self.open(&path, now);
            },
            Action::Screenshot => self.screenshot(now),
            _ => {}
        }
        let Some(Game { emu, frontend, .. }) = &mut self.game else { return };
        match action {
            Action::AdvanceFrame => frontend.advance_frame(),
            Action::Slot(slot) => frontend.select_slot(slot, now),
            Action::PreviousSlot => {
                frontend.select_slot((frontend.slot() + SLOT_COUNT - 1) % SLOT_COUNT, now);
            }
            Action::NextSlot => frontend.select_slot((frontend.slot() + 1) % SLOT_COUNT, now),
            Action::Debug => emu.debug = !emu.debug,
            Action::SaveState => frontend.save_slot(emu, now),
            Action::LoadState => self.redraw |= frontend.load_slot(emu, now),
            Action::Slower => frontend.speed.slower(),
            Action::Faster => frontend.speed.faster(),
            Action::Pause => frontend.speed.toggle_pause(),
            _ => {}
        }
    }

    /// A typed character. It arrives after the key press that made it.
    pub(crate) fn text(&mut self, c: char) {
        if self.game.is_some() || self.menu.is_some() || self.ignore_text { return }
        if let Some(browser) = &mut self.browser {
            browser.text(c);
            self.redraw = true;
        }
    }

    /// Key releases are not delivered to a window without focus.
    pub(crate) fn focus_lost(&mut self) {
        self.held.clear();
        self.release_buttons();
    }

    /// Let go of everything that is held down in the game.
    fn release_buttons(&mut self) {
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
            if self.menu.is_some() {
                frontend.expire_message(now);
            } else {
                self.redraw |= frontend.tick(emu, now);
            }
            // While paused nothing else makes it appear or go away.
            let overlay = frontend.overlay();
            if overlay != self.overlay {
                self.overlay = overlay;
                self.redraw = true;
            }
        }
        std::mem::take(&mut self.redraw)
    }

    /// When `tick` next has something to do; `None` until there is input.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        let frontend = &self.game.as_ref()?.frontend;
        if self.menu.is_some() { frontend.message_deadline() } else { frontend.deadline() }
    }

    /// True while the mouse is of no use.
    pub(crate) fn hides_pointer(&self) -> bool {
        self.view.fullscreen && self.game.is_some() && self.menu.is_none()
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
            let tall = vdp.has_half_height_pixels();
            let menu = self.menu.is_some();
            if !tall && !menu && self.overlay.is_none() {
                return (width, height, &vdp.framebuffer);
            }
            // Menus are drawn at the size of a normal picture.
            let window = if menu { (WIDTH as u32, 0) } else { window };
            self.screen = if tall {
                fit_tall(&vdp.framebuffer, width, height, window)
            } else {
                Screen { width, height, pixels: vdp.framebuffer.clone() }
            };
            if menu {
                self.screen =
                    Screen::framed(&self.screen.pixels, self.screen.width, self.screen.height);
            }
        } else if let Some(browser) = &self.browser {
            self.screen = browser.draw();
        }
        let menus = self.menus();
        if let Some(menu) = &self.menu { menu.draw(&mut self.screen, &menus, &self.keys); }
        if let (Some(text), Some(_)) = (&self.overlay, &self.game) { self.screen.note(text); }
        (self.screen.width, self.screen.height, &self.screen.pixels)
    }
}

/// Save a picture next to the ROM as `<rom stem>-1.png`, or the next number not
/// yet taken. Returns the file name.
fn save_new_png(rom: &Path, png: &[u8]) -> std::io::Result<String> {
    let stem = rom.file_stem().unwrap_or_default().to_string_lossy();
    let mut number = 1;
    loop {
        let name = format!("{stem}-{number}.png");
        match std::fs::File::create_new(rom.with_file_name(&name)) {
            Ok(mut file) => return file.write_all(png).map(|()| name),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e),
        }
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
            region: Region::E, volume: 50, rewind_budget: 1 << 20, fast_forward: 4,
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

    fn game(app: &App) -> &Game { app.game.as_ref().expect("a game") }

    /// An app playing `game.md` in a fresh folder.
    fn playing(name: &str) -> (TestDir, App) {
        let dir = TestDir::new(name);
        let rom = dir.0.join("game.md");
        fs::write(&rom, sram_rom()).unwrap();
        let mut app = App::with_rom(&rom, options(), Bindings::default(), silent()).unwrap();
        app.tick(Instant::now());
        (dir, app)
    }

    #[test]
    fn menu_stops_the_game_and_its_buttons() {
        let (_dir, mut app) = playing("app-menu");
        app.key(K::Right, true, Instant::now());
        app.key(K::Tab, true, Instant::now());
        press(&mut app, K::Escape);
        assert!(app.menu.is_some() && !app.wants_to_quit());
        assert_eq!(game(&app).emu.p1.buttons, 0xFF);
        assert_eq!(game(&app).frontend.speed.label(), None);
        assert!(app.tick(Instant::now()));
        let later = Instant::now() + std::time::Duration::from_secs(5);
        assert!(!app.tick(later), "nothing moves");
        assert_eq!(app.deadline(), None);
        press(&mut app, K::X);
        assert_eq!(game(&app).emu.p1.buttons, 0xFF);
        assert_eq!(app.picture((640, 448)).0, 320, "narrow pictures are framed");

        // Down to "Choose game", and there.
        press(&mut app, K::Down);
        press(&mut app, K::Return);
        assert!(app.game.is_none() && app.menu.is_none());
        // The list has the menu too, with nothing about games to choose.
        press(&mut app, K::F4);
        app.text('x');
        press(&mut app, K::F5);
        press(&mut app, K::F3);
        assert!(app.menu.is_some());
        press(&mut app, K::F4);
        assert!(app.menu.is_none());
        press(&mut app, K::Return);
        assert!(app.game.is_some(), "x was not searched for");
    }

    #[test]
    fn shortcuts_work_with_and_without_the_menu() {
        let (dir, mut app) = playing("app-shortcuts");
        for menu in [false, true] {
            if menu { press(&mut app, K::Escape); }
            press(&mut app, K::F7);
            assert_eq!(game(&app).frontend.slot(), 1);
            press(&mut app, K::Period);
            press(&mut app, K::M);
            assert_eq!((app.options.volume, app.volume.get()), (60, 0));
            press(&mut app, K::Comma);
            assert_eq!(app.volume.get(), 50, "changing the volume unmutes");
            press(&mut app, K::F11);
            assert_eq!(app.view.fullscreen, !menu);
            assert_eq!(app.menu.is_some(), menu);
            press(&mut app, K::Key3);
            assert_eq!(game(&app).frontend.slot(), 3);
            press(&mut app, K::F5);
            assert!(app.menu.is_none(), "saving closes the menu");
            assert!(dir.0.join("game.st3").exists());
            press(&mut app, K::Key0);
            press(&mut app, K::F6);
            assert_eq!(game(&app).frontend.slot(), 9);
            press(&mut app, K::Key0);
        }
        press(&mut app, K::F2);
        press(&mut app, K::F2);
        assert!(app.title().ends_with("Saved game-2.png"));
        assert!(fs::read(dir.0.join("game-1.png")).unwrap().starts_with(b"\x89PNG"));
        press(&mut app, K::H);
        assert!(app.menu.is_some());
        press(&mut app, K::H);
        assert!(app.menu.is_none(), "help opened by its key closes to the game");
    }

    #[test]
    fn messages_appear_over_the_picture_and_go_away_while_paused() {
        let (_dir, mut app) = playing("app-overlay");
        let mut now = Instant::now();
        let plain = app.picture((640, 448)).2.to_vec();
        app.key(K::P, true, now);
        assert!(app.tick(now));
        let paused = app.picture((640, 448)).2.to_vec();
        assert_ne!(plain, paused);
        app.key(K::Key4, true, now);
        assert!(app.tick(now));
        assert_ne!(app.picture((640, 448)).2, paused);
        while app.overlay.as_deref() != Some("Paused") {
            now = app.deadline().unwrap();
            app.tick(now);
        }
        assert!(app.picture((640, 448)).2 == paused);
    }

    #[test]
    fn restarting_and_saving_settings() {
        let (dir, mut app) = playing("app-restart");
        app.config_path = Some(dir.0.join("config.toml"));
        let now = Instant::now();
        press(&mut app, K::Escape);
        app.command(Command::Region(Region::U), now);
        app.command(Command::Scale(4), now);
        assert!(app.menu.is_some());
        assert!(game(&app).emu.bus.vdp.is_pal(), "not before a restart");
        app.command(Command::Do(Action::Restart), now);
        assert!(app.menu.is_none() && !game(&app).emu.bus.vdp.is_pal());
        assert!(game(&app).emu.bus.sram.contains(&0x5A));
        app.command(Command::SaveSettings, now);
        assert!(app.title().ends_with("Settings saved"));
        let (config, problems) = config::load(&dir.0.join("config.toml"), true);
        assert_eq!((config.scale, config.region, config.volume), (4, Region::U, 50));
        assert_eq!(problems, [""; 0]);
        app.command(Command::Do(Action::Quit), now);
        assert!(app.wants_to_quit());
    }

    #[test]
    fn mouse_opens_and_uses_the_menu() {
        let (_dir, mut app) = playing("app-mouse");
        app.click(Some((10, 20)), Instant::now());
        assert!(app.menu.is_none());
        app.toggle_menu();
        app.mouse_moved(10, 30);
        app.click(Some((10, 20)), Instant::now()); // Resume
        assert!(app.menu.is_none());
        app.toggle_menu();
        app.click(None, Instant::now());
        assert!(app.menu.is_none());
    }

    /// Set GENESIS_TEST_PICTURES to a directory to look at the pictures.
    #[test]
    fn menu_pictures() {
        let (_dir, mut app) = playing("app-pictures");
        app.config_path = Some("config.toml".into());
        press(&mut app, K::F5);
        let save = |app: &mut App, name: &str| {
            let (w, h, pixels) = app.picture((640, 448));
            assert_eq!(pixels.len(), w * h * 4);
            if let Some(out) = std::env::var_os("GENESIS_TEST_PICTURES") {
                let png = genesis_machine::output::encode_png(pixels, w as u32, h as u32);
                fs::write(Path::new(&out).join(name), png).unwrap();
            }
        };
        press(&mut app, K::Escape);
        for i in 0..app.menus().len() {
            save(&mut app, &format!("menu{i}.png"));
            press(&mut app, K::Right);
        }
        app.command(Command::Show(Page::Controllers), Instant::now());
        save(&mut app, "controllers.png");
        app.command(Command::Show(Page::Shortcuts), Instant::now());
        save(&mut app, "shortcuts.png");
        press(&mut app, K::Escape);
        press(&mut app, K::Escape);
        app.tick(Instant::now());
        save(&mut app, "note.png");
        press(&mut app, K::F3);
        save(&mut app, "list.png");
        press(&mut app, K::F4);
        save(&mut app, "list-menu.png");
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
