//! What keys do in a game, and the names both have in the configuration file.

use std::collections::HashMap;

use winit::event::VirtualKeyCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// A bit of `JoyInput::buttons`.
    Pad { player: u8, bit: u8 },
    /// A bit of `JoyInput::buttons6`.
    Pad6 { player: u8, bit: u8 },
    Slot(u8),
    Quit,
    Browser,
    Debug,
    Screenshot,
    SaveState,
    LoadState,
    Rewind,
    FastForward,
    Slower,
    Faster,
    Pause,
    AdvanceFrame,
    Menu,
    Help,
    Restart,
    PreviousSlot,
    NextSlot,
    VolumeDown,
    VolumeUp,
    Mute,
    Fullscreen,
}

pub(crate) struct Setting {
    /// Table inside `[keys]`.
    pub(crate) section: &'static str,
    pub(crate) name: &'static str,
    pub(crate) action: Action,
    /// Empty for none.
    pub(crate) default: &'static str,
}

impl Setting {
    pub(crate) fn path(&self) -> String { format!("keys.{}.{}", self.section, self.name) }
}

const fn set(
    section: &'static str, name: &'static str, action: Action, default: &'static str,
) -> Setting {
    Setting { section, name, action, default }
}
const fn pad(player: u8, bit: u8) -> Action { Action::Pad { player, bit } }
const fn pad6(player: u8, bit: u8) -> Action { Action::Pad6 { player, bit } }

pub(crate) const SETTINGS: [Setting; 55] = [
    set("player1", "up",    pad(1, 0), "Up"),
    set("player1", "down",  pad(1, 1), "Down"),
    set("player1", "left",  pad(1, 2), "Left"),
    set("player1", "right", pad(1, 3), "Right"),
    set("player1", "a",     pad(1, 6), "Z"),
    set("player1", "b",     pad(1, 4), "X"),
    set("player1", "c",     pad(1, 5), "C"),
    set("player1", "start", pad(1, 7), "Enter"),
    set("player1", "x",     pad6(1, 2), "A"),
    set("player1", "y",     pad6(1, 1), "S"),
    set("player1", "z",     pad6(1, 0), "D"),
    set("player1", "mode",  pad6(1, 3), "Q"),

    set("player2", "up",    pad(2, 0), "Numpad8"),
    set("player2", "down",  pad(2, 1), "Numpad2"),
    set("player2", "left",  pad(2, 2), "Numpad4"),
    set("player2", "right", pad(2, 3), "Numpad6"),
    set("player2", "a",     pad(2, 6), "Numpad7"),
    set("player2", "b",     pad(2, 4), "Numpad1"),
    set("player2", "c",     pad(2, 5), "Numpad3"),
    set("player2", "start", pad(2, 7), "Numpad0"),
    set("player2", "x",     pad6(2, 2), ""),
    set("player2", "y",     pad6(2, 1), ""),
    set("player2", "z",     pad6(2, 0), ""),
    set("player2", "mode",  pad6(2, 3), ""),

    set("system", "menu",          Action::Menu,         "Escape"),
    set("system", "help",          Action::Help,         "H"),
    set("system", "quit",          Action::Quit,         ""),
    set("system", "restart",       Action::Restart,      ""),
    set("system", "browser",       Action::Browser,      "F3"),
    set("system", "debug",         Action::Debug,        "F1"),
    set("system", "screenshot",    Action::Screenshot,   "F2"),
    set("system", "save_state",    Action::SaveState,    "F5"),
    set("system", "load_state",    Action::LoadState,    "F8"),
    set("system", "rewind",        Action::Rewind,       "Backspace"),
    set("system", "fast_forward",  Action::FastForward,  "Tab"),
    set("system", "slower",        Action::Slower,       "Minus"),
    set("system", "faster",        Action::Faster,       "Equals"),
    set("system", "pause",         Action::Pause,        "P"),
    set("system", "advance_frame", Action::AdvanceFrame, "N"),
    set("system", "previous_slot", Action::PreviousSlot, "F6"),
    set("system", "next_slot",     Action::NextSlot,     "F7"),
    set("system", "volume_down",   Action::VolumeDown,   "Comma"),
    set("system", "volume_up",     Action::VolumeUp,     "Period"),
    set("system", "mute",          Action::Mute,         "M"),
    set("system", "fullscreen",    Action::Fullscreen,   "F11"),
    set("system", "slot_0", Action::Slot(0), "0"),
    set("system", "slot_1", Action::Slot(1), "1"),
    set("system", "slot_2", Action::Slot(2), "2"),
    set("system", "slot_3", Action::Slot(3), "3"),
    set("system", "slot_4", Action::Slot(4), "4"),
    set("system", "slot_5", Action::Slot(5), "5"),
    set("system", "slot_6", Action::Slot(6), "6"),
    set("system", "slot_7", Action::Slot(7), "7"),
    set("system", "slot_8", Action::Slot(8), "8"),
    set("system", "slot_9", Action::Slot(9), "9"),
];

/// Keys whose name here is the name winit has for them.
macro_rules! same_names {
    ($($key:ident)*) => { &[$((stringify!($key), VirtualKeyCode::$key)),*] };
}

const SAME_NAMES: &[(&str, VirtualKeyCode)] = same_names! {
    A B C D E F G H I J K L M N O P Q R S T U V W X Y Z
    F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12
    Up Down Left Right Home End PageUp PageDown Insert Delete Escape Tab Space
    Minus Equals Comma Period Slash Backslash Semicolon Apostrophe Grave
    LBracket RBracket LShift RShift LControl RControl LAlt RAlt
    Numpad0 Numpad1 Numpad2 Numpad3 Numpad4 Numpad5 Numpad6 Numpad7 Numpad8 Numpad9
    NumpadAdd NumpadSubtract NumpadMultiply NumpadDivide NumpadDecimal NumpadEnter
    Pause Scroll OEM102
};

const OTHER_NAMES: &[(&str, VirtualKeyCode)] = &[
    ("Enter", VirtualKeyCode::Return),
    ("Backspace", VirtualKeyCode::Back),
    ("0", VirtualKeyCode::Key0),
    ("1", VirtualKeyCode::Key1),
    ("2", VirtualKeyCode::Key2),
    ("3", VirtualKeyCode::Key3),
    ("4", VirtualKeyCode::Key4),
    ("5", VirtualKeyCode::Key5),
    ("6", VirtualKeyCode::Key6),
    ("7", VirtualKeyCode::Key7),
    ("8", VirtualKeyCode::Key8),
    ("9", VirtualKeyCode::Key9),
    // Second names.
    ("Return", VirtualKeyCode::Return),
    ("-", VirtualKeyCode::Minus),
    ("=", VirtualKeyCode::Equals),
];

/// Upper and lower case are the same.
pub(crate) fn key_from_name(name: &str) -> Option<VirtualKeyCode> {
    SAME_NAMES.iter().chain(OTHER_NAMES)
        .find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|&(_, key)| key)
}

fn key_name(key: VirtualKeyCode) -> &'static str {
    SAME_NAMES.iter().chain(OTHER_NAMES).find(|(_, k)| *k == key).map_or("?", |(name, _)| name)
}

#[derive(Debug, PartialEq)]
pub(crate) struct Bindings(HashMap<VirtualKeyCode, Action>);

impl Default for Bindings {
    fn default() -> Self { Bindings::new(|_| None).0 }
}

impl Bindings {
    /// `chosen` gives the user's key for a setting: `None` if not set by the
    /// user, `Some(None)` for no key. A key can do one thing only: the user's
    /// choices win over defaults, and earlier settings over later ones. Also
    /// returns a message for each setting left without its key.
    pub(crate) fn new(
        chosen: impl Fn(&Setting) -> Option<Option<VirtualKeyCode>>,
    ) -> (Self, Vec<String>) {
        let mut owners: HashMap<VirtualKeyCode, &Setting> = HashMap::new();
        let mut problems = Vec::new();
        let (users, defaults): (Vec<_>, Vec<_>) = SETTINGS.iter()
            .map(|s| (s, chosen(s)))
            .partition(|(_, key)| key.is_some());
        let defaults = defaults.into_iter().map(|(s, _)| (s, key_from_name(s.default)));
        for (setting, key) in users.into_iter().map(|(s, k)| (s, k.flatten())).chain(defaults) {
            let Some(key) = key else { continue };
            if let Some(owner) = owners.get(&key) {
                problems.push(format!(
                    "{}: key \"{}\" is already used by {}, so this has no key",
                    setting.path(), key_name(key), owner.path()));
            } else {
                owners.insert(key, setting);
            }
        }
        (Bindings(owners.into_iter().map(|(k, s)| (k, s.action)).collect()), problems)
    }

    pub(crate) fn get(&self, key: VirtualKeyCode) -> Option<Action> {
        self.0.get(&key).copied()
    }

    /// The name of the key for `action`, or "" if it has none.
    pub(crate) fn name(&self, action: Action) -> &'static str {
        self.0.iter().find(|(_, a)| **a == action).map_or("", |(&key, _)| match key {
            VirtualKeyCode::Minus => "-",
            VirtualKeyCode::Equals => "=",
            VirtualKeyCode::Comma => ",",
            VirtualKeyCode::Period => ".",
            _ => key_name(key),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VirtualKeyCode as K;

    #[test]
    fn default_keys() {
        let b = Bindings::default();
        // Bits as in JoyInput.
        for (bit, (one, two)) in [
            (K::Up, K::Numpad8), (K::Down, K::Numpad2), (K::Left, K::Numpad4),
            (K::Right, K::Numpad6), (K::X, K::Numpad1), (K::C, K::Numpad3),
            (K::Z, K::Numpad7), (K::Return, K::Numpad0),
        ].into_iter().enumerate() {
            assert_eq!(b.get(one), Some(pad(1, bit as u8)));
            assert_eq!(b.get(two), Some(pad(2, bit as u8)));
        }
        for (bit, key) in [K::D, K::S, K::A, K::Q].into_iter().enumerate() {
            assert_eq!(b.get(key), Some(pad6(1, bit as u8)));
        }
        for (key, action) in [
            (K::Escape, Action::Menu), (K::Back, Action::Rewind), (K::Tab, Action::FastForward),
            (K::N, Action::AdvanceFrame), (K::F1, Action::Debug), (K::F2, Action::Screenshot),
            (K::F5, Action::SaveState), (K::F8, Action::LoadState), (K::Minus, Action::Slower),
            (K::Equals, Action::Faster), (K::P, Action::Pause), (K::Key0, Action::Slot(0)),
            (K::Key1, Action::Slot(1)), (K::Key9, Action::Slot(9)), (K::F3, Action::Browser),
        ] {
            assert_eq!(b.get(key), Some(action));
        }
        assert_eq!(b.get(K::B), None);
        assert_eq!((b.name(Action::Slower), b.name(Action::Slot(3)), b.name(Action::Quit)), ("-", "3", ""));
    }

    #[test]
    fn default_keys_exist_and_do_not_clash() {
        assert!(SETTINGS.iter().all(|s| s.default.is_empty() || key_from_name(s.default).is_some()));
        assert_eq!(Bindings::new(|_| None).1, [""; 0]);
    }

    #[test]
    fn names_ignore_case() {
        assert_eq!(key_from_name("numPAD4"), Some(K::Numpad4));
        assert_eq!(key_from_name("return"), key_from_name("Enter"));
        assert_eq!(key_from_name("Banana"), None);
        assert_eq!(key_name(K::Return), "Enter");
    }
}
