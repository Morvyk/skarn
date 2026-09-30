//! The images of one blur: `S`, the scene beneath, and the levels the chain builds from it.
//!
//! `levels[0]` is `S`: the scene beneath the blurred region in the working state, which the
//! caller draws into with an ordinary frame (bind it with [`BlurImages::scene_mut`], tell the
//! renderer the working state with `set_output_color`). `levels[1 ..= P]` are written by
//! [`VulkanRenderer::blur_chain`]; `levels[1]` is `B`, what the composite samples
//! ([`BlurImages::backdrop`]). Each is a plain offscreen FP16 texture of its own
//! (`Offscreen<VulkanTexture>`: device-local, optimal tiling, deferred destruction through the
//! renderer's retire queue like every texture), half the size of the one before, so dropping a
//! `BlurImages` frees all of them once the GPU is done with them. They rest in
//! `SHADER_READ_ONLY_OPTIMAL` between uses.

use smithay::backend::renderer::Offscreen;
use smithay::utils::{Buffer as BufferCoord, Physical, Size};

use super::WORKING_FORMAT;
use crate::render::{VulkanError, VulkanRenderer, VulkanTexture};

/// Bytes per texel of [`WORKING_FORMAT`] (four half floats).
const BYTES_PER_TEXEL: usize = 8;

/// The FP16 images of one blurred region: `S` and the levels of its chain.
#[derive(Debug)]
pub struct BlurImages {
    /// Level 0 (`S`) first, then levels `1 ..= levels`; level `i` is `size / 2^i`.
    pub(crate) levels: Vec<VulkanTexture>,
    /// The allocated size of level 0: a multiple of `2^levels`.
    size: Size<i32, Physical>,
}

impl BlurImages {
    /// The allocated size of `S` (and so of every level: level `i` is this over `2^i`).
    pub fn size(&self) -> Size<i32, Physical> {
        self.size
    }

    /// The number of down passes the images can carry: the deepest level they hold.
    pub fn levels(&self) -> u32 {
        self.levels.len() as u32 - 1
    }

    /// `S`, to bind as a render target for the scene beneath (`Bind<VulkanTexture>`).
    pub fn scene_mut(&mut self) -> &mut VulkanTexture {
        &mut self.levels[0]
    }

    /// `S`, to read back or sample.
    pub fn scene(&self) -> &VulkanTexture {
        &self.levels[0]
    }

    /// `B`: level 1, the blurred result, half the size of `S`. What [`VulkanFrame::draw_backdrop`]
    /// samples. It holds nothing until a chain has run.
    ///
    /// [`VulkanFrame::draw_backdrop`]: crate::render::VulkanFrame::draw_backdrop
    pub fn backdrop(&self) -> &VulkanTexture {
        &self.levels[1]
    }

    /// Level `level` (0 is `S`, 1 is `B`), for readbacks and tests.
    pub fn level(&self, level: u32) -> &VulkanTexture {
        &self.levels[level as usize]
    }

    /// The video memory the images take, in bytes (the pool's budget counts it).
    pub fn bytes(&self) -> usize {
        self.levels
            .iter()
            .map(|level| level.0.size.w as usize * level.0.size.h as usize * BYTES_PER_TEXEL)
            .sum()
    }
}

/// The allocated size of `S` for a region of `size` blurred with `levels` down passes: each side
/// rounded up to a multiple of `2^levels`, so that every level is an exact halving of the one above.
pub fn allocation_size(size: Size<i32, Physical>, levels: u32) -> Size<i32, Physical> {
    let m = 1i32 << levels;
    let round = |n: i32| (n.max(1) + m - 1) / m * m;
    Size::from((round(size.w), round(size.h)))
}

impl VulkanRenderer {
    /// Whether this device can run the blur: an FP16 offscreen target it can sample, which every
    /// desktop GPU has. Without it the effects layer draws no backdrops and says so once.
    pub fn blur_supported(&self) -> bool {
        self.offscreen_formats().contains(&WORKING_FORMAT)
    }

    /// Allocates the images of a blur over a region of `size` physical pixels (the input region
    /// `Rs`: the blurred shape grown by the plan's reach) with `levels` down passes
    /// (`1 ..= 6`). `S` is rounded up to a multiple of `2^levels`; a pool may hand out larger
    /// images than a region needs and run a chain over a part of them ([`Self::blur_chain`]'s
    /// `valid`).
    ///
    /// None of the images holds anything yet: `S` is for the caller to draw, levels `1 ..` are
    /// for the chain.
    pub fn blur_images(&mut self, size: Size<i32, Physical>, levels: u32) -> Result<BlurImages, VulkanError> {
        if !(1..=super::plan::MAX_LEVELS).contains(&levels) {
            return Err(VulkanError::Other(format!("a blur has 1 to 6 levels, not {levels}")));
        }
        if size.w <= 0 || size.h <= 0 {
            return Err(VulkanError::Other(format!("cannot blur an empty region ({size:?})")));
        }
        let size = allocation_size(size, levels);
        let mut textures = Vec::with_capacity(levels as usize + 1);
        for level in 0..=levels {
            let side: Size<i32, BufferCoord> = Size::from((size.w >> level, size.h >> level));
            // On failure the textures made so far drop here and retire through the usual queue.
            textures.push(self.create_buffer(WORKING_FORMAT, side)?);
        }
        tracing::trace!(?size, levels, "allocated blur images");
        Ok(BlurImages { levels: textures, size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_rounds_up_to_the_coarsest_block() {
        let size = |w, h| Size::<i32, Physical>::from((w, h));
        assert_eq!(allocation_size(size(100, 37), 3), size(104, 40));
        assert_eq!(allocation_size(size(128, 64), 6), size(128, 64));
        assert_eq!(allocation_size(size(1, 1), 6), size(64, 64));
        assert_eq!(allocation_size(size(3840, 2160), 2), size(3840, 2160));
        // Every level is an exact halving of the one above, down to the deepest.
        for levels in 1..=6 {
            let a = allocation_size(size(1001, 777), levels);
            assert_eq!((a.w >> levels) << levels, a.w);
            assert_eq!((a.h >> levels) << levels, a.h);
        }
    }
}
