//! The OpenGL and optional EGL DMA-BUF calls the presenter makes, taken from libepoxy, which
//! GTK draws with.
//!
//! libepoxy exports each GL/EGL function as a variable holding a pointer to it (`epoxy_glClear`),
//! which resolves the context's own function at its first call; the presenter calls through
//! those variables inside the GL area's context only.

use std::ffi::{c_char, c_void, CStr};

use super::dl::Library;

pub type Enum = u32;
pub type Int = i32;
pub type Uint = u32;
pub type Sizei = i32;

pub type EglDisplay = *mut c_void;
pub type EglContext = *mut c_void;
pub type EglClientBuffer = *mut c_void;
pub type EglImage = *mut c_void;

pub const NO_ERROR: Enum = 0;
pub const VERTEX_SHADER: Enum = 0x8B31;
pub const FRAGMENT_SHADER: Enum = 0x8B30;
pub const COMPILE_STATUS: Enum = 0x8B81;
pub const LINK_STATUS: Enum = 0x8B82;
pub const TEXTURE_2D: Enum = 0x0DE1;
pub const TEXTURE0: Enum = 0x84C0;
pub const TEXTURE_MIN_FILTER: Enum = 0x2801;
pub const TEXTURE_MAG_FILTER: Enum = 0x2800;
pub const TEXTURE_WRAP_S: Enum = 0x2802;
pub const TEXTURE_WRAP_T: Enum = 0x2803;
pub const LINEAR: Int = 0x2601;
pub const CLAMP_TO_EDGE: Int = 0x812F;
pub const R8: Int = 0x8229;
pub const RG8: Int = 0x822B;
pub const RED: Enum = 0x1903;
pub const RG: Enum = 0x8227;
pub const UNSIGNED_BYTE: Enum = 0x1401;
pub const UNPACK_ALIGNMENT: Enum = 0x0CF5;
pub const COLOR_BUFFER_BIT: Uint = 0x4000;
pub const TRIANGLES: Enum = 0x0004;
pub const MAX_TEXTURE_SIZE: Enum = 0x0D33;
pub const EXTENSIONS: Enum = 0x1F03;
pub const NUM_EXTENSIONS: Enum = 0x821D;

pub const EGL_NONE: Int = 0x3038;
pub const EGL_EXTENSIONS: Int = 0x3055;
pub const EGL_HEIGHT: Int = 0x3056;
pub const EGL_WIDTH: Int = 0x3057;
pub const EGL_LINUX_DMA_BUF_EXT: Enum = 0x3270;
pub const EGL_LINUX_DRM_FOURCC_EXT: Int = 0x3271;
pub const EGL_DMA_BUF_PLANE0_FD_EXT: Int = 0x3272;
pub const EGL_DMA_BUF_PLANE0_OFFSET_EXT: Int = 0x3273;
pub const EGL_DMA_BUF_PLANE0_PITCH_EXT: Int = 0x3274;
pub const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: Int = 0x3443;
pub const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: Int = 0x3444;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Optional EGL + `GL_OES_EGL_image` entry points resolved from `libepoxy.so.0`.
#[derive(Clone, Copy)]
pub struct EglDmabuf {
    has_egl: unsafe extern "C" fn() -> bool,
    egl_get_current_display: *const unsafe extern "C" fn() -> EglDisplay,
    egl_query_string: *const unsafe extern "C" fn(EglDisplay, Int) -> *const c_char,
    egl_create_image_khr: *const unsafe extern "C" fn(
        EglDisplay,
        EglContext,
        Enum,
        EglClientBuffer,
        *const Int,
    ) -> EglImage,
    egl_destroy_image_khr: *const unsafe extern "C" fn(EglDisplay, EglImage) -> Uint,
    gl_egl_image_target_texture_2d_oes: *const unsafe extern "C" fn(Enum, EglImage),
}

impl EglDmabuf {
    fn load(epoxy: &Library) -> Option<Self> {
        let has_egl_raw = epoxy.address("epoxy_has_egl").ok()?;
        // SAFETY: `epoxy_has_egl` is a C function `bool epoxy_has_egl(void)` exported by libepoxy.
        let has_egl: unsafe extern "C" fn() -> bool = unsafe { std::mem::transmute(has_egl_raw) };
        Some(Self {
            has_egl,
            egl_get_current_display: epoxy
                .address("epoxy_eglGetCurrentDisplay")
                .ok()?
                .cast_const()
                .cast(),
            egl_query_string: epoxy
                .address("epoxy_eglQueryString")
                .ok()?
                .cast_const()
                .cast(),
            egl_create_image_khr: epoxy
                .address("epoxy_eglCreateImageKHR")
                .ok()?
                .cast_const()
                .cast(),
            egl_destroy_image_khr: epoxy
                .address("epoxy_eglDestroyImageKHR")
                .ok()?
                .cast_const()
                .cast(),
            gl_egl_image_target_texture_2d_oes: epoxy
                .address("epoxy_glEGLImageTargetTexture2DOES")
                .ok()?
                .cast_const()
                .cast(),
        })
    }

    pub fn has_egl(&self) -> bool {
        // SAFETY: `epoxy_has_egl` checks whether libEGL is loadable without aborting.
        unsafe { (self.has_egl)() }
    }

    pub fn egl_get_current_display(&self) -> unsafe extern "C" fn() -> EglDisplay {
        // SAFETY: libepoxy exported variable for eglGetCurrentDisplay.
        unsafe { self.egl_get_current_display.read_volatile() }
    }

    pub fn egl_query_string(&self) -> unsafe extern "C" fn(EglDisplay, Int) -> *const c_char {
        // SAFETY: libepoxy exported variable for eglQueryString.
        unsafe { self.egl_query_string.read_volatile() }
    }

    pub fn egl_create_image_khr(
        &self,
    ) -> unsafe extern "C" fn(EglDisplay, EglContext, Enum, EglClientBuffer, *const Int) -> EglImage
    {
        // SAFETY: libepoxy exported variable for eglCreateImageKHR.
        unsafe { self.egl_create_image_khr.read_volatile() }
    }

    pub fn egl_destroy_image_khr(&self) -> unsafe extern "C" fn(EglDisplay, EglImage) -> Uint {
        // SAFETY: libepoxy exported variable for eglDestroyImageKHR.
        unsafe { self.egl_destroy_image_khr.read_volatile() }
    }

    pub fn gl_egl_image_target_texture_2d_oes(&self) -> unsafe extern "C" fn(Enum, EglImage) {
        // SAFETY: libepoxy exported variable for glEGLImageTargetTexture2DOES.
        unsafe { self.gl_egl_image_target_texture_2d_oes.read_volatile() }
    }
}

/// Verified EGL DMA-BUF import capability of the current GL context.
#[derive(Clone, Copy, Debug)]
pub struct DmabufCaps {
    pub display: EglDisplay,
    pub has_modifiers: bool,
}

macro_rules! functions {
    ($($field:ident: $symbol:literal fn($($argument:ty),*) $(-> $result:ty)?;)*) => {
        /// libepoxy's variables of the GL functions. Each is read at every call: it holds a
        /// resolver until its first call, which puts the context's own function in its place.
        pub struct Gl {
            $($field: *const unsafe extern "C" fn($($argument),*) $(-> $result)?,)*
            egl_dmabuf: Option<EglDmabuf>,
        }

        impl Gl {
            /// Finds libepoxy's variables. Err names what is missing.
            pub fn load() -> Result<Gl, String> {
                let epoxy = Library::open("libepoxy.so.0")?;
                let egl_dmabuf = EglDmabuf::load(&epoxy);
                Ok(Gl {
                    $($field: epoxy.address(concat!("epoxy_", $symbol))?.cast_const().cast(),)*
                    egl_dmabuf,
                })
            }

            pub fn egl_dmabuf(&self) -> Option<EglDmabuf> {
                self.egl_dmabuf
            }

            $(
                /// The function as libepoxy holds it now.
                pub fn $field(&self) -> unsafe extern "C" fn($($argument),*) $(-> $result)? {
                    // SAFETY: libepoxy's exported variable of this function's pointer type,
                    // which is never null and lives for the process.
                    unsafe { self.$field.read_volatile() }
                }
            )*
        }
    };
}

functions! {
    create_shader: "glCreateShader" fn(Enum) -> Uint;
    shader_source: "glShaderSource" fn(Uint, Sizei, *const *const c_char, *const Int);
    compile_shader: "glCompileShader" fn(Uint);
    get_shader_iv: "glGetShaderiv" fn(Uint, Enum, *mut Int);
    delete_shader: "glDeleteShader" fn(Uint);
    create_program: "glCreateProgram" fn() -> Uint;
    attach_shader: "glAttachShader" fn(Uint, Uint);
    link_program: "glLinkProgram" fn(Uint);
    get_program_iv: "glGetProgramiv" fn(Uint, Enum, *mut Int);
    use_program: "glUseProgram" fn(Uint);
    delete_program: "glDeleteProgram" fn(Uint);
    get_uniform_location: "glGetUniformLocation" fn(Uint, *const c_char) -> Int;
    uniform_1i: "glUniform1i" fn(Int, Int);
    uniform_4f: "glUniform4f" fn(Int, f32, f32, f32, f32);
    uniform_3fv: "glUniform3fv" fn(Int, Sizei, *const f32);
    uniform_matrix_3fv: "glUniformMatrix3fv" fn(Int, Sizei, u8, *const f32);
    gen_textures: "glGenTextures" fn(Sizei, *mut Uint);
    delete_textures: "glDeleteTextures" fn(Sizei, *const Uint);
    bind_texture: "glBindTexture" fn(Enum, Uint);
    active_texture: "glActiveTexture" fn(Enum);
    tex_parameter_i: "glTexParameteri" fn(Enum, Enum, Int);
    tex_image_2d: "glTexImage2D" fn(Enum, Int, Int, Sizei, Sizei, Int, Enum, Enum, *const c_void);
    tex_sub_image_2d: "glTexSubImage2D" fn(Enum, Int, Int, Int, Sizei, Sizei, Enum, Enum, *const c_void);
    pixel_store_i: "glPixelStorei" fn(Enum, Int);
    gen_vertex_arrays: "glGenVertexArrays" fn(Sizei, *mut Uint);
    bind_vertex_array: "glBindVertexArray" fn(Uint);
    delete_vertex_arrays: "glDeleteVertexArrays" fn(Sizei, *const Uint);
    draw_arrays: "glDrawArrays" fn(Enum, Int, Sizei);
    viewport: "glViewport" fn(Int, Int, Sizei, Sizei);
    clear_color: "glClearColor" fn(f32, f32, f32, f32);
    clear: "glClear" fn(Uint);
    get_integer_v: "glGetIntegerv" fn(Enum, *mut Int);
    get_string_i: "glGetStringi" fn(Enum, Uint) -> *const u8;
    get_error: "glGetError" fn() -> Enum;
}

impl Gl {
    /// Checks whether the current GL/EGL context supports importing DMA-BUF planes into
    /// `GL_TEXTURE_2D` (`EGL_EXT_image_dma_buf_import` + `GL_OES_EGL_image`), and whether
    /// DRM format modifiers (`EGL_EXT_image_dma_buf_import_modifiers`) are supported.
    ///
    /// # Safety
    ///
    /// The GL area's context must be current on the calling thread.
    pub unsafe fn probe_dmabuf(&self) -> Option<DmabufCaps> {
        let egl = self.egl_dmabuf()?;
        if !egl.has_egl() {
            return None;
        }
        // SAFETY: `epoxy_has_egl()` succeeded; safe to query current EGLDisplay.
        let display = unsafe { (egl.egl_get_current_display())() };
        if display.is_null() {
            return None;
        }
        // SAFETY: valid EGLDisplay returned by eglGetCurrentDisplay.
        let extensions = unsafe { (egl.egl_query_string())(display, EGL_EXTENSIONS) };
        if extensions.is_null() {
            return None;
        }
        // SAFETY: NUL-terminated string owned by EGL.
        let egl_exts = unsafe { CStr::from_ptr(extensions) }.to_bytes();
        let has_khr_image_base = egl_exts
            .split(|byte| *byte == b' ')
            .any(|token| token == b"EGL_KHR_image_base");
        let has_import = egl_exts
            .split(|byte| *byte == b' ')
            .any(|token| token == b"EGL_EXT_image_dma_buf_import");
        if !has_khr_image_base || !has_import {
            return None;
        }
        let has_modifiers = egl_exts
            .split(|byte| *byte == b' ')
            .any(|token| token == b"EGL_EXT_image_dma_buf_import_modifiers");
        let mut count = 0;
        // SAFETY: current GL 3.0+ / GLES 3.0+ context.
        unsafe { (self.get_integer_v())(NUM_EXTENSIONS, &mut count) };
        let mut has_oes_egl_image = false;
        for index in 0..count.max(0) as Uint {
            // SAFETY: index < GL_NUM_EXTENSIONS in current context.
            let ptr = unsafe { (self.get_string_i())(EXTENSIONS, index) };
            if ptr.is_null() {
                continue;
            }
            // SAFETY: NUL-terminated static GL extension name.
            if unsafe { CStr::from_ptr(ptr.cast::<c_char>()) }.to_bytes() == b"GL_OES_EGL_image" {
                has_oes_egl_image = true;
                break;
            }
        }
        has_oes_egl_image.then_some(DmabufCaps {
            display,
            has_modifiers,
        })
    }
}
