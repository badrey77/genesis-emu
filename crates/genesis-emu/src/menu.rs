//! The menu bar over the picture, and the help pages it opens. Knows what is
//! selected; `App` says what is in the menus and carries out the commands.

use winit::event::VirtualKeyCode;

use crate::config::Region;
use crate::keys::{Action, Bindings, Setting, SETTINGS};
use crate::screen::{Screen, BACKGROUND, BAR, DIM, FONT_SIZE, HIGHLIGHT, TEXT, WIDTH};

const BAR_HEIGHT: usize = 14;
const ROW_HEIGHT: usize = 10;
/// Room for the line above an item that begins a group.
const GAP: usize = 5;
/// Space around names in the bar.
const PADDING: usize = FONT_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page { Controllers, Shortcuts }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Close the menu.
    Resume,
    /// What a key can do too.
    Do(Action),
    /// Percent.
    Speed(u32),
    Region(Region),
    /// Window size.
    Scale(u32),
    SaveSettings,
    Show(Page),
}

pub(crate) struct Item {
    text: String,
    key: &'static str,
    pub(crate) command: Command,
    pub(crate) enabled: bool,
    /// The current one of several choices.
    marked: bool,
    begins_group: bool,
}

impl Item {
    pub(crate) fn new(text: impl Into<String>, command: Command) -> Self {
        Item {
            text: text.into(), key: "", command, enabled: true, marked: false, begins_group: false,
        }
    }
    /// An item for something that has a key, which is shown.
    pub(crate) fn action(text: impl Into<String>, action: Action, keys: &Bindings) -> Self {
        Item { key: keys.name(action), ..Item::new(text, Command::Do(action)) }
    }
    pub(crate) fn enabled(self, enabled: bool) -> Self { Item { enabled, ..self } }
    pub(crate) fn marked(self, marked: bool) -> Self { Item { marked, ..self } }
    pub(crate) fn begins_group(self) -> Self { Item { begins_group: true, ..self } }
}

pub(crate) struct Menu {
    pub(crate) name: &'static str,
    pub(crate) items: Vec<Item>,
}

/// What became of a key or click.
#[derive(Debug, PartialEq)]
pub(crate) enum Reply {
    Done,
    Command(Command),
    /// The key means nothing here.
    Unused,
}

#[derive(Debug, PartialEq)]
enum Target { Bar(usize), Item(usize), Nothing }

/// An open menu.
pub(crate) struct MenuBar {
    menu: usize,
    /// `None` until something is selected.
    row: Option<usize>,
    page: Option<Page>,
    /// The page was opened without the menu, and closes to the game.
    page_only: bool,
}

impl MenuBar {
    /// With a `page`, only that is shown.
    pub(crate) fn new(page: Option<Page>, menus: &[Menu]) -> Self {
        let mut bar = MenuBar { menu: 0, row: None, page, page_only: page.is_some() };
        bar.open(0, menus);
        bar
    }

    pub(crate) fn show_page(&mut self, page: Page) { self.page = Some(page); }

    fn close_page(&mut self) -> Reply {
        self.page = None;
        if self.page_only { Reply::Command(Command::Resume) } else { Reply::Done }
    }

    /// Handle a key press; `repeat` tells keyboard auto-repeat.
    pub(crate) fn key(&mut self, key: VirtualKeyCode, repeat: bool, menus: &[Menu]) -> Reply {
        use VirtualKeyCode as K;
        if self.page.is_some() {
            return if repeat { Reply::Done } else { self.close_page() };
        }
        match key {
            K::Left => self.open((self.menu + menus.len() - 1) % menus.len(), menus),
            K::Right => self.open((self.menu + 1) % menus.len(), menus),
            K::Up => self.step(false, menus),
            K::Down => self.step(true, menus),
            // Holding a key down works for the volume, say, but not to leave.
            K::Return | K::NumpadEnter | K::Escape if repeat => {}
            K::Escape => return Reply::Command(Command::Resume),
            K::Return | K::NumpadEnter => {
                let item = self.row.and_then(|row| menus[self.menu].items.get(row));
                if let Some(item) = item.filter(|item| item.enabled) {
                    return Reply::Command(item.command);
                }
            }
            _ => return Reply::Unused,
        }
        Reply::Done
    }

    fn open(&mut self, menu: usize, menus: &[Menu]) {
        self.menu = menu;
        self.row = menus[menu].items.iter().position(|item| item.enabled);
    }

    /// Go to the next or previous enabled item, around the ends.
    fn step(&mut self, down: bool, menus: &[Menu]) {
        let items = &menus[self.menu].items;
        let count = items.len();
        let start = self.row.unwrap_or(if down { count - 1 } else { 0 });
        self.row = (1..=count)
            .map(|i| if down { start + i } else { start + count - i } % count)
            .find(|&row| items[row].enabled);
    }

    /// The pointer moved to this place in the picture.
    pub(crate) fn hover(&mut self, x: usize, y: usize, menus: &[Menu]) {
        if self.page.is_some() { return }
        match self.target(x, y, menus) {
            Target::Bar(menu) if menu != self.menu => { self.menu = menu; self.row = None; }
            Target::Item(row) if menus[self.menu].items[row].enabled => self.row = Some(row),
            _ => {}
        }
    }

    pub(crate) fn click(&mut self, x: usize, y: usize, menus: &[Menu]) -> Reply {
        if self.page.is_some() { return self.close_page() }
        match self.target(x, y, menus) {
            Target::Bar(menu) => { self.menu = menu; self.row = None; Reply::Done }
            Target::Item(row) => {
                let item = &menus[self.menu].items[row];
                if item.enabled { Reply::Command(item.command) } else { Reply::Done }
            }
            Target::Nothing => Reply::Command(Command::Resume),
        }
    }

    fn target(&self, x: usize, y: usize, menus: &[Menu]) -> Target {
        if y < BAR_HEIGHT {
            return (0..menus.len())
                .find(|&i| (name_x(i, menus)..name_x(i + 1, menus)).contains(&x))
                .map_or(Target::Nothing, Target::Bar);
        }
        let (left, width) = self.columns(menus);
        if !(left..left + width).contains(&x) { return Target::Nothing }
        rows(&menus[self.menu]).position(|top| (top..top + ROW_HEIGHT).contains(&y))
            .map_or(Target::Nothing, Target::Item)
    }

    /// Left edge and width of the open menu.
    fn columns(&self, menus: &[Menu]) -> (usize, usize) {
        let longest = menus[self.menu].items.iter()
            .map(|item| item.text.chars().count() + item.key.len()).max().unwrap_or(0);
        // A mark before the text, and space before and after the key.
        let width = (longest + 5) * FONT_SIZE;
        (name_x(self.menu, menus).min(WIDTH.saturating_sub(width)), width)
    }

    /// Draw over `s`, which is at least `WIDTH` wide.
    pub(crate) fn draw(&self, s: &mut Screen, menus: &[Menu], keys: &Bindings) {
        s.dim();
        if let Some(page) = self.page {
            draw_page(s, page, keys);
            return;
        }
        s.fill(0, 0, s.width, BAR_HEIGHT, BAR);
        for (i, menu) in menus.iter().enumerate() {
            let (left, right) = (name_x(i, menus), name_x(i + 1, menus));
            if i == self.menu { s.fill(left, 0, right - left, BAR_HEIGHT, HIGHLIGHT); }
            s.text(left + PADDING, 3, menu.name, TEXT);
        }

        let menu = &menus[self.menu];
        let (left, width) = self.columns(menus);
        let bottom = rows(menu).last().map_or(BAR_HEIGHT, |top| top + ROW_HEIGHT) + 2;
        s.fill(left, BAR_HEIGHT, width, bottom - BAR_HEIGHT, BACKGROUND);
        for (row, (item, top)) in menu.items.iter().zip(rows(menu)).enumerate() {
            if item.begins_group { s.fill(left + 4, top - 3, width - 8, 1, BAR); }
            if self.row == Some(row) { s.fill(left, top, width, ROW_HEIGHT, HIGHLIGHT); }
            let color = if item.enabled { TEXT } else { DIM };
            if item.marked { s.fill(left + 6, top + 3, 4, 4, color); }
            s.text(left + 2 * FONT_SIZE, top + 1, &item.text, color);
            let key_x = left + width - (item.key.len() + 1) * FONT_SIZE;
            s.text(key_x, top + 1, item.key, if self.row == Some(row) { TEXT } else { DIM });
        }
    }
}

/// Where the name of a menu begins; for the number of menus, where they end.
fn name_x(menu: usize, menus: &[Menu]) -> usize {
    menus[..menu].iter().map(|m| m.name.len() * FONT_SIZE + 2 * PADDING - 4).sum()
}

/// The top of each item.
fn rows(menu: &Menu) -> impl Iterator<Item = usize> + '_ {
    menu.items.iter().scan(BAR_HEIGHT + 2, |next, item| {
        let top = *next + if item.begins_group { GAP } else { 0 };
        *next = top + ROW_HEIGHT;
        Some(top)
    })
}

fn draw_page(s: &mut Screen, page: Page, keys: &Bindings) {
    s.fill(0, 0, s.width, s.height, BACKGROUND);
    s.fill(0, 0, s.width, BAR_HEIGHT, BAR);
    let show_key = |s: &mut Screen, x, y, setting: &Setting| match keys.name(setting.action) {
        "" => s.text(x, y, "none", DIM),
        name => s.text(x, y, name, TEXT),
    };
    let title = match page {
        Page::Controllers => {
            s.text(112, 22, "Player 1", DIM);
            s.text(216, 22, "Player 2", DIM);
            let player = |n| SETTINGS.iter().filter(move |s| s.section == n);
            for (i, (one, two)) in player("player1").zip(player("player2")).enumerate() {
                let y = 36 + i * 13;
                s.text(8, y, &label(one), TEXT);
                show_key(s, 112, y, one);
                show_key(s, 216, y, two);
            }
            "Controller keys"
        }
        Page::Shortcuts => {
            let shortcuts = SETTINGS.iter()
                .filter(|s| s.section == "system" && !matches!(s.action, Action::Slot(1..)));
            for (i, setting) in shortcuts.enumerate() {
                s.text(8, 17 + i * 9, &label(setting), TEXT);
                show_key(s, 216, 17 + i * 9, setting);
            }
            "Shortcuts"
        }
    };
    s.text(8, 3, title, TEXT);
    s.text(s.width - 18 * FONT_SIZE, 3, "Any key: go back", DIM);
}

fn label(setting: &Setting) -> String {
    match setting.action {
        Action::Browser => "Choose game".into(),
        Action::Debug => "Print registers".into(),
        Action::Slot(_) => "Slot 0 (and so on)".into(),
        Action::Rewind => "Rewind (hold)".into(),
        Action::FastForward => "Fast forward (hold)".into(),
        Action::Pad { bit: 0..=3, .. } => setting.name[..1].to_uppercase() + &setting.name[1..],
        Action::Pad { .. } | Action::Pad6 { .. } => match setting.name {
            "start" => "Start".into(),
            "mode" => "Mode".into(),
            name => name.to_uppercase(),
        },
        _ => (setting.name[..1].to_uppercase() + &setting.name[1..]).replace('_', " "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VirtualKeyCode as K;

    fn menus() -> Vec<Menu> {
        let item = |n| Item::new("Item", Command::Speed(n));
        vec![
            Menu { name: "One", items: vec![
                item(0), item(1).enabled(false), item(2).begins_group(), item(3).enabled(false),
            ] },
            Menu { name: "Two", items: vec![item(4).enabled(false), item(5)] },
            Menu { name: "Off", items: vec![item(6).enabled(false)] },
        ]
    }

    #[test]
    fn keys_skip_disabled_items() {
        let (m, mut bar) = (menus(), MenuBar::new(None, &menus()));
        let mut press = |key| { bar.key(key, false, &m) };
        assert_eq!(press(K::Return), Reply::Command(Command::Speed(0)));
        press(K::Down);
        assert_eq!(press(K::Return), Reply::Command(Command::Speed(2)));
        press(K::Down);
        assert_eq!(press(K::Return), Reply::Command(Command::Speed(0)));
        press(K::Up);
        assert_eq!(press(K::Return), Reply::Command(Command::Speed(2)));
        press(K::Right);
        assert_eq!(press(K::Return), Reply::Command(Command::Speed(5)));
        press(K::Right);
        press(K::Down);
        assert_eq!(press(K::Return), Reply::Done, "nothing to choose");
        press(K::Right);
        press(K::Left);
        press(K::Left);
        assert_eq!(press(K::Return), Reply::Command(Command::Speed(5)));
        assert_eq!(press(K::F5), Reply::Unused);
        assert_eq!(press(K::Escape), Reply::Command(Command::Resume));
        assert_eq!(bar.key(K::Return, true, &m), Reply::Done);
    }

    #[test]
    fn mouse() {
        let (m, mut bar) = (menus(), MenuBar::new(None, &menus()));
        // Rows begin at 16 and are 10 high; the third comes after a gap.
        assert_eq!(bar.click(20, 17, &m), Reply::Command(Command::Speed(0)));
        assert_eq!(bar.click(20, 27, &m), Reply::Done, "disabled");
        assert_eq!(bar.click(20, 42, &m), Reply::Command(Command::Speed(2)));
        bar.hover(20, 45, &m);
        assert_eq!(bar.row, Some(2));
        bar.hover(20, 30, &m);
        assert_eq!(bar.row, Some(2), "a disabled item is not selected");
        bar.hover(name_x(1, &m) + 3, 5, &m);
        assert_eq!((bar.menu, bar.row), (1, None));
        bar.key(K::Down, false, &m);
        assert_eq!(bar.row, Some(1));
        assert_eq!(bar.click(300, 200, &m), Reply::Command(Command::Resume));
        assert_eq!(bar.click(300, 5, &m), Reply::Command(Command::Resume));
    }

    #[test]
    fn pages() {
        let (m, mut bar) = (menus(), MenuBar::new(None, &menus()));
        bar.show_page(Page::Shortcuts);
        assert_eq!(bar.key(K::Return, true, &m), Reply::Done);
        assert!(bar.page.is_some());
        assert_eq!(bar.key(K::Return, false, &m), Reply::Done);
        assert!(bar.page.is_none());
        let mut bar = MenuBar::new(Some(Page::Controllers), &m);
        assert_eq!(bar.click(5, 5, &m), Reply::Command(Command::Resume));
    }
}
