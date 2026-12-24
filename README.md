# genesis-emu

A Sega Genesis / Mega Drive emulator written in Rust, with a built-in ROM list, menus, save states, rewind and a debugger.

It has been developed and tested on Windows 11. The libraries it uses also support Linux and macOS, but it has not been tried there.

**No games are included.** You need your own ROM files (`.bin`, `.md`, `.gen` or `.smd`, not zipped).

## Features

- 68000 and Z80 processors, video chip (VDP), YM2612 and PSG sound
- NTSC and PAL (50 Hz) consoles, chosen from the ROM or by hand
- Two players, with 3-button and 6-button controllers on the keyboard
- Battery saves, 10 save-state slots per game and rewind
- Pause, frame advance, slow motion and fast-forward
- Menus for keyboard and mouse, full screen, PNG screenshots
- All in-game keys can be changed in a settings file
- `geodbg`, a command-line debugger with breakpoints, watchpoints and reverse stepping

## Build and run

Install [Rust](https://rustup.rs), then:

```sh
git clone https://github.com/badrey77/genesis-emu.git
cd genesis-emu
cargo build --release
```

Open a folder of games, or one game:

```sh
target/release/genesis path/to/roms
target/release/genesis path/to/game.md
```

On Windows the program is `target\release\genesis.exe`. You can also drop a game or folder onto its window.

| Option | Effect |
|---|---|
| `--scale N` | Window size, in multiples of 320x224 |
| `--region J\|U\|E` | Japan, USA or Europe (PAL) |
| `--config PATH` | Use this settings file |
| `--write-config` | Create a settings file with the defaults, then exit |
| `--trace FRAMES` | Run a game without a window, for testing |
| `--wav FILE` | With `--trace`, record the sound |

## Controls

### Controllers

| Button | Player 1 | Player 2 (number pad) |
|---|---|---|
| D-pad | Arrow keys | 8 / 2 / 4 / 6 |
| A / B / C | Z / X / C | 7 / 1 / 3 |
| Start | Enter | 0 |
| X / Y / Z | A / S / D | not set |
| Mode | Q | not set |

### Shortcuts in a game

| Key | Action |
|---|---|
| Escape or right-click | Menu (pauses the game) |
| H | Show all shortcuts |
| F3 | Back to the ROM list |
| F5 / F8 | Save / load state |
| 0-9, F6 / F7 | Choose a slot, previous / next slot |
| Backspace / Tab | Rewind / fast-forward, while held |
| - / = | Slower / faster |
| P / N | Pause / next frame |
| , / . / M | Quieter / louder / mute |
| F2 | Screenshot |
| F11 | Full screen |

In the ROM list, type to search, press Enter to open and **F4** for the menu.

Battery saves, save states and screenshots are stored next to the game file. Save states may stop working after an update to the emulator; battery saves do not depend on its version.

## Settings

**Game > Save settings** in the menu keeps the volume, region and window size. For everything else, such as keys and the ROM folder, run `genesis --write-config` and edit the file. It explains each setting. On Windows it is `%APPDATA%\genesis-emu\config.toml`.

## Tested games

These have been run into gameplay. None has been played through to the end.

- Sonic the Hedgehog
- Sonic the Hedgehog 3
- Streets of Rage 2
- Streets of Rage 3 (Europe)
- Gunstar Heroes
- Thunder Force IV (Europe)
- Aladdin
- Michael Jackson's Moonwalker
- Contra: Hard Corps (a modified version)

## Known limits

- No gamepad support yet
- Z80 interrupt modes 0 and 2 are not supported
- The timing of 68000 address errors is approximate
- Game Gear, Master System, 32X and Sega CD games do not run

## Development

| Crate | Contents |
|---|---|
| `genesis-core` | Shared types, ROM loading, regions |
| `genesis-cpu` | 68000 and the system bus |
| `genesis-vdp` | Video |
| `genesis-apu` | Z80, YM2612 and PSG |
| `genesis-audio` | Sound output |
| `genesis-machine` | The whole console: frame loop, save states, rewind |
| `genesis-emu` | The `genesis` program: window, menus, settings |
| `genesis-disasm` | 68000 disassembler |
| `genesis-debugger` | The `geodbg` debugger |

Run the tests with:

```sh
cargo test --release --workspace --lib --bins
```

The 68000 is also checked against the [SingleStepTests](https://github.com/SingleStepTests/ProcessorTests) 68000 test files, which are not included because of their size (about 194 MB). To run every test, put the `.json.gz` files from its `680x0/68000/v1` folder in a folder of your own, set `HARTE_TESTS` to that folder's absolute path, and run:

```sh
cargo test --release --workspace
```

Without those files, this second command fails.

## License

[MIT](LICENSE)
