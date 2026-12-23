use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
};

use gpui::{
    AtlasTile, Bounds, ContentMask, MonochromeSprite, PolychromeSprite, PrimitiveBatch, Quad,
    ScaledPixels, Scene, Shadow, SubpixelSprite, TransformationMatrix, Underline,
};
use rustc_hash::FxHasher;

use crate::directx_atlas::AtlasChanges;

/// A rectangle of the render target, in whole device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Region {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl Region {
    /// The pixels a primitive can touch, with a pixel to spare for antialiased edges.
    fn painted(bounds: &Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>) -> Self {
        let bounds = bounds.intersect(&mask.bounds);
        if bounds.is_empty() {
            return Self::default();
        }
        Self {
            left: bounds.left().as_f32().floor() as i32 - 1,
            top: bounds.top().as_f32().floor() as i32 - 1,
            right: (bounds.right().as_f32().ceil() as i32).saturating_add(1),
            bottom: (bounds.bottom().as_f32().ceil() as i32).saturating_add(1),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    pub(crate) fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    // Only used on nonempty regions clipped to the target.
    pub(crate) fn area(self) -> i64 {
        i64::from(self.right - self.left) * i64::from(self.bottom - self.top)
    }
}

/// Limit both the search per changed primitive and the number of rectangles cleared.
pub(crate) const MAX_REGIONS: usize = 8;

#[derive(Clone, Default)]
pub(crate) struct Damage {
    pub(crate) bounds: Region,
    regions: [Region; MAX_REGIONS],
    /// Zero means to use `bounds` alone, including after running out of slots.
    count: usize,
}

impl Damage {
    fn add(&mut self, region: Region) {
        if region.is_empty() {
            return;
        }
        let collapsed = self.count == 0 && !self.bounds.is_empty();
        self.bounds = self.bounds.union(region);
        if collapsed {
            return;
        }
        for prior in &mut self.regions[..self.count] {
            let joined = prior.union(region);
            if joined.area() <= prior.area() + region.area() {
                *prior = joined;
                return;
            }
        }
        if let Some(next) = self.regions.get_mut(self.count) {
            *next = region;
            self.count += 1;
        } else {
            self.count = 0;
        }
    }

    fn regions(&self) -> &[Region] {
        if self.count == 0 {
            std::slice::from_ref(&self.bounds)
        } else {
            &self.regions[..self.count]
        }
    }

    /// Only pay for the extra depth clear if it can save at least half the pixels.
    pub(crate) fn sparse_regions(&self) -> Option<&[Region]> {
        let regions = self.regions();
        (regions.len() > 1
            && regions.iter().map(|r| r.area()).sum::<i64>() <= self.bounds.area() / 2)
            .then_some(regions)
    }
}

/// What every pixel of a frame depends on besides its scene.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FrameTarget {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) clear_color: [f32; 4],
}

/// A primitive as it was painted, identified by everything but its draw order.
#[derive(Clone, Copy, Debug)]
struct Painted {
    key: u64,
    region: Region,
}

/// Finds the part of the render target that differs from what it already holds.
#[derive(Default)]
pub(crate) struct FrameDamage {
    target: Option<FrameTarget>,
    painted: Vec<Painted>,
    /// What changed in each of the latest frames, one per buffer of the swap chain.
    /// The buffer about to be drawn into was last drawn that many frames ago.
    recent: VecDeque<Damage>,
}

impl FrameDamage {
    /// Makes the next frames redraw everything, because the buffers' contents are unknown.
    pub(crate) fn reset(&mut self) {
        self.target = None;
    }

    /// Records `scene` as the next frame and returns the regions to redraw in a buffer
    /// that was last drawn `buffer_count` frames ago.
    pub(crate) fn advance(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
    ) -> Damage {
        let whole = Region {
            left: 0,
            top: 0,
            right: target.width as i32,
            bottom: target.height as i32,
        };
        let painted = painted_in_order(scene);
        if self.target != Some(target) {
            self.target = Some(target);
            self.recent.clear();
            self.recent.resize(
                buffer_count,
                Damage {
                    bounds: whole,
                    ..Damage::default()
                },
            );
        } else {
            let mut changed = Damage::default();
            match atlas {
                AtlasChanges::Tiles(_) => {
                    let mut add = |region: Region| changed.add(region.intersect(whole));
                    changed_primitives(&self.painted, &painted, &mut add);
                    repainted_tiles(scene, atlas, add);
                }
                AtlasChanges::Everything => changed.add(whole),
            }
            self.recent.push_back(changed);
            while self.recent.len() > buffer_count {
                self.recent.pop_front();
            }
        }
        self.painted = painted;
        let mut redraw = Damage::default();
        for frame in &self.recent {
            for &region in frame.regions() {
                redraw.add(region);
            }
        }
        redraw
    }
}

fn painted_in_order(scene: &Scene) -> Vec<Painted> {
    let mut painted = Vec::with_capacity(scene.len());
    let (mut paints, mut curves, mut tiles) = (Vec::new(), Vec::new(), Vec::new());
    for batch in scene.batches() {
        match batch {
            PrimitiveBatch::Shadows(range) => {
                painted.extend(scene.shadows[range].iter().map(|shadow| Painted {
                    key: key(
                        0,
                        &Shadow {
                            order: 0,
                            ..*shadow
                        },
                    ),
                    region: Region::painted(&shadow.bounds, &shadow.content_mask),
                }))
            }
            PrimitiveBatch::Quads(range) => {
                painted.extend(scene.quads[range].iter().map(|quad| Painted {
                    key: key(1, &Quad { order: 0, ..*quad }),
                    region: Region::painted(&quad.bounds, &quad.content_mask),
                }))
            }
            PrimitiveBatch::Paths(range) => painted.extend(scene.paths[range].iter().map(|path| {
                paints.clear();
                curves.clear();
                tiles.clear();
                path.append_to(&mut paints, &mut curves, &mut tiles);
                Painted {
                    key: key(key(key(2, &paints), &curves), &tiles),
                    region: Region::painted(&path.bounds(), path.content_mask()),
                }
            })),
            PrimitiveBatch::Underlines(range) => {
                painted.extend(scene.underlines[range].iter().map(|underline| Painted {
                    key: key(
                        3,
                        &Underline {
                            order: 0,
                            ..*underline
                        },
                    ),
                    region: Region::painted(&underline.bounds, &underline.content_mask),
                }))
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => painted.extend(
                scene.monochrome_sprites[range]
                    .iter()
                    .map(|sprite| Painted {
                        key: key(
                            4,
                            &MonochromeSprite {
                                order: 0,
                                ..*sprite
                            },
                        ),
                        region: sprite_region(
                            &sprite.bounds,
                            &sprite.content_mask,
                            &sprite.transformation,
                        ),
                    }),
            ),
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                painted.extend(scene.subpixel_sprites[range].iter().map(|sprite| Painted {
                    key: key(
                        5,
                        &SubpixelSprite {
                            order: 0,
                            ..*sprite
                        },
                    ),
                    region: sprite_region(
                        &sprite.bounds,
                        &sprite.content_mask,
                        &sprite.transformation,
                    ),
                }))
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => painted.extend(
                scene.polychrome_sprites[range]
                    .iter()
                    .map(|sprite| Painted {
                        key: key(
                            6,
                            &PolychromeSprite {
                                order: 0,
                                ..*sprite
                            },
                        ),
                        region: Region::painted(&sprite.bounds, &sprite.content_mask),
                    }),
            ),
            // The D3D11 renderer draws none of these.
            PrimitiveBatch::Customs(_)
            | PrimitiveBatch::Surfaces(_)
            | PrimitiveBatch::NativeViews(_) => {}
        }
    }
    painted
}

/// A transformed sprite can land anywhere in its mask.
fn sprite_region(
    bounds: &Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    transformation: &TransformationMatrix,
) -> Region {
    if transformation.is_unit() {
        Region::painted(bounds, mask)
    } else {
        Region::painted(&mask.bounds, mask)
    }
}

fn key(seed: u64, primitive: &impl Hash) -> u64 {
    let mut hasher = FxHasher::default();
    seed.hash(&mut hasher);
    primitive.hash(&mut hasher);
    hasher.finish()
}

/// Covers every primitive that was added, removed or moved in the drawing order.
///
/// Outside these regions, both frames paint the same primitives in the same order.
fn changed_primitives(before: &[Painted], after: &[Painted], mut add: impl FnMut(Region)) {
    let same = |(before, after): &(&Painted, &Painted)| before.key == after.key;
    let prefix = before.iter().zip(after).take_while(same).count();
    let (before, after) = (&before[prefix..], &after[prefix..]);
    if before.is_empty() && after.is_empty() {
        return;
    }
    let suffix = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(same)
        .count();
    let (before, after) = (
        &before[..before.len() - suffix],
        &after[..after.len() - suffix],
    );

    let kept = longest_increasing(&matches(before, after));
    let (mut kept_before, mut kept_after) = (vec![false; before.len()], vec![false; after.len()]);
    for (before, after) in kept {
        kept_before[before] = true;
        kept_after[after] = true;
    }
    for (painted, kept) in before
        .iter()
        .zip(kept_before)
        .chain(after.iter().zip(kept_after))
    {
        if !kept {
            add(painted.region);
        }
    }
}

/// Pairs equal primitives by their indices, ordered by the index in `after`.
fn matches(before: &[Painted], after: &[Painted]) -> Vec<(usize, usize)> {
    let by_key = |painted: &[Painted]| {
        let mut indices = (0..painted.len()).collect::<Vec<_>>();
        indices.sort_unstable_by_key(|&index| (painted[index].key, index));
        indices
    };
    let (old, new) = (by_key(before), by_key(after));
    let (mut old, mut new) = (old.into_iter().peekable(), new.into_iter().peekable());
    let mut pairs = Vec::new();
    while let (Some(&old_index), Some(&new_index)) = (old.peek(), new.peek()) {
        let order = before[old_index].key.cmp(&after[new_index].key);
        if order.is_eq() {
            pairs.push((old_index, new_index));
        }
        if order.is_le() {
            old.next();
        }
        if order.is_ge() {
            new.next();
        }
    }
    pairs.sort_unstable_by_key(|&(_, new_index)| new_index);
    pairs
}

/// The longest subsequence of `pairs` whose first indices increase.
fn longest_increasing(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // `tails[n]` is the pair that ends the best subsequence of `n + 1` pairs so far.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous = vec![None; pairs.len()];
    for (index, pair) in pairs.iter().enumerate() {
        let length = tails.partition_point(|&tail| pairs[tail].0 < pair.0);
        previous[index] = length.checked_sub(1).map(|length| tails[length]);
        if length == tails.len() {
            tails.push(index);
        } else {
            tails[length] = index;
        }
    }
    let mut next = tails.last().copied();
    let mut longest = Vec::with_capacity(tails.len());
    while let Some(index) = next {
        longest.push(pairs[index]);
        next = previous[index];
    }
    longest
}

/// Covers the sprites whose pixels in the atlas were replaced since the last frame.
fn repainted_tiles(scene: &Scene, atlas: &AtlasChanges, mut damage: impl FnMut(Region)) {
    let mut add = |tile: &AtlasTile, painted: Region| {
        if atlas.touches(tile) {
            damage(painted);
        }
    };
    if atlas.is_empty() {
        return;
    }
    for sprite in &scene.monochrome_sprites {
        add(
            &sprite.tile,
            sprite_region(&sprite.bounds, &sprite.content_mask, &sprite.transformation),
        );
    }
    for sprite in &scene.subpixel_sprites {
        add(
            &sprite.tile,
            sprite_region(&sprite.bounds, &sprite.content_mask, &sprite.transformation),
        );
    }
    for sprite in &scene.polychrome_sprites {
        add(
            &sprite.tile,
            Region::painted(&sprite.bounds, &sprite.content_mask),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: FrameTarget = FrameTarget {
        width: 100,
        height: 100,
        clear_color: [0.0; 4],
    };

    fn quad(x: f32, y: f32) -> Quad {
        let bounds = Bounds {
            origin: gpui::point(x.into(), y.into()),
            size: gpui::size(10.0.into(), 10.0.into()),
        };
        Quad {
            bounds,
            content_mask: ContentMask { bounds },
            ..Quad::default()
        }
    }

    fn region(left: i32, top: i32, right: i32, bottom: i32) -> Region {
        Region {
            left,
            top,
            right,
            bottom,
        }
    }

    fn advance(
        damage: &mut FrameDamage,
        quads: &[Quad],
        target: FrameTarget,
        buffer_count: usize,
    ) -> Region {
        redraw(damage, quads, target, buffer_count).bounds
    }

    fn redraw(
        damage: &mut FrameDamage,
        quads: &[Quad],
        target: FrameTarget,
        buffer_count: usize,
    ) -> Damage {
        let mut scene = Scene::default();
        for quad in quads {
            scene.insert_primitive(*quad);
        }
        scene.finish();
        damage.advance(&scene, &AtlasChanges::default(), target, buffer_count)
    }

    #[test]
    fn damage_covers_where_a_primitive_was_and_is() {
        let mut damage = FrameDamage::default();
        let still = quad(80.0, 80.0);
        advance(&mut damage, &[quad(10.0, 10.0), still], TARGET, 1);
        assert_eq!(
            advance(&mut damage, &[quad(30.0, 10.0), still], TARGET, 1),
            region(9, 9, 41, 21)
        );
        assert!(advance(&mut damage, &[quad(30.0, 10.0), still], TARGET, 1).is_empty());
    }

    #[test]
    fn distant_changes_expire_separately_for_each_buffer() {
        let mut damage = FrameDamage::default();
        let first = quad(-4.5, 0.0);
        let second = quad(95.0, 90.0);
        for _ in 0..3 {
            advance(&mut damage, &[], TARGET, 3);
        }
        advance(&mut damage, &[first], TARGET, 3);
        for _ in 0..2 {
            let changes = redraw(&mut damage, &[first, second], TARGET, 3);
            assert_eq!(
                changes.sparse_regions().unwrap(),
                &[region(0, 0, 7, 11), region(94, 89, 100, 100)]
            );
        }
        assert_eq!(
            advance(&mut damage, &[first, second], TARGET, 3),
            region(94, 89, 100, 100)
        );
        assert!(advance(&mut damage, &[first, second], TARGET, 3).is_empty());
    }

    #[test]
    fn dense_and_fragmented_changes_use_one_bounding_rectangle() {
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], TARGET, 1);
        let dense = redraw(&mut damage, &[quad(1.0, 0.0), quad(15.0, 0.0)], TARGET, 1);
        assert_eq!(dense.bounds, region(0, 0, 26, 11));
        assert!(dense.sparse_regions().is_none());

        let scattered = (0..16)
            .map(|i| quad((i % 4) as f32 * 30.0, (i / 4) as f32 * 30.0))
            .collect::<Vec<_>>();
        let fragmented = redraw(&mut damage, &scattered, TARGET, 1);
        assert_eq!(fragmented.bounds, region(0, 0, 100, 100));
        assert!(fragmented.sparse_regions().is_none());
    }

    #[test]
    fn each_buffer_gets_the_changes_of_the_frames_it_missed() {
        let mut damage = FrameDamage::default();
        let whole = region(0, 0, 100, 100);
        for _ in 0..3 {
            assert_eq!(advance(&mut damage, &[], TARGET, 3), whole);
        }
        assert!(advance(&mut damage, &[], TARGET, 3).is_empty());
        for _ in 0..3 {
            assert_eq!(
                advance(&mut damage, &[quad(10.0, 10.0)], TARGET, 3),
                region(9, 9, 21, 21)
            );
        }
        assert!(advance(&mut damage, &[quad(10.0, 10.0)], TARGET, 3).is_empty());
    }

    #[test]
    fn another_target_or_a_reset_redraws_everything() {
        let mut damage = FrameDamage::default();
        let whole = region(0, 0, 100, 100);
        advance(&mut damage, &[], TARGET, 1);
        let clear_color = [1.0; 4];
        let target = FrameTarget {
            clear_color,
            ..TARGET
        };
        assert_eq!(advance(&mut damage, &[], target, 1), whole);
        assert!(advance(&mut damage, &[], target, 1).is_empty());
        damage.reset();
        assert_eq!(advance(&mut damage, &[], target, 1), whole);
    }

    #[test]
    fn only_primitives_that_changed_places_are_damaged() {
        let painted = |key| Painted {
            key,
            region: region(key as i32, 0, key as i32 + 1, 1),
        };
        let order = |keys: &[u64]| keys.iter().copied().map(painted).collect::<Vec<_>>();
        let changed = |before: &[u64], after: &[u64]| {
            let mut damage = Damage::default();
            changed_primitives(&order(before), &order(after), |rect| damage.add(rect));
            damage.bounds
        };
        assert_eq!(
            changed(&[1, 2, 3, 4, 5], &[1, 5, 2, 3, 4]),
            region(5, 0, 6, 1)
        );
        assert_eq!(changed(&[1, 2, 3, 4], &[1, 3, 4]), region(2, 0, 3, 1));
        assert_eq!(changed(&[7, 7, 1], &[7, 1]), region(7, 0, 8, 1));
        assert!(changed(&[1, 2, 2, 3], &[1, 2, 2, 3]).is_empty());
    }
}
