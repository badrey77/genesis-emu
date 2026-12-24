//! The complete emulated console, without any window or input handling:
//! frame loop, save states, rewind history and diagnostic output.
//! Shared by the emulator (`genesis`) and the debugger (`geodbg`).

pub mod diag;
pub mod emulator;
pub mod output;
pub mod rewind;
pub mod state;

pub use emulator::{Emulator, JoyInput, Monitor, RunEnd};
