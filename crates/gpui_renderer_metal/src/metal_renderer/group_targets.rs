use crate::metal_atlas::MAX_TEXTURE_SIZE;
use gpui::{Bounds, CompositeGroup, ScaledPixels};
use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandBufferStatus, MTLDevice, MTLPixelFormat, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

pub(super) struct GroupTarget {
    id: u64,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

struct RetiredGroupTargets {
    command_buffer: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    targets: Vec<GroupTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GroupTargetFrame {
    pub(super) id: u64,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) struct GroupTargetPool {
    next_id: u64,
    live: Vec<GroupTarget>,
    retired: Vec<RetiredGroupTargets>,
    free: Vec<GroupTarget>,
    last_frame: Vec<GroupTargetFrame>,
    hold_retirement: bool,
}

impl GroupTargetPool {
    pub(super) fn new() -> Self {
        Self {
            next_id: 1,
            live: Vec::new(),
            retired: Vec::new(),
            free: Vec::new(),
            last_frame: Vec::new(),
            hold_retirement: false,
        }
    }

    pub(super) fn prepare(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        groups: &[CompositeGroup],
    ) -> anyhow::Result<()> {
        if !self.hold_retirement {
            self.reclaim(false);
        }
        if !self.live.is_empty() {
            self.free.append(&mut self.live);
        }
        self.last_frame.clear();
        let max_texture_size = MAX_TEXTURE_SIZE.width.0 as u32;
        for group in groups {
            if group.hidden {
                continue;
            }
            let Some((width, height)) = group_target_extent(group.visible_bounds, max_texture_size)
            else {
                continue;
            };
            let target = if let Some(index) = self.free.iter().position(|target| {
                target.texture.width() == width as usize
                    && target.texture.height() == height as usize
            }) {
                self.free.swap_remove(index)
            } else {
                self.create_target(device, width, height)?
            };
            self.last_frame.push(GroupTargetFrame {
                id: target.id,
                width: target.texture.width() as u32,
                height: target.texture.height() as u32,
            });
            self.live.push(target);
        }
        self.free.clear();
        Ok(())
    }

    pub(super) fn retire_encoded(&mut self, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>) {
        if self.live.is_empty() {
            return;
        }
        self.retired.push(RetiredGroupTargets {
            command_buffer: command_buffer.retain(),
            targets: std::mem::take(&mut self.live),
        });
    }

    pub(super) fn release_unsubmitted(&mut self) {
        self.free.append(&mut self.live);
        self.last_frame.clear();
    }

    pub(super) fn reclaim(&mut self, wait: bool) {
        let mut pending = Vec::new();
        for batch in self.retired.drain(..) {
            let status = batch.command_buffer.status();
            if wait
                && status != MTLCommandBufferStatus::NotEnqueued
                && status != MTLCommandBufferStatus::Completed
                && status != MTLCommandBufferStatus::Error
            {
                batch.command_buffer.waitUntilCompleted();
            }
            if matches!(
                batch.command_buffer.status(),
                MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
            ) {
                self.free.extend(batch.targets);
            } else {
                pending.push(batch);
            }
        }
        self.retired = pending;
        if wait {
            self.hold_retirement = false;
        }
    }

    #[cfg(test)]
    pub(super) fn hold_retirement(&mut self) {
        self.hold_retirement = true;
    }

    #[cfg(test)]
    pub(super) fn last_frame(&self) -> &[GroupTargetFrame] {
        &self.last_frame
    }

    #[cfg(test)]
    pub(super) fn last_frame_bytes(&self) -> u64 {
        self.last_frame.iter().fold(0, |bytes, target| {
            bytes.saturating_add(u64::from(target.width) * u64::from(target.height) * 4)
        })
    }

    fn create_target(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        width: u32,
        height: u32,
    ) -> anyhow::Result<GroupTarget> {
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: The dimensions are positive and limited to the largest texture Metal supports.
        unsafe {
            descriptor.setWidth(width as usize);
            descriptor.setHeight(height as usize);
        }
        descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(MTLStorageMode::Private);
        let texture = device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| anyhow::anyhow!("allocating Metal composite group target"))?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        Ok(GroupTarget { id, texture })
    }
}

pub(super) fn group_target_extent(
    bounds: Bounds<ScaledPixels>,
    max_texture_size: u32,
) -> Option<(u32, u32)> {
    if bounds.is_empty() || max_texture_size == 0 {
        return None;
    }
    let width = bounds.size.width.0.ceil();
    let height = bounds.size.height.0.ceil();
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    Some((
        (width as u32).min(max_texture_size).max(1),
        (height as u32).min(max_texture_size).max(1),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    fn bounds(width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    #[test]
    fn group_target_extent_ceils_visible_bounds() {
        assert_eq!(group_target_extent(bounds(10.2, 4.1), 16384), Some((11, 5)));
        assert_eq!(group_target_extent(bounds(0., 8.), 16384), None);
        assert_eq!(
            group_target_extent(bounds(20000., 8.), 16384),
            Some((16384, 8))
        );
    }
}
