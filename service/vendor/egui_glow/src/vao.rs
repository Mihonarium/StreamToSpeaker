#![allow(unsafe_code)]

use glow::HasContext as _;

use crate::check_for_gl_error;

// ----------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct BufferInfo {
    pub location: u32, //
    pub vector_size: i32,
    pub data_type: u32, //GL_FLOAT,GL_UNSIGNED_BYTE
    pub normalized: bool,
    pub stride: i32,
    pub offset: i32,
}

// ----------------------------------------------------------------------------

/// Wrapper around either Emulated VAO or GL's VAO.
pub(crate) struct VertexArrayObject {
    // If `None`, we emulate VAO:s.
    vao: Option<crate::glow::VertexArray>,
    vbo: glow::Buffer,
    buffer_infos: Vec<BufferInfo>,
}

impl VertexArrayObject {
    #[allow(clippy::needless_pass_by_value)] // false positive
    pub(crate) unsafe fn new(
        gl: &glow::Context,
        vbo: glow::Buffer,
        buffer_infos: Vec<BufferInfo>,
    ) -> Result<Self, String> {
        let vao = if supports_vao(gl) {
            unsafe {
                let vao = gl.create_vertex_array()?;
                check_for_gl_error!(gl, "create_vertex_array");

                // Store state in the VAO:
                gl.bind_vertex_array(Some(vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));

                for attribute in &buffer_infos {
                    gl.vertex_attrib_pointer_f32(
                        attribute.location,
                        attribute.vector_size,
                        attribute.data_type,
                        attribute.normalized,
                        attribute.stride,
                        attribute.offset,
                    );
                    check_for_gl_error!(gl, "vertex_attrib_pointer_f32");
                    gl.enable_vertex_attrib_array(attribute.location);
                    check_for_gl_error!(gl, "enable_vertex_attrib_array");
                }

                gl.bind_vertex_array(None);

                Some(vao)
            }
        } else {
            log::debug!("VAO not supported");
            None
        };

        Ok(Self { vao, vbo, buffer_infos })
    }

    pub(crate) unsafe fn bind(&self, gl: &glow::Context) {
        unsafe {
            if let Some(vao) = self.vao {
                gl.bind_vertex_array(Some(vao));
                check_for_gl_error!(gl, "bind_vertex_array");
            } else {
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
                check_for_gl_error!(gl, "bind_buffer");

                for attribute in &self.buffer_infos {
                    gl.vertex_attrib_pointer_f32(
                        attribute.location,
                        attribute.vector_size,
                        attribute.data_type,
                        attribute.normalized,
                        attribute.stride,
                        attribute.offset,
                    );
                    check_for_gl_error!(gl, "vertex_attrib_pointer_f32");
                    gl.enable_vertex_attrib_array(attribute.location);
                    check_for_gl_error!(gl, "enable_vertex_attrib_array");
                }
            }
        }
    }

    pub(crate) unsafe fn unbind(&self, gl: &glow::Context) {
        unsafe {
            if self.vao.is_some() {
                gl.bind_vertex_array(None);
            } else {
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                for attribute in &self.buffer_infos {
                    gl.disable_vertex_attrib_array(attribute.location);
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------

fn supports_vao(gl: &glow::Context) -> bool {
    let version = gl.version();
    if version.major >= 3 {
        return true;
    }

    let extensions = gl.supported_extensions();
    if version.is_embedded {
        extensions.contains("OES_vertex_array_object") || extensions.contains("GL_OES_vertex_array_object")
    } else {
        extensions.contains("ARB_vertex_array_object") || extensions.contains("GL_ARB_vertex_array_object")
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static VERSION: Cell<Option<&'static [u8]>> = const { Cell::new(None) };
        static TEXTURE_LIMIT: Cell<i32> = const { Cell::new(0) };
    }

    fn context(version: &'static [u8], limit: i32) -> Result<glow::Context, crate::PainterError> {
        extern "system" fn string(parameter: u32) -> *const u8 {
            match parameter {
                glow::VERSION => VERSION.with(Cell::take).map_or(std::ptr::null(), |s| s.as_ptr()),
                glow::EXTENSIONS => b"GL_ARB_vertex_array_object\0".as_ptr(),
                _ => b"mock\0".as_ptr(),
            }
        }
        unsafe extern "system" fn integer(parameter: u32, value: *mut i32) {
            if parameter == glow::MAX_TEXTURE_SIZE {
                unsafe { *value = TEXTURE_LIMIT.with(Cell::get) };
            }
        }
        extern "system" fn error() -> u32 { glow::NO_ERROR }

        VERSION.with(|v| v.set(Some(version)));
        TEXTURE_LIMIT.with(|v| v.set(limit));
        unsafe {
            glow::Context::try_from_loader_function_with_version_check(|name| match name.to_bytes() {
                b"glGetString" => string as *const _,
                b"glGetIntegerv" if version != b"1.1\0" => integer as *const _,
                b"glGetError" => error as *const _,
                _ => std::ptr::null(),
            }, crate::PainterError::check_version)
        }
    }

    #[test]
    fn vao_support_uses_the_version_already_read_from_the_driver() {
        assert!(supports_vao(&context(b"2.1\0", 1024).unwrap()));
        assert!(!supports_vao(&context(b"OpenGL ES 2.0\0", 1024).unwrap()));
        assert!(supports_vao(&context(b"3.2\0", 1024).unwrap()));
    }

    #[test]
    fn only_readable_capability_limits_rule_out_the_display() {
        assert!(!context(b"unavailable\0", 0).unwrap_err().unsupported_display());
        for (version, limit, permanent) in [
            (b"1.1\0", 0, true), (b"2.1\0", 512, true), (b"2.1\0", 0, false),
        ] {
            let err = context(version, limit)
                .and_then(|gl| crate::Painter::new(std::sync::Arc::new(gl), "", None, false))
                .err().unwrap();
            assert_eq!(err.unsupported_display(), permanent);
            if version == b"1.1\0" {
                assert_eq!(err.to_string(), "OpenGL: egui_glow requires opengl 2.0+. ");
            }
        }
    }
}
