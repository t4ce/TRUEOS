//! Pure `no_std` Shingle slab, parent hierarchy, O(1) command protocol,
//! and zero-allocation SVG `<g>` / `<rect>` ingestion.

use crate::atlas::AtlasRegion;

/// Sentinel indicating a top-level root shingle (no parent).
/// Any number of independent roots may coexist in the same slab.
pub const NO_PARENT: u32 = u32::MAX;

pub const SHINGLE_KIND_SOLID_OPAQUE: u32 = 0;
pub const SHINGLE_KIND_ATLAS_OPAQUE_NEAREST: u32 = 1;
pub const SHINGLE_KIND_ATLAS_OPAQUE_BILINEAR: u32 = 2;
pub const SHINGLE_KIND_ATLAS_PREMUL: u32 = 3;
pub const SHINGLE_KIND_ATLAS_PREMUL_BILINEAR: u32 = 4;
pub const SHINGLE_KIND_MASK: u32 = 0xFF;

/// Hard cycle guard for parent-chain traversal (mirrors shader safety bound).
pub const MAX_PARENT_DEPTH: usize = 32;

/// Pack RGBA8 into little-endian `u32` matching WGSL `unpack4x8unorm`.
/// Byte 0 = R, Byte 1 = G, Byte 2 = B, Byte 3 = A.
#[inline(always)]
pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16) | ((a as u32) << 24)
}

/// Convert packed RGBA8 (`Shingle::color`) into TRUEOS scanout XRGB8888.
#[inline(always)]
pub const fn rgba_to_xrgb(c: u32) -> u32 {
    let r = c & 0xFF;
    let g = (c >> 8) & 0xFF;
    let b = (c >> 16) & 0xFF;
    (r << 16) | (g << 8) | b
}

/// The single geometric primitive of O1UI5: 2 triangles generated procedurally
/// from `origin` + `diag`, scaled and translated by its `parent` chain.
///
/// Exact 64-byte layout shared bit-for-bit between Rust and
/// `shaders/shingle_v2.wgsl`:
/// - `origin`: byte  0..12 (`vec3<f32>`) — local x, y, z (natural 3D Z-stack)
/// - `parent`: byte 12..16 (`u32`)       — parent slab index or `NO_PARENT`
/// - `diag`:   byte 16..24 (`vec2<f32>`) — width, height (`[0, 0]` = O(1) hidden)
/// - `scale`:  byte 24..32 (`vec2<f32>`) — local scale propagating to children
/// - `color`:  byte 32..36 (`u32`)       — flat RGBA8 (`unpack4x8unorm`)
/// - `uv_min`: byte 36..40 (`[u16;2]`)   — page-local texel origin (x, y)
/// - `uv_size`: byte 40..44 (`[u16;2]`)  — page-local texel extent (w, h)
/// - `kind_flags`: byte 44..48 (`u32`)   — low byte = fill/sampling kind
/// - `atlas_page`: byte 48..52 (`u32`)   — page index inside `PageAtlas`
/// - `_reserved`: byte 52..64 (12 bytes) — parent sin/cos bits, then reserved
#[repr(C, align(64))]
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Shingle {
    pub origin: [f32; 3],
    pub parent: u32,
    pub diag: [f32; 2],
    pub scale: [f32; 2],
    pub color: u32,
    pub uv_min: [u16; 2],
    pub uv_size: [u16; 2],
    pub kind_flags: u32,
    pub atlas_page: u32,
    pub _reserved: [u32; 3],
}

const _: () = assert!(core::mem::size_of::<Shingle>() == 64);
const _: () = assert!(core::mem::align_of::<Shingle>() == 64);

impl Shingle {
    const IDENTITY_ROTATION: [u32; 3] = [0; 3];
    const ROTATION_ENABLED: u32 = 1;

    /// Zero-area degenerate shingle dropped in 1 cycle by hardware clipping.
    pub const HIDDEN: Self = Self {
        origin: [0.0, 0.0, 0.0],
        parent: NO_PARENT,
        diag: [0.0, 0.0],
        scale: [1.0, 1.0],
        color: 0,
        uv_min: [0, 0],
        uv_size: [0, 0],
        kind_flags: SHINGLE_KIND_SOLID_OPAQUE,
        atlas_page: 0,
        _reserved: Self::IDENTITY_ROTATION,
    };

    /// Construct a visible rectangle shingle in local coordinates.
    #[inline(always)]
    pub const fn rect(x: f32, y: f32, z: f32, w: f32, h: f32, color: u32, parent: u32) -> Self {
        Self {
            origin: [x, y, z],
            parent,
            diag: [w, h],
            scale: [1.0, 1.0],
            color,
            uv_min: [0, 0],
            uv_size: [0, 0],
            kind_flags: SHINGLE_KIND_SOLID_OPAQUE,
            atlas_page: 0,
            _reserved: Self::IDENTITY_ROTATION,
        }
    }

    /// Construct an invisible transform anchor (e.g. an SVG `<g>` container).
    #[inline(always)]
    pub const fn group(x: f32, y: f32, z: f32, sx: f32, sy: f32, parent: u32) -> Self {
        Self {
            origin: [x, y, z],
            parent,
            diag: [0.0, 0.0],
            scale: [sx, sy],
            color: 0,
            uv_min: [0, 0],
            uv_size: [0, 0],
            kind_flags: SHINGLE_KIND_SOLID_OPAQUE,
            atlas_page: 0,
            _reserved: Self::IDENTITY_ROTATION,
        }
    }

    /// Construct an invisible group whose children rotate clockwise in screen
    /// coordinates by `sin`/`cos`, then receive the group's scale and origin.
    #[inline]
    pub const fn group_rotated(
        x: f32,
        y: f32,
        z: f32,
        sx: f32,
        sy: f32,
        sin: f32,
        cos: f32,
        parent: u32,
    ) -> Self {
        let mut group = Self::group(x, y, z, sx, sy, parent);
        group._reserved[0] = sin.to_bits();
        group._reserved[1] = cos.to_bits();
        group._reserved[2] = Self::ROTATION_ENABLED;
        group
    }

    #[inline(always)]
    pub fn rotation_sin_cos(&self) -> (f32, f32) {
        // Reserved-zero shingles predate group rotation and must retain the
        // identity transform across a kernel update.
        if self._reserved[2] != Self::ROTATION_ENABLED {
            return (0.0, 1.0);
        }
        (
            f32::from_bits(self._reserved[0]),
            f32::from_bits(self._reserved[1]),
        )
    }

    #[inline(always)]
    pub const fn kind(&self) -> u32 {
        self.kind_flags & SHINGLE_KIND_MASK
    }

    #[inline(always)]
    pub const fn is_atlas_backed(&self) -> bool {
        let kind = self.kind();
        kind == SHINGLE_KIND_ATLAS_OPAQUE_NEAREST
            || kind == SHINGLE_KIND_ATLAS_OPAQUE_BILINEAR
            || kind == SHINGLE_KIND_ATLAS_PREMUL
            || kind == SHINGLE_KIND_ATLAS_PREMUL_BILINEAR
    }

    #[inline(always)]
    pub const fn textured(
        x: f32,
        y: f32,
        z: f32,
        w: f32,
        h: f32,
        region: AtlasRegion,
        kind: u32,
        parent: u32,
    ) -> Self {
        Self {
            origin: [x, y, z],
            parent,
            diag: [w, h],
            scale: [1.0, 1.0],
            color: 0xFFFF_FFFF,
            uv_min: region.uv_min,
            uv_size: region.uv_size,
            kind_flags: kind & SHINGLE_KIND_MASK,
            atlas_page: region.page,
            _reserved: Self::IDENTITY_ROTATION,
        }
    }
}

/// Direct O(1) slot index into the DDR5 `Shingle` slab.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct Handle(pub u32);

/// Minimal controlled-update protocol. Replaces virtual-DOM diffing with
/// direct O(1) surgical writes to the slab.
#[derive(Copy, Clone, Debug)]
pub enum Cmd {
    SetOrigin(Handle, [f32; 3]),
    Translate(Handle, [f32; 3]),
    SetDiag(Handle, [f32; 2]),
    SetScale(Handle, [f32; 2]),
    SetColor(Handle, u32),
    SetParent(Handle, u32),
    Hide(Handle),
    SetAtlasRegion(Handle, AtlasRegion, u32),
    SetSolid(Handle, u32),
}

/// Summary returned by `Scene::load_svg`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SvgLoadReport {
    pub spawned: u32,
    pub groups: u32,
    pub rects: u32,
    pub truncated: bool,
}

/// Retained flat shingle scene operating directly over caller-owned memory
/// (e.g. a PAT0/WB `MappedRange` in DDR5 or a static buffer).
pub struct Scene<'a> {
    slab: &'a mut [Shingle],
    active: u32,
}

impl<'a> Scene<'a> {
    /// Wrap a backing shingle slice and reset active count to 0.
    pub fn new(slab: &'a mut [Shingle]) -> Self {
        Self { slab, active: 0 }
    }

    /// Wrap an already-populated slab (e.g. resuming a retained GPU buffer).
    pub fn from_existing(slab: &'a mut [Shingle], active: u32) -> Self {
        let clamped = (active as usize).min(slab.len()) as u32;
        Self {
            slab,
            active: clamped,
        }
    }

    /// Append a new shingle in O(1). Returns `None` if the slab is full.
    #[inline]
    pub fn spawn(&mut self, shingle: Shingle) -> Option<Handle> {
        let idx = self.active as usize;
        if idx >= self.slab.len() {
            return None;
        }
        self.slab[idx] = shingle;
        self.active += 1;
        Some(Handle(idx as u32))
    }

    /// Reserve the next high-water slot without initializing its contents.
    /// Callers that recycle shingles use this together with [`Self::write_shingle`]
    /// and keep `active` as the slab high-water mark.
    #[inline]
    pub fn reserve_handle(&mut self) -> Option<Handle> {
        let idx = self.active as usize;
        if idx >= self.slab.len() {
            return None;
        }
        self.active += 1;
        Some(Handle(idx as u32))
    }

    /// Write one complete 64-byte shingle line in O(1). This is the write path
    /// used when a freed slab slot is reused for a newly forged shingle.
    #[inline]
    pub fn write_shingle(&mut self, handle: Handle, shingle: Shingle) -> bool {
        let idx = handle.0 as usize;
        if handle.0 >= self.active || idx >= self.slab.len() {
            return false;
        }
        self.slab[idx] = shingle;
        true
    }

    /// Apply a single surgical O(1) mutation straight into the slab.
    #[inline(always)]
    pub fn apply(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::SetOrigin(h, o) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.origin = o;
                }
            }
            Cmd::Translate(h, d) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.origin[0] += d[0];
                    s.origin[1] += d[1];
                    s.origin[2] += d[2];
                }
            }
            Cmd::SetDiag(h, diag) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.diag = diag;
                }
            }
            Cmd::SetScale(h, scale) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.scale = scale;
                }
            }
            Cmd::SetColor(h, color) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.color = color;
                }
            }
            Cmd::SetParent(h, parent) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.parent = parent;
                }
            }
            Cmd::Hide(h) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.diag = [0.0, 0.0];
                }
            }
            Cmd::SetAtlasRegion(h, region, kind) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.color = 0xFFFF_FFFF;
                    s.uv_min = region.uv_min;
                    s.uv_size = region.uv_size;
                    s.kind_flags = kind & SHINGLE_KIND_MASK;
                    s.atlas_page = region.page;
                }
            }
            Cmd::SetSolid(h, color) => {
                if let Some(s) = self.slab.get_mut(h.0 as usize) {
                    s.color = color;
                    s.uv_min = [0, 0];
                    s.uv_size = [0, 0];
                    s.kind_flags = SHINGLE_KIND_SOLID_OPAQUE;
                    s.atlas_page = 0;
                }
            }
        }
    }

    /// Apply a batch of O(1) commands in order.
    #[inline]
    pub fn apply_batch(&mut self, cmds: &[Cmd]) {
        for &cmd in cmds {
            self.apply(cmd);
        }
    }

    #[inline]
    pub fn active_count(&self) -> u32 {
        self.active
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.slab.len()
    }

    #[inline]
    pub fn get(&self, h: Handle) -> Option<&Shingle> {
        self.slab.get(h.0 as usize)
    }

    #[inline]
    pub fn as_slice(&self) -> &[Shingle] {
        &self.slab[..self.active as usize]
    }

    /// Raw byte view of the active slab for DMA / vgpu inspection.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        let active = self.as_slice();
        // SAFETY: `Shingle` is `#[repr(C, align(64))]` with all 64 bytes
        // explicitly initialized (including `_pad`), and `active` bounds the
        // pointer and byte length to `self.slab`.
        unsafe {
            core::slice::from_raw_parts(active.as_ptr().cast::<u8>(), core::mem::size_of_val(active))
        }
    }

    /// Resolve a shingle's world-space `(origin, size)` by walking its parent chain.
    /// Exact CPU twin of the vertex shader walk in `shaders/shingle_v2.wgsl`.
    pub fn resolve_world(&self, idx: u32) -> ([f32; 3], [f32; 2]) {
        let Some(s) = self.slab.get(idx as usize) else {
            return ([0.0; 3], [0.0; 2]);
        };
        let mut p = s.origin;
        let mut size = [s.diag[0] * s.scale[0], s.diag[1] * s.scale[1]];
        let mut pid = s.parent;
        let mut hops = 0usize;
        while pid != NO_PARENT && hops < MAX_PARENT_DEPTH {
            let Some(pr) = self.slab.get(pid as usize) else {
                break;
            };
            let x = p[0] * pr.scale[0];
            let y = p[1] * pr.scale[1];
            let (sin, cos) = pr.rotation_sin_cos();
            p[0] = x * cos - y * sin + pr.origin[0];
            p[1] = x * sin + y * cos + pr.origin[1];
            p[2] += pr.origin[2];
            size[0] *= pr.scale[0];
            size[1] *= pr.scale[1];
            pid = pr.parent;
            hops += 1;
        }
        (p, size)
    }

    /// Pick the front-most (highest world Z) visible shingle covering `(x, y)`.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<Handle> {
        let mut best: Option<(Handle, f32)> = None;
        for i in 0..self.active {
            let s = &self.slab[i as usize];
            if s.diag[0] <= 0.0 || s.diag[1] <= 0.0 || (s.color >> 24) == 0 {
                continue;
            }
            let (pos, size) = self.resolve_world(i);
            if x >= pos[0] && x <= pos[0] + size[0] && y >= pos[1] && y <= pos[1] + size[1] {
                let take = match best {
                    None => true,
                    Some((_, best_z)) => pos[2] >= best_z,
                };
                if take {
                    best = Some((Handle(i), pos[2]));
                }
            }
        }
        best.map(|(h, _)| h)
    }

    /// O(n) zero-allocation loader for minimal `<g>` + `<rect>` SVG documents.
    ///
    /// Supported attributes:
    /// - `<g transform="translate(x,y) scale(sx,sy)" data-z="0.1">`
    /// - `<rect x=".." y=".." width=".." height=".." fill="#RRGGBB" opacity="0.5" data-z=".."/>`
    pub fn load_svg(&mut self, svg: &[u8]) -> SvgLoadReport {
        let mut report = SvgLoadReport {
            spawned: 0,
            groups: 0,
            rects: 0,
            truncated: false,
        };
        let mut parent_stack = [NO_PARENT; 16];
        let mut depth: usize = 0;
        let mut z_cursor: f32 = 0.01;
        let mut i = 0usize;

        while i < svg.len() {
            if svg[i] != b'<' {
                i += 1;
                continue;
            }
            let Some(rel_end) = svg[i + 1..].iter().position(|&b| b == b'>') else {
                break;
            };
            let tag = &svg[i + 1..i + 1 + rel_end];
            i += rel_end + 2;

            let tag = trim_ascii(tag);
            if tag.is_empty() || tag[0] == b'!' || tag[0] == b'?' {
                continue;
            }

            if tag.starts_with(b"/g") {
                if depth > 0 {
                    depth -= 1;
                }
                continue;
            }

            let self_closing = tag.ends_with(b"/");
            let current_parent = if depth > 0 {
                parent_stack[depth - 1]
            } else {
                NO_PARENT
            };

            if is_tag(tag, b"g") {
                let (tx, ty, sx, sy) = parse_transform(attr_value(tag, b"transform"));
                let z = parse_f32_opt(attr_value(tag, b"data-z")).unwrap_or(0.0);
                if let Some(h) = self.spawn(Shingle::group(tx, ty, z, sx, sy, current_parent)) {
                    report.spawned += 1;
                    report.groups += 1;
                    if !self_closing && depth < parent_stack.len() {
                        parent_stack[depth] = h.0;
                        depth += 1;
                    }
                } else {
                    report.truncated = true;
                    break;
                }
            } else if is_tag(tag, b"rect") {
                let x = parse_f32_opt(attr_value(tag, b"x")).unwrap_or(0.0);
                let y = parse_f32_opt(attr_value(tag, b"y")).unwrap_or(0.0);
                let w = parse_f32_opt(attr_value(tag, b"width")).unwrap_or(0.0);
                let h_px = parse_f32_opt(attr_value(tag, b"height")).unwrap_or(0.0);
                let z = parse_f32_opt(attr_value(tag, b"data-z")).unwrap_or_else(|| {
                    let cur = z_cursor;
                    z_cursor += 0.001;
                    cur
                });
                let opacity = parse_f32_opt(attr_value(tag, b"opacity")).unwrap_or(1.0);
                let color = parse_hex_color(attr_value(tag, b"fill"), opacity);

                if self
                    .spawn(Shingle::rect(x, y, z, w, h_px, color, current_parent))
                    .is_some()
                {
                    report.spawned += 1;
                    report.rects += 1;
                } else {
                    report.truncated = true;
                    break;
                }
            }
        }
        report
    }
}

// --- Tiny zero-alloc SVG token helpers ---

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn is_tag(tag: &[u8], name: &[u8]) -> bool {
    if !tag.starts_with(name) {
        return false;
    }
    match tag.get(name.len()) {
        None => true,
        Some(&b) => b.is_ascii_whitespace() || b == b'/',
    }
}

fn attr_value<'a>(tag: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut i = 0usize;
    while i + key.len() + 2 < tag.len() {
        let boundary = i == 0 || tag[i - 1].is_ascii_whitespace();
        if boundary && &tag[i..i + key.len()] == key && tag[i + key.len()] == b'=' {
            let quote = tag[i + key.len() + 1];
            if quote == b'"' || quote == b'\'' {
                let start = i + key.len() + 2;
                if let Some(len) = tag[start..].iter().position(|&b| b == quote) {
                    return Some(&tag[start..start + len]);
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_f32_opt(bytes: Option<&[u8]>) -> Option<f32> {
    let s = core::str::from_utf8(trim_ascii(bytes?)).ok()?;
    s.parse::<f32>().ok()
}

fn parse_pair(slice: &[u8]) -> (f32, f32) {
    let mut parts = slice
        .split(|&b| b == b',' || b.is_ascii_whitespace())
        .filter(|p| !p.is_empty());
    let a = parts
        .next()
        .and_then(|p| core::str::from_utf8(p).ok())
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(0.0);
    let b = parts
        .next()
        .and_then(|p| core::str::from_utf8(p).ok())
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(a);
    (a, b)
}

fn parse_transform(attr: Option<&[u8]>) -> (f32, f32, f32, f32) {
    let Some(raw) = attr else {
        return (0.0, 0.0, 1.0, 1.0);
    };
    let (mut tx, mut ty, mut sx, mut sy) = (0.0, 0.0, 1.0, 1.0);
    if let Some(pos) = find_subslice(raw, b"translate(") {
        let rest = &raw[pos + 10..];
        if let Some(end) = rest.iter().position(|&b| b == b')') {
            let (x, y) = parse_pair(&rest[..end]);
            tx = x;
            ty = if rest[..end]
                .iter()
                .any(|&b| b == b',' || b.is_ascii_whitespace())
            {
                y
            } else {
                0.0
            };
        }
    }
    if let Some(pos) = find_subslice(raw, b"scale(") {
        let rest = &raw[pos + 6..];
        if let Some(end) = rest.iter().position(|&b| b == b')') {
            let (x, y) = parse_pair(&rest[..end]);
            sx = x;
            sy = y;
        }
    }
    (tx, ty, sx, sy)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    for i in 0..=haystack.len() - needle.len() {
        if &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
    }
    None
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

fn hex_byte(hi: u8, lo: u8) -> u8 {
    (hex_nibble(hi) << 4) | hex_nibble(lo)
}

fn parse_hex_color(attr: Option<&[u8]>, opacity: f32) -> u32 {
    let a = ((opacity.clamp(0.0, 1.0)) * 255.0 + 0.5) as u8;
    let Some(raw) = attr.map(trim_ascii) else {
        return rgba(220, 224, 232, a);
    };
    if raw == b"none" {
        return 0;
    }
    let hex = raw.strip_prefix(b"#").unwrap_or(raw);
    match hex.len() {
        6 => rgba(
            hex_byte(hex[0], hex[1]),
            hex_byte(hex[2], hex[3]),
            hex_byte(hex[4], hex[5]),
            a,
        ),
        8 => rgba(
            hex_byte(hex[0], hex[1]),
            hex_byte(hex[2], hex[3]),
            hex_byte(hex[4], hex[5]),
            hex_byte(hex[6], hex[7]),
        ),
        _ => rgba(220, 224, 232, a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shingle_abi_matches_gen12_cache_line_and_wgsl() {
        assert_eq!(core::mem::size_of::<Shingle>(), 64);
        assert_eq!(core::mem::align_of::<Shingle>(), 64);
        assert_eq!(core::mem::offset_of!(Shingle, origin), 0);
        assert_eq!(core::mem::offset_of!(Shingle, parent), 12);
        assert_eq!(core::mem::offset_of!(Shingle, diag), 16);
        assert_eq!(core::mem::offset_of!(Shingle, scale), 24);
        assert_eq!(core::mem::offset_of!(Shingle, color), 32);
        assert_eq!(
            Shingle::group(0.0, 0.0, 0.0, 1.0, 1.0, NO_PARENT).rotation_sin_cos(),
            (0.0, 1.0)
        );
    }

    #[test]
    fn svg_group_hierarchy_propagates_in_o1() {
        let svg = br##"
        <svg viewBox="0 0 800 600">
          <g transform="translate(100, 50) scale(2, 2)">
            <rect x="10" y="20" width="30" height="40" fill="#F2C94C" />
          </g>
        </svg>"##;
        let mut buf = [Shingle::HIDDEN; 8];
        let mut scene = Scene::new(&mut buf);
        let report = scene.load_svg(svg);
        assert_eq!(report.groups, 1);
        assert_eq!(report.rects, 1);

        // Child world position = origin(10,20) * scale(2,2) + group(100,50) = (120, 90)
        let (pos, size) = scene.resolve_world(1);
        assert_eq!(pos[0], 120.0);
        assert_eq!(pos[1], 90.0);
        assert_eq!(size, [60.0, 80.0]);

        // Move group in O(1); child moves automatically.
        scene.apply(Cmd::Translate(Handle(0), [25.0, -10.0, 0.0]));
        let (pos2, _) = scene.resolve_world(1);
        assert_eq!(pos2[0], 145.0);
        assert_eq!(pos2[1], 80.0);
    }

    #[test]
    fn rotated_group_turns_children_around_its_origin() {
        let mut slab = [Shingle::HIDDEN; 4];
        let mut scene = Scene::new(&mut slab);
        let root = scene
            .spawn(Shingle::group_rotated(
                100.0, 50.0, 0.0, 1.0, 1.0, 1.0, 0.0, NO_PARENT,
            ))
            .unwrap();
        scene
            .spawn(Shingle::rect(10.0, 0.0, 0.0, 4.0, 4.0, 0xFF00_00FF, root.0))
            .unwrap();

        let (pos, _) = scene.resolve_world(1);
        assert!((pos[0] - 100.0).abs() < 1e-6);
        assert!((pos[1] - 60.0).abs() < 1e-6);
    }
}
