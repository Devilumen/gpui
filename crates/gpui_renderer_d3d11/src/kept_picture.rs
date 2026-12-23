use gpui::{AtlasChanges, Corners, Damage, DamageRegion, PolychromeSprite, PrimitiveBatch, Scene};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// Smaller pictures are cheap to sample.
const MIN_KEPT_AREA: i64 = 256 * 256;

/// The largest picture of the last frame, such as the wallpaper behind a chat.
///
/// Sampling a picture takes WARP many times longer than copying the resulting pixels. Once a
/// picture has been sampled for twice as many pixels as it covers, its pixels are kept, so that
/// later frames can copy them. A picture that changes in every frame never gets there.
pub(crate) struct KeptPicture {
    /// The picture without its draw order, which other primitives can change.
    sprite: PolychromeSprite,
    /// Its position in [`Scene::polychrome_sprites`].
    index: usize,
    region: DamageRegion,
    state: State,
}

enum State {
    /// How many pixels were sampled since the picture last changed.
    Sampled(i64),
    /// Something below the picture shows through, or there is no room for its pixels.
    Unsuitable,
    Kept(ID3D11Texture2D),
}

/// A picture that a frame copies instead of sampling it.
pub(crate) struct PictureCopy {
    /// Its position in [`Scene::polychrome_sprites`].
    pub(crate) index: usize,
    /// How many quads are drawn before the picture.
    pub(crate) quads_below: usize,
    /// The pixels it covers, all of them opaque.
    pub(crate) region: DamageRegion,
    /// Those pixels.
    pub(crate) texture: ID3D11Texture2D,
}

impl KeptPicture {
    /// Finds the largest picture of `scene`, which is `previous` if that didn't change.
    pub(crate) fn find(
        previous: Option<Self>,
        scene: &Scene,
        changes: &AtlasChanges,
        target: DamageRegion,
    ) -> Option<Self> {
        let (index, sprite, region) = scene
            .polychrome_sprites
            .iter()
            .enumerate()
            .filter_map(|(index, sprite)| Some((index, sprite, covered_region(sprite, target)?)))
            .max_by_key(|(_, _, region)| region.area())?;
        let sprite = PolychromeSprite {
            order: 0,
            ..*sprite
        };
        let state = previous
            .filter(|previous| {
                previous.sprite == sprite
                    && previous.region == region
                    && !changes.touches(&sprite.tile)
            })
            .map_or(State::Sampled(0), |previous| previous.state);
        Some(Self {
            sprite,
            index,
            region,
            state,
        })
    }

    /// What to copy when redrawing `damage`, if the pixels were kept.
    pub(crate) fn copy(&self, scene: &Scene, damage: &Damage) -> Option<PictureCopy> {
        let State::Kept(texture) = &self.state else {
            return None;
        };
        if self.region.intersect(damage.bounds).is_empty() {
            return None;
        }
        let mut quads_below = 0;
        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Quads(range) => quads_below = range.end,
                PrimitiveBatch::PolychromeSprites { range, .. } if range.contains(&self.index) => {
                    break;
                }
                _ => {}
            }
        }
        Some(PictureCopy {
            index: self.index,
            quads_below,
            region: self.region,
            texture: texture.clone(),
        })
    }

    /// Counts the pixels that redrawing `damage` sampled. Returns the picture and the pixels it
    /// covers if they should be kept now.
    pub(crate) fn record(&mut self, damage: &Damage) -> Option<(usize, DamageRegion)> {
        let State::Sampled(sampled) = &mut self.state else {
            return None;
        };
        let regions = damage
            .sparse_regions()
            .unwrap_or(std::slice::from_ref(&damage.bounds));
        for region in regions {
            let covered = region.intersect(self.region);
            if !covered.is_empty() {
                *sampled += covered.area();
            }
        }
        (*sampled >= 2 * self.region.area()).then_some((self.index, self.region))
    }

    #[cfg(test)]
    pub(crate) fn is_kept(&self) -> bool {
        matches!(self.state, State::Kept(_))
    }

    /// Stores the pixels of the picture, or that they can't be kept.
    pub(crate) fn keep(&mut self, texture: Option<ID3D11Texture2D>) {
        self.state = texture.map_or(State::Unsuitable, State::Kept);
    }
}

/// The pixels of the target that `sprite` covers, if keeping them could be worth it.
fn covered_region(sprite: &PolychromeSprite, target: DamageRegion) -> Option<DamageRegion> {
    if sprite.opacity < 1.0
        || sprite.grayscale != false.into()
        || sprite.corner_radii != Corners::default()
    {
        return None;
    }
    let clip = sprite.bounds.intersect(&sprite.content_mask.bounds);
    let edges = [clip.left(), clip.top(), clip.right(), clip.bottom()].map(|edge| edge.as_f32());
    if edges.iter().any(|edge| edge.fract() != 0.0) {
        return None;
    }
    let [left, top, right, bottom] = edges.map(|edge| edge as i32);
    let region = target.intersect(DamageRegion {
        left,
        top,
        right,
        bottom,
    });
    // Telling whether a picture is opaque takes a copy of its tile, so the tile has to be small.
    let tile = sprite.tile.bounds.size;
    let tile_area = i64::from(tile.width.0) * i64::from(tile.height.0);
    (!region.is_empty() && region.area() >= tile_area.max(MIN_KEPT_AREA)).then_some(region)
}
