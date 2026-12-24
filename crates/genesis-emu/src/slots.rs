//! Save-state slot files, kept next to the ROM as `<rom stem>.st0` to `.st9`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(crate) const SLOT_COUNT: u8 = 10;

pub(crate) fn slot_path(rom: &Path, slot: u8) -> PathBuf {
    debug_assert!(slot < SLOT_COUNT);
    rom.with_extension(format!("st{slot}"))
}

/// Write a slot so that a crash leaves either the old file or the new one:
/// the data goes to a temporary file first, which then replaces the slot.
pub(crate) fn write_slot(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);

    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file); // Windows cannot rename an open file
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Read a slot. `None` means nothing has been saved there.
pub(crate) fn read_slot(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A fresh directory for one test, removed on drop.
#[cfg(test)]
pub(crate) struct TestDir(pub(crate) PathBuf);

#[cfg(test)]
impl TestDir {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("genesis-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_sit_next_to_the_rom() {
        let rom = Path::new("roms").join("sonic.md");
        assert_eq!(slot_path(&rom, 0), Path::new("roms").join("sonic.st0"));
        assert_eq!(slot_path(&rom, 9), Path::new("roms").join("sonic.st9"));
        // Only the last extension is replaced.
        assert_eq!(slot_path(Path::new("Game v1.1.bin"), 3), Path::new("Game v1.1.st3"));
        assert_eq!(slot_path(Path::new("game"), 3), Path::new("game.st3"));
    }

    #[test]
    fn write_replaces_and_leaves_no_temporary() {
        let dir = TestDir::new("slots");
        let path = dir.0.join("game.st1");
        assert_eq!(read_slot(&path).unwrap(), None);
        write_slot(&path, b"first").unwrap();
        write_slot(&path, b"second").unwrap();
        assert_eq!(read_slot(&path).unwrap().unwrap(), b"second");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn failed_replace_cleans_up() {
        let dir = TestDir::new("slots-fail");
        // A directory in the slot's place makes the rename fail.
        let path = dir.0.join("game.st1");
        fs::create_dir(&path).unwrap();
        assert!(write_slot(&path, b"data").is_err());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }
}
