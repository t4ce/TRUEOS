// O1UI5 Shingle Shader v2 — Solid + Linear RGBA8 PageAtlas (BTI2).
// One non-indexed draw: draw(6 * active_shingles) using the retained vertex-id
// topology.

const NO_PARENT: u32 = 0xFFFFFFFFu;
const MAX_PARENT_DEPTH: u32 = 32u;

const KIND_SOLID_OPAQUE: u32 = 0u;
const KIND_ATLAS_OPAQUE_NEAREST: u32 = 1u;
const KIND_ATLAS_OPAQUE_BILINEAR: u32 = 2u;
const KIND_ATLAS_PREMUL: u32 = 3u;
const KIND_ATLAS_PREMUL_BILINEAR: u32 = 4u;

struct Shingle {
    origin: vec3<f32>,
    parent: u32,
    diag: vec2<f32>,
    scale: vec2<f32>,
    color: u32,
    uv_min_packed: u32,
    uv_size_packed: u32,
    kind_flags: u32,
    atlas_page: u32,
    rotation_sin: f32,
    rotation_cos: f32,
    rotation_flags: u32,
};

struct FramePushV2 {
    view_proj: mat4x4<f32>,
    viewport: vec2<f32>,
    time_sec: f32,
    shingle_count: u32,
    atlas_page_width: u32,
    atlas_page_height: u32,
    atlas_page_count: u32,
    atlas_flags: u32,
};

@group(0) @binding(0) var<storage, read> shingles: array<Shingle>;
@group(0) @binding(1) var<storage, read> frame: FramePushV2;
@group(0) @binding(2) var<storage, read> atlas_rgba8: array<u32>;

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
    @location(1) local_uv: vec2<f32>,
    @location(2) @interpolate(flat) tex_bounds: vec4<u32>,
    @location(3) @interpolate(flat) atlas_meta: vec4<u32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    let iid = vid / 6u;
    let local = vid - iid * 6u;
    let right = local == 1u || local == 3u || local == 4u;
    let bottom = local == 2u || local == 4u || local == 5u;
    let corner = vec2<f32>(select(0.0, 1.0, right), select(0.0, 1.0, bottom));
    let s = shingles[iid];

    var p = vec3<f32>(corner * s.diag * s.scale, 0.0) + s.origin;
    var pid = s.parent;
    var hops = 0u;
    while (pid != NO_PARENT && pid < frame.shingle_count && hops < MAX_PARENT_DEPTH) {
        let pr = shingles[pid];
        let scaled = p.xy * pr.scale;
        let rotated = select(
            scaled,
            vec2<f32>(
                scaled.x * pr.rotation_cos - scaled.y * pr.rotation_sin,
                scaled.x * pr.rotation_sin + scaled.y * pr.rotation_cos,
            ),
            pr.rotation_flags != 0u,
        );
        p = vec3<f32>(rotated, p.z) + pr.origin;
        pid = pr.parent;
        hops = hops + 1u;
    }

    let req_kind = s.kind_flags & 0xFFu;
    let uv_min_x = s.uv_min_packed & 0xFFFFu;
    let uv_min_y = s.uv_min_packed >> 16u;
    let uv_w = s.uv_size_packed & 0xFFFFu;
    let uv_h = s.uv_size_packed >> 16u;

    let page_w = frame.atlas_page_width;
    let page_h = frame.atlas_page_height;
    let page_texels = page_w * page_h;

    let atlas_valid = (req_kind == KIND_ATLAS_OPAQUE_NEAREST
        || req_kind == KIND_ATLAS_OPAQUE_BILINEAR
        || req_kind == KIND_ATLAS_PREMUL
        || req_kind == KIND_ATLAS_PREMUL_BILINEAR)
        && frame.atlas_page_count > 0u
        && s.atlas_page < frame.atlas_page_count
        && uv_w > 0u
        && uv_h > 0u
        && (uv_min_x + uv_w) <= page_w
        && (uv_min_y + uv_h) <= page_h;

    var out: VsOut;
    out.clip_pos = frame.view_proj * vec4<f32>(p, 1.0);
    out.color = unpack4x8unorm(s.color);
    out.local_uv = corner;

    if atlas_valid {
        let max_x = uv_min_x + uv_w - 1u;
        let max_y = uv_min_y + uv_h - 1u;
        out.tex_bounds = vec4<u32>(uv_min_x, uv_min_y, max_x, max_y);
        out.atlas_meta = vec4<u32>(
            req_kind,
            s.atlas_page * page_texels,
            page_w,
            frame.atlas_page_count * page_texels,
        );
    } else {
        out.tex_bounds = vec4<u32>(0u, 0u, 0u, 0u);
        out.atlas_meta = vec4<u32>(KIND_SOLID_OPAQUE, 0u, 0u, 0u);
    }
    return out;
}

fn fetch_texel(page_base: u32, row_stride: u32, total_texels: u32, tx: u32, ty: u32) -> vec4<f32> {
    let idx = page_base + ty * row_stride + tx;
    if idx >= total_texels {
        return vec4<f32>(1.0, 0.0, 1.0, 1.0);
    }
    return unpack4x8unorm(atlas_rgba8[idx]);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let kind = in.atlas_meta.x;
    if kind == KIND_SOLID_OPAQUE {
        return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
    }

    let min_x = in.tex_bounds.x;
    let min_y = in.tex_bounds.y;
    let max_x = in.tex_bounds.z;
    let max_y = in.tex_bounds.w;
    let page_base = in.atlas_meta.y;
    let row_stride = in.atlas_meta.z;
    let total_texels = in.atlas_meta.w;

    let uv = clamp(in.local_uv, vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0));
    let span_x = f32(max_x - min_x + 1u);
    let span_y = f32(max_y - min_y + 1u);

    if kind == KIND_ATLAS_OPAQUE_NEAREST || kind == KIND_ATLAS_PREMUL {
        let rx = clamp(u32(floor(uv.x * span_x)), 0u, max_x - min_x);
        let ry = clamp(u32(floor(uv.y * span_y)), 0u, max_y - min_y);
        let tex = fetch_texel(page_base, row_stride, total_texels, min_x + rx, min_y + ry);
        if kind == KIND_ATLAS_PREMUL {
            return vec4<f32>(
                tex.rgb * in.color.rgb * in.color.a,
                tex.a * in.color.a,
            );
        }
        return vec4<f32>(tex.rgb * in.color.rgb, 1.0);
    }

    let ftx = f32(min_x) + uv.x * span_x - 0.5;
    let fty = f32(min_y) + uv.y * span_y - 0.5;

    let x0f = floor(ftx);
    let y0f = floor(fty);
    let fx = clamp(ftx - x0f, 0.0, 1.0);
    let fy = clamp(fty - y0f, 0.0, 1.0);

    let x0 = u32(clamp(i32(x0f), i32(min_x), i32(max_x)));
    let x1 = u32(clamp(i32(x0f) + 1, i32(min_x), i32(max_x)));
    let y0 = u32(clamp(i32(y0f), i32(min_y), i32(max_y)));
    let y1 = u32(clamp(i32(y0f) + 1, i32(min_y), i32(max_y)));

    let c00 = fetch_texel(page_base, row_stride, total_texels, x0, y0);
    let c10 = fetch_texel(page_base, row_stride, total_texels, x1, y0);
    let c01 = fetch_texel(page_base, row_stride, total_texels, x0, y1);
    let c11 = fetch_texel(page_base, row_stride, total_texels, x1, y1);

    let top = mix(c00, c10, fx);
    let bot = mix(c01, c11, fx);
    let tex = mix(top, bot, fy);
    if kind == KIND_ATLAS_PREMUL_BILINEAR {
        return vec4<f32>(
            tex.rgb * in.color.rgb * in.color.a,
            tex.a * in.color.a,
        );
    }
    return vec4<f32>(tex.rgb * in.color.rgb, 1.0);
}
