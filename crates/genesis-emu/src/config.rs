//! The configuration file. Each setting is read on its own, so a mistake in one
//! leaves the others in effect.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize};
use toml::{Table, Value};

use crate::keys::{key_from_name, Bindings, SETTINGS};

pub(crate) const DEFAULT_FILE: &str = include_str!("default_config.toml");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) enum Region {
    #[default]
    Auto,
    J,
    U,
    E,
}

impl TryFrom<String> for Region {
    type Error = String;

    /// Upper and lower case are the same.
    fn try_from(name: String) -> Result<Self, String> {
        match name.to_ascii_uppercase().as_str() {
            "AUTO" => Ok(Region::Auto),
            "J" => Ok(Region::J),
            "U" => Ok(Region::U),
            "E" => Ok(Region::E),
            _ => Err(format!("unknown region '{name}' (expected auto, J, U or E)")),
        }
    }
}

impl Region {
    /// The code for `Emulator::force_region`, if the region is to be forced.
    pub(crate) fn code(self) -> Option<&'static str> {
        match self {
            Region::Auto => None,
            Region::J => Some("J"),
            Region::U => Some("U"),
            Region::E => Some("E"),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Config {
    pub(crate) rom_dir: Option<PathBuf>,
    pub(crate) scale: u32,
    pub(crate) region: Region,
    /// Percent.
    pub(crate) volume: u32,
    pub(crate) rewind_memory_mb: u32,
    pub(crate) fast_forward_limit: u32,
    pub(crate) keys: Bindings,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            rom_dir: None,
            scale: 2,
            region: Region::Auto,
            volume: 100,
            rewind_memory_mb: 64,
            fast_forward_limit: 4,
            keys: Bindings::default(),
        }
    }
}

/// `var` looks up an environment variable.
pub(crate) fn default_path(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        var("APPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| home.join("Library/Application Support"))
    } else {
        // The XDG specification says to ignore relative paths.
        var("XDG_CONFIG_HOME").filter(|p| p.is_absolute())
            .or_else(|| var("HOME").map(|home| home.join(".config")))
    };
    base.map(|dir| dir.join("genesis-emu").join("config.toml"))
}

/// Read a configuration file. Problems are described in the second value; the
/// settings they concern keep their defaults. A missing file is a problem only
/// if `required`.
pub(crate) fn load(path: &Path, required: bool) -> (Config, Vec<String>) {
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| "not UTF-8 text, using default settings".to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !required => return Default::default(),
        Err(e) => Err(format!("cannot read, using default settings: {e}")),
    };
    let (mut config, problems) = match text {
        Ok(text) => parse(&text),
        Err(problem) => (Config::default(), vec![problem]),
    };
    // A relative ROM directory is relative to the file.
    if let (Some(dir), Some(base)) = (&mut config.rom_dir, path.parent()) {
        *dir = base.join(&*dir);
    }
    (config, problems)
}

pub(crate) fn parse(text: &str) -> (Config, Vec<String>) {
    let mut config = Config::default();
    let mut problems = Vec::new();
    // Some Windows editors start files with a byte order mark.
    let mut table = match text.trim_start_matches('\u{feff}').parse::<Table>() {
        Ok(table) => table,
        Err(e) => {
            problems.push(format!("using default settings: {}", e.to_string().trim_end()));
            return (config, problems);
        }
    };

    let mut rom_dir = String::new();
    take(&mut table, "rom_dir", &mut rom_dir, &mut problems);
    config.rom_dir = (!rom_dir.is_empty()).then(|| rom_dir.into());
    take(&mut table, "region", &mut config.region, &mut problems);
    for (name, setting, min, max) in [
        ("scale", &mut config.scale, 1, 16),
        ("volume", &mut config.volume, 0, 100),
        ("rewind_memory_mb", &mut config.rewind_memory_mb, 0, 2048),
        ("fast_forward_limit", &mut config.fast_forward_limit, 2, 16),
    ] {
        let mut value = i64::from(*setting);
        take(&mut table, name, &mut value, &mut problems);
        if (min..=max).contains(&value) {
            *setting = value as u32;
        } else {
            problems.push(format!("{name}: {value} is not between {min} and {max}, using {setting}"));
        }
    }

    match table.remove("keys") {
        None => {}
        Some(Value::Table(keys)) => config.keys = parse_keys(keys, &mut problems),
        Some(_) => problems.push("keys: expected a table such as [keys.player1]".into()),
    }
    problems.extend(table.keys().map(|name| format!("{name}: unknown setting")));
    (config, problems)
}

/// Move the setting `name` out of `table` into `setting`, if present and valid.
fn take<T: DeserializeOwned>(
    table: &mut Table, name: &str, setting: &mut T, problems: &mut Vec<String>,
) {
    let Some(value) = table.remove(name) else { return };
    match value.try_into() {
        Ok(value) => *setting = value,
        Err(e) => problems.push(format!("{name}: {}, using the default", e.to_string().trim_end())),
    }
}

fn parse_keys(mut keys: Table, problems: &mut Vec<String>) -> Bindings {
    let mut chosen = HashMap::new();
    for section in ["player1", "player2", "system"] {
        let mut table = match keys.remove(section) {
            None => continue,
            Some(Value::Table(table)) => table,
            Some(_) => {
                problems.push(format!("keys.{section}: expected a table"));
                continue;
            }
        };
        for setting in SETTINGS.iter().filter(|s| s.section == section) {
            let Some(value) = table.remove(setting.name) else { continue };
            let path = setting.path();
            match value.as_str().map(|name| (name, key_from_name(name))) {
                Some(("", _)) => { chosen.insert(path, None); }
                Some((_, Some(key))) => { chosen.insert(path, Some(key)); }
                Some((name, None)) => problems.push(
                    format!("{path}: unknown key \"{name}\", using the default")),
                None => problems.push(
                    format!("{path}: expected a key name in quotes, using the default")),
            }
        }
        problems.extend(table.keys().map(|name| format!("keys.{section}.{name}: unknown setting")));
    }
    problems.extend(keys.keys().map(|name| format!("keys.{name}: unknown setting")));

    let (bindings, clashes) = Bindings::new(|s| chosen.get(&s.path()).copied());
    problems.extend(clashes);
    bindings
}

/// Write the default file. Never replaces an existing one.
pub(crate) fn write_default(path: &Path) -> Result<(), String> {
    let write = || {
        if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
        std::fs::File::create_new(path)?.write_all(DEFAULT_FILE.as_bytes())
    };
    write().map_err(|e: io::Error| match e.kind() {
        io::ErrorKind::AlreadyExists => format!("{} already exists, not changed", path.display()),
        _ => format!("Cannot write {}: {e}", path.display()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Action;
    use crate::slots::TestDir;
    use winit::event::VirtualKeyCode as K;

    /// Parse a file with exactly one problem, and return it.
    fn problem(text: &str) -> (Config, String) {
        let (config, mut problems) = parse(text);
        assert_eq!(problems.len(), 1, "{problems:?}");
        (config, problems.pop().unwrap())
    }

    #[test]
    fn empty_and_default_files_mean_defaults() {
        assert_eq!(parse(""), (Config::default(), vec![]));
        assert_eq!(parse(DEFAULT_FILE), (Config::default(), vec![]));
    }

    #[test]
    fn default_file_lists_every_setting() {
        let table: Table = DEFAULT_FILE.parse().unwrap();
        for name in ["rom_dir", "scale", "region", "volume", "rewind_memory_mb",
                     "fast_forward_limit"] {
            assert!(table.contains_key(name), "{name}");
        }
        for s in &SETTINGS {
            assert_eq!(table["keys"][s.section][s.name].as_str(), Some(s.default), "{}", s.path());
        }
    }

    #[test]
    fn settings_are_read() {
        let (c, problems) = parse("\u{feff}rom_dir = 'C:\\roms'\nscale = 3\nregion = \"e\"\n\
            volume = 0\nrewind_memory_mb = 0\nfast_forward_limit = 8\n\
            [keys.player1]\na = \"space\"\n[keys.system]\ndebug = \"\"\n");
        assert_eq!(problems, [""; 0]);
        assert_eq!(c.rom_dir, Some("C:\\roms".into()));
        assert_eq!((c.scale, c.region, c.volume), (3, Region::E, 0));
        assert_eq!((c.rewind_memory_mb, c.fast_forward_limit), (0, 8));
        assert_eq!(c.keys.get(K::Space), Some(Action::Pad { player: 1, bit: 6 }));
        assert_eq!((c.keys.get(K::Z), c.keys.get(K::F1)), (None, None));
        assert_eq!(c.keys.get(K::X), Some(Action::Pad { player: 1, bit: 4 }));
    }

    #[test]
    fn problems_name_the_setting_and_spare_the_others() {
        for (line, setting) in [
            ("volume = 101", "volume: "),
            ("volume = -1", "volume: "),
            ("volume = 'loud'", "volume: "),
            ("volume = 9223372036854775807", "volume: "),
            ("region = 'X'", "region: "),
            ("rom_dir = 3", "rom_dir: "),
            ("fast_forward_limit = 1", "fast_forward_limit: "),
            ("volumne = 3", "volumne: unknown setting"),
            ("keys = 3", "keys: "),
            ("[keys]\nplayer1 = 3", "keys.player1: "),
            ("[keys.player3]\na = 'A'", "keys.player3: unknown setting"),
            ("[keys.player1]\njump = 'A'", "keys.player1.jump: unknown setting"),
            ("[keys.player1]\na = 'Banana'", "keys.player1.a: unknown key \"Banana\""),
            ("[keys.player1]\na = 5", "keys.player1.a: "),
        ] {
            let (config, text) = problem(&format!("scale = 5\n{line}"));
            assert!(text.starts_with(setting), "{line}: {text}");
            assert!(!text.contains('\n'), "{text}");
            assert_eq!(config, Config { scale: 5, ..Config::default() }, "{line}");
        }
    }

    #[test]
    fn syntax_errors_give_the_line() {
        for text in ["scale = 3\nvolume = = 4", "scale = 3\nscale = 4", "[keys.player1\n"] {
            let (config, text) = problem(text);
            assert!(text.contains("line "), "{text}");
            assert_eq!(config, Config::default());
        }
    }

    #[test]
    fn duplicate_keys_are_reported() {
        let (c, text) = problem("[keys.player1]\na = 'J'\nb = 'j'");
        assert_eq!(text,
            "keys.player1.b: key \"J\" is already used by keys.player1.a, so this has no key");
        assert_eq!(c.keys.get(K::J), Some(Action::Pad { player: 1, bit: 6 }));
        // The user's choice wins over a default, whichever comes first.
        let (c, text) = problem("[keys.system]\npause = 'Up'");
        assert!(text.starts_with("keys.player1.up: key \"Up\""), "{text}");
        assert_eq!(c.keys.get(K::Up), Some(Action::Pause));
        // Exchanging two keys is fine.
        assert_eq!(parse("[keys.player1]\na = 'X'\nb = 'Z'").1, [""; 0]);
    }

    #[test]
    fn files() {
        let dir = TestDir::new("config");
        let path = dir.0.join("sub").join("config.toml");
        assert_eq!(load(&path, false), (Config::default(), vec![]));
        assert_eq!(load(&path, true).1.len(), 1);
        assert!(!path.exists(), "loading must not create the file");

        write_default(&path).unwrap();
        assert_eq!(load(&path, true), (Config::default(), vec![]));
        std::fs::write(&path, "rom_dir = 'roms'\nbad =").unwrap();
        assert!(write_default(&path).unwrap_err().contains("already exists"));
        assert_eq!(load(&path, true).1.len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), b"rom_dir = 'roms'\nbad =");

        std::fs::write(&path, "rom_dir = 'roms'").unwrap();
        assert_eq!(load(&path, true).0.rom_dir, Some(dir.0.join("sub").join("roms")));
        std::fs::write(&path, b"\xFF\xFE").unwrap();
        assert!(load(&path, true).1[0].contains("UTF-8"));
        assert_eq!(load(&dir.0, true).1.len(), 1, "a directory is not a file");
    }

    #[test]
    fn default_location() {
        let base = std::env::temp_dir();
        let path = default_path(|_| Some(base.clone().into())).unwrap();
        assert!(path.starts_with(&base) && path.ends_with("genesis-emu/config.toml"));
        assert_eq!(default_path(|_| None), None);
    }
}
