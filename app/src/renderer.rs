//! Engine 3.0 GPU YUV420p -> RGB renderer using OpenGL (`eframe::glow`).
//!
//! Uploads planar Y, U, and V as three R8 textures and performs BT.709 color conversion
//! plus 0/90/180/270-degree orientation rotation directly inside the GPU fragment shader.

use std::sync::{Arc, Mutex};

use eframe::{
    egui::{self, PaintCallback, Rect},
    egui_glow,
    glow::{self, HasContext},
};
use mv_touch::{Orientation, ViewPoint};

use crate::decoder::YuvFrame;

const VERT_SRC: &str = r#"#version 150
in vec2 a_pos;
in vec2 a_uv;
out vec2 v_uv;
void main() {
    v_uv = a_uv;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;

const FRAG_SRC: &str = r#"#version 150
uniform sampler2D u_tex_y;
uniform sampler2D u_tex_u;
uniform sampler2D u_tex_v;
in vec2 v_uv;
out vec4 o_color;
void main() {
    float y = max(0.0, texture(u_tex_y, v_uv).r - 16.0 / 255.0) * 1.16438356;
    float u = texture(u_tex_u, v_uv).r - 0.5;
    float v = texture(u_tex_v, v_uv).r - 0.5;
    float r = clamp(y + 1.792741 * v, 0.0, 1.0);
    float g = clamp(y - 0.213249 * u - 0.532909 * v, 0.0, 1.0);
    float b = clamp(y + 2.112402 * u, 0.0, 1.0);
    o_color = vec4(r, g, b, 1.0);
}
"#;

struct GlState {
    program: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    tex_y: glow::Texture,
    tex_u: glow::Texture,
    tex_v: glow::Texture,
    loc_y: Option<glow::UniformLocation>,
    loc_u: Option<glow::UniformLocation>,
    loc_v: Option<glow::UniformLocation>,
    alloc_w: usize,
    alloc_h: usize,
    uploaded_seq: u64,
}

#[derive(Default)]
pub struct YuvRenderer {
    gl_state: Option<GlState>,
    failed: bool,
}

pub type SharedYuvRenderer = Arc<Mutex<YuvRenderer>>;

pub fn new_shared_renderer() -> SharedYuvRenderer {
    Arc::new(Mutex::new(YuvRenderer::default()))
}

/// Build vertex buffer `[x, y, u, v]` for 2 triangles covering NDC `[-1, 1]` with
/// GPU-rotated native UVs matching [`Orientation::view_to_native`].
fn build_quad_vertices(orientation: Orientation) -> [f32; 24] {
    let corners: [([f32; 2], (f32, f32)); 4] = [
        ([-1.0, 1.0], (0.0, 0.0)),  // top-left
        ([1.0, 1.0], (1.0, 0.0)),   // top-right
        ([1.0, -1.0], (1.0, 1.0)),  // bottom-right
        ([-1.0, -1.0], (0.0, 1.0)), // bottom-left
    ];
    let mut mapped = [[0.0f32; 4]; 4];
    for (idx, (pos, (u, v))) in corners.into_iter().enumerate() {
        let (nx, ny) = orientation.view_to_native(ViewPoint::new(u, v));
        mapped[idx] = [pos[0], pos[1], nx, ny];
    }
    let order = [0, 1, 2, 0, 2, 3];
    let mut out = [0.0f32; 24];
    for (i, &c) in order.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&mapped[c]);
    }
    out
}

impl YuvRenderer {
    fn ensure_init(&mut self, gl: &glow::Context) -> bool {
        if self.failed {
            return false;
        }
        if self.gl_state.is_some() {
            return true;
        }
        unsafe {
            match init_gl_state(gl) {
                Ok(st) => {
                    self.gl_state = Some(st);
                    log::info!("Engine 3.0 OpenGL YUV420p shader initialized");
                    true
                }
                Err(e) => {
                    log::warn!("Engine 3.0 GL YUV shader unavailable: {e}");
                    self.failed = true;
                    false
                }
            }
        }
    }

    pub fn paint(&mut self, gl: &glow::Context, frame: &YuvFrame, orientation: Orientation) {
        if !self.ensure_init(gl) {
            return;
        }
        let Some(st) = self.gl_state.as_mut() else {
            return;
        };
        let w = frame.width;
        let h = frame.height;
        let cw = w / 2;
        let ch = h / 2;
        if w == 0 || h == 0 || cw == 0 || ch == 0 {
            return;
        }

        unsafe {
            if st.uploaded_seq != frame.seq || st.alloc_w != w || st.alloc_h != h {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                let reallocate = st.alloc_w != w || st.alloc_h != h;
                upload_plane(
                    gl,
                    st.tex_y,
                    w as i32,
                    h as i32,
                    frame.y_plane(),
                    reallocate,
                );
                upload_plane(
                    gl,
                    st.tex_u,
                    cw as i32,
                    ch as i32,
                    frame.u_plane(),
                    reallocate,
                );
                upload_plane(
                    gl,
                    st.tex_v,
                    cw as i32,
                    ch as i32,
                    frame.v_plane(),
                    reallocate,
                );
                st.alloc_w = w;
                st.alloc_h = h;
                st.uploaded_seq = frame.seq;
            }

            let verts = build_quad_vertices(orientation);
            let vert_bytes = std::slice::from_raw_parts(
                verts.as_ptr() as *const u8,
                std::mem::size_of_val(&verts),
            );

            gl.use_program(Some(st.program));
            gl.bind_vertex_array(Some(st.vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(st.vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vert_bytes, glow::STREAM_DRAW);

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(st.tex_y));
            if let Some(loc) = &st.loc_y {
                gl.uniform_1_i32(Some(loc), 0);
            }
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(st.tex_u));
            if let Some(loc) = &st.loc_u {
                gl.uniform_1_i32(Some(loc), 1);
            }
            gl.active_texture(glow::TEXTURE2);
            gl.bind_texture(glow::TEXTURE_2D, Some(st.tex_v));
            if let Some(loc) = &st.loc_v {
                gl.uniform_1_i32(Some(loc), 2);
            }

            gl.draw_arrays(glow::TRIANGLES, 0, 6);

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }
}

unsafe fn upload_plane(
    gl: &glow::Context,
    tex: glow::Texture,
    w: i32,
    h: i32,
    pixels: &[u8],
    reallocate: bool,
) {
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        if reallocate {
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::R8 as i32,
                w,
                h,
                0,
                glow::RED,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(pixels)),
            );
        } else {
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                w,
                h,
                glow::RED,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(pixels)),
            );
        }
    }
}

unsafe fn create_r8_texture(gl: &glow::Context) -> Result<glow::Texture, String> {
    unsafe {
        let tex = gl.create_texture().map_err(|e| e.to_string())?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        Ok(tex)
    }
}

unsafe fn compile_shader(gl: &glow::Context, kind: u32, src: &str) -> Result<glow::Shader, String> {
    unsafe {
        let shader = gl.create_shader(kind).map_err(|e| e.to_string())?;
        gl.shader_source(shader, src);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            return Err(format!("shader compile failed: {log}"));
        }
        Ok(shader)
    }
}

unsafe fn init_gl_state(gl: &glow::Context) -> Result<GlState, String> {
    unsafe {
        let program = gl.create_program().map_err(|e| e.to_string())?;
        let vs = compile_shader(gl, glow::VERTEX_SHADER, VERT_SRC)?;
        let fs = compile_shader(gl, glow::FRAGMENT_SHADER, FRAG_SRC)?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("program link failed: {log}"));
        }

        let vao = gl.create_vertex_array().map_err(|e| e.to_string())?;
        let vbo = gl.create_buffer().map_err(|e| e.to_string())?;
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        if let Some(pos_loc) = gl.get_attrib_location(program, "a_pos") {
            gl.enable_vertex_array_attrib(vao, pos_loc);
            gl.vertex_attrib_pointer_f32(pos_loc, 2, glow::FLOAT, false, stride, 0);
        }
        if let Some(uv_loc) = gl.get_attrib_location(program, "a_uv") {
            gl.enable_vertex_array_attrib(vao, uv_loc);
            gl.vertex_attrib_pointer_f32(
                uv_loc,
                2,
                glow::FLOAT,
                false,
                stride,
                (2 * std::mem::size_of::<f32>()) as i32,
            );
        }
        gl.bind_vertex_array(None);

        let loc_y = gl.get_uniform_location(program, "u_tex_y");
        let loc_u = gl.get_uniform_location(program, "u_tex_u");
        let loc_v = gl.get_uniform_location(program, "u_tex_v");

        let tex_y = create_r8_texture(gl)?;
        let tex_u = create_r8_texture(gl)?;
        let tex_v = create_r8_texture(gl)?;

        Ok(GlState {
            program,
            vao,
            vbo,
            tex_y,
            tex_u,
            tex_v,
            loc_y,
            loc_u,
            loc_v,
            alloc_w: 0,
            alloc_h: 0,
            uploaded_seq: 0,
        })
    }
}

/// Schedule a GPU YUV420p quad paint into `ui.painter()` for `rect`.
pub fn paint_yuv_frame(
    painter: &egui::Painter,
    rect: Rect,
    renderer: SharedYuvRenderer,
    frame: Arc<YuvFrame>,
    orientation: Orientation,
) {
    let cb = egui_glow::CallbackFn::new(move |_info, glow_painter| {
        if let Ok(mut guard) = renderer.lock() {
            guard.paint(glow_painter.gl(), &frame, orientation);
        }
    });
    painter.add(PaintCallback {
        rect,
        callback: Arc::new(cb),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_vertices_rotate_uvs_correctly() {
        let v_portrait = build_quad_vertices(Orientation::Portrait);
        // Top-left NDC (-1, 1) -> UV (0, 0)
        assert_eq!(&v_portrait[0..4], &[-1.0, 1.0, 0.0, 0.0]);
        // Top-right NDC (1, 1) -> UV (1, 0)
        assert_eq!(&v_portrait[4..8], &[1.0, 1.0, 1.0, 0.0]);

        let v_ccw = build_quad_vertices(Orientation::Ccw90);
        // Ccw90 view_to_native(0, 0) -> (1, 0)
        assert!((v_ccw[2] - 1.0).abs() < 1e-5);
        assert!((v_ccw[3] - 0.0).abs() < 1e-5);
    }

    #[test]
    fn yuv_frame_converts_neutral_gray_to_rgb() {
        // Y=128, U=128, V=128 -> neutral gray (~130, 130, 130)
        let mut data = vec![128u8; 4 * 4 + 2 * 2 * 2];
        data[0] = 235; // white luma at (0,0)
        let f = YuvFrame {
            seq: 1,
            width: 4,
            height: 4,
            data,
        };
        let img = f.to_color_image();
        assert_eq!(img.size, [4, 4]);
        let white = img.pixels[0];
        assert!(white.r() > 240 && white.g() > 240 && white.b() > 240);
        let gray = img.pixels[1];
        assert!((gray.r() as i32 - gray.g() as i32).abs() <= 2);
        assert!((gray.g() as i32 - gray.b() as i32).abs() <= 2);
    }
}
