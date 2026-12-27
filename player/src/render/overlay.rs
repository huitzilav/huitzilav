// SPDX-License-Identifier: MPL-2.0
use crate::{Failure::Open, Result, letters::Fonts};
use glow::{Context, HasContext, NativeProgram, NativeTexture};

const FRAGMENT: &str = r#"#version 300 es
precision highp float;
in vec2 uv;
out vec4 color;
uniform sampler2D letters;
void main() {
    color = texture(letters,uv);
}"#;

#[derive(Default)]
pub(super) struct Overlay {
    text: String,
    fonts: std::cell::OnceCell<Option<Fonts>>,
    texture: Option<(NativeProgram, NativeTexture)>,
    size: (u32, u32),
    height: u32,
}

impl Overlay {
    pub fn set(&mut self, text: String) {
        self.text = text;
        self.size = (0, 0);
    }

    pub fn prepare(&mut self, gl: &Context, picture: NativeProgram) -> Result<()> {
        if self.fonts.get().is_some() {
            return Ok(());
        }
        if self.fonts.get_or_init(Fonts::new).is_none() {
            eprintln!("No subtitle font found. Continuing without text.");
            return Ok(());
        }
        // SAFETY: the renderer owns both programs in the current GLES context.
        unsafe {
            let program = super::program(gl, FRAGMENT)?;
            let texture = gl.create_texture().map_err(|_| Open)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            self.texture = Some((program, texture));
            gl.use_program(Some(picture));
        }
        Ok(())
    }

    pub fn draw(
        &mut self,
        gl: &Context,
        picture: NativeProgram,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    ) -> Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        self.prepare(gl, picture)?;
        let Some(Some(fonts)) = self.fonts.get_mut() else {
            return Ok(());
        };
        // SAFETY: the renderer keeps this GLES context current. Each bitmap has
        // exactly four bytes per pixel and lives through the upload.
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            let (program, texture) = self.texture.unwrap();
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            if self.size != (w, h) {
                let bitmap = fonts.bitmap(&self.text, w, h);
                self.size = (w, h);
                self.height = bitmap.height;
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA as i32,
                    w as i32,
                    self.height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&bitmap.pixels)),
                );
            }
            gl.use_program(Some(program));
            gl.viewport(x, y + (h / 20) as i32, w as i32, self.height as i32);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.disable(glow::BLEND);
            gl.use_program(Some(picture));
            if gl.get_error() != glow::NO_ERROR {
                return Err(Open);
            }
        }
        Ok(())
    }
}
