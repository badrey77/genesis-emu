//! Playback control: ties pacing, speed, rewind and save slots to the machine.
//! Knows nothing about windows or keys.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use genesis_machine::{rewind::RewindBuffer, Emulator};
use crate::slots::{read_slot, slot_path, write_slot, SLOT_COUNT};
use crate::speed::{run_within, Action, Pacer, Speed, SNAPSHOT_INTERVAL};

const MESSAGE_TIME: Duration = Duration::from_secs(2);

/// What the frontend needs from the emulated machine.
pub(crate) trait Machine {
    fn run_frame(&mut self);
    fn frame_duration(&self) -> Duration;
    fn set_audio_enabled(&mut self, enabled: bool);
    fn save_state(&self) -> Vec<u8>;
    fn load_state(&mut self, data: &[u8]) -> Result<(), String>;
}

impl Machine for Emulator {
    fn run_frame(&mut self) {
        Emulator::run_frame(self);
        self.maybe_dump_diagnostics();
    }
    fn frame_duration(&self) -> Duration { Emulator::frame_duration(self) }
    fn set_audio_enabled(&mut self, enabled: bool) { self.audio_enabled = enabled; }
    fn save_state(&self) -> Vec<u8> { Emulator::save_state(self) }
    fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        Emulator::load_state(self, data)
    }
}

pub(crate) struct Frontend {
    pub(crate) speed: Speed,
    pacer: Pacer,
    rewind: RewindBuffer,
    frames_since_snapshot: u32,
    advance: bool,
    rom_path: PathBuf,
    slot: u8,
    /// Text shown in the title, and when it disappears.
    message: Option<(String, Instant)>,
}

impl Frontend {
    /// `rewind_budget` is in bytes; `fast_forward` is the most frames run per
    /// displayed picture while fast-forwarding.
    pub(crate) fn new(rom_path: PathBuf, rewind_budget: usize, fast_forward: u32) -> Self {
        Frontend {
            speed: Speed::new(fast_forward),
            pacer: Pacer::default(),
            rewind: RewindBuffer::new(rewind_budget),
            frames_since_snapshot: 0,
            advance: false,
            rom_path,
            slot: 0,
            message: None,
        }
    }

    /// Do whatever is due at `now`. Returns true if there is a new picture.
    pub(crate) fn tick(&mut self, machine: &mut impl Machine, now: Instant) -> bool {
        self.expire_message(now);
        let frame = machine.frame_duration();
        let ticks = self.pacer.ticks_due(now, self.speed.tick_period(frame));
        if ticks == 0 { return false }

        machine.set_audio_enabled(self.speed.audio_enabled());
        match self.speed.action() {
            Action::Run { frames } => {
                self.advance = false;
                // Leave part of the frame time for drawing.
                let started = Instant::now();
                run_within(frames * ticks, frame * 3 / 4, || started.elapsed(),
                    || self.run_frame(machine));
                true
            }
            Action::Paused => {
                let advance = std::mem::take(&mut self.advance);
                if advance { self.run_frame(machine); }
                advance
            }
            Action::Rewind => self.step_back(machine, now),
        }
    }

    /// When `tick` next has something to do.
    pub(crate) fn deadline(&self) -> Option<Instant> { self.pacer.deadline() }

    /// Run one more frame at the next tick if paused.
    pub(crate) fn advance_frame(&mut self) {
        self.advance = self.speed.action() == Action::Paused;
    }

    pub(crate) fn title(&self) -> String {
        let mut title = String::from("Genesis Emulator");
        if let Some(label) = self.speed.label() { title += &format!(" [{label}]"); }
        if let Some((text, _)) = &self.message { title += &format!(" - {text}"); }
        title
    }

    /// Text to show over the picture.
    pub(crate) fn overlay(&self) -> Option<String> {
        self.message.as_ref().map(|(text, _)| text.clone()).or_else(|| self.speed.label())
    }

    pub(crate) fn expire_message(&mut self, now: Instant) {
        if self.message_deadline().is_some_and(|until| now >= until) { self.message = None; }
    }

    pub(crate) fn message_deadline(&self) -> Option<Instant> {
        self.message.as_ref().map(|(_, until)| *until)
    }

    pub(crate) fn slot(&self) -> u8 { self.slot }

    pub(crate) fn slot_used(&self, slot: u8) -> bool { slot_path(&self.rom_path, slot).exists() }

    pub(crate) fn select_slot(&mut self, slot: u8, now: Instant) {
        if slot >= SLOT_COUNT { return }
        self.slot = slot;
        let empty = if self.slot_used(slot) { "" } else { " (empty)" };
        self.show(format!("Slot {slot} selected{empty}"), now);
    }

    pub(crate) fn save_slot(&mut self, machine: &impl Machine, now: Instant) {
        let slot = self.slot;
        let state = machine.save_state();
        let result = if state.is_empty() {
            Err("save states are not available".to_string())
        } else {
            write_slot(&slot_path(&self.rom_path, slot), &state).map_err(|e| e.to_string())
        };
        match result {
            Ok(()) => self.show(format!("Saved slot {slot}"), now),
            Err(e) => self.fail(format!("Saving slot {slot} failed: {e}"), now),
        }
    }

    /// Load the selected slot. Returns true if there is a new picture.
    pub(crate) fn load_slot(&mut self, machine: &mut impl Machine, now: Instant) -> bool {
        let slot = self.slot;
        let result = match read_slot(&slot_path(&self.rom_path, slot)) {
            Ok(Some(state)) => machine.load_state(&state),
            Ok(None) => {
                self.show(format!("Slot {slot} is empty"), now);
                return false;
            }
            Err(e) => Err(e.to_string()),
        };
        match result {
            Ok(()) => {
                self.show(format!("Loaded slot {slot}"), now);
                // While running, the next frame redraws anyway.
                let paused = self.speed.action() == Action::Paused;
                if paused { draw_loaded_state(machine); }
                paused
            }
            Err(e) => {
                self.fail(format!("Loading slot {slot} failed: {e}"), now);
                false
            }
        }
    }

    fn run_frame(&mut self, machine: &mut impl Machine) {
        machine.run_frame();
        self.frames_since_snapshot += 1;
        if self.frames_since_snapshot >= SNAPSHOT_INTERVAL {
            self.frames_since_snapshot = 0;
            let state = machine.save_state();
            if !state.is_empty() { self.rewind.push(state); }
        }
    }

    fn step_back(&mut self, machine: &mut impl Machine, now: Instant) -> bool {
        self.frames_since_snapshot = 0;
        let Some(state) = self.rewind.step_back() else {
            self.show("Nothing to rewind".into(), now);
            return false;
        };
        match machine.load_state(&state) {
            Ok(()) => {
                draw_loaded_state(machine);
                true
            }
            Err(e) => {
                self.fail(format!("Rewind failed: {e}"), now);
                false
            }
        }
    }

    pub(crate) fn show(&mut self, text: String, now: Instant) {
        self.message = Some((text, now + MESSAGE_TIME));
    }

    fn fail(&mut self, text: String, now: Instant) {
        eprintln!("{text}");
        self.show(text, now);
    }
}

/// Loading a state does not redraw the picture, so run one silent frame.
fn draw_loaded_state(machine: &mut impl Machine) {
    machine.set_audio_enabled(false);
    machine.run_frame();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slots::TestDir;

    const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 60);

    /// The "machine" is a frame counter; the picture is the frame last run.
    #[derive(Default)]
    struct Fake { frame: u32, picture: u32, audio: bool, heard: u32, no_states: bool }

    impl Machine for Fake {
        fn run_frame(&mut self) {
            self.frame += 1;
            self.picture = self.frame;
            self.heard += u32::from(self.audio);
        }
        fn frame_duration(&self) -> Duration { FRAME }
        fn set_audio_enabled(&mut self, enabled: bool) { self.audio = enabled; }
        fn save_state(&self) -> Vec<u8> {
            if self.no_states { Vec::new() } else { self.frame.to_le_bytes().to_vec() }
        }
        fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
            self.frame = u32::from_le_bytes(data.try_into().map_err(|_| "bad state")?);
            Ok(())
        }
    }

    fn run_ticks(f: &mut Frontend, m: &mut Fake, now: &mut Instant, ticks: u32) -> u32 {
        (0..ticks).filter(|_| {
            *now = f.deadline().unwrap_or(*now);
            f.tick(m, *now)
        }).count() as u32
    }

    fn setup() -> (Frontend, Fake, Instant) {
        (Frontend::new("none/game.md".into(), 64 << 20, 4), Fake::default(), Instant::now())
    }

    #[test]
    fn rewinding_steps_back_silently_and_resumes_there() {
        let (mut f, mut m, mut now) = setup();
        run_ticks(&mut f, &mut m, &mut now, 60);
        assert_eq!((m.frame, m.heard), (60, 60));

        f.speed.rewinding = true;
        assert!(f.title().contains("Rewind"));
        // Snapshots were taken at 60, 57, 54, ...; the picture is one later.
        for expected in [61, 58, 55] {
            assert_eq!(run_ticks(&mut f, &mut m, &mut now, 1), 1);
            assert_eq!(m.picture, expected);
        }
        run_ticks(&mut f, &mut m, &mut now, 100);
        assert_eq!(m.picture, 4, "stays at the oldest snapshot");
        assert_eq!(m.heard, 60);

        f.speed.rewinding = false;
        run_ticks(&mut f, &mut m, &mut now, 2);
        assert_eq!((m.frame, m.heard), (6, 62));
    }

    #[test]
    fn rewinding_takes_as_long_as_playing() {
        let (mut f, mut m, mut now) = setup();
        run_ticks(&mut f, &mut m, &mut now, 600);
        f.speed.rewinding = true;
        let end = now + Duration::from_secs(5);
        while now < end {
            run_ticks(&mut f, &mut m, &mut now, 1);
        }
        assert!((297..=304).contains(&m.frame), "{}", m.frame);
    }

    #[test]
    fn pause_and_single_step() {
        let (mut f, mut m, mut now) = setup();
        run_ticks(&mut f, &mut m, &mut now, 5);
        f.advance_frame(); // ignored unless paused
        f.speed.toggle_pause();
        assert_eq!(run_ticks(&mut f, &mut m, &mut now, 10), 0);
        f.advance_frame();
        assert_eq!(run_ticks(&mut f, &mut m, &mut now, 10), 1);
        assert_eq!((m.frame, m.heard), (6, 5));
        assert_eq!(f.title(), "Genesis Emulator [Paused]");
    }

    #[test]
    fn slots_save_load_and_report() {
        let dir = TestDir::new("frontend");
        let mut f = Frontend::new(dir.0.join("game.md"), 64 << 20, 4);
        let (_, mut m, mut now) = setup();
        run_ticks(&mut f, &mut m, &mut now, 10);
        f.select_slot(4, now);
        assert_eq!(f.title(), "Genesis Emulator - Slot 4 selected (empty)");
        assert!(!f.load_slot(&mut m, now));
        assert!(f.title().ends_with("Slot 4 is empty"));
        f.save_slot(&m, now);
        assert!(f.title().ends_with("Saved slot 4"));
        assert!(dir.0.join("game.st4").exists());

        run_ticks(&mut f, &mut m, &mut now, 10);
        assert!(!f.load_slot(&mut m, now));
        assert_eq!(m.frame, 10);
        // While paused, loading must redraw by itself.
        f.speed.toggle_pause();
        assert!(f.load_slot(&mut m, now));
        assert_eq!((m.picture, m.audio), (11, false));

        std::fs::write(dir.0.join("game.st4"), b"junk!").unwrap();
        assert!(!f.load_slot(&mut m, now));
        assert!(f.title().ends_with("Loading slot 4 failed: bad state"));
        run_ticks(&mut f, &mut m, &mut now, 200);
        assert_eq!(f.title(), "Genesis Emulator [Paused]", "message expires");
    }

    #[test]
    fn missing_save_state_support_is_reported() {
        let (mut f, mut m, mut now) = setup();
        m.no_states = true;
        run_ticks(&mut f, &mut m, &mut now, 10);
        f.save_slot(&m, now);
        assert!(f.title().contains("Saving slot 0 failed"));
        f.speed.rewinding = true;
        assert_eq!(run_ticks(&mut f, &mut m, &mut now, 1), 0);
        assert!(f.title().contains("Nothing to rewind"));
        assert_eq!(m.frame, 10);
    }
}
