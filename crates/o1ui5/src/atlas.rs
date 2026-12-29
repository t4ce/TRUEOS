//! Retained, timeline-gated RGBA8 page atlas (`no_std`, zero allocations).
//!
//! Texture-side sibling of `SlabRing`:
//! - Pages are laid out sequentially in one linear RGBA8 storage buffer
//!   (`stride_px = page_width`, `page_stride_bytes = page_width * page_height * 4`).
//! - Each page is a single contiguous byte slice, so an upload is one
//!   `device.write_buffer(atlas_buf, lease.byte_offset, pixels)` call (or a
//!   single future DMA/NIC transfer into the same GPUVA range).
//! - Eviction is strictly gated on `page.in_flight_timeline <= retired_timeline`.

/// Default tile/page edge matching OSM and standard UI atlas buckets.
pub const DEFAULT_PAGE_EDGE: u32 = 256;

/// Immutable geometry of the linear RGBA8 atlas buffer shared with
/// `FramePushV2` and `ShingleFloorSubmitV2`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AtlasLayout {
    pub page_width: u32,
    pub page_height: u32,
    pub page_count: u32,
}

impl AtlasLayout {
    pub const fn new(page_width: u32, page_height: u32, page_count: u32) -> Self {
        Self {
            page_width,
            page_height,
            page_count,
        }
    }

    #[inline(always)]
    pub const fn page_texels(self) -> u32 {
        self.page_width.saturating_mul(self.page_height)
    }

    #[inline(always)]
    pub const fn page_bytes(self) -> usize {
        (self.page_texels() as usize).saturating_mul(4)
    }

    #[inline(always)]
    pub const fn total_texels(self) -> u32 {
        self.page_texels().saturating_mul(self.page_count)
    }

    #[inline(always)]
    pub const fn total_bytes(self) -> usize {
        self.page_bytes().saturating_mul(self.page_count as usize)
    }

    #[inline(always)]
    pub const fn page_byte_offset(self, page: u32) -> usize {
        (page as usize).saturating_mul(self.page_bytes())
    }
}

/// Page-local texel rectangle bound directly onto a 64-byte `Shingle`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AtlasRegion {
    pub page: u32,
    pub uv_min: [u16; 2],
    pub uv_size: [u16; 2],
}

impl AtlasRegion {
    #[inline(always)]
    pub const fn full_page(page: u32, page_width: u16, page_height: u16) -> Self {
        Self {
            page,
            uv_min: [0, 0],
            uv_size: [page_width, page_height],
        }
    }

    #[inline(always)]
    pub const fn subrect(page: u32, x: u16, y: u16, w: u16, h: u16) -> Self {
        Self {
            page,
            uv_min: [x, y],
            uv_size: [w, h],
        }
    }
}

/// Shelf sub-allocator for packing small subrects into one pinned atlas page.
///
/// This is the icon/glyph companion to [`PageAtlas`]. Call
/// [`PageAtlas::reserve_pinned`] once, then hand its returned `page` to this
/// allocator. It hands out [`AtlasRegion::subrect`] without introducing any
/// new GPU concepts: the resulting regions are consumed by the same
/// `Shingle::textured` / `Cmd::SetAtlasRegion` path as full pages.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PageShelf {
    page: u32,
    page_width: u16,
    page_height: u16,
    next_x: u16,
    next_y: u16,
    row_height: u16,
}

impl PageShelf {
    pub const fn new(page: u32, page_width: u16, page_height: u16) -> Self {
        Self {
            page,
            page_width,
            page_height,
            next_x: 0,
            next_y: 0,
            row_height: 0,
        }
    }

    #[inline(always)]
    pub const fn page(self) -> u32 {
        self.page
    }

    /// Allocate one packed subrect in row-major shelf order.
    pub fn allocate(&mut self, width: u16, height: u16) -> Option<AtlasRegion> {
        if width == 0 || height == 0 || width > self.page_width || height > self.page_height {
            return None;
        }
        if self.next_x.saturating_add(width) > self.page_width {
            self.next_x = 0;
            self.next_y = self.next_y.saturating_add(self.row_height);
            self.row_height = 0;
        }
        if self.next_y.saturating_add(height) > self.page_height {
            return None;
        }
        let region = AtlasRegion::subrect(self.page, self.next_x, self.next_y, width, height);
        self.next_x = self.next_x.saturating_add(width);
        self.row_height = self.row_height.max(height);
        Some(region)
    }

    pub fn reset(&mut self) {
        self.next_x = 0;
        self.next_y = 0;
        self.row_height = 0;
    }
}

/// Errors returned when acquiring a page for upload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AtlasAcquireError {
    AllPagesInFlight,
    InvalidPage,
}

/// Fail-closed upload lease for a single retired or free atlas page.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PageUploadLease {
    pub page: u32,
    pub tag: u64,
    pub byte_offset: usize,
    pub byte_len: usize,
    pub region: AtlasRegion,
    pub evicted_tag: Option<u64>,
}

/// Outcome of requesting a tagged resource from `PageAtlas`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PageAcquire {
    Hit(AtlasRegion),
    Upload(PageUploadLease),
}

#[derive(Copy, Clone, Debug)]
struct PageSlot {
    tag: u64,
    occupied: bool,
    pinned: bool,
    last_used_seq: u64,
    in_flight_timeline: u64,
}

impl PageSlot {
    const EMPTY: Self = Self {
        tag: 0,
        occupied: false,
        pinned: false,
        last_used_seq: 0,
        in_flight_timeline: 0,
    };
}

/// Fixed-capacity retained page cache with timeline-gated LRU eviction.
pub struct PageAtlas<const PAGES: usize> {
    layout: AtlasLayout,
    slots: [PageSlot; PAGES],
    use_clock: u64,
}

impl<const PAGES: usize> PageAtlas<PAGES> {
    pub const fn new(page_width: u32, page_height: u32) -> Self {
        Self {
            layout: AtlasLayout::new(page_width, page_height, PAGES as u32),
            slots: [PageSlot::EMPTY; PAGES],
            use_clock: 0,
        }
    }

    /// Convenience constructor for standard `256×256` RGBA8 pages.
    pub const fn new_256() -> Self {
        Self::new(DEFAULT_PAGE_EDGE, DEFAULT_PAGE_EDGE)
    }

    #[inline(always)]
    pub const fn layout(&self) -> AtlasLayout {
        self.layout
    }

    #[inline(always)]
    pub const fn page_count(&self) -> usize {
        PAGES
    }

    #[inline]
    fn next_use_seq(&mut self) -> u64 {
        self.use_clock = self.use_clock.wrapping_add(1);
        self.use_clock
    }

    #[inline]
    fn full_region(&self, page: u32) -> AtlasRegion {
        AtlasRegion::full_page(
            page,
            self.layout.page_width as u16,
            self.layout.page_height as u16,
        )
    }

    /// Reserve and permanently pin an empty page.
    pub fn reserve_pinned(&mut self, tag: u64) -> Result<PageUploadLease, AtlasAcquireError> {
        let mut chosen = None;
        for (idx, slot) in self.slots.iter().enumerate() {
            if !slot.occupied && !slot.pinned {
                chosen = Some(idx);
                break;
            }
        }
        let idx = chosen.ok_or(AtlasAcquireError::AllPagesInFlight)?;
        let seq = self.next_use_seq();
        self.slots[idx].pinned = true;
        self.slots[idx].occupied = false;
        self.slots[idx].tag = tag;
        self.slots[idx].last_used_seq = seq;

        let page = idx as u32;
        Ok(PageUploadLease {
            page,
            tag,
            byte_offset: self.layout.page_byte_offset(page),
            byte_len: self.layout.page_bytes(),
            region: self.full_region(page),
            evicted_tag: None,
        })
    }

    /// Look up a resident page without modifying eviction state beyond LRU touch.
    pub fn lookup(&mut self, tag: u64) -> Option<AtlasRegion> {
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.occupied && slot.tag == tag {
                self.use_clock = self.use_clock.wrapping_add(1);
                slot.last_used_seq = self.use_clock;
                return Some(self.full_region(idx as u32));
            }
        }
        None
    }

    /// Acquire a page for `tag`, preferring a free slot and otherwise evicting
    /// the least-recently-used non-pinned retired page.
    pub fn acquire_or_evict(
        &mut self,
        tag: u64,
        retired_timeline: u64,
    ) -> Result<PageAcquire, AtlasAcquireError> {
        if let Some(region) = self.lookup(tag) {
            return Ok(PageAcquire::Hit(region));
        }

        let mut free_idx = None;
        let mut lru_idx = None;
        let mut lru_seq = u64::MAX;

        for (idx, slot) in self.slots.iter().enumerate() {
            if slot.pinned {
                continue;
            }
            if slot.in_flight_timeline != 0 && slot.in_flight_timeline > retired_timeline {
                continue;
            }
            if !slot.occupied {
                free_idx = Some(idx);
                break;
            }
            if slot.last_used_seq < lru_seq {
                lru_seq = slot.last_used_seq;
                lru_idx = Some(idx);
            }
        }

        let idx = free_idx
            .or(lru_idx)
            .ok_or(AtlasAcquireError::AllPagesInFlight)?;

        let evicted_tag = if self.slots[idx].occupied {
            Some(self.slots[idx].tag)
        } else {
            None
        };

        self.slots[idx].occupied = false;
        self.slots[idx].tag = 0;

        let page = idx as u32;
        Ok(PageAcquire::Upload(PageUploadLease {
            page,
            tag,
            byte_offset: self.layout.page_byte_offset(page),
            byte_len: self.layout.page_bytes(),
            region: self.full_region(page),
            evicted_tag,
        }))
    }

    /// Commit a completed upload lease, making `lease.tag` resident.
    pub fn commit_upload(
        &mut self,
        lease: PageUploadLease,
    ) -> Result<AtlasRegion, AtlasAcquireError> {
        let idx = lease.page as usize;
        if idx >= PAGES {
            return Err(AtlasAcquireError::InvalidPage);
        }
        let seq = self.next_use_seq();
        self.slots[idx].tag = lease.tag;
        self.slots[idx].occupied = true;
        self.slots[idx].last_used_seq = seq;
        Ok(lease.region)
    }

    /// Explicitly abort an upload lease.
    pub fn abort_upload(&mut self, lease: PageUploadLease, unpin: bool) {
        let idx = lease.page as usize;
        if idx < PAGES {
            self.slots[idx].occupied = false;
            self.slots[idx].tag = 0;
            if unpin {
                self.slots[idx].pinned = false;
            }
        }
    }

    /// Stamp a page as referenced by an in-flight Render0 submission.
    #[inline]
    pub fn mark_in_flight(&mut self, page: u32, timeline_point: u64) {
        if let Some(slot) = self.slots.get_mut(page as usize) {
            if timeline_point > slot.in_flight_timeline {
                slot.in_flight_timeline = timeline_point;
            }
        }
    }

    /// Stamp every atlas-backed page referenced by an active shingle slice.
    #[inline]
    pub fn mark_shingles_in_flight(
        &mut self,
        shingles: &[crate::scene::Shingle],
        timeline_point: u64,
    ) {
        for shingle in shingles {
            if shingle.is_atlas_backed() && shingle.diag[0] > 0.0 && shingle.diag[1] > 0.0 {
                self.mark_in_flight(shingle.atlas_page, timeline_point);
            }
        }
    }

    /// Number of currently resident (occupied) pages.
    pub fn resident_count(&self) -> usize {
        self.slots.iter().filter(|slot| slot.occupied).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_gate_blocks_eviction_of_in_flight_pages() {
        let mut atlas = PageAtlas::<2>::new_256();

        let PageAcquire::Upload(lease0) = atlas.acquire_or_evict(100, 0).unwrap() else {
            panic!("expected upload");
        };
        atlas.commit_upload(lease0).unwrap();
        atlas.mark_in_flight(lease0.page, 10);

        let PageAcquire::Upload(lease1) = atlas.acquire_or_evict(200, 0).unwrap() else {
            panic!("expected upload");
        };
        atlas.commit_upload(lease1).unwrap();
        atlas.mark_in_flight(lease1.page, 12);

        assert_eq!(
            atlas.acquire_or_evict(300, 9),
            Err(AtlasAcquireError::AllPagesInFlight)
        );

        let PageAcquire::Upload(lease2) = atlas.acquire_or_evict(300, 10).unwrap() else {
            panic!("expected eviction of retired page 0");
        };
        assert_eq!(lease2.page, lease0.page);
        assert_eq!(lease2.evicted_tag, Some(100));
        assert_eq!(lease2.byte_offset, 0);
        assert_eq!(lease2.byte_len, 256 * 256 * 4);
    }

    #[test]
    fn pinned_page_is_never_evicted_and_lru_order_holds() {
        let mut atlas = PageAtlas::<3>::new_256();
        let pinned = atlas.reserve_pinned(1).unwrap();
        atlas.commit_upload(pinned).unwrap();

        let PageAcquire::Upload(a) = atlas.acquire_or_evict(10, 0).unwrap() else {
            panic!()
        };
        atlas.commit_upload(a).unwrap();
        let PageAcquire::Upload(b) = atlas.acquire_or_evict(20, 0).unwrap() else {
            panic!()
        };
        atlas.commit_upload(b).unwrap();

        assert!(matches!(
            atlas.acquire_or_evict(10, 0),
            Ok(PageAcquire::Hit(_))
        ));

        let PageAcquire::Upload(c) = atlas.acquire_or_evict(30, 0).unwrap() else {
            panic!()
        };
        assert_eq!(c.page, b.page);
        assert_eq!(c.evicted_tag, Some(20));
        assert!(atlas.lookup(1).is_some());
    }

    #[test]
    fn page_shelf_packs_subrects_and_wraps_rows() {
        let mut shelf = PageShelf::new(0, 64, 64);
        assert_eq!(
            shelf.allocate(32, 16),
            Some(AtlasRegion::subrect(0, 0, 0, 32, 16))
        );
        assert_eq!(
            shelf.allocate(32, 16),
            Some(AtlasRegion::subrect(0, 32, 0, 32, 16))
        );
        assert_eq!(
            shelf.allocate(64, 16),
            Some(AtlasRegion::subrect(0, 0, 16, 64, 16))
        );
        assert_eq!(
            shelf.allocate(64, 32),
            Some(AtlasRegion::subrect(0, 0, 32, 64, 32))
        );
        assert_eq!(shelf.allocate(1, 1), None);
        shelf.reset();
        assert_eq!(
            shelf.allocate(8, 8),
            Some(AtlasRegion::subrect(0, 0, 0, 8, 8))
        );
    }
}
