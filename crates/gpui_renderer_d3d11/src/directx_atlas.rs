use anyhow::Context as _;
use etagere::AtlasAllocator;
use std::cell::RefCell;
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    },
    Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_SAMPLE_DESC,
    },
};

use gpui::{
    AtlasBackend, AtlasChanges, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId,
    AtlasTextureKind, AtlasTextureList, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point,
    Size,
};

use crate::directx_devices::max_texture_dimension;

const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

const INITIAL_NON_IMAGE_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(512),
    height: DevicePixels(512),
};

const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;
const INITIAL_GLYPH_ROWS: DevicePixels = DevicePixels(128);
const IMAGE_ROW_BYTES: usize = 512 * 4;
const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;

fn texture_format(kind: AtlasTextureKind) -> (DXGI_FORMAT, u8) {
    match kind {
        AtlasTextureKind::Monochrome => (DXGI_FORMAT_R8_UNORM, 1),
        AtlasTextureKind::Polychrome => (DXGI_FORMAT_B8G8R8A8_UNORM, 4),
        AtlasTextureKind::Subpixel => (DXGI_FORMAT_R8G8B8A8_UNORM, 4),
    }
}

fn device_box(bounds: Bounds<DevicePixels>) -> D3D11_BOX {
    D3D11_BOX {
        left: bounds.left().0 as u32,
        top: bounds.top().0 as u32,
        front: 0,
        right: bounds.right().0 as u32,
        bottom: bounds.bottom().0 as u32,
        back: 1,
    }
}

fn is_dedicated_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

pub(crate) struct DirectXAtlas {
    state: RefCell<AtlasState<DirectXAtlasTextures>>,
    glyphs_invalidated: AtlasInvalidationFlag,
}

struct DirectXAtlasTextures {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    monochrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    polychrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    subpixel_textures: AtlasTextureList<DirectXAtlasTexture>,
    max_size: Size<DevicePixels>,
    changes: AtlasChanges,
    image_strip: Option<(AtlasTextureId, Bounds<DevicePixels>)>,
    strip_bytes: Vec<u8>,
    last_image: Option<(AtlasTextureId, Bounds<DevicePixels>)>,
}

struct DirectXAtlasTexture {
    id: AtlasTextureId,
    dedicated: bool,
    is_image: bool,
    allocator: AtlasAllocator,
    backing: AtlasBacking,
    live_atlas_keys: u32,
}

struct AtlasBacking {
    size: Size<DevicePixels>,
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

impl DirectXAtlas {
    pub(crate) fn new(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Self {
        let state = AtlasState::new(DirectXAtlasTextures {
            device: device.clone(),
            device_context: device_context.clone(),
            monochrome_textures: Default::default(),
            polychrome_textures: Default::default(),
            subpixel_textures: Default::default(),
            max_size: max_texture_size(device),
            changes: AtlasChanges::default(),
            image_strip: None,
            strip_bytes: Vec::new(),
            last_image: None,
        });
        let glyphs_invalidated = state.glyphs_invalidated_flag();
        DirectXAtlas {
            state: RefCell::new(state),
            glyphs_invalidated,
        }
    }

    /// Returns the view backing `id`, or `None` once every tile in it has been
    /// removed. A scene can still reference such a texture when a cached view
    /// replays a paint from before the image was dropped, so callers must skip
    /// those sprites rather than assume the texture exists.
    pub(crate) fn get_texture_view(
        &self,
        id: AtlasTextureId,
    ) -> Option<[Option<ID3D11ShaderResourceView>; 1]> {
        let mut state = self.state.borrow_mut();
        state.backend.last_image = None;
        if state
            .backend
            .image_strip
            .is_some_and(|(target, _)| target == id)
        {
            state.backend.flush_image_strip();
        }
        let texture = state.backend.texture(id)?;
        Some([Some(texture.backing.view.clone())])
    }

    /// Whether every texel of an image is opaque. Reads them back, which waits for the device.
    pub(crate) fn is_opaque(&self, tile: &AtlasTile) -> anyhow::Result<bool> {
        if tile.texture_id.kind != AtlasTextureKind::Polychrome
            || self.get_texture_view(tile.texture_id).is_none()
        {
            return Ok(false);
        }
        let state = self.state.borrow();
        let textures = &state.backend;
        let texture = textures
            .texture(tile.texture_id)
            .context("the tile's texture is missing")?;
        let bounds = tile.bounds;
        let (width, height) = (bounds.size.width.0 as u32, bounds.size.height.0 as u32);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture_format(tile.texture_id.kind).0,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut texels = None;
        // SAFETY: the description and the output slot are valid for the duration of the call.
        unsafe {
            textures
                .device
                .CreateTexture2D(&desc, None, Some(&mut texels))?
        };
        let texels = texels.context("creating a staging texture returned nothing")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to the context's device and have the same format, and the
        // tile lies within its texture. The staging texture was created for reading.
        unsafe {
            textures.device_context.CopySubresourceRegion(
                &texels,
                0,
                0,
                0,
                0,
                &texture.backing.texture,
                0,
                Some(&device_box(bounds)),
            );
            textures
                .device_context
                .Map(&texels, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let is_opaque = (0..height as usize).all(|row| {
            // SAFETY: `Map` succeeded, so each of the `height` rows has `width` texels of four
            // bytes at a multiple of `RowPitch`, readable until `Unmap`.
            let row = unsafe {
                std::slice::from_raw_parts(
                    mapped
                        .pData
                        .cast::<[u8; 4]>()
                        .byte_add(row * mapped.RowPitch as usize),
                    width as usize,
                )
            };
            row.iter().all(|texel| texel[3] == u8::MAX)
        });
        // SAFETY: the texture is mapped, and no slice of it is left.
        unsafe { textures.device_context.Unmap(&texels, 0) };
        Ok(is_opaque)
    }

    /// Whether the atlas changed since [`take_changes`](Self::take_changes) was last called.
    pub(crate) fn has_changes(&self) -> bool {
        !self.state.borrow().backend.changes.is_empty()
    }

    /// Returns what changed in the atlas since the last call.
    pub(crate) fn take_changes(&self) -> AtlasChanges {
        std::mem::take(&mut self.state.borrow_mut().backend.changes)
    }

    pub(crate) fn handle_device_lost(
        &self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
    ) {
        self.state.borrow_mut().clear(|textures| {
            textures.device = device.clone();
            textures.device_context = device_context.clone();
            textures.monochrome_textures = AtlasTextureList::default();
            textures.polychrome_textures = AtlasTextureList::default();
            textures.subpixel_textures = AtlasTextureList::default();
            textures.max_size = max_texture_size(device);
            textures.changes = AtlasChanges::Everything;
            textures.image_strip = None;
            textures.last_image = None;
        });
    }
}

impl PlatformAtlas for DirectXAtlas {
    fn get_or_insert_svg_with(
        &self,
        key: gpui::RenderSvgParams,
        build: &mut dyn FnMut() -> anyhow::Result<Option<gpui::SvgAlphaMask>>,
    ) -> anyhow::Result<Option<gpui::AtlasEntry>> {
        self.state.borrow_mut().get_or_insert_svg_with(key, build)
    }

    fn max_texture_dimension(&self) -> DevicePixels {
        self.state.borrow().backend.max_size.width
    }

    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<AtlasTile>> {
        self.state.borrow_mut().get_or_insert_with(key, build)
    }

    fn remove(&self, key: &AtlasKey) {
        self.state.borrow_mut().remove(key);
    }

    fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
        self.state.borrow_mut().remove_where(predicate);
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.state.borrow().texture_bytes(texture_id)
    }

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl AtlasBackend for DirectXAtlasTextures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> anyhow::Result<AtlasTile> {
        // `UpdateSubresource` trusts the size of the tile, so the driver would read past the end
        // of a shorter slice.
        let (_, bytes_per_pixel) = texture_format(kind);
        let required = (size.width.0.max(0) as usize)
            .saturating_mul(size.height.0.max(0) as usize)
            .saturating_mul(bytes_per_pixel as usize);
        anyhow::ensure!(
            bytes.len() >= required,
            "atlas tile needs {required} bytes, got {}",
            bytes.len()
        );
        let tile = self.allocate(size, kind, is_image)?;
        if is_image
            && kind == AtlasTextureKind::Polychrome
            && size.width.0 <= 128
            && size.height.0 <= 64
            && self.follows_image(tile)
        {
            self.stage_image(tile, &bytes[..required]);
        } else {
            if self
                .image_strip
                .is_some_and(|(target, _)| target == tile.texture_id)
            {
                self.flush_image_strip();
            }
            let texture = self
                .texture(tile.texture_id)
                .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
            texture.upload(
                &self.device_context,
                tile.bounds,
                bytes,
                size.width.to_bytes(bytes_per_pixel),
            );
        }
        self.changes.add(tile.texture_id, tile.bounds);
        Ok(tile)
    }

    fn remove(&mut self, tile: AtlasTile) {
        let id = tile.texture_id;

        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };

        let Some(texture_slot) = textures.textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            texture.deallocate(tile);
            if texture.is_unreferenced() {
                if self.image_strip.is_some_and(|(target, _)| target == id) {
                    self.image_strip = None;
                }
                if self.last_image.is_some_and(|(target, _)| target == id) {
                    self.last_image = None;
                }
                textures.free_list.push(texture.id.index as usize);
                self.changes.add_texture(texture.id);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.texture(texture_id).map_or(0, |texture| {
            let size = texture.backing.size;
            let (_, bytes_per_pixel) = texture_format(texture_id.kind);
            size.width.0 as usize * size.height.0 as usize * bytes_per_pixel as usize
        })
    }
}

impl DirectXAtlasTextures {
    fn follows_image(&mut self, tile: AtlasTile) -> bool {
        let bounds = tile.bounds;
        let Some((id, last)) = self.last_image.replace((tile.texture_id, bounds)) else {
            return false;
        };
        if id != tile.texture_id || last.size.height != bounds.size.height {
            return false;
        }
        let same_row = last.top() == bounds.top() && last.right() == bounds.left();
        let next_row =
            self.image_strip.is_some() && last.bottom() == bounds.top() && bounds.left().0 == 0;
        same_row || next_row
    }

    fn stage_image(&mut self, tile: AtlasTile, bytes: &[u8]) {
        let row_bytes = tile.bounds.size.width.0 as usize * 4;
        let offset = if let Some((id, strip)) = &mut self.image_strip
            && *id == tile.texture_id
            && strip.right() == tile.bounds.left()
            && strip.top() == tile.bounds.top()
            && strip.size.height == tile.bounds.size.height
            && strip.size.width.0 as usize * 4 + row_bytes <= IMAGE_ROW_BYTES
        {
            let offset = strip.size.width.0 as usize * 4;
            strip.size.width += tile.bounds.size.width;
            offset
        } else {
            self.flush_image_strip();
            self.image_strip = Some((tile.texture_id, tile.bounds));
            let length = IMAGE_ROW_BYTES * tile.bounds.size.height.0 as usize;
            if self.strip_bytes.len() < length {
                self.strip_bytes
                    .reserve_exact(length - self.strip_bytes.len());
                self.strip_bytes.resize(length, 0);
            }
            0
        };
        for (row, src) in self
            .strip_bytes
            .chunks_exact_mut(IMAGE_ROW_BYTES)
            .zip(bytes.chunks_exact(row_bytes))
        {
            row[offset..offset + row_bytes].copy_from_slice(src);
        }
    }

    fn flush_image_strip(&mut self) {
        if let Some((id, bounds)) = self.image_strip.take() {
            let texture = self.texture(id).expect("pending image page was released");
            texture.upload(
                &self.device_context,
                bounds,
                &self.strip_bytes,
                IMAGE_ROW_BYTES as u32,
            );
        }
    }

    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
        is_image: bool,
    ) -> anyhow::Result<AtlasTile> {
        anyhow::ensure!(
            size.width.0 > 0
                && size.height.0 > 0
                && size.width <= self.max_size.width
                && size.height <= self.max_size.height,
            "invalid atlas tile size: {size:?}"
        );
        let dedicated = is_dedicated_size(size);
        if !dedicated {
            let textures = match texture_kind {
                AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
                AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            };

            for texture in textures
                .iter_mut()
                .rev()
                .filter(|texture| !texture.dedicated && texture.is_image == is_image)
            {
                let Some(tile) = texture.allocate(size) else {
                    continue;
                };
                if tile.bounds.bottom() > texture.backing.size.height {
                    texture
                        .backing
                        .grow(&self.device, &self.device_context, texture_kind)
                        .inspect_err(|_| texture.deallocate(tile))?;
                }
                return Ok(tile);
            }
        }

        self.push_texture(size, texture_kind, dedicated, is_image)
    }

    fn packed_page_size(
        &self,
        kind: AtlasTextureKind,
        is_image: bool,
        tile_width: DevicePixels,
    ) -> Size<DevicePixels> {
        let textures = match kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        let mut pages = textures
            .textures
            .iter()
            .flatten()
            .filter(|texture| !texture.dedicated && texture.is_image == is_image);
        if !is_image && pages.next().is_none() {
            return INITIAL_NON_IMAGE_ATLAS_SIZE;
        }
        let half_width = DEFAULT_ATLAS_SIZE.width.0 / 2;
        if is_image
            && tile_width.0 >= 16
            && half_width % tile_width.0 == 0
            && pages.nth(1).is_none()
        {
            return Size {
                width: DevicePixels(half_width),
                ..DEFAULT_ATLAS_SIZE
            };
        }
        DEFAULT_ATLAS_SIZE
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
        dedicated: bool,
        is_image: bool,
    ) -> anyhow::Result<AtlasTile> {
        let size = if dedicated {
            min_size.min(&self.max_size)
        } else {
            self.packed_page_size(kind, is_image, min_size.width)
                .min(&self.max_size)
        };
        // Keep the allocator's full page so the tile positions and batch boundaries
        // are independent of how many rows currently have storage on the device.
        let mut backing_size = size;
        if !dedicated
            && !is_image
            && size == INITIAL_NON_IMAGE_ATLAS_SIZE
            && min_size.height <= INITIAL_GLYPH_ROWS
        {
            backing_size.height = INITIAL_GLYPH_ROWS;
        }
        let texture_list = match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };
        let index = texture_list
            .free_list
            .last()
            .copied()
            .unwrap_or(texture_list.textures.len());
        let mut texture = DirectXAtlasTexture {
            id: AtlasTextureId {
                index: index as u32,
                kind,
            },
            dedicated,
            is_image,
            allocator: AtlasAllocator::new(device_size_to_etagere(size)),
            backing: AtlasBacking::new(&self.device, kind, backing_size)?,
            live_atlas_keys: 0,
        };
        let tile = texture
            .allocate(min_size)
            .context("tile did not fit a new atlas page")?;
        self.changes.add_texture(texture.id);
        if let Some(ix) = texture_list.free_list.pop() {
            texture_list.textures[ix] = Some(texture);
        } else {
            texture_list.textures.push(Some(texture));
        }
        Ok(tile)
    }

    fn texture(&self, id: AtlasTextureId) -> Option<&DirectXAtlasTexture> {
        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        textures.textures.get(id.index as usize)?.as_ref()
    }
}

impl AtlasBacking {
    fn new(
        device: &ID3D11Device,
        kind: AtlasTextureKind,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<Self> {
        let (pixel_format, _) = texture_format(kind);
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.0 as u32,
            Height: size.height.0 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: pixel_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        let mut view = None;
        // SAFETY: the descriptor and both out parameters live through the calls. The
        // default view covers the single mip of this shader-readable texture.
        unsafe {
            device.CreateTexture2D(&texture_desc, None, Some(&mut texture))?;
            let texture = texture.context("CreateTexture2D returned no atlas texture")?;
            device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            let view = view.context("CreateShaderResourceView returned no atlas view")?;
            Ok(Self {
                size,
                texture,
                view,
            })
        }
    }

    fn grow(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        kind: AtlasTextureKind,
    ) -> anyhow::Result<()> {
        let new = Self::new(device, kind, INITIAL_NON_IMAGE_ATLAS_SIZE)?;
        // SAFETY: only the short first page can grow. Both textures have the same
        // format and width and the old mip fits in the taller one at (0, 0).
        unsafe {
            context.CopySubresourceRegion(&new.texture, 0, 0, 0, 0, &self.texture, 0, None);
        }
        // Recorded sprites use texel coordinates and shaders query the current view's
        // dimensions. Copy before uploading the tile that crosses the old bottom.
        *self = new;
        Ok(())
    }
}

impl DirectXAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        if !self.dedicated && self.live_atlas_keys >= MAX_PACKED_TILES_PER_TEXTURE {
            return None;
        }
        let allocation = self.allocator.allocate(device_size_to_etagere(size))?;
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
            padding: 0,
        };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    fn upload(
        &self,
        device_context: &ID3D11DeviceContext,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
        row_pitch: u32,
    ) {
        let (_, bytes_per_pixel) = texture_format(self.id.kind);
        let width = bounds.size.width.to_bytes(bytes_per_pixel);
        assert!(row_pitch >= width);
        assert!(
            bytes.len()
                >= (bounds.size.height.0 as usize - 1) * row_pitch as usize + width as usize
        );
        // SAFETY: `insert` checked that `bytes` covers every row of the box, which `allocate`
        // placed inside this texture.
        unsafe {
            device_context.UpdateSubresource(
                &self.backing.texture,
                0,
                Some(&device_box(bounds)),
                bytes.as_ptr() as _,
                row_pitch,
                0,
            );
        }
    }

    fn deallocate(&mut self, tile: AtlasTile) {
        self.allocator.deallocate(tile.tile_id.into());
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&self) -> bool {
        self.live_atlas_keys == 0
    }
}

fn max_texture_size(device: &ID3D11Device) -> Size<DevicePixels> {
    let dimension = DevicePixels(max_texture_dimension(device) as i32);
    Size::new(dimension, dimension)
}

fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    etagere::Size::new(size.width.into(), size.height.into())
}

fn etagere_point_to_device(value: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels::from(value.x),
        y: DevicePixels::from(value.y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ImageId, RenderImageParams};
    use std::borrow::Cow;
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_1},
            Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice},
        },
    };

    fn create_atlas() -> DirectXAtlas {
        create_atlas_at(None)
    }

    fn create_atlas_at(feature_levels: Option<&[D3D_FEATURE_LEVEL]>) -> DirectXAtlas {
        let mut device: Option<ID3D11Device> = None;
        let mut device_context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                feature_levels,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut device_context),
            )
        }
        .expect("failed to create a WARP Direct3D 11 device");
        DirectXAtlas::new(
            &device.expect("D3D11CreateDevice returned no device"),
            &device_context.expect("D3D11CreateDevice returned no device context"),
        )
    }

    fn make_image_key(image_id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(image_id),
            frame_index: 0,
        })
    }

    fn insert_tile(atlas: &DirectXAtlas, key: AtlasKey, size: Size<DevicePixels>) -> AtlasTile {
        atlas
            .get_or_insert_with(key, &mut || {
                let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
                Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some")
    }

    #[test]
    fn separate_images_skip_the_copy() {
        let atlas = create_atlas();
        for index in 1..=8 {
            let size = Size::new(
                DevicePixels(64),
                DevicePixels(if index % 2 == 0 { 32 } else { 64 }),
            );
            insert_tile(&atlas, make_image_key(index), size);
        }
        let state = atlas.state.borrow();
        assert!(state.backend.image_strip.is_none());
        assert!(state.backend.strip_bytes.is_empty());
    }

    #[test]
    fn adjacent_images_share_a_write_until_the_page_is_sampled() -> anyhow::Result<()> {
        let atlas = create_atlas();
        let size = Size::new(DevicePixels(64), DevicePixels(64));
        let insert = |key, value| {
            atlas.get_or_insert_with(make_image_key(key), &mut || {
                Ok(Some((size, Cow::Owned(vec![value; 64 * 64 * 4 + 8]))))
            })
        };
        let single = insert(0, 17)?.unwrap();
        assert!(atlas.state.borrow().backend.strip_bytes.is_empty());
        let first = insert(1, 37)?.unwrap();
        assert_eq!(single.texture_id, first.texture_id);
        let next = insert(2, 91)?.unwrap();
        assert_eq!(first.texture_id, next.texture_id);
        {
            let state = atlas.state.borrow();
            let (id, bounds) = state.backend.image_strip.unwrap();
            assert_eq!(id, first.texture_id);
            assert_eq!(bounds.origin, first.bounds.origin);
            assert_eq!(bounds.size, Size::new(DevicePixels(128), DevicePixels(64)));
            for row in state
                .backend
                .strip_bytes
                .chunks_exact(IMAGE_ROW_BYTES)
                .take(64)
            {
                assert_eq!(&row[..256], &[37; 256]);
                assert_eq!(&row[256..512], &[91; 256]);
            }
        }
        assert!(atlas.get_texture_view(first.texture_id).is_some());
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        insert(3, 73)?;
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        Ok(())
    }

    #[test]
    fn image_writes_do_not_survive_page_or_device_replacement() {
        let atlas = create_atlas();
        let key = make_image_key(1);
        let small = Size::new(DevicePixels(64), DevicePixels(64));
        insert_tile(&atlas, make_image_key(2), small);
        let first = insert_tile(&atlas, key.clone(), small);
        assert!(atlas.state.borrow().backend.image_strip.is_some());
        atlas.remove(&key);
        atlas.remove(&make_image_key(2));
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        let next = insert_tile(&atlas, key, small);
        assert_eq!(first.texture_id, next.texture_id);
        insert_tile(&atlas, make_image_key(3), small);
        assert!(atlas.state.borrow().backend.image_strip.is_some());
        let replacement = create_atlas();
        let state = replacement.state.borrow();
        atlas.handle_device_lost(&state.backend.device, &state.backend.device_context);
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        assert!(atlas.get_texture_view(next.texture_id).is_none());
    }

    #[test]
    fn short_image_upload_leaves_the_key_free_for_a_retry() -> anyhow::Result<()> {
        let atlas = create_atlas();
        let key = make_image_key(1);
        let size = Size::new(DevicePixels(2), DevicePixels(2));
        let result = atlas.get_or_insert_with(key.clone(), &mut || {
            Ok(Some((size, Cow::Borrowed(&[0; 15]))))
        });
        assert!(result.is_err());

        let mut built_again = false;
        let tile = atlas.get_or_insert_with(key, &mut || {
            built_again = true;
            Ok(Some((size, Cow::Borrowed(&[0; 16]))))
        })?;
        assert!(built_again && tile.is_some());
        Ok(())
    }

    #[test]
    fn incomplete_upload_does_not_grow_the_page_or_cache_the_key() -> anyhow::Result<()> {
        let atlas = create_atlas();
        let size = gpui::size(DevicePixels(256), DevicePixels(128));
        let key = |path: &'static str| {
            AtlasKey::Svg(gpui::RenderSvgParams {
                path: path.into(),
                size,
            })
        };
        let first = insert_tile(&atlas, key("left"), size);
        insert_tile(&atlas, key("right"), size);
        let before = atlas.texture_bytes(first.texture_id);
        assert_eq!(before, 512 * 128);
        atlas.take_changes();

        let next = key("next shelf");
        let bytes = vec![255; 256 * 128];
        let result = atlas.get_or_insert_with(next.clone(), &mut || {
            Ok(Some((size, Cow::Borrowed(&bytes[1..]))))
        });
        assert!(result.is_err());
        assert!(atlas.take_changes().is_empty());
        assert_eq!(atlas.texture_bytes(first.texture_id), before);
        let tile = atlas
            .get_or_insert_with(next, &mut || Ok(Some((size, Cow::Borrowed(&bytes)))))?
            .expect("missing replacement tile");
        assert_eq!(tile.texture_id, first.texture_id);
        assert_eq!(tile.bounds.left(), DevicePixels(0));
        assert_eq!(tile.bounds.top(), size.height);
        assert_eq!(atlas.texture_bytes(tile.texture_id), 512 * 512);
        for name in ["left", "right", "next shelf"] {
            atlas.remove(&key(name));
        }
        assert_eq!(atlas.texture_bytes(tile.texture_id), 0);
        let reused = insert_tile(&atlas, key("reused"), size);
        assert_eq!(reused.texture_id, first.texture_id);
        assert_eq!(atlas.texture_bytes(reused.texture_id), before);
        Ok(())
    }

    #[test]
    fn texture_limit_follows_the_feature_level() {
        let atlas = create_atlas_at(Some(&[D3D_FEATURE_LEVEL_10_1]));
        let largest = atlas.max_texture_dimension();
        assert_eq!(largest, DevicePixels(8192));
        insert_tile(
            &atlas,
            make_image_key(1),
            Size::new(largest, DevicePixels(1)),
        );
        assert_eq!(create_atlas().max_texture_dimension(), DevicePixels(16384));
    }

    #[test]
    fn test_oversized_tiles_use_dedicated_exact_size_textures() {
        let atlas = create_atlas();

        let wide = Size {
            width: DevicePixels(1400),
            height: DevicePixels(300),
        };
        let small = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let wide_key = make_image_key(1);
        let small_key = make_image_key(2);

        let wide_tile = insert_tile(&atlas, wide_key.clone(), wide);
        let small_tile = insert_tile(&atlas, small_key, small);

        assert_ne!(wide_tile.texture_id, small_tile.texture_id);
        atlas.remove(&wide_key);
        assert!(atlas.get_texture_view(wide_tile.texture_id).is_none());
        assert!(atlas.get_texture_view(small_tile.texture_id).is_some());
    }

    #[test]
    fn test_non_image_pages_start_at_512_grow_to_1024_and_reset_after_eviction() {
        use gpui::{FontId, GlyphId, Pixels, RenderGlyphParams, RenderSvgParams, SharedString};

        let atlas = create_atlas();

        let subpixel_key = AtlasKey::Glyph(RenderGlyphParams {
            font_id: FontId(0),
            glyph_id: GlyphId(1),
            font_size: Pixels::from(14.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: false,
            subpixel_rendering: true,
            dilation: 0,
        });
        let emoji_key = AtlasKey::Glyph(RenderGlyphParams {
            font_id: FontId(1),
            glyph_id: GlyphId(2),
            font_size: Pixels::from(18.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        });
        let svg_key = |index: usize| {
            AtlasKey::Svg(RenderSvgParams {
                path: SharedString::from(format!("svg-{index}")),
                size: Size {
                    width: DevicePixels(256),
                    height: DevicePixels(256),
                },
            })
        };

        let subpixel_tile = insert_tile(
            &atlas,
            subpixel_key.clone(),
            Size {
                width: DevicePixels(12),
                height: DevicePixels(18),
            },
        );
        let emoji_tile = insert_tile(
            &atlas,
            emoji_key.clone(),
            Size {
                width: DevicePixels(24),
                height: DevicePixels(24),
            },
        );
        let first_svg_tile = atlas
            .get_or_insert_with(svg_key(0), &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(256),
                        height: DevicePixels(256),
                    },
                    Cow::Owned(vec![1u8; 256 * 256]),
                )))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some");

        assert_eq!(atlas.texture_bytes(subpixel_tile.texture_id), 512 * 128 * 4);
        assert_eq!(atlas.texture_bytes(emoji_tile.texture_id), 512 * 128 * 4);
        for mut key in [subpixel_key, emoji_key] {
            let AtlasKey::Glyph(params) = &mut key else {
                unreachable!()
            };
            params.glyph_id = GlyphId(3);
            insert_tile(&atlas, key, Size::new(DevicePixels(512), DevicePixels(128)));
        }
        assert_eq!(atlas.texture_bytes(subpixel_tile.texture_id), 512 * 512 * 4);
        assert_eq!(atlas.texture_bytes(emoji_tile.texture_id), 512 * 512 * 4);
        assert_eq!(atlas.texture_bytes(first_svg_tile.texture_id), 512 * 512);

        for index in 1..4 {
            let tile = atlas
                .get_or_insert_with(svg_key(index), &mut || {
                    Ok(Some((
                        Size {
                            width: DevicePixels(256),
                            height: DevicePixels(256),
                        },
                        Cow::Owned(vec![1u8; 256 * 256]),
                    )))
                })
                .expect("allocation should succeed")
                .expect("callback returns Some");
            assert_eq!(tile.texture_id, first_svg_tile.texture_id);
        }

        let grown_svg_tile = atlas
            .get_or_insert_with(svg_key(4), &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(256),
                        height: DevicePixels(256),
                    },
                    Cow::Owned(vec![1u8; 256 * 256]),
                )))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some");
        assert_ne!(grown_svg_tile.texture_id, first_svg_tile.texture_id);
        assert_eq!(atlas.texture_bytes(grown_svg_tile.texture_id), 1024 * 1024);

        atlas.remove_where(&mut |key| matches!(key, AtlasKey::Svg(_)));
        assert_eq!(atlas.texture_bytes(first_svg_tile.texture_id), 0);
        assert_eq!(atlas.texture_bytes(grown_svg_tile.texture_id), 0);

        let reset_svg_tile = atlas
            .get_or_insert_with(svg_key(99), &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(24),
                        height: DevicePixels(24),
                    },
                    Cow::Owned(vec![1u8; 24 * 24]),
                )))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some");
        assert_eq!(atlas.texture_bytes(reset_svg_tile.texture_id), 512 * 128);
        let next = insert_tile(
            &atlas,
            svg_key(100),
            Size::new(DevicePixels(256), DevicePixels(256)),
        );
        assert_eq!(reset_svg_tile.texture_id, next.texture_id);
        assert_eq!(atlas.texture_bytes(reset_svg_tile.texture_id), 512 * 512);
    }

    #[test]
    fn test_aligned_image_pages_start_at_half_width_and_grow_after_two_pages() {
        let atlas = create_atlas();

        // Dedicated textures should not count toward the packed image page limit.
        let dedicated = insert_tile(
            &atlas,
            make_image_key(0),
            Size {
                width: DevicePixels(600),
                height: DevicePixels(64),
            },
        );
        assert_eq!(atlas.texture_bytes(dedicated.texture_id), 600 * 64 * 4);

        let tile_size = Size {
            width: DevicePixels(256),
            height: DevicePixels(256),
        };
        let first_page = insert_tile(&atlas, make_image_key(1), tile_size).texture_id;
        assert_eq!(atlas.texture_bytes(first_page), 512 * 1024 * 4);
        for id in 2..=8 {
            let tile = insert_tile(&atlas, make_image_key(id), tile_size);
            assert_eq!(tile.texture_id, first_page);
        }

        let second_page = insert_tile(&atlas, make_image_key(9), tile_size).texture_id;
        assert_ne!(second_page, first_page);
        assert_eq!(atlas.texture_bytes(second_page), 512 * 1024 * 4);
        for id in 10..=16 {
            let tile = insert_tile(&atlas, make_image_key(id), tile_size);
            assert_eq!(tile.texture_id, second_page);
        }

        let third_page = insert_tile(&atlas, make_image_key(17), tile_size).texture_id;
        assert_ne!(third_page, first_page);
        assert_ne!(third_page, second_page);
        assert_eq!(atlas.texture_bytes(third_page), 1024 * 1024 * 4);

        // Unaligned widths and widths below 16 pixels still allocate full-width pages.
        let unaligned_atlas = create_atlas();
        let unaligned = insert_tile(
            &unaligned_atlas,
            make_image_key(1),
            Size {
                width: DevicePixels(100),
                height: DevicePixels(100),
            },
        );
        assert_eq!(
            unaligned_atlas.texture_bytes(unaligned.texture_id),
            1024 * 1024 * 4
        );

        let tiny_atlas = create_atlas();
        let tiny = insert_tile(
            &tiny_atlas,
            make_image_key(1),
            Size {
                width: DevicePixels(8),
                height: DevicePixels(8),
            },
        );
        assert_eq!(tiny_atlas.texture_bytes(tiny.texture_id), 1024 * 1024 * 4);
    }
}
