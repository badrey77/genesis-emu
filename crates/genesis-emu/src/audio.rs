//! Volume control in front of the audio device.

use std::{cell::Cell, rc::Rc};

use genesis_audio::AudioOut;

struct Volume {
    out: Box<dyn AudioOut>,
    percent: Rc<Cell<u32>>,
    scaled: Vec<i16>,
}

impl AudioOut for Volume {
    fn push_samples(&mut self, samples: &[i16]) {
        let percent = self.percent.get() as i32;
        self.scaled.clear();
        self.scaled.extend(samples.iter().map(|&s| (i32::from(s) * percent / 100) as i16));
        self.out.push_samples(&self.scaled);
    }
    fn sample_rate(&self) -> u32 { self.out.sample_rate() }
    fn channels(&self) -> u16 { self.out.channels() }
}

/// `percent` is at most 100 and may change at any time.
pub(crate) fn with_volume(out: Box<dyn AudioOut>, percent: Rc<Cell<u32>>) -> Box<dyn AudioOut> {
    Box::new(Volume { out, percent, scaled: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Recorder(Rc<RefCell<Vec<i16>>>);
    impl AudioOut for Recorder {
        fn push_samples(&mut self, samples: &[i16]) { self.0.borrow_mut().extend(samples); }
        fn sample_rate(&self) -> u32 { 48000 }
        fn channels(&self) -> u16 { 2 }
    }

    #[test]
    fn scales_samples() {
        let percent = Rc::new(Cell::new(0));
        for (value, expected) in [
            (100, [32767, -32768, 10]), (50, [16383, -16384, 5]), (0, [0, 0, 0]),
        ] {
            let heard = Rc::new(RefCell::new(Vec::new()));
            let mut out = with_volume(Box::new(Recorder(heard.clone())), percent.clone());
            percent.set(value);
            out.push_samples(&[32767, -32768]);
            out.push_samples(&[10]);
            assert_eq!(*heard.borrow(), expected);
            assert_eq!((out.sample_rate(), out.channels()), (48000, 2));
        }
    }
}
