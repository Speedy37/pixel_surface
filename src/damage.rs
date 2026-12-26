//! The damage of the last frames, to bring an older buffer up to date.

use crate::{MAX_BUFFERS, Rect};

/// Enough frames for the oldest of the buffers.
const HISTORY: usize = MAX_BUFFERS;

#[derive(Debug, Default)]
pub(crate) struct DamageHistory {
    /// How many frames were presented since the last reset.
    frame: u64,
    /// The frame at which each buffer was last presented, 0 for never.
    shown: [u64; MAX_BUFFERS],
    /// The damage of frame `n` at `n % HISTORY`.
    damage: [Rect; HISTORY],
}

impl DamageHistory {
    pub fn reset(&mut self) {
        *self = Self::default();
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

    /// The region to render in buffer `index` for it to match the frame changing `damage`.
    pub fn redraw(&self, index: u8, damage: Rect, full: Rect) -> Rect {
        let shown = self.shown[index as usize];
        if shown == 0 || self.frame - shown >= HISTORY as u64 {
            return full;
        }
        (shown + 1..=self.frame).fold(damage, |redraw, frame| {
            redraw.union(self.damage[(frame % HISTORY as u64) as usize])
        })
    }

    pub fn presented(&mut self, index: u8, damage: Rect) {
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
    fn new_buffers_redraw_everything() {
        let history = DamageHistory::default();
        assert_eq!(history.age(0), 0, "never shown");
        assert_eq!(history.redraw(0, Rect::new(1, 1, 1, 1), FULL), FULL);
    }

    #[test]
    fn single_buffer_redraws_the_damage() {
        let mut history = DamageHistory::default();
        history.presented(0, FULL);
        let damage = Rect::new(10, 10, 5, 5);
        assert_eq!(history.age(0), 1, "shown last frame");
        assert_eq!(history.redraw(0, damage, FULL), damage);
    }

    #[test]
    fn older_buffers_add_the_frames_they_missed() {
        let mut history = DamageHistory::default();
        history.presented(0, FULL);
        history.presented(1, FULL);
        history.presented(0, Rect::new(0, 0, 10, 10));
        history.presented(1, Rect::new(50, 50, 10, 10));
        assert_eq!(history.age(0), 2, "shown two frames ago");
        assert_eq!(
            history.redraw(0, Rect::new(20, 20, 10, 10), FULL),
            Rect::new(20, 20, 40, 40),
            "the new damage and the one of frame 4"
        );
    }

    #[test]
    fn buffers_older_than_the_history_redraw_everything() {
        let mut history = DamageHistory::default();
        history.presented(0, FULL);
        for _ in 0..HISTORY {
            history.presented(1, Rect::new(0, 0, 1, 1));
        }
        assert_eq!(history.redraw(0, Rect::new(0, 0, 1, 1), FULL), FULL);
    }
}
