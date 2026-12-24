//! Volume control in front of the audio device.

use genesis_audio::AudioOut;

struct Volume {
    out: Box<dyn AudioOut>,
    percent: i32,
    scaled: Vec<i16>,
}

impl AudioOut for Volume {
    fn push_samples(&mut self, samples: &[i16]) {
        self.scaled.clear();
        self.scaled.extend(samples.iter().map(|&s| (i32::from(s) * self.percent / 100) as i16));
        self.out.push_samples(&self.scaled);
    }
    fn sample_rate(&self) -> u32 { self.out.sample_rate() }
    fn channels(&self) -> u16 { self.out.channels() }
}

/// `percent` is at most 100.
pub(crate) fn with_volume(out: Box<dyn AudioOut>, percent: u32) -> Box<dyn AudioOut> {
    if percent >= 100 { return out }
    Box::new(Volume { out, percent: percent as i32, scaled: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    struct Recorder(Rc<RefCell<Vec<i16>>>);
    impl AudioOut for Recorder {
        fn push_samples(&mut self, samples: &[i16]) { self.0.borrow_mut().extend(samples); }
        fn sample_rate(&self) -> u32 { 48000 }
        fn channels(&self) -> u16 { 2 }
    }

    #[test]
    fn scales_samples() {
        for (percent, expected) in [
            (100, [32767, -32768, 10]), (50, [16383, -16384, 5]), (0, [0, 0, 0]),
        ] {
            let heard = Rc::new(RefCell::new(Vec::new()));
            let mut out = with_volume(Box::new(Recorder(heard.clone())), percent);
            out.push_samples(&[32767, -32768]);
            out.push_samples(&[10]);
            assert_eq!(*heard.borrow(), expected);
            assert_eq!((out.sample_rate(), out.channels()), (48000, 2));
        }
    }
}
