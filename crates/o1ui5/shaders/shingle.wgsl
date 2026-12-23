// O1UI5 Base Shader — Pure 2-Triangle Shingles
// Zero vertex buffer, zero index buffer, single instanced draw call:
//   draw_instanced(vertex_count = 6, instance_count = active_shingles)

const NO_PARENT: u32 = 0xFFFFFFFFu;
const MAX_PARENT_DEPTH: u32 = 32u;

// Exact 64-byte Gen12 L3 cache-line ABI matching Rust `#[repr(C, align(64))] Shingle`.
struct Shingle {
    origin: vec3<f32>,  // offset  0..12 (local x, y, z)
    parent: u32,        // offset 12..16 (parent index or NO_PARENT)
    diag: vec2<f32>,    // offset 16..24 (width, height; 0,0 = hidden)
    scale: vec2<f32>,   // offset 24..32 (local scale propagated to children)
    color: u32,         // offset 32..36 (RGBA8 packed for unpack4x8unorm)
    pad0: u32,          // offset 36..40
    pad1: u32,          // offset 40..44
    pad2: u32,          // offset 44..48
    pad3: vec4<u32>,    // offset 48..64 (reserved for future paint/atlas handle)
};

// 80-byte push-constant block (fits inside Gen12's 96-byte VS push window).
struct FramePush {
    view_proj: mat4x4<f32>,
    viewport: vec2<f32>,
    time_sec: f32,
    shingle_count: u32,
};

@group(0) @binding(0) var<storage, read> shingles: array<Shingle>;
var<push_constant> frame: FramePush;

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
};

// Two triangles forming one quad shingle.
const CORNERS = array<vec2<f32>, 6>(
    vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
    vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0), vec2<f32>(0.0, 1.0),
);

@vertex
fn vs_main(
    @builtin(vertex_index) vid: u32,
    @builtin(instance_index) iid: u32,
) -> VsOut {
    let s = shingles[iid];

    // Local 2-triangle vertex + own scale & origin.
    var p = vec3<f32>(CORNERS[vid] * s.diag * s.scale, 0.0) + s.origin;

    // Walk parent chain for O(1) pan, scale, and additive 3D Z-stacking.
    var pid = s.parent;
    var hops = 0u;
    while (pid != NO_PARENT && hops < MAX_PARENT_DEPTH) {
        let pr = shingles[pid];
        p = vec3<f32>(p.xy * pr.scale, p.z) + pr.origin;
        pid = pr.parent;
        hops = hops + 1u;
    }

    var out: VsOut;
    out.clip_pos = frame.view_proj * vec4<f32>(p, 1.0);
    out.color = unpack4x8unorm(s.color);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return in.color;
}
