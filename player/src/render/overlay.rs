// SPDX-License-Identifier: MPL-2.0
use crate::{Failure::Open, Result, subtitles::Shown};
use glow::{Context, HasContext, NativeProgram, NativeTexture};
use huitzil_subtitles::{Image, Picture, Pixels};

/// A rectangle, given as left, top, width and height in the coordinates of the screen.
const RECTANGLE: &str = r#"#version 300 es
uniform vec4 place;
out vec2 uv;
void main(){
    uv=vec2(gl_VertexID&1,gl_VertexID>>1);
    gl_Position=vec4(place.xy+uv*place.zw,0.0,1.0);
}"#;
const FRAGMENT: &str = r#"#version 300 es
precision highp float;
in vec2 uv;
out vec4 color;
uniform sampler2D pixels;
uniform bool mask;
uniform vec4 tint;
void main() {
    vec4 pixel = texture(pixels,uv);
    color = mask ? tint*pixel.r : pixel;
}"#;

pub(super) struct Overlay {
    program: NativeProgram,
    canvas: (u32, u32),
    images: Vec<(Image, NativeTexture)>,
    /// The largest width and height of a texture.
    limit: u32,
}

impl Overlay {
    pub fn new(gl: &Context) -> Result<Self> {
        Ok(Self {
            program: super::program(gl, RECTANGLE, FRAGMENT)?,
            canvas: (0, 0),
            images: vec![],
            // SAFETY: the renderer has just made this context current.
            limit: unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) } as u32,
        })
    }

    pub fn set(&mut self, gl: &Context, shown: Shown) -> Result<()> {
        self.canvas = shown.canvas;
        let mut old = std::mem::take(&mut self.images);
        for image in shown.images {
            // Only damaged subtitles have such images, and the film goes on without them.
            if image.width.max(image.height) > self.limit {
                continue;
            }
            // What is on the screen already isn't uploaded again.
            let same = old.iter().position(|(i, _)| i.pixels == image.pixels);
            let texture = match same {
                Some(i) => old.swap_remove(i).1,
                None => upload(gl, &image)?,
            };
            self.images.push((image, texture));
        }
        for (_, texture) in old {
            // SAFETY: the texture belongs to this context and is no longer listed.
            unsafe { gl.delete_texture(texture) }
        }
        Ok(())
    }

    pub fn draw(&self, gl: &Context, film: [u32; 4], window: (u32, u32)) -> Result<()> {
        if self.images.is_empty() {
            return Ok(());
        }
        let film = film.map(f64::from);
        let picture = Picture {
            canvas: self.canvas,
            images: &[],
            changed: false,
        };
        let [left, top, width, height] = picture.place(film[2], film[3]);
        // From the canvas to the window, whose coordinates go from -1 to 1 and upwards.
        let across = width / f64::from(self.canvas.0.max(1));
        let down = height / f64::from(self.canvas.1.max(1));
        let (w, h) = (f64::from(window.0) / 2., f64::from(window.1) / 2.);
        // SAFETY: the renderer keeps this GLES context current, which owns the program and the textures. The vertex
        // shader makes the corners without client-side arrays.
        unsafe {
            gl.viewport(0, 0, window.0 as i32, window.1 as i32);
            gl.use_program(Some(self.program));
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.active_texture(glow::TEXTURE0);
            let location = |key| gl.get_uniform_location(self.program, key);
            let (place, mask, tint) = (location("place"), location("mask"), location("tint"));
            for (image, texture) in &self.images {
                gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                let x = film[0] + left + f64::from(image.x) * across;
                let y = film[1] + top + f64::from(image.y) * down;
                gl.uniform_4_f32(
                    place.as_ref(),
                    (x / w - 1.) as f32,
                    (1. - y / h) as f32,
                    (f64::from(image.width) * across / w) as f32,
                    (-f64::from(image.height) * down / h) as f32,
                );
                let color = match image.pixels {
                    Pixels::Mask { color, .. } => Some(color.map(|c| f32::from(c) / 255.)),
                    Pixels::Rgba(_) => None,
                };
                gl.uniform_1_i32(mask.as_ref(), color.is_some().into());
                let [r, g, b, a] = color.unwrap_or_default();
                gl.uniform_4_f32(tint.as_ref(), r * a, g * a, b * a, a);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            gl.disable(glow::BLEND);
            if gl.get_error() != glow::NO_ERROR {
                return Err(Open);
            }
        }
        Ok(())
    }
}

fn upload(gl: &Context, image: &Image) -> Result<NativeTexture> {
    let (inner, format, channels, bytes) = match &image.pixels {
        Pixels::Rgba(bytes) => (glow::RGBA8, glow::RGBA, 4, bytes),
        Pixels::Mask { coverage, .. } => (glow::R8, glow::RED, 1, coverage),
    };
    if bytes.len() != image.width as usize * image.height as usize * channels {
        return Err(Open);
    }
    // SAFETY: the length was just compared with the size, and rows have no gaps with an alignment of one.
    unsafe {
        let texture = gl.create_texture().map_err(|_| Open)?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            inner as i32,
            image.width as i32,
            image.height as i32,
            0,
            format,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(bytes)),
        );
        for (key, value) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, key, value as i32);
        }
        Ok(texture)
    }
}
