//! A few rectangles that don't overlap: the damage of a frame.

use crate::Rect;

/// Each rectangle costs a call on most platforms: past this, the closest ones are merged.
const MAX_RECTS: usize = 8;

/// Part of a surface, as a few rectangles that never overlap.
///
/// Adding a rectangle merges it with those it overlaps, and with the closest one when there are too
/// many: a region covers at least what was added to it, and can cover more.
#[derive(Clone, Copy, Default)]
pub struct Region {
    rects: [Rect; MAX_RECTS],
    len: usize,
}

impl Region {
    /// The whole surface, whatever its size.
    pub const ALL: Self = {
        let mut rects = [Rect::new(0, 0, 0, 0); MAX_RECTS];
        rects[0] = Rect::new(0, 0, u32::MAX, u32::MAX);
        Self { rects, len: 1 }
    };

    /// A region without any pixel.
    pub const EMPTY: Self = Self {
        rects: [Rect::new(0, 0, 0, 0); MAX_RECTS],
        len: 0,
    };

    /// The rectangles, none of them empty.
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.len]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The smallest rectangle containing the region.
    pub fn bounds(&self) -> Rect {
        self.rects()
            .iter()
            .fold(Rect::default(), |bounds, &rect| bounds.union(rect))
    }

    /// Cover `rect` too, an empty one being ignored.
    pub fn add(&mut self, mut rect: Rect) {
        if rect.is_empty() {
            return;
        }
        // Merging can make the rectangle reach others: check them all again.
        loop {
            let merged = self.rects().iter().position(|&other| {
                !rect.intersect(other).is_empty() || merge_cost(rect, other) == 0
            });
            let merged = match merged {
                Some(index) => index,
                None if self.len < MAX_RECTS => break,
                None => (0..self.len)
                    .min_by_key(|&index| merge_cost(rect, self.rects[index]))
                    .expect("MAX_RECTS > 0"),
            };
            rect = rect.union(self.rects[merged]);
            self.len -= 1;
            self.rects[merged] = self.rects[self.len];
        }
        self.rects[self.len] = rect;
        self.len += 1;
    }

    /// The part of the region inside `rect`.
    #[must_use]
    pub fn intersect(self, rect: Rect) -> Self {
        self.into_iter()
            .map(|other| other.intersect(rect))
            .collect()
    }

    /// Both regions.
    #[must_use]
    pub fn union(mut self, other: Self) -> Self {
        self.extend(other);
        self
    }
}

/// The pixels covered by merging two rectangles that neither covers.
fn merge_cost(a: Rect, b: Rect) -> u64 {
    let area = |rect: Rect| u64::from(rect.width) * u64::from(rect.height);
    area(a.union(b)).saturating_sub(area(a).saturating_add(area(b)))
}

impl std::fmt::Debug for Region {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.rects()).finish()
    }
}

impl Extend<Rect> for Region {
    fn extend<T: IntoIterator<Item = Rect>>(&mut self, rects: T) {
        for rect in rects {
            self.add(rect);
        }
    }
}

impl FromIterator<Rect> for Region {
    fn from_iter<T: IntoIterator<Item = Rect>>(rects: T) -> Self {
        let mut region = Self::EMPTY;
        region.extend(rects);
        region
    }
}

impl IntoIterator for Region {
    type Item = Rect;
    type IntoIter = std::iter::Take<std::array::IntoIter<Rect, MAX_RECTS>>;

    fn into_iter(self) -> Self::IntoIter {
        self.rects.into_iter().take(self.len)
    }
}

impl From<Rect> for Region {
    fn from(rect: Rect) -> Self {
        std::iter::once(rect).collect()
    }
}

impl From<&Self> for Region {
    fn from(region: &Self) -> Self {
        *region
    }
}

impl From<&[Rect]> for Region {
    fn from(rects: &[Rect]) -> Self {
        rects.iter().copied().collect()
    }
}

impl From<&Vec<Rect>> for Region {
    fn from(rects: &Vec<Rect>) -> Self {
        rects.as_slice().into()
    }
}

impl<const N: usize> From<[Rect; N]> for Region {
    fn from(rects: [Rect; N]) -> Self {
        rects.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distant_rectangles_stay_apart() {
        let rects = [Rect::new(0, 0, 10, 10), Rect::new(90, 90, 10, 10)];
        assert_eq!(Region::from(rects).rects(), rects);
    }

    #[test]
    fn adjacent_tiles_are_merged() {
        let tiles = (0..64).map(|i| Rect::new(i % 8 * 16, i / 8 * 16, 16, 16));
        let region: Region = tiles.collect();
        assert_eq!(region.rects(), [Rect::new(0, 0, 128, 128)]);
    }

    #[test]
    fn a_merge_reaches_the_others() {
        let mut region = Region::from([Rect::new(0, 0, 10, 10), Rect::new(20, 0, 10, 10)]);
        region.add(Rect::new(5, 0, 20, 10));
        assert_eq!(region.rects(), [Rect::new(0, 0, 30, 10)]);
    }

    #[test]
    fn everything_absorbs_the_rest() {
        let region = Region::from(Rect::new(5, 5, 5, 5)).union(Region::ALL);
        let full = Rect::new(0, 0, 100, 50);
        assert_eq!(region.intersect(full).rects(), [full]);
    }

    /// Whatever is added: covered, without any overlap, in a few rectangles.
    #[test]
    fn any_rectangles_are_covered_without_overlap() {
        let mut seed = 1u32;
        let mut random = |max: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % max
        };
        for _ in 0..500 {
            let added: Vec<Rect> = (0..random(30))
                .map(|_| Rect::new(random(60), random(60), random(12), random(12)))
                .collect();
            let region = Region::from(&added);
            assert!(region.rects().len() <= MAX_RECTS);
            for y in 0..72 {
                for x in 0..72 {
                    let pixel = Rect::new(x, y, 1, 1);
                    let count = |rects: &[Rect]| {
                        rects
                            .iter()
                            .filter(|rect| !rect.intersect(pixel).is_empty())
                            .count()
                    };
                    let covered = count(region.rects());
                    assert!(covered <= 1, "overlap at {x},{y} of {region:?}");
                    assert!(
                        covered == 1 || count(&added) == 0,
                        "{x},{y} is missing from {region:?}"
                    );
                }
            }
        }
    }
}
