// SPDX-License-Identifier: MPL-2.0
#![allow(unsafe_code)]
mod overlay;
use crate::{
    Failure::Open,
    Result,
    subtitles::Shown,
    video::{Frame, Picture, Storage},
};
use glow::{Context, HasContext, NativeProgram, NativeTexture};
use huitzil_core::VideoParams;
use sdl3::{
    VideoSubsystem,
    video::{GLContext, GLProfile, Window},
};
use std::{
    ffi::c_void,
    os::fd::AsRawFd,
    sync::{Arc, Weak},
};

type Handle = *mut c_void;
type Create = extern "C" fn(Handle, Handle, u32, Handle, *const i32) -> Handle;
type Destroy = extern "C" fn(Handle, Handle) -> u32;
type Bind = extern "C" fn(u32, Handle);
struct Egl {
    display: Handle,
    create: Create,
    destroy: Destroy,
    bind: Bind,
}

impl Egl {
    fn load(video: &VideoSubsystem) -> Result<Self> {
        // SAFETY: SDL returns pointers from the current EGL/GLES implementation.
        // The four function signatures follow EGL_KHR_image and GL_OES_EGL_image.
        unsafe {
            let current: extern "C" fn() -> Handle = std::mem::transmute(
                video
                    .gl_get_proc_address("eglGetCurrentDisplay")
                    .ok_or(Open)?,
            );
            let display = current();
            if display.is_null() {
                return Err(Open);
            }
            let create: Create =
                std::mem::transmute(video.gl_get_proc_address("eglCreateImageKHR").ok_or(Open)?);
            let destroy: Destroy = std::mem::transmute(
                video
                    .gl_get_proc_address("eglDestroyImageKHR")
                    .ok_or(Open)?,
            );
            let bind: Bind = std::mem::transmute(
                video
                    .gl_get_proc_address("glEGLImageTargetTexture2DOES")
                    .ok_or(Open)?,
            );
            Ok(Self {
                display,
                create,
                destroy,
                bind,
            })
        }
    }

    fn import(&self, gl: &Context, picture: &Picture, index: usize) -> Result<NativeTexture> {
        let (object, offset, pitch) = picture.planes[index];
        let (file, _, modifier) = &picture.files[object as usize];
        let size = &picture.size;
        // EGL_LINUX_DRM_FOURCC_EXT and the plane-zero attributes describe
        // each plane as a separate single-plane image.
        let attrs = [
            0x3057,
            (size.width >> index) as i32,
            0x3056,
            (size.height >> index) as i32,
            0x3271,
            picture.drm[index] as i32,
            0x3272,
            file.as_raw_fd(),
            0x3273,
            offset as i32,
            0x3274,
            pitch as i32,
            0x3443,
            *modifier as i32,
            0x3444,
            (*modifier >> 32) as i32,
            0x3038,
        ];
        let image = (self.create)(
            self.display,
            std::ptr::null_mut(),
            0x3270,
            std::ptr::null_mut(),
            attrs.as_ptr(),
        );
        if image.is_null() {
            return Err(Open);
        }
        // SAFETY: the context is current, and the DMA-BUF and image live
        // through binding. The texture retains its own reference afterwards.
        unsafe {
            let texture = gl.create_texture();
            if let Ok(texture) = texture {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                (self.bind)(glow::TEXTURE_2D, image);
                for key in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, key, glow::LINEAR as i32)
                }
                for key in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, key, glow::CLAMP_TO_EDGE as i32)
                }
            }
            (self.destroy)(self.display, image);
            if gl.get_error() != glow::NO_ERROR {
                return Err(Open);
            }
            texture.map_err(|_| Open)
        }
    }
}

const WHOLE: &str = r#"#version 300 es
out vec2 uv;
void main(){
    vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);
    uv=vec2(p.x,1.0-p.y);
    gl_Position=vec4(p*2.0-1.0,0.0,1.0);
}"#;

fn program(gl: &Context, vertex: &str, fragment: &str) -> Result<NativeProgram> {
    // SAFETY: the current GLES 3 context owns the program and both shaders.
    unsafe {
        let p = gl.create_program().map_err(|_| Open)?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, vertex),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = gl.create_shader(kind).map_err(|_| Open)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(Open);
            }
            gl.attach_shader(p, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(p);
        if !gl.get_program_link_status(p) {
            return Err(Open);
        }
        gl.use_program(Some(p));
        gl.uniform_1_i32(gl.get_uniform_location(p, "chroma").as_ref(), 1);
        Ok(p)
    }
}

struct Textures {
    owner: Weak<Storage>,
    planes: [NativeTexture; 2],
}

pub struct Renderer {
    gl: Context,
    egl: Egl,
    program: NativeProgram,
    textures: Vec<Textures>,
    current: Option<Frame>,
    previous: Option<Frame>,
    _context: GLContext,
    window: Window,
    params: VideoParams,
    fullscreen: bool,
    overlay: overlay::Overlay,
}

fn aspect(p: &VideoParams) -> f64 {
    let sar = p
        .sample_aspect_ratio
        .filter(|r| r.num > 0 && r.den > 0)
        .map_or(1., |r| f64::from(r.num) / f64::from(r.den));
    f64::from(p.width.max(1)) * sar / f64::from(p.height.max(1))
}
/// The brightest light in the film in cd/m². Without a statement, a high guess: too low would lose what is bright.
fn peak(p: &VideoParams) -> f32 {
    let measured = p.content_light.map(|l| f32::from(l.max_cll));
    let mastered = p.mastering_display.map(|m| m.max_luminance as f32 / 1e4);
    let hlg = p.color.is_some_and(|c| c.transfer == 18).then_some(1000.);
    [hlg, measured, mastered]
        .into_iter()
        .flatten()
        .find(|nits| *nits > 0.)
        .unwrap_or(4000.)
        .clamp(250., 10_000.)
}
fn fit(ratio: f64, width: u32, height: u32) -> (u32, u32) {
    let w = f64::from(width).min(f64::from(height) * ratio);
    (
        (w.round() as u32).max(1),
        ((w / ratio).round() as u32).max(1),
    )
}

impl Renderer {
    pub fn new(video: &VideoSubsystem, params: VideoParams) -> Result<Self> {
        let screen = video
            .get_primary_display()
            .and_then(|d| d.get_usable_bounds())
            .map_err(|_| Open)?;
        let (w, h) = fit(
            aspect(&params),
            screen.width(),
            screen.height().min(u32::from(params.height)),
        );
        let attr = video.gl_attr();
        attr.set_context_profile(GLProfile::GLES);
        attr.set_context_version(3, 0);
        let window = video
            .window("HuitzilAV", w, h)
            .opengl()
            .position_centered()
            .resizable()
            .build()
            .map_err(|_| Open)?;
        let context = window.gl_create_context().map_err(|_| Open)?;
        window.gl_make_current(&context).map_err(|_| Open)?;
        let _ = video.gl_set_swap_interval(sdl3::video::SwapInterval::Immediate);
        // SAFETY: SDL resolves entry points for this current GLES context.
        // The renderer keeps both the window and context on the main thread.
        let gl = unsafe {
            Context::from_loader_function(|name| {
                video
                    .gl_get_proc_address(name)
                    .map_or(std::ptr::null(), |p| p as *const c_void)
            })
        };
        let egl = Egl::load(video)?;
        let overlay = overlay::Overlay::new(&gl)?;
        let program = program(&gl, WHOLE, include_str!("picture.frag"))?;
        Ok(Self {
            gl,
            egl,
            program,
            textures: vec![],
            current: None,
            previous: None,
            _context: context,
            window,
            params,
            fullscreen: false,
            overlay,
        })
    }

    fn textures(&mut self, picture: &Picture) -> Result<[NativeTexture; 2]> {
        let owner = Arc::downgrade(&picture.0);
        if let Some(t) = self.textures.iter().find(|t| t.owner.ptr_eq(&owner)) {
            return Ok(t.planes);
        }
        self.textures.retain(|t| {
            if t.owner.strong_count() > 0 {
                return true;
            }
            // SAFETY: this context owns both textures and the pool is gone.
            unsafe {
                for tex in t.planes {
                    self.gl.delete_texture(tex)
                }
            }
            false
        });
        let planes = [
            self.egl.import(&self.gl, picture, 0)?,
            self.egl.import(&self.gl, picture, 1)?,
        ];
        self.textures.push(Textures { owner, planes });
        Ok(planes)
    }

    pub fn toggle(&mut self) {
        self.fullscreen = !self.fullscreen;
        let _ = self.window.set_fullscreen(self.fullscreen);
    }

    /// Where the film is in the window: left, top, width and height.
    pub fn area(&self) -> [u32; 4] {
        let (sw, sh) = self.window.size_in_pixels();
        let (w, h) = fit(aspect(&self.params), sw, sh);
        [sw.saturating_sub(w) / 2, sh.saturating_sub(h) / 2, w, h]
    }

    pub fn draw(&mut self, frame: Option<Frame>, subtitles: Option<Shown>) -> Result<()> {
        if let Some(shown) = subtitles {
            self.overlay.set(&self.gl, shown)?
        }
        if let Some(frame) = frame {
            self.previous = self.current.replace(frame)
        }
        let Some(frame) = &self.current else {
            return Ok(());
        };
        let size = frame.size;
        let top_left = frame.top_left;
        let picture = frame.picture.clone();
        let planes = self.textures(&picture)?;
        let (sw, sh) = self.window.size_in_pixels();
        let film = self.area();
        let [x, y, w, h] = film.map(|n| n as i32);
        let gl = &self.gl;
        self.uniforms(&picture, size.width, size.height, top_left);
        // SAFETY: textures and program belong to the current context. The
        // vertex shader generates a triangle without client-side arrays.
        unsafe {
            gl.viewport(x, sh as i32 - y - h, w, h);
            gl.clear(glow::COLOR_BUFFER_BIT);
            for (i, texture) in planes.into_iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(texture))
            }
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            if gl.get_error() != glow::NO_ERROR {
                return Err(Open);
            }
        }
        self.overlay.draw(gl, film, (sw, sh))?;
        self.window.gl_swap_window();
        Ok(())
    }

    fn uniforms(&self, picture: &Picture, w: u32, h: u32, top_left: bool) {
        let gl = &self.gl;
        let color = self.params.color;
        let matrix = color.map_or(2, |c| c.matrix);
        let wide = matches!(matrix, 9 | 10) || color.is_some_and(|c| c.primaries == 9);
        let (kr, kb) = match matrix {
            9 | 10 => (0.2627, 0.0593),
            5 | 6 => (0.299, 0.114),
            2 if h <= 576 => (0.299, 0.114),
            _ => (0.2126, 0.0722),
        };
        let full = color.and_then(|c| c.full_range).unwrap_or(false);
        let scale = if picture.ten { 65535. / 256. } else { 255. };
        let max = if picture.ten { 1023. / 4. } else { 255. };
        let (cw, ch) = (picture.size.width as f32, picture.size.height as f32);
        // SAFETY: uniform types and locations match the linked program.
        unsafe {
            gl.use_program(Some(self.program));
            let loc = |key| gl.get_uniform_location(self.program, key);
            gl.uniform_2_f32(loc("crop").as_ref(), w as f32 / cw, h as f32 / ch);
            gl.uniform_2_f32(
                loc("siting").as_ref(),
                0.5 / cw,
                if top_left { 0.5 / ch } else { 0. },
            );
            gl.uniform_2_f32(loc("weights").as_ref(), kr, kb);
            gl.uniform_4_f32(
                loc("range_yc").as_ref(),
                if full { 0. } else { 16. / scale },
                scale / if full { max } else { 219. },
                128. / scale,
                scale / if full { max } else { 224. },
            );
            gl.uniform_1_i32(
                loc("transfer").as_ref(),
                color.map_or(0, |c| c.transfer.into()),
            );
            gl.uniform_1_i32(loc("wide").as_ref(), wide.into());
            gl.uniform_1_f32(loc("peak").as_ref(), peak(&self.params));
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/peak.rs"]
mod tests;
