//! Save states: snapshot and restore of the whole emulated machine.

use crate::emulator::Emulator;

impl Emulator {
    /// Serialize the machine. ROM contents and host-side state are not included.
    pub(crate) fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }

    /// Restore a snapshot from `save_state`. On error the machine is unchanged.
    pub(crate) fn load_state(&mut self, _data: &[u8]) -> Result<(), String> {
        Err("save states are not implemented yet".into())
    }
}
