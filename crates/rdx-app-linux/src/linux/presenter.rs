//! Draws the newest picture in the session window's GL area: NV12 in two textures (luma as
//! one red channel, chroma as red and green), turned into RGB by the stream's matrix and range
//! in the fragment shader, aspect-fit on #0B0C0E. Supports both zero-copy VA-API DMA-BUF
//! import via `EGL_EXT_image_dma_buf_import` + `GL_OES_EGL_image` and CPU NV12 upload fallback.

use std::ffi::{c_char, c_void, CString};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::Arc;

use super::dl::Library;
use super::gl::{self, DmabufCaps, EglDmabuf, EglImage, Gl, Int, Sizei, Uint};
use crate::colour::conversion;
use crate::decode::{DmabufFrame, Nv12, Picture};
use crate::egl_cache::{DmabufPlaneKey, EglImageTable, SurfaceImageKey, MAX_CACHED_SURFACES};
use crate::pointer::{clipped_viewport_and_uv, place, PictureScale};
use rdx_viewer_core::frame_sink::{
    RDX_FRAME_FILTER_AUTO, RDX_FRAME_FILTER_BILINEAR, RDX_FRAME_FILTER_SHARP,
};

const GL_PIXEL_UNPACK_BUFFER: gl::Enum = 0x88EC;
const GL_STREAM_DRAW: gl::Enum = 0x88E0;
const GL_MAP_WRITE_BIT: Uint = 0x0002;
const GL_MAP_INVALIDATE_BUFFER_BIT: Uint = 0x0008;

#[derive(Clone, Copy)]
struct PboGl {
    gen_buffers: *const unsafe extern "C" fn(Sizei, *mut Uint),
    delete_buffers: *const unsafe extern "C" fn(Sizei, *const Uint),
    bind_buffer: *const unsafe extern "C" fn(gl::Enum, Uint),
    buffer_data: *const unsafe extern "C" fn(gl::Enum, isize, *const c_void, gl::Enum),
    map_buffer_range: *const unsafe extern "C" fn(gl::Enum, isize, isize, Uint) -> *mut c_void,
    unmap_buffer: *const unsafe extern "C" fn(gl::Enum) -> u8,
}

impl PboGl {
    fn load() -> Option<Self> {
        let epoxy = Library::open("libepoxy.so.0").ok()?;
        Some(Self {
            gen_buffers: epoxy
                .address("epoxy_glGenBuffers")
                .ok()?
                .cast_const()
                .cast(),
            delete_buffers: epoxy
                .address("epoxy_glDeleteBuffers")
                .ok()?
                .cast_const()
                .cast(),
            bind_buffer: epoxy
                .address("epoxy_glBindBuffer")
                .ok()?
                .cast_const()
                .cast(),
            buffer_data: epoxy
                .address("epoxy_glBufferData")
                .ok()?
                .cast_const()
                .cast(),
            map_buffer_range: epoxy
                .address("epoxy_glMapBufferRange")
                .ok()?
                .cast_const()
                .cast(),
            unmap_buffer: epoxy
                .address("epoxy_glUnmapBuffer")
                .ok()?
                .cast_const()
                .cast(),
        })
    }

    fn gen_buffers(&self) -> unsafe extern "C" fn(Sizei, *mut Uint) {
        unsafe { self.gen_buffers.read_volatile() }
    }

    fn delete_buffers(&self) -> unsafe extern "C" fn(Sizei, *const Uint) {
        unsafe { self.delete_buffers.read_volatile() }
    }

    fn bind_buffer(&self) -> unsafe extern "C" fn(gl::Enum, Uint) {
        unsafe { self.bind_buffer.read_volatile() }
    }

    fn buffer_data(&self) -> unsafe extern "C" fn(gl::Enum, isize, *const c_void, gl::Enum) {
        unsafe { self.buffer_data.read_volatile() }
    }

    fn map_buffer_range(
        &self,
    ) -> unsafe extern "C" fn(gl::Enum, isize, isize, Uint) -> *mut c_void {
        unsafe { self.map_buffer_range.read_volatile() }
    }

    fn unmap_buffer(&self) -> unsafe extern "C" fn(gl::Enum) -> u8 {
        unsafe { self.unmap_buffer.read_volatile() }
    }
}

struct PboUploader {
    fns: PboGl,
    buffers: [[Uint; 2]; 2],
    capacities: [[usize; 2]; 2],
    index: usize,
}

impl PboUploader {
    unsafe fn new() -> Option<Self> {
        let fns = PboGl::load()?;
        let mut raw = [0u32; 4];
        unsafe { (fns.gen_buffers())(4, raw.as_mut_ptr()) };
        if raw.contains(&0) {
            unsafe { (fns.delete_buffers())(4, raw.as_ptr()) };
            return None;
        }
        Some(Self {
            fns,
            buffers: [[raw[0], raw[1]], [raw[2], raw[3]]],
            capacities: [[0; 2]; 2],
            index: 0,
        })
    }

    unsafe fn stage_plane(&mut self, unit: usize, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let Ok(len) = isize::try_from(bytes.len()) else {
            return false;
        };
        let slot = self.index;
        let buffer = self.buffers[slot][unit];
        unsafe {
            (self.fns.bind_buffer())(GL_PIXEL_UNPACK_BUFFER, buffer);
            if self.capacities[slot][unit] < bytes.len() {
                (self.fns.buffer_data())(GL_PIXEL_UNPACK_BUFFER, len, ptr::null(), GL_STREAM_DRAW);
                self.capacities[slot][unit] = bytes.len();
            }
            let mapped = (self.fns.map_buffer_range())(
                GL_PIXEL_UNPACK_BUFFER,
                0,
                len,
                GL_MAP_WRITE_BIT | GL_MAP_INVALIDATE_BUFFER_BIT,
            );
            if mapped.is_null() {
                (self.fns.bind_buffer())(GL_PIXEL_UNPACK_BUFFER, 0);
                return false;
            }
            ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
            if (self.fns.unmap_buffer())(GL_PIXEL_UNPACK_BUFFER) == 0 {
                (self.fns.bind_buffer())(GL_PIXEL_UNPACK_BUFFER, 0);
                return false;
            }
        }
        true
    }

    unsafe fn unbind(&self) {
        unsafe { (self.fns.bind_buffer())(GL_PIXEL_UNPACK_BUFFER, 0) };
    }

    fn advance(&mut self) {
        self.index ^= 1;
    }

    unsafe fn delete(&self) {
        let raw = [
            self.buffers[0][0],
            self.buffers[0][1],
            self.buffers[1][0],
            self.buffers[1][1],
        ];
        unsafe {
            (self.fns.bind_buffer())(GL_PIXEL_UNPACK_BUFFER, 0);
            (self.fns.delete_buffers())(4, raw.as_ptr());
        }
    }
}

/// The window's colour behind and around the picture: #0B0C0E.
const BACKGROUND: [f32; 3] = [11.0 / 255.0, 12.0 / 255.0, 14.0 / 255.0];

/// One triangle that covers the viewport; the picture's top row is texture row 0, mapped
/// through `uv_crop = vec4(scale_x, scale_y, offset_x, offset_y)` so cropped DMA-BUF surfaces
/// sample only their active display rectangle.
const VERTEX: &str = "
uniform vec4 uv_crop;
out vec2 coordinate;
void main() {
    vec2 position = vec2(float((gl_VertexID & 1) * 4 - 1), float((gl_VertexID & 2) * 2 - 1));
    vec2 uv = vec2((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);
    coordinate = uv * uv_crop.xy + uv_crop.zw;
    gl_Position = vec4(position, 0.0, 1.0);
}
";

const FRAGMENT: &str = "
uniform sampler2D luma;
uniform sampler2D chroma;
uniform mat3 yuv_to_rgb;
uniform vec3 offset;
uniform vec4 uv_clamp_y;
uniform vec4 uv_clamp_uv;
uniform vec4 luma_metrics;
uniform int filter_mode;
in vec2 coordinate;
out vec4 colour;
float sample_y(vec2 coord) {
    return texture(luma, clamp(coord, uv_clamp_y.xy, uv_clamp_y.zw)).r;
}
float sample_y_sharp(vec2 coord) {
    vec2 tex_size = luma_metrics.xy;
    vec2 inv_size = luma_metrics.zw;
    vec2 p = coord * tex_size;
    vec2 tc = floor(p - 0.5) + 0.5;
    vec2 f = p - tc;
    vec2 f2 = f * f;
    vec2 f3 = f2 * f;

    vec2 w0 = f2 - 0.5 * (f3 + f);
    vec2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    vec2 w3 = 0.5 * (f3 - f2);
    vec2 w2 = 1.0 - w0 - w1 - w3;

    vec2 w12 = w1 + w2;
    vec2 t0 = (tc - 1.0) * inv_size;
    vec2 t12 = (tc + w2 / w12) * inv_size;
    vec2 t3 = (tc + 2.0) * inv_size;

    float y00 = sample_y(vec2(t0.x, t0.y));
    float y10 = sample_y(vec2(t12.x, t0.y));
    float y20 = sample_y(vec2(t3.x, t0.y));

    float y01 = sample_y(vec2(t0.x, t12.y));
    float y11 = sample_y(vec2(t12.x, t12.y));
    float y21 = sample_y(vec2(t3.x, t12.y));

    float y02 = sample_y(vec2(t0.x, t3.y));
    float y12 = sample_y(vec2(t12.x, t3.y));
    float y22 = sample_y(vec2(t3.x, t3.y));

    float row0 = y00 * w0.x + y10 * w12.x + y20 * w3.x;
    float row1 = y01 * w0.x + y11 * w12.x + y21 * w3.x;
    float row2 = y02 * w0.x + y12 * w12.x + y22 * w3.x;
    float ye = clamp(row0 * w0.y + row1 * w12.y + row2 * w3.y, 0.0, 1.0);

    float yb = sample_y(coord + vec2(0.0, -inv_size.y));
    float yd = sample_y(coord + vec2(-inv_size.x, 0.0));
    float yf = sample_y(coord + vec2(inv_size.x, 0.0));
    float yh = sample_y(coord + vec2(0.0, inv_size.y));
    float low = min(min(yb, yd), min(yf, yh));
    float high = max(max(yb, yd), max(yf, yh));
    float hit_low = min(low, ye) / max(4.0 * high, 1.0 / 1024.0);
    float hit_high = (1.0 - max(high, ye)) / min(4.0 * low - 4.0, -1.0 / 1024.0);
    float lobe = max(-0.1875, min(max(-hit_low, hit_high), 0.0)) * 0.75;
    return clamp((lobe * (yb + yd + yf + yh) + ye) / (4.0 * lobe + 1.0), 0.0, 1.0);
}
void main() {
    vec2 cy = clamp(coordinate, uv_clamp_y.xy, uv_clamp_y.zw);
    vec2 cuv = clamp(coordinate, uv_clamp_uv.xy, uv_clamp_uv.zw);
    float y = filter_mode == 1 ? sample_y_sharp(cy) : texture(luma, cy).r;
    vec3 yuv = vec3(y, texture(chroma, cuv).rg);
    colour = vec4(clamp(yuv_to_rgb * (yuv - offset), 0.0, 1.0), 1.0);
}
";

pub(crate) fn resolve_sharp_filter(
    filter: u32,
    placed_width: f64,
    placed_height: f64,
    picture_width: u32,
    picture_height: u32,
) -> bool {
    match filter {
        RDX_FRAME_FILTER_BILINEAR => false,
        RDX_FRAME_FILTER_SHARP => true,
        _ => {
            placed_width > f64::from(picture_width) + 0.5
                || placed_height > f64::from(picture_height) + 0.5
        }
    }
}

pub(crate) fn compose_uv_crop(base: [f32; 4], sub: [f32; 4]) -> [f32; 4] {
    [
        base[0] * sub[0],
        base[1] * sub[1],
        base[2] + base[0] * sub[2],
        base[3] + base[1] * sub[3],
    ]
}

pub struct Renderer {
    gl: Gl,
    program: Uint,
    vertex_array: Uint,
    /// Luma, then chroma.
    textures: [Uint; 2],
    yuv_to_rgb: Int,
    offset: Int,
    uv_crop: Int,
    uv_clamp_y: Int,
    uv_clamp_uv: Int,
    luma_metrics: Int,
    filter_mode: Int,
    base_uv_crop: [f32; 4],
    filter: u32,
    scale_mode: PictureScale,
    /// The size of the picture in the textures, None before the first.
    picture: Option<(u32, u32)>,
    /// The longest texture edge this context takes (`GL_MAX_TEXTURE_SIZE`).
    largest: u32,
    /// Present when this EGL/GL context supports importing DMA-BUF planes as textures.
    dmabuf_caps: Option<DmabufCaps>,
    /// EGL display that owns cached EGLImages, retained even if `dmabuf_caps` is later disabled.
    egl_display: gl::EglDisplay,
    /// Bounded LRU cache of `[luma, chroma]` `EGLImageKHR` pairs keyed by VA-API session & surface
    /// slot, avoiding per-frame `eglCreateImageKHR`/`eglDestroyImageKHR` round-trips.
    egl_image_cache: EglImageTable<[EglImage; 2]>,
    /// True once the current decode session has bound a DMA-BUF frame without GL error, gating
    /// synchronous `glGetError()` validation to first-frame checks and debug builds.
    dmabuf_validated: bool,
    /// VA-API surface leases for `[current, previous]` DMA-BUF frames so the decoder cannot
    /// overwrite a surface while bound in EGL or still scanning out on the GPU.
    dmabuf_leases: [Option<Arc<rdx_vaapi::DmabufLease>>; 2],
    /// Whether `textures` were last bound from EGLImages (so a subsequent CPU upload uses
    /// `glTexImage2D` to reallocate normal mutable texture storage).
    was_dmabuf: bool,
    pbo: Option<PboUploader>,
}

impl Renderer {
    /// Builds the program in the GL area's context, which is current. `is_es` for an OpenGL
    /// ES context, which GTK uses where desktop OpenGL is not there.
    pub fn new(is_es: bool) -> Result<Renderer, String> {
        let gl = Gl::load()?;
        let header = if is_es {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 150\n"
        };
        // SAFETY: GL calls inside the current context, with the names it gave and buffers
        // that live for each call.
        unsafe {
            let vertex = compile(&gl, gl::VERTEX_SHADER, &format!("{header}{VERTEX}"))?;
            let fragment = compile(&gl, gl::FRAGMENT_SHADER, &format!("{header}{FRAGMENT}"))?;
            let program = (gl.create_program())();
            (gl.attach_shader())(program, vertex);
            (gl.attach_shader())(program, fragment);
            (gl.link_program())(program);
            (gl.delete_shader())(vertex);
            (gl.delete_shader())(fragment);
            let mut is_linked = 0;
            (gl.get_program_iv())(program, gl::LINK_STATUS, &mut is_linked);
            if is_linked == 0 {
                (gl.delete_program())(program);
                return Err("the picture's shader program did not link".to_owned());
            }
            let location = |name: &str| {
                let name = CString::new(name).expect("no NUL");
                (gl.get_uniform_location())(program, name.as_ptr())
            };
            let (luma, chroma) = (location("luma"), location("chroma"));
            let (yuv_to_rgb, offset, uv_crop, uv_clamp_y, uv_clamp_uv, luma_metrics, filter_mode) = (
                location("yuv_to_rgb"),
                location("offset"),
                location("uv_crop"),
                location("uv_clamp_y"),
                location("uv_clamp_uv"),
                location("luma_metrics"),
                location("filter_mode"),
            );
            (gl.use_program())(program);
            (gl.uniform_1i())(luma, 0);
            (gl.uniform_1i())(chroma, 1);
            (gl.uniform_4f())(uv_crop, 1.0, 1.0, 0.0, 0.0);
            (gl.uniform_4f())(uv_clamp_y, 0.0, 0.0, 1.0, 1.0);
            (gl.uniform_4f())(uv_clamp_uv, 0.0, 0.0, 1.0, 1.0);
            (gl.uniform_4f())(luma_metrics, 1.0, 1.0, 1.0, 1.0);
            (gl.uniform_1i())(filter_mode, 0);
            let mut vertex_array = 0;
            (gl.gen_vertex_arrays())(1, &mut vertex_array);
            let mut largest = 0;
            (gl.get_integer_v())(gl::MAX_TEXTURE_SIZE, &mut largest);
            let largest = u32::try_from(largest).unwrap_or(0);
            if largest == 0 {
                (gl.delete_vertex_arrays())(1, &vertex_array);
                (gl.delete_program())(program);
                return Err("this context gave no largest texture size".to_owned());
            }
            let mut textures = [0; 2];
            (gl.gen_textures())(2, textures.as_mut_ptr());
            for texture in textures {
                (gl.bind_texture())(gl::TEXTURE_2D, texture);
                for (parameter, value) in [
                    (gl::TEXTURE_MIN_FILTER, gl::LINEAR),
                    (gl::TEXTURE_MAG_FILTER, gl::LINEAR),
                    (gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE),
                    (gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE),
                ] {
                    (gl.tex_parameter_i())(gl::TEXTURE_2D, parameter, value);
                }
            }
            let dmabuf_caps = gl.probe_dmabuf();
            let egl_display = dmabuf_caps.map_or(ptr::null_mut(), |caps| caps.display);
            let pbo = PboUploader::new();
            Ok(Renderer {
                gl,
                program,
                vertex_array,
                textures,
                yuv_to_rgb,
                offset,
                uv_crop,
                uv_clamp_y,
                uv_clamp_uv,
                luma_metrics,
                filter_mode,
                base_uv_crop: [1.0, 1.0, 0.0, 0.0],
                filter: RDX_FRAME_FILTER_AUTO,
                scale_mode: PictureScale::Fit,
                picture: None,
                largest,
                dmabuf_caps,
                egl_display,
                egl_image_cache: EglImageTable::new(MAX_CACHED_SURFACES),
                dmabuf_validated: false,
                dmabuf_leases: [None, None],
                was_dmabuf: false,
                pbo,
            })
        }
    }

    pub fn set_filter(&mut self, filter: u32) {
        self.filter = filter;
    }

    pub fn set_scale_mode(&mut self, mode: PictureScale) {
        self.scale_mode = mode;
    }

    /// The longest picture edge this renderer draws.
    pub fn largest_picture(&self) -> u32 {
        self.largest
    }

    /// Whether this renderer can import DMA-BUF surfaces directly via EGL.
    pub fn supports_dmabuf(&self) -> bool {
        self.dmabuf_caps.is_some()
    }

    /// Puts `picture` in the textures and its colour in the program. False, changing nothing,
    /// for a picture larger than the context's textures take or a DMA-BUF frame that EGL could
    /// not import.
    pub fn upload(&mut self, picture: &Picture) -> bool {
        match picture {
            Picture::Cpu(nv12) => self.upload_cpu(nv12),
            Picture::Dmabuf(dmabuf) => self.upload_dmabuf(dmabuf),
        }
    }

    fn upload_cpu(&mut self, picture: &Nv12) -> bool {
        if picture.width.max(picture.height) > self.largest {
            return false;
        }
        self.destroy_egl_images();
        let (chroma_width, chroma_height) = picture.chroma_size();
        let is_new_storage =
            self.was_dmabuf || self.picture != Some((picture.width, picture.height));
        let planes = [
            (
                picture.luma(),
                picture.width,
                picture.height,
                gl::R8,
                gl::RED,
            ),
            (
                picture.chroma(),
                chroma_width,
                chroma_height,
                gl::RG8,
                gl::RG,
            ),
        ];
        // SAFETY: GL calls inside the current context; each plane holds its rows tightly,
        // as UNPACK_ALIGNMENT 1 reads them, and lives for the call.
        unsafe {
            (self.gl.pixel_store_i())(gl::UNPACK_ALIGNMENT, 1);
            let mut used_pbo = false;
            for (unit, (bytes, width, height, internal, format)) in planes.into_iter().enumerate() {
                (self.gl.active_texture())(gl::TEXTURE0 + unit as u32);
                (self.gl.bind_texture())(gl::TEXTURE_2D, self.textures[unit]);
                let (width, height) = (width as i32, height as i32);
                let staged = self
                    .pbo
                    .as_mut()
                    .is_some_and(|pbo| pbo.stage_plane(unit, bytes));
                let data = if staged {
                    used_pbo = true;
                    ptr::null()
                } else {
                    bytes.as_ptr().cast()
                };
                if is_new_storage {
                    (self.gl.tex_image_2d())(
                        gl::TEXTURE_2D,
                        0,
                        internal,
                        width,
                        height,
                        0,
                        format,
                        gl::UNSIGNED_BYTE,
                        data,
                    );
                } else {
                    (self.gl.tex_sub_image_2d())(
                        gl::TEXTURE_2D,
                        0,
                        0,
                        0,
                        width,
                        height,
                        format,
                        gl::UNSIGNED_BYTE,
                        data,
                    );
                }
                if staged {
                    if let Some(pbo) = self.pbo.as_ref() {
                        pbo.unbind();
                    }
                }
            }
            if used_pbo {
                if let Some(pbo) = self.pbo.as_mut() {
                    pbo.advance();
                }
            }
            self.set_shader_uniforms(
                picture.colour,
                [1.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 1.0],
                [0.0, 0.0, 1.0, 1.0],
                (picture.width, picture.height),
            );
        }
        self.dmabuf_leases[1] = self.dmabuf_leases[0].take();
        self.picture = Some((picture.width, picture.height));
        self.was_dmabuf = false;
        true
    }

    fn drain_gl_errors(&self) {
        for _ in 0..16 {
            // SAFETY: current GL context.
            if unsafe { (self.gl.get_error())() } == gl::NO_ERROR {
                break;
            }
        }
    }

    fn upload_dmabuf(&mut self, dmabuf: &DmabufFrame) -> bool {
        let (Some(egl), Some(caps)) = (self.gl.egl_dmabuf(), self.dmabuf_caps) else {
            return false;
        };
        if dmabuf.coded_width == 0
            || dmabuf.coded_height == 0
            || dmabuf.coded_width.max(dmabuf.coded_height) > self.largest
        {
            self.destroy_egl_images();
            self.dmabuf_caps = None;
            return false;
        }
        let display = self.egl_display;
        if self
            .egl_image_cache
            .begin_session(dmabuf.session_id, |pair| {
                destroy_image_pair(egl, display, pair);
            })
        {
            self.dmabuf_validated = false;
        }
        let key = SurfaceImageKey {
            session_id: dmabuf.session_id,
            surface_slot: dmabuf.surface_slot,
            coded_width: dmabuf.coded_width,
            coded_height: dmabuf.coded_height,
            luma: DmabufPlaneKey {
                drm_format: dmabuf.luma.drm_format,
                offset: dmabuf.luma.offset,
                pitch: dmabuf.luma.pitch,
                modifier: dmabuf.luma.modifier,
            },
            chroma: DmabufPlaneKey {
                drm_format: dmabuf.chroma.drm_format,
                offset: dmabuf.chroma.offset,
                pitch: dmabuf.chroma.pitch,
                modifier: dmabuf.chroma.modifier,
            },
        };
        let images = if let Some(&cached) = self.egl_image_cache.get(&key) {
            cached
        } else {
            let (Some(y_fd), Some(uv_fd)) = (
                dmabuf.objects.get(dmabuf.luma.object_index),
                dmabuf.objects.get(dmabuf.chroma.object_index),
            ) else {
                return false;
            };
            let specs = [
                (
                    dmabuf.coded_width,
                    dmabuf.coded_height,
                    y_fd.as_raw_fd(),
                    dmabuf.luma,
                ),
                (
                    dmabuf.coded_width.div_ceil(2),
                    dmabuf.coded_height.div_ceil(2),
                    uv_fd.as_raw_fd(),
                    dmabuf.chroma,
                ),
            ];
            let mut created_pair: [EglImage; 2] = [ptr::null_mut(); 2];
            // SAFETY: EGL calls inside the current context with verified extension support.
            unsafe {
                for (slot, (plane_w, plane_h, fd, plane)) in specs.into_iter().enumerate() {
                    let mut attrs = [0i32; 17];
                    let mut n = 0;
                    let mut push = |key: Int, value: Int| {
                        attrs[n] = key;
                        attrs[n + 1] = value;
                        n += 2;
                    };
                    push(gl::EGL_WIDTH, plane_w as Int);
                    push(gl::EGL_HEIGHT, plane_h as Int);
                    push(gl::EGL_LINUX_DRM_FOURCC_EXT, plane.drm_format as Int);
                    push(gl::EGL_DMA_BUF_PLANE0_FD_EXT, fd);
                    push(gl::EGL_DMA_BUF_PLANE0_OFFSET_EXT, plane.offset as Int);
                    push(gl::EGL_DMA_BUF_PLANE0_PITCH_EXT, plane.pitch as Int);
                    if caps.has_modifiers && plane.modifier != gl::DRM_FORMAT_MOD_INVALID {
                        push(
                            gl::EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                            (plane.modifier & 0xffff_ffff) as Int,
                        );
                        push(
                            gl::EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                            (plane.modifier >> 32) as Int,
                        );
                    }
                    attrs[n] = gl::EGL_NONE;
                    let image = (egl.egl_create_image_khr())(
                        caps.display,
                        ptr::null_mut(),
                        gl::EGL_LINUX_DMA_BUF_EXT,
                        ptr::null_mut(),
                        attrs.as_ptr(),
                    );
                    if image.is_null() {
                        destroy_image_pair(egl, caps.display, created_pair);
                        self.destroy_egl_images();
                        self.dmabuf_caps = None;
                        return false;
                    }
                    created_pair[slot] = image;
                }
            }
            self.egl_image_cache.insert(key, created_pair, |evicted| {
                destroy_image_pair(egl, display, evicted);
            });
            created_pair
        };

        let check_gl_error = !self.dmabuf_validated || cfg!(debug_assertions);
        // SAFETY: GL/EGL calls inside the current context with verified extension support.
        unsafe {
            if check_gl_error {
                // Clear any pre-existing GL error so we only observe errors from binding these images.
                self.drain_gl_errors();
            }
            for (unit, image) in images.into_iter().enumerate() {
                (self.gl.active_texture())(gl::TEXTURE0 + unit as u32);
                (self.gl.bind_texture())(gl::TEXTURE_2D, self.textures[unit]);
                (egl.gl_egl_image_target_texture_2d_oes())(gl::TEXTURE_2D, image);
            }
            if check_gl_error && (self.gl.get_error())() != gl::NO_ERROR {
                self.drain_gl_errors();
                self.destroy_egl_images();
                self.was_dmabuf = true;
                self.dmabuf_caps = None;
                return false;
            }
            self.dmabuf_validated = true;
            self.dmabuf_leases[1] = self.dmabuf_leases[0].replace(Arc::clone(&dmabuf.lease));
            let coded_w = dmabuf.coded_width as f32;
            let coded_h = dmabuf.coded_height as f32;
            let min_x = dmabuf.crop_left as f32 / coded_w;
            let min_y = dmabuf.crop_top as f32 / coded_h;
            let max_x = (dmabuf.crop_left + dmabuf.width) as f32 / coded_w;
            let max_y = (dmabuf.crop_top + dmabuf.height) as f32 / coded_h;
            let inset = |lo: f32, hi: f32, pad: f32| -> (f32, f32) {
                let a = lo + pad;
                let b = hi - pad;
                if a <= b {
                    (a, b)
                } else {
                    let mid = 0.5 * (lo + hi);
                    (mid, mid)
                }
            };
            let (yx0, yx1) = inset(min_x, max_x, 0.5 / coded_w);
            let (yy0, yy1) = inset(min_y, max_y, 0.5 / coded_h);
            let (ux0, ux1) = inset(min_x, max_x, 1.0 / coded_w);
            let (uy0, uy1) = inset(min_y, max_y, 1.0 / coded_h);
            self.set_shader_uniforms(
                dmabuf.colour,
                [
                    dmabuf.width as f32 / coded_w,
                    dmabuf.height as f32 / coded_h,
                    min_x,
                    min_y,
                ],
                [yx0, yy0, yx1, yy1],
                [ux0, uy0, ux1, uy1],
                (dmabuf.coded_width, dmabuf.coded_height),
            );
        }
        self.picture = Some((dmabuf.width, dmabuf.height));
        self.was_dmabuf = true;
        true
    }

    /// # Safety
    ///
    /// The GL area's context is current.
    unsafe fn set_shader_uniforms(
        &mut self,
        stream_colour: crate::colour::Colour,
        crop: [f32; 4],
        clamp_y: [f32; 4],
        clamp_uv: [f32; 4],
        luma_size: (u32, u32),
    ) {
        self.base_uv_crop = crop;
        let colour = conversion(stream_colour);
        // Row-major in Rust, column-major in GL.
        let rows = colour.rows;
        let columns: [f32; 9] = std::array::from_fn(|at| rows[at % 3][at / 3]);
        let lw = luma_size.0.max(1) as f32;
        let lh = luma_size.1.max(1) as f32;
        unsafe {
            (self.gl.use_program())(self.program);
            (self.gl.uniform_4f())(self.uv_crop, crop[0], crop[1], crop[2], crop[3]);
            (self.gl.uniform_4f())(
                self.uv_clamp_y,
                clamp_y[0],
                clamp_y[1],
                clamp_y[2],
                clamp_y[3],
            );
            (self.gl.uniform_4f())(
                self.uv_clamp_uv,
                clamp_uv[0],
                clamp_uv[1],
                clamp_uv[2],
                clamp_uv[3],
            );
            (self.gl.uniform_4f())(self.luma_metrics, lw, lh, 1.0 / lw, 1.0 / lh);
            (self.gl.uniform_matrix_3fv())(self.yuv_to_rgb, 1, 0, columns.as_ptr());
            (self.gl.uniform_3fv())(self.offset, 1, colour.offset.as_ptr());
        }
    }

    fn destroy_egl_images(&mut self) {
        self.dmabuf_validated = false;
        let egl = self.gl.egl_dmabuf();
        let display = self.egl_display;
        self.egl_image_cache.clear(|pair| {
            if let Some(egl) = egl {
                destroy_image_pair(egl, display, pair);
            }
        });
    }

    /// Draws into the area's framebuffer of `width` by `height` device pixels: the background,
    /// and the picture over it once there is one.
    pub fn draw(&self, width: i32, height: i32) {
        let gl = &self.gl;
        // SAFETY: GL calls inside the current context, on objects this renderer made.
        unsafe {
            (gl.viewport())(0, 0, width, height);
            (gl.clear_color())(BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 1.0);
            (gl.clear())(gl::COLOR_BUFFER_BIT);
            let Some((picture_width, picture_height)) = self.picture else {
                return;
            };
            let Some(placed) = place(
                f64::from(width),
                f64::from(height),
                picture_width,
                picture_height,
                1.0,
                self.scale_mode,
            ) else {
                return;
            };
            let Some((viewport, sub_uv)) = clipped_viewport_and_uv(width, height, placed) else {
                return;
            };
            let crop = compose_uv_crop(self.base_uv_crop, sub_uv);
            let sharp = resolve_sharp_filter(
                self.filter,
                placed.width,
                placed.height,
                picture_width,
                picture_height,
            );
            (gl.viewport())(viewport[0], viewport[1], viewport[2], viewport[3]);
            (gl.use_program())(self.program);
            (gl.uniform_4f())(self.uv_crop, crop[0], crop[1], crop[2], crop[3]);
            (gl.uniform_1i())(self.filter_mode, i32::from(sharp));
            for (unit, texture) in self.textures.into_iter().enumerate() {
                (gl.active_texture())(gl::TEXTURE0 + unit as u32);
                (gl.bind_texture())(gl::TEXTURE_2D, texture);
            }
            (gl.bind_vertex_array())(self.vertex_array);
            (gl.draw_arrays())(gl::TRIANGLES, 0, 3);
            (gl.bind_vertex_array())(0);
        }
    }

    /// Lets go of what the renderer made, inside the context that is going.
    pub fn delete(&mut self) {
        self.destroy_egl_images();
        self.dmabuf_leases = [None, None];
        if let Some(pbo) = self.pbo.take() {
            unsafe { pbo.delete() };
        }
        let gl = &self.gl;
        // SAFETY: GL calls inside the current context, on objects this renderer made.
        unsafe {
            (gl.delete_textures())(2, self.textures.as_ptr());
            (gl.delete_vertex_arrays())(1, &self.vertex_array);
            (gl.delete_program())(self.program);
        }
        self.picture = None;
        self.was_dmabuf = false;
    }
}

/// Destroys a pair of `EGLImageKHR` handles on `display` if non-null.
fn destroy_image_pair(egl: EglDmabuf, display: gl::EglDisplay, pair: [EglImage; 2]) {
    if display.is_null() {
        return;
    }
    for image in pair {
        if !image.is_null() {
            // SAFETY: EGLImageKHR created on `display` and destroyed exactly once.
            unsafe { (egl.egl_destroy_image_khr())(display, image) };
        }
    }
}

/// Compiles one shader, or says why it did not.
///
/// # Safety
///
/// The GL area's context is current.
unsafe fn compile(gl: &Gl, kind: gl::Enum, source: &str) -> Result<Uint, String> {
    let source = CString::new(source).map_err(|_| "a shader holds a NUL".to_owned())?;
    let text: *const c_char = source.as_ptr();
    // SAFETY: GL calls inside the current context; the source lives for the call.
    unsafe {
        let shader = (gl.create_shader())(kind);
        (gl.shader_source())(shader, 1, &text, ptr::null());
        (gl.compile_shader())(shader);
        let mut is_compiled = 0;
        (gl.get_shader_iv())(shader, gl::COMPILE_STATUS, &mut is_compiled);
        if is_compiled == 0 {
            (gl.delete_shader())(shader);
            return Err("the picture's shader did not compile".to_owned());
        }
        Ok(shader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharp_filter_resolution_follows_auto_bilinear_and_sharp_rules() {
        assert!(!resolve_sharp_filter(
            RDX_FRAME_FILTER_BILINEAR,
            3840.0,
            2160.0,
            1920,
            1080
        ));
        assert!(resolve_sharp_filter(
            RDX_FRAME_FILTER_SHARP,
            960.0,
            540.0,
            1920,
            1080
        ));
        assert!(resolve_sharp_filter(
            RDX_FRAME_FILTER_AUTO,
            2560.0,
            1440.0,
            1920,
            1080
        ));
        assert!(!resolve_sharp_filter(
            RDX_FRAME_FILTER_AUTO,
            1920.0,
            1080.0,
            1920,
            1080
        ));
        assert!(!resolve_sharp_filter(
            RDX_FRAME_FILTER_AUTO,
            1280.0,
            720.0,
            1920,
            1080
        ));
    }

    #[test]
    fn compose_uv_crop_combines_dmabuf_and_viewport_subrect() {
        let base = [0.5, 0.5, 0.25, 0.25];
        let sub = [0.5, 1.0, 0.25, 0.0];
        let combined = compose_uv_crop(base, sub);
        assert!((combined[0] - 0.25).abs() < 1e-6);
        assert!((combined[1] - 0.5).abs() < 1e-6);
        assert!((combined[2] - 0.375).abs() < 1e-6);
        assert!((combined[3] - 0.25).abs() < 1e-6);
    }
}
