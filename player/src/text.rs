// SPDX-License-Identifier: MPL-2.0
//! Draws text subtitles with ass-rs and the fonts of the system.
use ass_core::parser::Script;
use ass_renderer::{
    backends::{BackendType, coverage::RenderBitmap},
    renderer::{RenderContext, Renderer},
};
use huitzil_subtitles::{Error, Image, Pixels, TextRenderer};

pub struct Letters(Renderer);

impl Letters {
    /// Looks at every font of the system, which takes a moment.
    pub fn new() -> Result<Self, Error> {
        Renderer::new(BackendType::Software, RenderContext::new(1920, 1080))
            .map(Self)
            .map_err(foreign)
    }
}

fn foreign(e: impl std::fmt::Display) -> Error {
    Error::Foreign(e.to_string())
}

impl TextRenderer for Letters {
    fn draw(&mut self, script: &str, (width, height): (u32, u32)) -> Result<Vec<Image>, Error> {
        let script = Script::parse(script).map_err(foreign)?;
        self.0.set_context(RenderContext::new(width, height));
        let bitmaps = self.0.render_frame_bitmaps(&script, 0).map_err(foreign)?;
        Ok(bitmaps.into_iter().map(image).collect())
    }
}

fn image(bitmap: RenderBitmap) -> Image {
    let (x, y, width, height, pixels) = match bitmap {
        RenderBitmap::Coverage {
            width,
            height,
            coverage,
            x,
            y,
            color,
        } => (x, y, width, height, Pixels::Mask { coverage, color }),
        RenderBitmap::Rgba {
            width,
            height,
            pixels,
            x,
            y,
        } => (x, y, width, height, Pixels::Rgba(pixels)),
    };
    Image {
        x,
        y,
        width,
        height,
        pixels,
        forced: false,
    }
}
