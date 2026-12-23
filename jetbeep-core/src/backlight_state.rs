//! Last backlight percent passed to `bus::backlight_set`.
//!
//! Firmware owns the backlight at boot, so core does not know the real value until the app sets
//! one. This store records the last clamped value on every platform; `bus::backlight_get` reads it.

use core::sync::atomic::{AtomicU8, Ordering};

// 255 can never be a clamped percent (the maximum stored value is `MAX_PERCENT`).
const UNSET: u8 = u8::MAX;
const MAX_PERCENT: u8 = 100;

pub(crate) struct BacklightState(AtomicU8);

impl BacklightState {
    pub(crate) const fn new() -> Self {
        Self(AtomicU8::new(UNSET))
    }

    /// Stores `percent` clamped to `0..=MAX_PERCENT` and returns the stored value.
    pub(crate) fn set(&self, percent: u8) -> u8 {
        let clamped = percent.min(MAX_PERCENT);
        // Relaxed: single workq thread, no ordering against other data.
        self.0.store(clamped, Ordering::Relaxed);
        clamped
    }

    /// Last stored percent, or `None` until the first `set`.
    pub(crate) fn get(&self) -> Option<u8> {
        match self.0.load(Ordering::Relaxed) {
            UNSET => None,
            value => Some(value),
        }
    }
}

pub(crate) static BACKLIGHT: BacklightState = BacklightState::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_state_reads_none_until_first_set() {
        let state = BacklightState::new();
        assert_eq!(state.get(), None);
        state.set(30);
        assert_eq!(state.get(), Some(30));
    }

    #[test]
    fn set_clamps_to_max_percent() {
        let state = BacklightState::new();
        for (input, expected) in [
            (0, 0),
            (30, 30),
            (100, 100),
            (101, 100),
            (150, 100),
            (255, 100),
        ] {
            assert_eq!(state.set(input), expected);
            assert_eq!(state.get(), Some(expected));
        }
    }
}
