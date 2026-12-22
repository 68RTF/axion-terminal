use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;

use axion_engine::{CursorShape, CursorSnapshot, RenderSnapshot, StyleFlags, UnderlineStyle};
use bytemuck::{Pod, Zeroable};
use glow::HasContext;
use khronos_egl as egl;
use wayland_client::Proxy;
use wayland_egl::WlEglSurface;

use crate::atlas::GlyphAtlas;
use crate::color::pack_rgba_u32;
use crate::config::{GpuUploadStrategy, RenderTuningConfig};
use crate::renderer::{FrameRenderStats, RenderFrameParams};
use crate::selection::Selection;
use crate::telemetry::now_ns;
use crate::wayland::WaylandWindow;

// EGL / GLES extension constants verified on Mesa 26.3.1 Intel UHD RPL-P
const EGL_BUFFER_AGE_EXT: i32 = 0x313D;
const GL_MAP_WRITE_BIT: u32 = 0x0002;
const GL_MAP_PERSISTENT_BIT_EXT: u32 = 0x0040;
const GL_MAP_COHERENT_BIT_EXT: u32 = 0x0080;
const GL_TIME_ELAPSED_EXT: u32 = 0x88BF;
const GL_QUERY_RESULT_EXT: u32 = 0x8866;
const GL_QUERY_RESULT_AVAILABLE_EXT: u32 = 0x8867;
const GL_SHADER_STORAGE_BUFFER: u32 = 0x90D2;
const GL_DYNAMIC_DRAW: u32 = 0x88E8;
const GL_SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
const GL_SYNC_FLUSH_COMMANDS_BIT: u32 = 0x0000_0001;

type EglSwapBuffersWithDamageFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const i32, i32) -> u32;
type GlBufferStorageExtFn =
    unsafe extern "C" fn(u32, isize, *const c_void, u32);
type GlMapBufferRangeFn =
    unsafe extern "C" fn(u32, isize, isize, u32) -> *mut c_void;
type GlFenceSyncFn = unsafe extern "C" fn(u32, u32) -> *mut c_void;
type GlClientWaitSyncFn = unsafe extern "C" fn(*mut c_void, u32, u64) -> u32;
type GlDeleteSyncFn = unsafe extern "C" fn(*mut c_void);
type GlGenQueriesFn = unsafe extern "C" fn(i32, *mut u32);
type GlDeleteQueriesFn = unsafe extern "C" fn(i32, *const u32);
type GlBeginQueryFn = unsafe extern "C" fn(u32, u32);
type GlEndQueryFn = unsafe extern "C" fn(u32);
type GlGetQueryObjectuivFn = unsafe extern "C" fn(u32, u32, *mut u32);
type GlGetQueryObjectui64vExtFn = unsafe extern "C" fn(u32, u32, *mut u64);

/// 8-byte Direct-Packed GPU cell matching Axion Engine's compact 8B internal model.
/// - `glyph_flags`:
///   - bits 0..24: `glyph_meta_idx` into `GlyphAtlas::gpu_metas` (0 = empty/space)
///   - bit 24: wide lead
///   - bit 25: wide spacer
///   - bit 26: cell selected
#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
struct PackedGpuCell {
    glyph_flags: u32,
    style_id: u32,
}

const _: () = assert!(std::mem::size_of::<PackedGpuCell>() == 8);

#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
struct GpuStyle {
    fg_rgba: u32,
    bg_rgba: u32,
    /// bits 0..2: underline style (0=none,1=single,2=double,3=curly,4=dotted,5=dashed)
    /// bit 3: strikethrough, bit 4: overline, bit 5: bg_is_default
    flags: u32,
    /// 0 = use `fg_rgba`, non-zero = packed explicit underline RGBA (SGR 58)
    underline_rgba: u32,
}

const _: () = assert!(std::mem::size_of::<GpuStyle>() == 16);

const DIRECT_VS: &str = r#"#version 310 es
precision highp float;
out vec2 v_px;
uniform vec2 u_viewport;
void main() {
    vec2 pos = vec2(float((gl_VertexID & 1) * 4 - 1), float(((gl_VertexID >> 1) & 1) * 4 - 1));
    gl_Position = vec4(pos, 0.0, 1.0);
    vec2 uv = pos * 0.5 + 0.5;
    v_px = vec2(uv.x * u_viewport.x, (1.0 - uv.y) * u_viewport.y);
}
"#;

const DIRECT_FS: &str = r#"#version 310 es
precision highp float;
precision highp int;

struct PackedCell {
    uint glyph_flags;
    uint style_id;
};
struct GpuStyle {
    uint fg_rgba;
    uint bg_rgba;
    uint flags;
    uint underline_rgba;
};
struct GpuGlyphMeta {
    uint xy;
    uint wh;
    uint bearing_xy;
    uint is_color;
};

layout(std430, binding = 0) readonly buffer CellGridBuf {
    PackedCell cells[];
};
layout(std430, binding = 1) readonly buffer StyleLutBuf {
    GpuStyle styles[];
};
layout(std430, binding = 2) readonly buffer GlyphMetaBuf {
    GpuGlyphMeta glyphs[];
};

in vec2 v_px;
uniform vec2 u_viewport;
uniform vec2 u_padding;
uniform vec2 u_cell_size;
uniform ivec3 u_grid_dims; // columns, rows, live glyph metadata count
uniform int u_style_count; // live style LUT count
uniform float u_ascent;
uniform float u_ul_pos;
uniform ivec4 u_cursor; // col, row, visible, shape(0=Block,1=UL,2=Bar)
uniform vec4 u_default_bg;
uniform vec4 u_cursor_color;
uniform vec4 u_selection_bg;
uniform int u_has_bg;
uniform vec4 u_bg_rect; // dx, dy, dw, dh
uniform float u_bg_brightness;
uniform float u_bg_opacity;
uniform highp sampler2D u_mono_atlas;
uniform highp sampler2D u_color_atlas;
uniform highp sampler2D u_bg_tex;
uniform vec2 u_mono_size;
uniform vec2 u_color_size;

out vec4 frag_color;

vec4 unpack_rgba(uint u) {
    return vec4(
        float(u & 255u),
        float((u >> 8u) & 255u),
        float((u >> 16u) & 255u),
        float((u >> 24u) & 255u)
    ) / 255.0;
}

vec3 sample_background(vec2 px) {
    vec3 base = u_default_bg.rgb;
    if (u_has_bg != 0) {
        vec2 buv = (px - u_bg_rect.xy) / u_bg_rect.zw;
        if (buv.x >= 0.0 && buv.y >= 0.0 && buv.x <= 1.0 && buv.y <= 1.0) {
            vec4 bc = texture(u_bg_tex, buv);
            float a = bc.a * u_bg_opacity;
            base = mix(base, bc.rgb * u_bg_brightness, a);
        }
    }
    return base;
}

void main() {
    vec2 gpx = v_px - u_padding;
    int col = int(floor(gpx.x / u_cell_size.x));
    int row = int(floor(gpx.y / u_cell_size.y));

    if (col < 0 || row < 0 || col >= u_grid_dims.x || row >= u_grid_dims.y) {
        frag_color = vec4(sample_background(v_px), 1.0);
        return;
    }

    int idx = row * u_grid_dims.x + col;
    PackedCell cell = cells[idx];
    vec2 local_px = gpx - vec2(float(col) * u_cell_size.x, float(row) * u_cell_size.y);

    bool is_spacer = (cell.glyph_flags & (1u << 25u)) != 0u;
    int eff_col = col;
    if (is_spacer && col > 0) {
        eff_col = col - 1;
        cell = cells[row * u_grid_dims.x + eff_col];
        local_px.x += u_cell_size.x;
    }

    GpuStyle st;
    if (cell.style_id < uint(u_style_count)) {
        st = styles[cell.style_id];
    } else if (u_style_count > 0) {
        st = styles[0];
    } else {
        st = GpuStyle(0u, 0u, 32u, 0u);
    }
    vec4 fg = unpack_rgba(st.fg_rgba);
    vec4 bg = unpack_rgba(st.bg_rgba);
    bool bg_is_default = (st.flags & 32u) != 0u;
    bool selected = (cell.glyph_flags & (1u << 26u)) != 0u;

    bool is_cursor = (u_cursor.z != 0) && (u_cursor.y == row) && u_cursor.x == eff_col;
    bool block_cur = is_cursor && (u_cursor.w == 0);

    vec3 out_rgb;
    if (block_cur) {
        out_rgb = u_cursor_color.rgb;
        fg = u_default_bg;
    } else if (selected) {
        out_rgb = u_selection_bg.rgb;
    } else if (bg_is_default) {
        out_rgb = sample_background(v_px);
    } else {
        out_rgb = bg.rgb;
    }

    uint gid = cell.glyph_flags & 0x00FFFFFFu;
    if (gid != 0u && gid < uint(u_grid_dims.z)) {
        GpuGlyphMeta gm = glyphs[gid];
        int ax = int(gm.xy & 0xFFFFu);
        int ay = int((gm.xy >> 16u) & 0xFFFFu);
        int gw = int(gm.wh & 0xFFFFu);
        int gh = int((gm.wh >> 16u) & 0xFFFFu);
        int bx = int(gm.bearing_xy & 0xFFFFu);
        if (bx >= 32768) bx -= 65536;
        int by = int((gm.bearing_xy >> 16u) & 0xFFFFu);
        if (by >= 32768) by -= 65536;

        ivec2 lp = ivec2(floor(local_px));
        ivec2 g_rel = lp - ivec2(bx, int(u_ascent) - by);
        if (g_rel.x >= 0 && g_rel.y >= 0 && g_rel.x < gw && g_rel.y < gh) {
            if (gm.is_color != 0u) {
                vec4 gc = texelFetch(u_color_atlas, ivec2(ax, ay) + g_rel, 0);
                out_rgb = round(mix(out_rgb, gc.rgb, gc.a) * 255.0) / 255.0;
            } else {
                float cov = texelFetch(u_mono_atlas, ivec2(ax, ay) + g_rel, 0).r;
                out_rgb = round(mix(out_rgb, fg.rgb, cov * fg.a) * 255.0) / 255.0;
            }
        }
    }

    // Decorations (exact integer pixel coordinates matching CPU/SHM reference!)
    int lpy = int(floor(local_px.y));
    int lpx = int(floor(local_px.x));
    int ch_i = int(u_cell_size.y);
    uint ul_style = st.flags & 7u;
    if (ul_style != 0u) {
        vec3 ul_rgb = (st.underline_rgba != 0u) ? unpack_rgba(st.underline_rgba).rgb : fg.rgb;
        int uy = min(int(u_ascent) + int(u_ul_pos), ch_i - 1);
        if (ul_style == 1u) {
            if (lpy == uy) out_rgb = ul_rgb;
        } else if (ul_style == 2u) {
            int uy2 = max(uy - 2, 0);
            if (lpy == uy || lpy == uy2) out_rgb = ul_rgb;
        } else if (ul_style == 3u) {
            int wave = uy + int(round(sin(float(lpx) * 1.1)));
            if (lpy == wave) out_rgb = ul_rgb;
        } else if (ul_style == 4u) {
            if (lpy == uy && (lpx & 1) == 0) out_rgb = ul_rgb;
        } else {
            if (lpy == uy && (lpx % 6) < 4) out_rgb = ul_rgb;
        }
    }
    if ((st.flags & 8u) != 0u) {
        int sy = ch_i / 2;
        if (lpy == sy) out_rgb = fg.rgb;
    }
    if ((st.flags & 16u) != 0u) {
        if (lpy == 0) out_rgb = fg.rgb;
    }

    if (is_cursor && !block_cur) {
        if (u_cursor.w == 1 && lpy >= ch_i - 2) {
            out_rgb = u_cursor_color.rgb;
        } else if (u_cursor.w == 2 && lpx < 2) {
            out_rgb = u_cursor_color.rgb;
        }
    }

    frag_color = vec4(out_rgb, 1.0);
}
"#;

struct PersistentRingSlot {
    buf: glow::NativeBuffer,
    mapped: *mut u8,
    cap_bytes: usize,
    fence: *mut c_void,
}

struct ExtProcs {
    swap_with_damage: Option<EglSwapBuffersWithDamageFn>,
    buffer_storage: Option<GlBufferStorageExtFn>,
    map_buffer_range: Option<GlMapBufferRangeFn>,
    fence_sync: Option<GlFenceSyncFn>,
    client_wait_sync: Option<GlClientWaitSyncFn>,
    delete_sync: Option<GlDeleteSyncFn>,
    gen_queries: Option<GlGenQueriesFn>,
    delete_queries: Option<GlDeleteQueriesFn>,
    begin_query: Option<GlBeginQueryFn>,
    end_query: Option<GlEndQueryFn>,
    get_query_uiv: Option<GlGetQueryObjectuivFn>,
    get_query_ui64v: Option<GlGetQueryObjectui64vExtFn>,
    has_buffer_age: bool,
}

unsafe fn load_proc(egl_inst: &egl::Instance<egl::Static>, name: &str) -> Option<*const c_void> {
    let f = egl_inst.get_proc_address(name)?;
    Some(f as *const c_void)
}

#[derive(Clone, Debug, Default)]
struct FrameRowDirty {
    full: bool,
    rows: Vec<bool>,
}

// Own each initialized EGL resource until construction succeeds. Declared
// after the native window so EGL surface teardown always runs first.
struct EglInit<'a> {
    egl: &'a egl::Instance<egl::Static>,
    display: egl::Display,
    context: Option<egl::Context>,
    surface: Option<egl::Surface>,
    gl: Option<glow::Context>,
    program: Option<glow::Program>,
    vao: Option<glow::VertexArray>,
    buffers: Vec<glow::Buffer>,
    textures: Vec<glow::Texture>,
}
impl Drop for EglInit<'_> {
    fn drop(&mut self) {
        if let Some(gl) = &self.gl {
            unsafe {
                for t in self.textures.drain(..) {
                    gl.delete_texture(t);
                }
                for b in self.buffers.drain(..) {
                    gl.delete_buffer(b);
                }
                if let Some(vao) = self.vao.take() {
                    gl.delete_vertex_array(vao);
                }
                if let Some(prog) = self.program.take() {
                    gl.delete_program(prog);
                }
            }
        }
        if let Some(surface) = self.surface {
            let _ = self.egl.make_current(self.display,None,None,None);
            let _ = self.egl.destroy_surface(self.display,surface);
        }
        if let Some(ctx) = self.context { let _ = self.egl.destroy_context(self.display,ctx); }
        let _ = self.egl.terminate(self.display);
    }
}

#[derive(Default,serde::Serialize)]
pub(crate) struct DrawTimers {
    pub samples_ns: Vec<(u64,u64)>,
    pub disjoint: u64,
    pub skipped: u64,
    pub pending: usize,
}

pub struct GlesDirectRenderer {
    pub(super) auto_fallback: bool,
    pub(super) failed_swap_size: Option<(u32, u32)>,
    #[cfg(test)]
    pub(super) inject_swap_error: bool,
    egl_inst: egl::Instance<egl::Static>,
    display: egl::Display,
    surface: egl::Surface,
    context: egl::Context,
    wl_egl: WlEglSurface,
    _connection: wayland_client::Connection,
    gl: glow::Context,
    ext: ExtProcs,

    width: u32,
    height: u32,
    program: glow::Program,
    vao: glow::VertexArray,

    // Primary / ring / persistent cell SSBOs
    cell_ssbos: [glow::Buffer; 3],
    cell_ssbo_cap: [usize; 3],
    cell_ring_idx: usize,
    persistent_slots: Vec<PersistentRingSlot>,
    persistent_idx: usize,

    style_ssbo: glow::Buffer,
    style_ssbo_cap: usize,
    glyph_meta_ssbo: glow::Buffer,
    glyph_meta_cap: usize,

    mono_tex: glow::Texture,
    color_tex: glow::Texture,
    bg_tex: glow::Texture,
    mono_alloc: (u32, u32),
    color_alloc: (u32, u32),
    bg_img_size: (u32, u32),
    has_bg: bool,

    // Uniform locations cached once at init (0 string lookups per frame!)
    u_viewport: Option<glow::UniformLocation>,
    u_padding: Option<glow::UniformLocation>,
    u_cell_size: Option<glow::UniformLocation>,
    u_grid_dims: Option<glow::UniformLocation>,
    u_style_count: Option<glow::UniformLocation>,
    u_ascent: Option<glow::UniformLocation>,
    u_ul_pos: Option<glow::UniformLocation>,
    u_cursor: Option<glow::UniformLocation>,
    u_default_bg: Option<glow::UniformLocation>,
    u_cursor_color: Option<glow::UniformLocation>,
    u_selection_bg: Option<glow::UniformLocation>,
    u_has_bg: Option<glow::UniformLocation>,
    u_bg_rect: Option<glow::UniformLocation>,
    u_bg_brightness: Option<glow::UniformLocation>,
    u_bg_opacity: Option<glow::UniformLocation>,
    u_mono_size: Option<glow::UniformLocation>,
    u_color_size: Option<glow::UniformLocation>,

    // CPU-side packed mirrors
    packed_cells: Vec<PackedGpuCell>,
    packed_cols: usize,
    packed_rows: usize,
    style_lut: Vec<GpuStyle>,
    last_reverse_video: bool,
    pub(crate) capture: Option<Vec<u8>>,
    style_epoch: u64,
    last_atlas_gen: u64,
    last_selection: Option<Selection>,
    last_cursor: Option<CursorSnapshot>,

    // Scissor dirty-region tracking across buffer_age frames
    dirty_row_scratch: Vec<bool>,
    row_history: [FrameRowDirty; 4],
    history_head: usize,
    last_pad_x: u32,
    last_pad_y: u32,
    last_cell_w: i32,
    last_cell_h: i32,
    last_bg_rect: [f32; 4],
    last_bg_brightness: f32,
    last_bg_opacity: f32,

    // Non-stalling 4-query ring for GL_EXT_disjoint_timer_query (never stalls, never deadlocks)
    timer_queries: [u32; 4],
    timer_in_flight: [bool; 4],
    timer_write_idx: usize,
    timer_ids: [u64;4],
    frame_id: u64,
    pub(crate) timers: DrawTimers,
    pub(crate) trace_timers: bool,

    // Tuning knobs
    upload_strategy: GpuUploadStrategy,
    scissor_dirty: bool,
    gpu_timer_queries: bool,
}

impl GlesDirectRenderer {
    pub fn new(
        win: &WaylandWindow,
        width: u32,
        height: u32,
        tuning: &RenderTuningConfig,
    ) -> Result<Self, String> {
        let egl_inst = egl::Instance::new(egl::Static);
        let display = unsafe { egl_inst.get_display(win.raw_display_ptr()) }
            .ok_or("eglGetDisplay failed")?;
        egl_inst
            .initialize(display)
            .map_err(|e| format!("eglInitialize: {e}"))?;
        let wl_egl;
        let mut init = EglInit {
            egl: &egl_inst,
            display,
            context: None,
            surface: None,
            gl: None,
            program: None,
            vao: None,
            buffers: Vec::new(),
            textures: Vec::new(),
        };
        egl_inst
            .bind_api(egl::OPENGL_ES_API)
            .map_err(|e| format!("eglBindAPI: {e}"))?;

        let exts_str = egl_inst
            .query_string(Some(display), egl::EXTENSIONS)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_default();
        let has_buffer_age = exts_str.contains("EGL_EXT_buffer_age");
        let has_no_error = exts_str.contains("EGL_KHR_create_context_no_error");

        let cfg_attribs = [
            egl::SURFACE_TYPE,
            egl::WINDOW_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::RED_SIZE,
            8,
            egl::GREEN_SIZE,
            8,
            egl::BLUE_SIZE,
            8,
            egl::ALPHA_SIZE,
            8,
            egl::NONE,
        ];
        let config = egl_inst
            .choose_first_config(display, &cfg_attribs)
            .map_err(|e| format!("eglChooseConfig: {e}"))?
            .ok_or("no EGL ES3 config")?;

        let ctx_attribs_31_noerr = [
            egl::CONTEXT_MAJOR_VERSION,
            3,
            egl::CONTEXT_MINOR_VERSION,
            1,
            0x31B3, // EGL_CONTEXT_OPENGL_NO_ERROR_KHR
            1,
            egl::NONE,
        ];
        let ctx_attribs_31 = [
            egl::CONTEXT_MAJOR_VERSION,
            3,
            egl::CONTEXT_MINOR_VERSION,
            1,
            egl::NONE,
        ];
        let context = if has_no_error {
            egl_inst
                .create_context(display, config, None, &ctx_attribs_31_noerr)
                .or_else(|_| egl_inst.create_context(display, config, None, &ctx_attribs_31))
        } else {
            egl_inst.create_context(display, config, None, &ctx_attribs_31)
        }
        .map_err(|e| format!("eglCreateContext ES 3.1: {e}"))?;

        init.context = Some(context);
        wl_egl = WlEglSurface::new(win.surface().id(), width as i32, height as i32)
            .map_err(|e| format!("WlEglSurface::new: {e}"))?;
        let surface = unsafe {
            egl_inst
                .create_window_surface(display, config, wl_egl.ptr() as egl::NativeWindowType, None)
                .map_err(|e| format!("eglCreateWindowSurface: {e}"))?
        };
        init.surface = Some(surface);
        egl_inst
            .make_current(display, Some(surface), Some(surface), Some(context))
            .map_err(|e| format!("eglMakeCurrent: {e}"))?;
        // Non-blocking swap: Wayland presentation / scheduling owns pacing!
        let _ = egl_inst.swap_interval(display, 0);

        let gl = unsafe {
            glow::Context::from_loader_function(|s| {
                egl_inst
                    .get_proc_address(s)
                    .map_or(ptr::null(), |f| f as *const _)
            })
        };

        let ext = unsafe {
            let has = |name| exts_str.split_whitespace().any(|e| e == name);
            let swap_with_damage = (if has("EGL_KHR_swap_buffers_with_damage") {
                load_proc(&egl_inst,"eglSwapBuffersWithDamageKHR")
            } else if has("EGL_EXT_swap_buffers_with_damage") {
                load_proc(&egl_inst,"eglSwapBuffersWithDamageEXT")
            } else { None })
                .map(|p| std::mem::transmute::<*const c_void, EglSwapBuffersWithDamageFn>(p));
            let buffer_storage = load_proc(&egl_inst, "glBufferStorageEXT")
                .map(|p| std::mem::transmute::<*const c_void, GlBufferStorageExtFn>(p));
            let map_buffer_range = load_proc(&egl_inst, "glMapBufferRange")
                .map(|p| std::mem::transmute::<*const c_void, GlMapBufferRangeFn>(p));
            let fence_sync = load_proc(&egl_inst, "glFenceSync")
                .map(|p| std::mem::transmute::<*const c_void, GlFenceSyncFn>(p));
            let client_wait_sync = load_proc(&egl_inst, "glClientWaitSync")
                .map(|p| std::mem::transmute::<*const c_void, GlClientWaitSyncFn>(p));
            let delete_sync = load_proc(&egl_inst, "glDeleteSync")
                .map(|p| std::mem::transmute::<*const c_void, GlDeleteSyncFn>(p));
            let gen_queries = load_proc(&egl_inst, "glGenQueriesEXT")
                .or_else(|| load_proc(&egl_inst, "glGenQueries"))
                .map(|p| std::mem::transmute::<*const c_void, GlGenQueriesFn>(p));
            let delete_queries = load_proc(&egl_inst, "glDeleteQueriesEXT")
                .or_else(|| load_proc(&egl_inst, "glDeleteQueries"))
                .map(|p| std::mem::transmute::<*const c_void, GlDeleteQueriesFn>(p));
            let begin_query = load_proc(&egl_inst, "glBeginQueryEXT")
                .or_else(|| load_proc(&egl_inst, "glBeginQuery"))
                .map(|p| std::mem::transmute::<*const c_void, GlBeginQueryFn>(p));
            let end_query = load_proc(&egl_inst, "glEndQueryEXT")
                .or_else(|| load_proc(&egl_inst, "glEndQuery"))
                .map(|p| std::mem::transmute::<*const c_void, GlEndQueryFn>(p));
            let get_query_uiv = load_proc(&egl_inst, "glGetQueryObjectuivEXT")
                .or_else(|| load_proc(&egl_inst, "glGetQueryObjectuiv"))
                .map(|p| std::mem::transmute::<*const c_void, GlGetQueryObjectuivFn>(p));
            let get_query_ui64v = load_proc(&egl_inst, "glGetQueryObjectui64vEXT")
                .map(|p| std::mem::transmute::<*const c_void, GlGetQueryObjectui64vExtFn>(p));
            ExtProcs {
                swap_with_damage,
                buffer_storage,
                map_buffer_range,
                fence_sync,
                client_wait_sync,
                delete_sync,
                gen_queries,
                delete_queries,
                begin_query,
                end_query,
                get_query_uiv,
                get_query_ui64v,
                has_buffer_age,
            }
        };

        let program = compile_program(&gl, DIRECT_VS, DIRECT_FS)?;
        init.gl = Some(gl);
        init.program = Some(program);
        let gl_ref = init.gl.as_ref().unwrap();
        let vao = unsafe { gl_ref.create_vertex_array()? };
        init.vao = Some(vao);
        let c0 = unsafe { gl_ref.create_buffer()? };
        init.buffers.push(c0);
        let c1 = unsafe { gl_ref.create_buffer()? };
        init.buffers.push(c1);
        let c2 = unsafe { gl_ref.create_buffer()? };
        init.buffers.push(c2);
        let cell_ssbos = [c0, c1, c2];
        let style_ssbo = unsafe { gl_ref.create_buffer()? };
        init.buffers.push(style_ssbo);
        let glyph_meta_ssbo = unsafe { gl_ref.create_buffer()? };
        init.buffers.push(glyph_meta_ssbo);
        let mono_tex = unsafe { create_tex(gl_ref, false)? };
        init.textures.push(mono_tex);
        let color_tex = unsafe { create_tex(gl_ref, true)? };
        init.textures.push(color_tex);
        let bg_tex = unsafe { create_tex(gl_ref, true)? };
        init.textures.push(bg_tex);
        let gl = init.gl.take().unwrap();
        init.program = None;
        init.vao = None;
        init.buffers.clear();
        init.textures.clear();

        let mut timer_queries = [0u32; 4];
        let gpu_timer_queries = tuning.gpu_timer_queries
            && gl.supported_extensions().contains("GL_EXT_disjoint_timer_query")
            && ext.begin_query.is_some() && ext.end_query.is_some()
            && ext.get_query_uiv.is_some() && ext.get_query_ui64v.is_some()
            && ext.gen_queries.is_some() && ext.delete_queries.is_some();
        if gpu_timer_queries {
            if let Some(gen_q) = ext.gen_queries {
                unsafe { gen_q(4, timer_queries.as_mut_ptr()) };
            }
        }

        let (
            u_viewport,
            u_padding,
            u_cell_size,
            u_grid_dims,
            u_style_count,
            u_ascent,
            u_ul_pos,
            u_cursor,
            u_default_bg,
            u_cursor_color,
            u_selection_bg,
            u_has_bg,
            u_bg_rect,
            u_bg_brightness,
            u_bg_opacity,
            u_mono_size,
            u_color_size,
        ) = unsafe {
            gl.use_program(Some(program));
            if let Some(loc) = gl.get_uniform_location(program, "u_mono_atlas") {
                gl.uniform_1_i32(Some(&loc), 0);
            }
            if let Some(loc) = gl.get_uniform_location(program, "u_color_atlas") {
                gl.uniform_1_i32(Some(&loc), 1);
            }
            if let Some(loc) = gl.get_uniform_location(program, "u_bg_tex") {
                gl.uniform_1_i32(Some(&loc), 2);
            }
            (
                gl.get_uniform_location(program, "u_viewport"),
                gl.get_uniform_location(program, "u_padding"),
                gl.get_uniform_location(program, "u_cell_size"),
                gl.get_uniform_location(program, "u_grid_dims"),
                gl.get_uniform_location(program, "u_style_count"),
                gl.get_uniform_location(program, "u_ascent"),
                gl.get_uniform_location(program, "u_ul_pos"),
                gl.get_uniform_location(program, "u_cursor"),
                gl.get_uniform_location(program, "u_default_bg"),
                gl.get_uniform_location(program, "u_cursor_color"),
                gl.get_uniform_location(program, "u_selection_bg"),
                gl.get_uniform_location(program, "u_has_bg"),
                gl.get_uniform_location(program, "u_bg_rect"),
                gl.get_uniform_location(program, "u_bg_brightness"),
                gl.get_uniform_location(program, "u_bg_opacity"),
                gl.get_uniform_location(program, "u_mono_size"),
                gl.get_uniform_location(program, "u_color_size"),
            )
        };

        std::mem::forget(init);
        Ok(Self {
            auto_fallback: false,
            failed_swap_size: None,
            #[cfg(test)]
            inject_swap_error: false,
            egl_inst,
            display,
            surface,
            context,
            wl_egl,
            _connection: win.conn.clone(),
            gl,
            ext,
            width,
            height,
            program,
            vao,
            cell_ssbos,
            cell_ssbo_cap: [0; 3],
            cell_ring_idx: 0,
            persistent_slots: Vec::new(),
            persistent_idx: 0,
            style_ssbo,
            style_ssbo_cap: 0,
            glyph_meta_ssbo,
            glyph_meta_cap: 0,
            mono_tex,
            color_tex,
            bg_tex,
            mono_alloc: (0, 0),
            color_alloc: (0, 0),
            bg_img_size: (0, 0),
            has_bg: false,
            u_viewport,
            u_padding,
            u_cell_size,
            u_grid_dims,
            u_style_count,
            u_ascent,
            u_ul_pos,
            u_cursor,
            u_default_bg,
            u_cursor_color,
            u_selection_bg,
            u_has_bg,
            u_bg_rect,
            u_bg_brightness,
            u_bg_opacity,
            u_mono_size,
            u_color_size,
            packed_cells: Vec::new(),
            packed_cols: 0,
            packed_rows: 0,
            style_lut: Vec::with_capacity(64),
            last_reverse_video: false,
            capture: None,
            style_epoch: 0,
            last_atlas_gen: 0,
            last_selection: None,
            last_cursor: None,
            dirty_row_scratch: Vec::with_capacity(128),
            row_history: std::array::from_fn(|_| FrameRowDirty::default()),
            history_head: 0,
            last_pad_x: 0,
            last_pad_y: 0,
            last_cell_w: 0,
            last_cell_h: 0,
            last_bg_rect: [0.0; 4],
            last_bg_brightness: 1.0,
            last_bg_opacity: 1.0,
            timer_queries,
            timer_in_flight: [false; 4],
            timer_write_idx: 0,
            timer_ids: [0;4],
            frame_id: 0,
            timers: DrawTimers::default(),
            trace_timers: false,
            upload_strategy: tuning.gpu_upload,
            scissor_dirty: tuning.scissor_dirty,
            gpu_timer_queries,
        })
    }

    pub fn has_bg_texture(&self) -> bool {
        self.has_bg
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.width = width.max(1);
        self.height = height.max(1);
        self.wl_egl.resize(self.width as i32, self.height as i32, 0, 0);
        for h in &mut self.row_history {
            h.full = true;
            h.rows.clear();
        }
        Ok(())
    }

    fn sync_atlas(&mut self, atlas: &mut GlyphAtlas) -> u64 {
        let mut uploaded = 0u64;
        unsafe {
            if atlas.full_reupload_mono || self.mono_alloc != (atlas.mono_w, atlas.mono_h) {
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.mono_tex));
                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::R8 as i32,
                    atlas.mono_w as i32,
                    atlas.mono_h as i32,
                    0,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&atlas.mono_pixels)),
                );
                self.mono_alloc = (atlas.mono_w, atlas.mono_h);
                atlas.full_reupload_mono = false;
                uploaded += atlas.mono_pixels.len() as u64;
            }
            if atlas.full_reupload_color || self.color_alloc != (atlas.color_w, atlas.color_h) {
                self.gl.active_texture(glow::TEXTURE1);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.color_tex));
                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    atlas.color_w as i32,
                    atlas.color_h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&atlas.color_pixels)),
                );
                self.color_alloc = (atlas.color_w, atlas.color_h);
                atlas.full_reupload_color = false;
                uploaded += atlas.color_pixels.len() as u64;
            }
            let rects = atlas.take_dirty_uploads();
            for r in rects {
                if r.is_color {
                    self.gl.active_texture(glow::TEXTURE1);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(self.color_tex));
                    self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                    self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, atlas.color_w as i32);
                    let off = ((r.y * atlas.color_w + r.x) * 4) as usize;
                    self.gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        r.x as i32,
                        r.y as i32,
                        r.w as i32,
                        r.h as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&atlas.color_pixels[off..])),
                    );
                    self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                    uploaded += (r.w * r.h * 4) as u64;
                } else {
                    self.gl.active_texture(glow::TEXTURE0);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(self.mono_tex));
                    self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                    self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, atlas.mono_w as i32);
                    let off = (r.y * atlas.mono_w + r.x) as usize;
                    self.gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        r.x as i32,
                        r.y as i32,
                        r.w as i32,
                        r.h as i32,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&atlas.mono_pixels[off..])),
                    );
                    self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                    uploaded += (r.w * r.h) as u64;
                }
            }
            // Upload any newly appended GpuGlyphMeta entries directly from GlyphAtlas!
            let total_metas = atlas.gpu_metas.len();
            if atlas.meta_dirty_from < total_metas {
                self.gl.bind_buffer(GL_SHADER_STORAGE_BUFFER, Some(self.glyph_meta_ssbo));
                let raw: &[u8] = bytemuck::cast_slice(&atlas.gpu_metas);
                if raw.len() > self.glyph_meta_cap || atlas.meta_dirty_from == 0 {
                    let cap = (raw.len() * 2).max(8192);
                    self.gl.buffer_data_size(GL_SHADER_STORAGE_BUFFER, cap as i32, GL_DYNAMIC_DRAW);
                    self.gl.buffer_sub_data_u8_slice(GL_SHADER_STORAGE_BUFFER, 0, raw);
                    self.glyph_meta_cap = cap;
                    uploaded += raw.len() as u64;
                } else {
                    let start_byte = atlas.meta_dirty_from * std::mem::size_of::<crate::atlas::GpuGlyphMeta>();
                    self.gl.buffer_sub_data_u8_slice(
                        GL_SHADER_STORAGE_BUFFER,
                        start_byte as i32,
                        &raw[start_byte..],
                    );
                    uploaded += (raw.len() - start_byte) as u64;
                }
                atlas.meta_dirty_from = total_metas;
            }
        }
        uploaded
    }

    fn sync_styles(&mut self, snap: &RenderSnapshot, palette: &crate::color::Palette) -> u64 {
        let count = snap.styles.len();
        let rev = snap.reverse_video;
        let remapped = self.style_epoch != snap.styles.id_epoch();
        if !remapped && count == self.style_lut.len() && rev == self.last_reverse_video {
            return 0;
        }
        self.style_epoch = snap.styles.id_epoch();
        let full_rebuild = remapped || rev != self.last_reverse_video || count < self.style_lut.len();
        let start = if full_rebuild {
            self.style_lut.clear();
            0
        } else {
            self.style_lut.len()
        };
        self.last_reverse_video = rev;

        // Supports >65,535 styles dynamically without truncation!
        self.style_lut.reserve(count - start);
        for id in start..count {
            let st = snap.styles.get(id as u32);
            let (fg, bg, bg_is_def) = palette.resolve_cell_colors(st, rev);
            let ul: u32 = match st.flags.underline_style() {
                UnderlineStyle::None => 0,
                UnderlineStyle::Single => 1,
                UnderlineStyle::Double => 2,
                UnderlineStyle::Curly => 3,
                UnderlineStyle::Dotted => 4,
                UnderlineStyle::Dashed => 5,
            };
            let mut flags = ul;
            if st.flags.contains(StyleFlags::STRIKETHROUGH) {
                flags |= 8;
            }
            if st.flags.contains(StyleFlags::OVERLINE) {
                flags |= 16;
            }
            if st.flags.contains(StyleFlags::HIDDEN) { flags = 0; }
            if bg_is_def {
                flags |= 32;
            }
            let underline_rgba = if st.underline_color.is_default() || st.flags.contains(StyleFlags::HIDDEN) {
                0
            } else {
                pack_rgba_u32(palette.resolve_color(st.underline_color, fg))
            };
            self.style_lut.push(GpuStyle {
                fg_rgba: pack_rgba_u32(fg),
                bg_rgba: pack_rgba_u32(bg),
                flags,
                underline_rgba,
            });
        }

        let raw: &[u8] = bytemuck::cast_slice(&self.style_lut);
        let mut uploaded = 0u64;
        unsafe {
            self.gl.bind_buffer(GL_SHADER_STORAGE_BUFFER, Some(self.style_ssbo));
            if raw.len() > self.style_ssbo_cap || full_rebuild {
                let cap = (raw.len() * 2).max(4096);
                self.gl.buffer_data_size(GL_SHADER_STORAGE_BUFFER, cap as i32, GL_DYNAMIC_DRAW);
                self.gl.buffer_sub_data_u8_slice(GL_SHADER_STORAGE_BUFFER, 0, raw);
                self.style_ssbo_cap = cap;
                uploaded += raw.len() as u64;
            } else {
                let off = start * std::mem::size_of::<GpuStyle>();
                self.gl.buffer_sub_data_u8_slice(GL_SHADER_STORAGE_BUFFER, off as i32, &raw[off..]);
                uploaded += (raw.len() - off) as u64;
            }
        }
        uploaded
    }

    fn ensure_persistent_ring(&mut self, needed_bytes: usize) -> bool {
        if !self.gl.supported_extensions().contains("GL_EXT_buffer_storage")
            || self.ext.fence_sync.is_none() || self.ext.client_wait_sync.is_none()
            || self.ext.delete_sync.is_none() { return false; }
        let (Some(buf_storage), Some(map_range)) = (self.ext.buffer_storage, self.ext.map_buffer_range) else {
            return false;
        };
        if !self.persistent_slots.is_empty() && self.persistent_slots[0].cap_bytes >= needed_bytes {
            return true;
        }
        // Tear down old persistent ring if growing
        self.destroy_persistent_ring();
        let cap = (needed_bytes * 2).max(65536);
        let flags = GL_MAP_WRITE_BIT | GL_MAP_PERSISTENT_BIT_EXT | GL_MAP_COHERENT_BIT_EXT;
        for _ in 0..3 {
            let Ok(buf) = (unsafe { self.gl.create_buffer() }) else {
                self.destroy_persistent_ring();
                return false;
            };
            unsafe {
                self.gl.bind_buffer(GL_SHADER_STORAGE_BUFFER, Some(buf));
                buf_storage(GL_SHADER_STORAGE_BUFFER, cap as isize, ptr::null(), flags);
                let ptr = map_range(GL_SHADER_STORAGE_BUFFER, 0, cap as isize, flags);
                if ptr.is_null() {
                    self.gl.delete_buffer(buf);
                    self.destroy_persistent_ring();
                    return false;
                }
                self.persistent_slots.push(PersistentRingSlot {
                    buf,
                    mapped: ptr as *mut u8,
                    cap_bytes: cap,
                    fence: ptr::null_mut(),
                });
            }
        }
        true
    }

    fn destroy_persistent_ring(&mut self) {
        unsafe {
            for slot in self.persistent_slots.drain(..) {
                if !slot.fence.is_null() {
                    if let Some(del_sync) = self.ext.delete_sync {
                        del_sync(slot.fence);
                    }
                }
                self.gl.delete_buffer(slot.buf);
            }
        }
    }

    fn upload_cells(
        &mut self,
        full_upload: bool,
        cols: usize,
        rows: usize,
    ) -> (glow::Buffer, u64) {
        let total_bytes = self.packed_cells.len() * std::mem::size_of::<PackedGpuCell>();
        let dirty_count = self.dirty_row_scratch.iter().filter(|&&d| d).count();

        let effective_strat = match self.upload_strategy {
            GpuUploadStrategy::Adaptive => {
                if full_upload || dirty_count * 2 >= rows {
                    GpuUploadStrategy::FullSubData
                } else {
                    GpuUploadStrategy::PartialSubData
                }
            }
            other => other,
        };

        // Persistent mapped ring buffer (GL_EXT_buffer_storage)
        if effective_strat == GpuUploadStrategy::Persistent && self.ensure_persistent_ring(total_bytes) {
            let raw: &[u8] = bytemuck::cast_slice(&self.packed_cells);
            let idx = self.persistent_idx;
            self.persistent_idx = (self.persistent_idx + 1) % self.persistent_slots.len();
            let slot = &mut self.persistent_slots[idx];
            unsafe {
                if !slot.fence.is_null() {
                    if let Some(wait) = self.ext.client_wait_sync {
                        let result = wait(slot.fence, GL_SYNC_FLUSH_COMMANDS_BIT, 5_000_000);
                        if !matches!(result, glow::ALREADY_SIGNALED | glow::CONDITION_SATISFIED) {
                            // Delete the busy GL objects (driver defers reclamation).
                            // Never touch the mapped memory after a failed wait.
                            self.destroy_persistent_ring();
                            self.upload_strategy = GpuUploadStrategy::FullSubData;
                            return self.upload_cells(true,cols,rows);
                        }
                    }
                    if let Some(del) = self.ext.delete_sync {
                        del(slot.fence);
                    }
                    slot.fence = ptr::null_mut();
                }
                ptr::copy_nonoverlapping(raw.as_ptr(), slot.mapped, total_bytes);
            }
            return (slot.buf, total_bytes as u64);
        }

        let raw: &[u8] = bytemuck::cast_slice(&self.packed_cells);

        // Rotating 3-SSBO ring buffer
        if effective_strat == GpuUploadStrategy::Ring {
            let idx = self.cell_ring_idx;
            self.cell_ring_idx = (self.cell_ring_idx + 1) % 3;
            let buf = self.cell_ssbos[idx];
            unsafe {
                self.gl.bind_buffer(GL_SHADER_STORAGE_BUFFER, Some(buf));
                if total_bytes > self.cell_ssbo_cap[idx] {
                    let cap = (total_bytes * 2).max(65536);
                    self.gl.buffer_data_size(GL_SHADER_STORAGE_BUFFER, cap as i32, GL_DYNAMIC_DRAW);
                    self.cell_ssbo_cap[idx] = cap;
                }
                self.gl.buffer_sub_data_u8_slice(GL_SHADER_STORAGE_BUFFER, 0, raw);
            }
            return (buf, total_bytes as u64);
        }

        // Single SSBO (Orphan / FullSubData / PartialSubData)
        let buf = self.cell_ssbos[0];
        let mut uploaded = 0u64;
        unsafe {
            self.gl.bind_buffer(GL_SHADER_STORAGE_BUFFER, Some(buf));
            if effective_strat == GpuUploadStrategy::Orphan {
                let cap = total_bytes.max(self.cell_ssbo_cap[0]).max(65536);
                self.gl.buffer_data_size(GL_SHADER_STORAGE_BUFFER, cap as i32, GL_DYNAMIC_DRAW);
                self.gl.buffer_sub_data_u8_slice(GL_SHADER_STORAGE_BUFFER, 0, raw);
                self.cell_ssbo_cap[0] = cap;
                uploaded = total_bytes as u64;
            } else if total_bytes > self.cell_ssbo_cap[0]
                || full_upload
                || effective_strat == GpuUploadStrategy::FullSubData
            {
                if total_bytes > self.cell_ssbo_cap[0] {
                    let cap = (total_bytes * 2).max(65536);
                    self.gl.buffer_data_size(GL_SHADER_STORAGE_BUFFER, cap as i32, GL_DYNAMIC_DRAW);
                    self.cell_ssbo_cap[0] = cap;
                }
                self.gl.buffer_sub_data_u8_slice(GL_SHADER_STORAGE_BUFFER, 0, raw);
                uploaded = total_bytes as u64;
            } else {
                // Coalesce contiguous dirty rows into single glBufferSubData calls!
                let row_bytes = cols * std::mem::size_of::<PackedGpuCell>();
                let mut r = 0;
                while r < rows {
                    if !self.dirty_row_scratch[r] {
                        r += 1;
                        continue;
                    }
                    let start_r = r;
                    while r < rows && self.dirty_row_scratch[r] {
                        r += 1;
                    }
                    let off = start_r * row_bytes;
                    let len = (r - start_r) * row_bytes;
                    self.gl.buffer_sub_data_u8_slice(
                        GL_SHADER_STORAGE_BUFFER,
                        off as i32,
                        &raw[off..off + len],
                    );
                    uploaded += len as u64;
                }
            }
        }
        (buf, uploaded)
    }

    fn harvest_timers(&mut self) {
        if !self.gpu_timer_queries { return; }
        let get = self.ext.get_query_uiv.unwrap();
        let value = self.ext.get_query_ui64v.unwrap();
        unsafe {
            let invalid = self.gl.get_parameter_i32(0x8FBB) != 0; // GPU_DISJOINT_EXT
            for slot in 0..4 {
                if !self.timer_in_flight[slot] { continue; }
                if invalid {
                    self.timers.disjoint += 1;
                } else {
                    let mut available = 0;
                    get(self.timer_queries[slot], GL_QUERY_RESULT_AVAILABLE_EXT, &mut available);
                    if available == 0 { continue; }
                    let mut ns = 0;
                    value(self.timer_queries[slot], GL_QUERY_RESULT_EXT, &mut ns);
                    if self.trace_timers { self.timers.samples_ns.push((self.timer_ids[slot],ns)); }
                }
                self.timer_in_flight[slot] = false;
            }
        }
        self.timers.pending = self.timer_in_flight.iter().filter(|v| **v).count();
    }

    pub(crate) fn finish_timers(&mut self) -> DrawTimers {
        if self.gpu_timer_queries {
            let deadline = now_ns() + 50_000_000;
            loop {
                self.harvest_timers();
                if self.timers.pending == 0 || now_ns() >= deadline { break; }
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
        }
        std::mem::take(&mut self.timers)
    }

    pub fn render_frame(&mut self, mut p: RenderFrameParams<'_>) -> Result<FrameRenderStats, String> {
        self.draw(&mut p)
    }

    pub(super) fn draw(&mut self, p: &mut RenderFrameParams<'_>) -> Result<FrameRenderStats, String> {
        self.failed_swap_size = None;
        let t0 = now_ns();
        let mut stats = FrameRenderStats::default();
        let cols = p.snap.cols;
        let rows = p.snap.rows;
        let total_cells = cols * rows;

        // 1. Check async background arrival & free CPU RGBA immediately upon GPU upload!
        let mut bg_just_uploaded = false;
        if let Some(bg) = p.bg.as_deref_mut() {
            if let Some(dec) = bg.take_ready_for_gpu() {
                unsafe {
                    self.gl.active_texture(glow::TEXTURE2);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(self.bg_tex));
                    self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA8 as i32,
                        dec.width as i32,
                        dec.height as i32,
                        0,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&dec.rgba)),
                    );
                }
                stats.upload_bytes += dec.rgba.len() as u64;
                self.bg_img_size = (dec.width, dec.height);
                self.has_bg = true;
                bg_just_uploaded = true;
                stats.bg_uploaded_this_frame = true;
                // `dec` drops here -> frees CPU RGBA copy immediately!
            }
        }

        // 2. Determine full vs partial cell repack (including atlas eviction generation & selection change!)
        let size_changed = cols != self.packed_cols || rows != self.packed_rows;
        let sel_changed = p.selection != self.last_selection;
        let atlas_gen_before = p.atlas.generation;
        let mut full_repack = p.force_full
            || self.style_epoch != p.snap.styles.id_epoch()
            || self.last_reverse_video != p.snap.reverse_video
            || size_changed
            || bg_just_uploaded
            || sel_changed
            || p.snap.damage.full_dirty
            || p.snap.damage.scroll_delta != 0
            || self.last_atlas_gen != atlas_gen_before
            || p.pad_x != self.last_pad_x
            || p.pad_y != self.last_pad_y
            || p.font.metrics.cell_w != self.last_cell_w
            || p.font.metrics.cell_h != self.last_cell_h;

        if size_changed {
            self.packed_cells.resize(total_cells, PackedGpuCell::default());
            self.packed_cols = cols;
            self.packed_rows = rows;
        }

        self.dirty_row_scratch.clear();
        self.dirty_row_scratch.resize(rows, full_repack);
        if !full_repack {
            for rd in &p.snap.damage.dirty_rows {
                let r = rd.row as usize;
                if r < rows {
                    self.dirty_row_scratch[r] = true;
                }
            }
            // Cursor movement without cell damage: mark old and new cursor rows dirty for scissor/damage!
            if let Some(prev_c) = self.last_cursor {
                if prev_c != p.snap.cursor {
                    if prev_c.row < rows {
                        self.dirty_row_scratch[prev_c.row] = true;
                    }
                    if p.snap.cursor.row < rows {
                        self.dirty_row_scratch[p.snap.cursor.row] = true;
                    }
                }
            }
        }

        // Pack dirty cells (never submit IDs from a previous atlas generation)
        let mut pass = 0;
        loop {
            let gen_start = p.atlas.generation;
            let mut repacked = 0u64;
            for r in 0..rows {
                if !full_repack && !self.dirty_row_scratch[r] {
                    continue;
                }
                let row_cells = &p.snap.cells[r * cols..(r + 1) * cols];
                let dst_row = &mut self.packed_cells[r * cols..(r + 1) * cols];
                for c in 0..cols {
                    let cell = row_cells[c];
                    let is_spacer = cell.is_wide_spacer();
                    let is_wide = cell.is_wide();
                    let mut gflags: u32 = if is_spacer {
                        1u32 << 25
                    } else {
                        let span = if is_wide { 2 } else { 1 };
                        let st = p.snap.styles.get(cell.style_id);
                        let sm = (if st.flags.contains(StyleFlags::BOLD) { 1 } else { 0 })
                            | (if st.flags.contains(StyleFlags::ITALIC) { 2 } else { 0 });
                        let meta_id = if st.flags.contains(StyleFlags::HIDDEN) { 0 } else if let Some(gs) = p.snap.grapheme(cell) {
                            p.atlas.get_or_insert_grapheme(p.font, gs, sm, span).meta_id
                        } else if let Some(ch) = cell.inline_char() {
                            if ch == ' ' {
                                0
                            } else {
                                p.atlas.get_or_insert_char(p.font, ch, sm, span).meta_id
                            }
                        } else {
                            0
                        };
                        (meta_id & 0x00FF_FFFF) | if is_wide { 1u32 << 24 } else { 0 }
                    };
                    if let Some(sel) = p.selection {
                        if sel.contains(r, c) || (is_wide && sel.contains(r, c+1)) {
                            gflags |= 1u32 << 26;
                        }
                    }
                    dst_row[c] = PackedGpuCell {
                        glyph_flags: gflags,
                        style_id: cell.style_id,
                    };
                    repacked += 1;
                }
            }
            stats.cells_repacked += repacked;
            if p.atlas.generation != gen_start {
                // Retry from an empty atlas. If the working set itself is too
                // large, grow only the exhausted plane and retry atomically.
                if pass != 0 {
                    let limit = unsafe { self.gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) };
                    p.atlas.grow_exhausted(limit.max(0) as u32)?;
                }
                p.atlas.clear();
                // Atlas evicted mid-frame! All previous meta_ids are invalid -> rebuild full grid cleanly.
                full_repack = true;
                self.dirty_row_scratch.fill(true);
                pass += 1;
                continue;
            }
            break;
        }
        if self.last_atlas_gen != p.atlas.generation {
            // A previously uploaded atlas may be re-bound after a different
            // instance was used. Its own dirty flags alone cannot detect that.
            p.atlas.full_reupload_mono = true;
            p.atlas.full_reupload_color = true;
            p.atlas.meta_dirty_from = 0;
        }
        self.last_atlas_gen = p.atlas.generation;
        self.last_selection = p.selection;
        self.last_cursor = Some(p.snap.cursor);
        self.last_pad_x = p.pad_x;
        self.last_pad_y = p.pad_y;
        self.last_cell_w = p.font.metrics.cell_w;
        self.last_cell_h = p.font.metrics.cell_h;
        stats.full_redraw = full_repack;

        self.harvest_timers();
        self.frame_id += 1;

        let t_prep = now_ns();
        stats.prep_us = (t_prep - t0) / 1000;

        // 4. Upload atlas, styles, and packed cells SSBO (zero per-frame heap alloc!)
        stats.upload_bytes += self.sync_atlas(p.atlas);
        stats.upload_bytes += self.sync_styles(p.snap, p.palette);
        let cur_hist_idx = self.history_head;
        self.row_history[cur_hist_idx].full = full_repack;
        self.row_history[cur_hist_idx].rows.clone_from(&self.dirty_row_scratch);
        self.history_head = (self.history_head + 1) % self.row_history.len();

        let (active_cell_ssbo, cell_bytes) =
            self.upload_cells(full_repack, cols, rows);
        stats.upload_bytes += cell_bytes;

        // Query EGL_BUFFER_AGE_EXT before drawing (needed for safe scissor dirty-region rendering!)
        let buffer_age = if self.scissor_dirty && self.ext.has_buffer_age {
            self.egl_inst
                .query_surface(self.display, self.surface, EGL_BUFFER_AGE_EXT)
                .unwrap_or(0)
        } else {
            0
        };
        stats.buffer_age = buffer_age;

        // Compute scissor rect (in GL bottom-left coordinates) if scissor_dirty is enabled and age is valid
        let cw = p.font.metrics.cell_w.max(6) as f32;
        let ch = p.font.metrics.cell_h.max(10) as f32;
        let mut scissor_rect: Option<(i32, i32, i32, i32)> = None;
        if self.scissor_dirty && !full_repack && buffer_age >= 1 && buffer_age <= 3 {
            let mut union_full = false;
            let mut min_row = rows;
            let mut max_row = 0usize;
            for k in 0..(buffer_age as usize) {
                let hi = (cur_hist_idx + self.row_history.len() - k) % self.row_history.len();
                let h = &self.row_history[hi];
                if h.full || h.rows.len() != rows {
                    union_full = true;
                    break;
                }
                for (r, &d) in h.rows.iter().enumerate() {
                    if d {
                        min_row = min_row.min(r);
                        max_row = max_row.max(r + 1);
                    }
                }
            }
            if !union_full && min_row < max_row {
                let top_y = (p.pad_y as i32 + (min_row as i32) * (ch as i32)).max(0);
                let bot_y = (p.pad_y as i32 + (max_row as i32) * (ch as i32)).min(self.height as i32);
                let sh = (bot_y - top_y).max(1);
                let gl_y = (self.height as i32 - bot_y).max(0);
                scissor_rect = Some((0, gl_y, self.width as i32, sh));
            }
        }

        // Compute background rect
        if let Some(bg) = p.bg.as_deref() {
            if self.has_bg {
                let (dx, dy, dw, dh) = bg.compute_dest_rect(
                    self.bg_img_size.0,
                    self.bg_img_size.1,
                    self.width,
                    self.height,
                );
                self.last_bg_rect = [dx, dy, dw, dh];
                self.last_bg_brightness = bg.brightness;
                self.last_bg_opacity = bg.opacity;
            }
        }

        // 5. Issue single fullscreen-triangle draw call (+ optional GL_SCISSOR_TEST & GPU timer query)
        unsafe {
            self.gl.viewport(0, 0, self.width as i32, self.height as i32);
            self.gl.use_program(Some(self.program));
            self.gl.bind_vertex_array(Some(self.vao));
            self.gl.bind_buffer_base(GL_SHADER_STORAGE_BUFFER, 0, Some(active_cell_ssbo));
            self.gl.bind_buffer_base(GL_SHADER_STORAGE_BUFFER, 1, Some(self.style_ssbo));
            self.gl.bind_buffer_base(GL_SHADER_STORAGE_BUFFER, 2, Some(self.glyph_meta_ssbo));

            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.mono_tex));
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.color_tex));
            self.gl.active_texture(glow::TEXTURE2);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.bg_tex));

            self.gl.uniform_2_f32(self.u_viewport.as_ref(), self.width as f32, self.height as f32);
            self.gl.uniform_2_f32(self.u_padding.as_ref(), p.pad_x as f32, p.pad_y as f32);
            self.gl.uniform_2_f32(self.u_cell_size.as_ref(), cw, ch);
            // SSBO capacity may exceed the current generation's live prefix.
            self.gl.uniform_3_i32(
                self.u_grid_dims.as_ref(), cols as i32, rows as i32, p.atlas.gpu_metas.len() as i32,
            );
            self.gl.uniform_1_i32(
                self.u_style_count.as_ref(), self.style_lut.len() as i32,
            );
            self.gl.uniform_1_f32(self.u_ascent.as_ref(), p.font.metrics.ascent as f32);
            self.gl.uniform_1_f32(self.u_ul_pos.as_ref(), p.font.metrics.underline_pos.max(1) as f32);
            let cshape = match p.snap.cursor.shape {
                CursorShape::Block => 0,
                CursorShape::Underline => 1,
                CursorShape::Bar => 2,
            };
            // Both fragments of a wide glyph resolve to its leading cell.
            let cursor = p.snap.cursor;
            let mut cursor_col = cursor.col;
            if cursor_col > 0 && cursor_col < cols && cursor.row < rows
                && p.snap.cell(cursor.row, cursor_col).is_wide_spacer()
            {
                cursor_col -= 1;
            }
            self.gl.uniform_4_i32(
                self.u_cursor.as_ref(),
                cursor_col as i32,
                p.snap.cursor.row as i32,
                if p.snap.cursor.visible { 1 } else { 0 },
                cshape,
            );
            let dbg = p.palette.default_bg;
            self.gl.uniform_4_f32(
                self.u_default_bg.as_ref(),
                dbg[0] as f32 / 255.0,
                dbg[1] as f32 / 255.0,
                dbg[2] as f32 / 255.0,
                1.0,
            );
            let cc = p.palette.cursor;
            self.gl.uniform_4_f32(
                self.u_cursor_color.as_ref(),
                cc[0] as f32 / 255.0,
                cc[1] as f32 / 255.0,
                cc[2] as f32 / 255.0,
                1.0,
            );
            let sb = p.palette.selection_bg;
            self.gl.uniform_4_f32(
                self.u_selection_bg.as_ref(),
                sb[0] as f32 / 255.0,
                sb[1] as f32 / 255.0,
                sb[2] as f32 / 255.0,
                1.0,
            );
            self.gl.uniform_1_i32(self.u_has_bg.as_ref(), if self.has_bg && p.bg.is_some() { 1 } else { 0 });
            self.gl.uniform_4_f32(
                self.u_bg_rect.as_ref(),
                self.last_bg_rect[0],
                self.last_bg_rect[1],
                self.last_bg_rect[2].max(1.0),
                self.last_bg_rect[3].max(1.0),
            );
            self.gl.uniform_1_f32(self.u_bg_brightness.as_ref(), self.last_bg_brightness);
            self.gl.uniform_1_f32(self.u_bg_opacity.as_ref(), self.last_bg_opacity);
            self.gl.uniform_2_f32(self.u_mono_size.as_ref(), self.mono_alloc.0.max(1) as f32, self.mono_alloc.1.max(1) as f32);
            self.gl.uniform_2_f32(self.u_color_size.as_ref(), self.color_alloc.0.max(1) as f32, self.color_alloc.1.max(1) as f32);

            let began_timer = if self.gpu_timer_queries {
                let mut chosen = None;
                for offset in 0..4 {
                    let s = (self.timer_write_idx + offset) % 4;
                    if !self.timer_in_flight[s] && self.timer_queries[s] != 0 {
                        chosen = Some(s);
                        break;
                    }
                }
                if let (Some(s), Some(bq)) = (chosen, self.ext.begin_query) {
                    bq(GL_TIME_ELAPSED_EXT, self.timer_queries[s]);
                    self.timer_ids[s] = self.frame_id;
                    self.timer_write_idx = s;
                    true
                } else {
                    self.timers.skipped += 1;
                    false
                }
            } else {
                false
            };

            if let Some((sx, sy, sw, sh)) = scissor_rect {
                self.gl.enable(glow::SCISSOR_TEST);
                self.gl.scissor(sx, sy, sw, sh);
                stats.scissor_used = true;
            } else {
                self.gl.disable(glow::SCISSOR_TEST);
            }

            if self.trace_timers && self.frame_id <= 3
                && self.gl.is_enabled(glow::SCISSOR_TEST) != stats.scissor_used {
                return Err("GL scissor state mismatch".into());
            }
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
            stats.draw_calls = 1;

            if stats.scissor_used {
                self.gl.disable(glow::SCISSOR_TEST);
            }

            if began_timer {
                if let Some(eq) = self.ext.end_query {
                    eq(GL_TIME_ELAPSED_EXT);
                    self.timer_in_flight[self.timer_write_idx] = true;
                    self.timer_write_idx = (self.timer_write_idx + 1) % 4;
                }
            }

            // Place fence for persistent mapped slot if used
            if self.upload_strategy == GpuUploadStrategy::Persistent && !self.persistent_slots.is_empty() {
                if let Some(fsync) = self.ext.fence_sync {
                    let prev_idx = (self.persistent_idx + self.persistent_slots.len() - 1) % self.persistent_slots.len();
                    self.persistent_slots[prev_idx].fence = fsync(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
                    if self.persistent_slots[prev_idx].fence.is_null() {
                        self.destroy_persistent_ring();
                        self.upload_strategy = GpuUploadStrategy::FullSubData;
                    }
                }
            }
        }

        if let Some(px) = &mut self.capture {
            let bytes = (self.width as usize).checked_mul(self.height as usize)
                .and_then(|v| v.checked_mul(4)).filter(|n| *n <= i32::MAX as usize)
                .ok_or("back buffer too large")?;
            px.resize(bytes, 0);
            unsafe {
                self.gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
                self.gl.read_pixels(0,0,self.width as i32,self.height as i32,
                    glow::RGBA,glow::UNSIGNED_BYTE,glow::PixelPackData::Slice(Some(px)));
            }
        }
        // 6. Request Wayland callbacks BEFORE eglSwapBuffers (which issues wl_surface.commit!)
        if p.request_frame_cb {
            p.win.request_frame_callback();
        }
        let commit_ns = now_ns();
        p.win.request_presentation_feedback(commit_ns);

        let swapped = if let (Some((sx, sy, sw, sh)), Some(swap_dmg)) =
            (scissor_rect, self.ext.swap_with_damage)
        {
            let rects = [sx, sy, sw, sh];
            unsafe { swap_dmg(self.display.as_ptr(), self.surface.as_ptr(), rects.as_ptr(), 1) != 0 }
        } else {
            false
        };
        #[cfg(test)]
        if self.inject_swap_error {
            self.failed_swap_size = Some((self.width, self.height));
            return Err("injected EGL swap failure".into());
        }
        if !swapped {
            if let Err(e) = self.egl_inst.swap_buffers(self.display, self.surface) {
                self.failed_swap_size = Some((self.width, self.height));
                return Err(format!("eglSwapBuffers: {e}"));
            }
        }
        p.win.flush()?;

        let t_end = now_ns();
        stats.submit_us = (t_end - t_prep) / 1000;
        stats.total_us = (t_end - t0) / 1000;
        stats.commit_ns = commit_ns;
        stats.submitted_ns = t_end;
        Ok(stats)
    }

    /// Return the actual pre-swap buffer. Never redraw for verification.
    pub fn capture_rgba(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
        let flipped = self.capture.as_ref().ok_or("capture was not requested")?;
        let row_bytes = self.width as usize * 4;
        if row_bytes.checked_mul(self.height as usize) != Some(flipped.len()) {
            return Err("capture predates resize".into());
        }
        let mut out = vec![0u8; flipped.len()];
        for y in 0..(self.height as usize) {
            let src = (self.height as usize - 1 - y) * row_bytes;
            let dst = y * row_bytes;
            out[dst..dst + row_bytes].copy_from_slice(&flipped[src..src + row_bytes]);
        }
        Ok((self.width, self.height, out))
    }
}

impl Drop for GlesDirectRenderer {
    fn drop(&mut self) {
        let current = self
            .egl_inst
            .make_current(self.display, Some(self.surface), Some(self.surface), Some(self.context))
            .is_ok();
        if current {
            self.destroy_persistent_ring();
            unsafe {
                if let Some(del_q) = self.ext.delete_queries {
                    if self.timer_queries.iter().any(|&q| q != 0) {
                        del_q(4, self.timer_queries.as_ptr());
                    }
                }
                self.gl.delete_texture(self.mono_tex);
                self.gl.delete_texture(self.color_tex);
                self.gl.delete_texture(self.bg_tex);
                for b in self.cell_ssbos {
                    self.gl.delete_buffer(b);
                }
                self.gl.delete_buffer(self.style_ssbo);
                self.gl.delete_buffer(self.glyph_meta_ssbo);
                self.gl.delete_vertex_array(self.vao);
                self.gl.delete_program(self.program);
            }
        }
        let _ = self.egl_inst.make_current(self.display, None, None, None);
        let _ = self.egl_inst.destroy_surface(self.display, self.surface);
        let _ = self.egl_inst.destroy_context(self.display, self.context);
        let _ = self.egl_inst.terminate(self.display);
    }
}

unsafe fn create_tex(gl: &glow::Context, rgba: bool) -> Result<glow::Texture, String> {
    let t = gl.create_texture()?;
    gl.bind_texture(glow::TEXTURE_2D, Some(t));
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
    if rgba {
        let px = [0u8; 4];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            1,
            1,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&px)),
        );
    } else {
        let px = [0u8; 1];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::R8 as i32,
            1,
            1,
            0,
            glow::RED,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&px)),
        );
    }
    Ok(t)
}

fn compile_program(gl: &glow::Context, vs_src: &str, fs_src: &str) -> Result<glow::Program, String> {
    unsafe {
        let vs = gl.create_shader(glow::VERTEX_SHADER)?;
        gl.shader_source(vs, vs_src);
        gl.compile_shader(vs);
        if !gl.get_shader_compile_status(vs) {
            let log = gl.get_shader_info_log(vs);
            gl.delete_shader(vs);
            return Err(format!("VS compile error: {log}"));
        }
        let fs = gl.create_shader(glow::FRAGMENT_SHADER)?;
        gl.shader_source(fs, fs_src);
        gl.compile_shader(fs);
        if !gl.get_shader_compile_status(fs) {
            let log = gl.get_shader_info_log(fs);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            return Err(format!("FS compile error: {log}"));
        }
        let prog = gl.create_program()?;
        gl.attach_shader(prog, vs);
        gl.attach_shader(prog, fs);
        gl.link_program(prog);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(prog) {
            let log = gl.get_program_info_log(prog);
            gl.delete_program(prog);
            return Err(format!("Program link error: {log}"));
        }
        Ok(prog)
    }
}

#[allow(dead_code)]
fn _unused_c_types(_: *const c_char, _: c_int, _: CString) {}
