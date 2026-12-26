//! The damage of the last frames, to bring an older buffer up to date.

use crate::{MAX_BUFFERS, Rect, Region};

/// Enough frames for the oldest of the buffers.
const HISTORY: usize = MAX_BUFFERS;

#[derive(Debug, Default)]
pub(crate) struct DamageHistory {
    /// How many frames were presented since the last reset.
    frame: u64,
    /// The frame at which each buffer was last presented, 0 for never.
    shown: [u64; MAX_BUFFERS],
    /// The damage of frame `n` at `n % HISTORY`.
    damage: [Region; HISTORY],
}

impl DamageHistory {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// No frame was presented since the last reset: what is on screen is unknown.
    pub fn is_empty(&self) -> bool {
        self.frame == 0
    }

    /// The buffer doesn't hold the frame it was last presented with anymore.
    pub fn forget(&mut self, index: u8) {
        self.shown[index as usize] = 0;
    }

    pub fn age(&self, index: u8) -> u8 {
        let shown = self.shown[index as usize];
        if shown == 0 {
            0
        } else {
            u8::try_from(self.frame - shown + 1).unwrap_or(u8::MAX)
        }
    }

    /// What changed since buffer `index` was last presented.
    pub fn missed(&self, index: u8, full: Rect) -> Region {
        let shown = self.shown[index as usize];
        if shown == 0 || self.frame - shown >= HISTORY as u64 {
            return full.into();
        }
        (shown + 1..=self.frame).fold(Region::EMPTY, |missed, frame| {
            missed.union(self.damage[(frame % HISTORY as u64) as usize])
        })
    }

    pub fn presented(&mut self, index: u8, damage: Region) {
        self.frame += 1;
        self.damage[(self.frame % HISTORY as u64) as usize] = damage;
        self.shown[index as usize] = self.frame;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Rect = Rect::new(0, 0, 100, 100);

    #[test]
    fn new_buffers_missed_everything() {
        let history = DamageHistory::default();
        assert_eq!(history.age(0), 0, "never shown");
        assert_eq!(history.missed(0, FULL).rects(), [FULL]);
    }

    #[test]
    fn a_single_buffer_misses_nothing() {
        let mut history = DamageHistory::default();
        history.presented(0, FULL.into());
        assert_eq!(history.age(0), 1, "shown last frame");
        assert!(history.missed(0, FULL).is_empty());
    }

    #[test]
    fn older_buffers_missed_the_frames_since() {
        let mut history = DamageHistory::default();
        history.presented(0, FULL.into());
        history.presented(1, FULL.into());
        history.presented(0, Rect::new(0, 0, 10, 10).into());
        history.presented(1, Rect::new(50, 50, 10, 10).into());
        history.presented(2, Rect::new(80, 0, 10, 10).into());
        assert_eq!(history.age(0), 3, "shown three frames ago");
        assert_eq!(
            history.missed(0, FULL).rects(),
            [Rect::new(50, 50, 10, 10), Rect::new(80, 0, 10, 10)],
            "the damage of frames 4 and 5"
        );
    }

    #[test]
    fn buffers_older_than_the_history_missed_everything() {
        let mut history = DamageHistory::default();
        history.presented(0, FULL.into());
        for _ in 0..HISTORY {
            history.presented(1, Rect::new(0, 0, 1, 1).into());
        }
        assert_eq!(history.missed(0, FULL).rects(), [FULL]);
    }
}
