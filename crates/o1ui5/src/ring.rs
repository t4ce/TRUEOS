//! Two-generation retained shingle storage with timeline-gated reuse and
//! exact 64-byte dirty-line tracking.

use crate::scene::{Cmd, Handle, Scene, Shingle, SvgLoadReport};

const DIRTY_WORDS: usize = 8;
const MAX_TRACKED_SLOTS: usize = DIRTY_WORDS * 64;
const MIRROR_CAPACITY: usize = 128;

#[derive(Copy, Clone)]
enum MirrorOp {
    Cmd(Cmd),
    Write { handle: Handle, shingle: Shingle },
}

#[derive(Copy, Clone, Debug)]
struct DirtyLines {
    bits: [u64; DIRTY_WORDS],
    all_dirty: bool,
}

impl DirtyLines {
    const fn empty() -> Self {
        Self {
            bits: [0; DIRTY_WORDS],
            all_dirty: false,
        }
    }

    const fn full() -> Self {
        Self {
            bits: [u64::MAX; DIRTY_WORDS],
            all_dirty: true,
        }
    }

    #[inline]
    fn mark(&mut self, slot: u32) {
        let slot = slot as usize;
        if slot < MAX_TRACKED_SLOTS {
            self.bits[slot >> 6] |= 1u64 << (slot & 63);
        } else {
            self.all_dirty = true;
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.bits = [0; DIRTY_WORDS];
        self.all_dirty = false;
    }

    #[inline]
    fn for_each_dirty_range(&self, active_count: u32, mut flush: impl FnMut(usize, usize)) {
        let active_bytes = active_count as usize * core::mem::size_of::<Shingle>();
        if active_bytes == 0 {
            return;
        }
        if self.all_dirty {
            flush(0, active_bytes);
            return;
        }
        for (word_index, mut word) in self.bits.iter().copied().enumerate() {
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                let slot = (word_index << 6) + bit;
                if slot < active_count as usize {
                    flush(slot * 64, 64);
                }
                word &= word - 1;
            }
        }
    }

    #[inline]
    fn dirty_span(&self, active_count: u32) -> Option<(usize, usize)> {
        let active_bytes = active_count as usize * core::mem::size_of::<Shingle>();
        if active_bytes == 0 {
            return None;
        }
        if self.all_dirty {
            return Some((0, active_bytes));
        }
        let mut min_slot = usize::MAX;
        let mut max_slot = 0usize;
        let mut found = false;
        for (word_index, mut word) in self.bits.iter().copied().enumerate() {
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                let slot = (word_index << 6) + bit;
                if slot < active_count as usize {
                    min_slot = min_slot.min(slot);
                    max_slot = max_slot.max(slot);
                    found = true;
                }
                word &= word - 1;
            }
        }
        if found {
            Some((min_slot * 64, (max_slot - min_slot + 1) * 64))
        } else {
            None
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RingAcquireError {
    /// The next write generation still has an unretired GPU submission.
    AllGenerationsBusy,
}

/// App-owned retained scene with two coherent generations.
///
/// The Blueprint applies O(1) edits locally and never copies the scene into the
/// kernel. A generation is reused only after its GPU timeline point retires.
pub struct SlabRing<const N: usize> {
    generations: [[Shingle; N]; 2],
    dirty: [DirtyLines; 2],
    in_flight_timeline: [u64; 2],
    active: u32,
    write_gen: usize,
    submitted_generation: Option<usize>,
    pending_mirror: [Option<MirrorOp>; MIRROR_CAPACITY],
    pending_mirror_len: usize,
    mirror_overflow: bool,
}

impl<const N: usize> SlabRing<N> {
    pub const fn new() -> Self {
        Self {
            generations: [[Shingle::HIDDEN; N]; 2],
            dirty: [DirtyLines::empty(); 2],
            in_flight_timeline: [0; 2],
            active: 0,
            write_gen: 0,
            submitted_generation: None,
            pending_mirror: [None; MIRROR_CAPACITY],
            pending_mirror_len: 0,
            mirror_overflow: false,
        }
    }

    /// Load an SVG once into generation zero and mirror it to generation one.
    pub fn load_svg(&mut self, svg: &[u8]) -> SvgLoadReport {
        let report = {
            let mut scene = Scene::new(&mut self.generations[0]);
            let report = scene.load_svg(svg);
            self.active = scene.active_count();
            report
        };
        self.generations[1] = self.generations[0];
        self.dirty = [DirtyLines::full(), DirtyLines::full()];
        self.in_flight_timeline = [0; 2];
        self.write_gen = 0;
        self.submitted_generation = None;
        self.pending_mirror_len = 0;
        self.mirror_overflow = false;
        report
    }

    /// Select a generation once its prior timeline point has retired. Pass
    /// `u64::MAX` for CPU-only tests.
    #[inline]
    pub fn begin_write(&mut self, retired_timeline: u64) -> Result<usize, RingAcquireError> {
        let generation = self.write_gen;
        if self.in_flight_timeline[generation] != 0
            && self.in_flight_timeline[generation] > retired_timeline
        {
            return Err(RingAcquireError::AllGenerationsBusy);
        }

        if self.mirror_overflow {
            let other = generation ^ 1;
            let mirror = self.generations[other];
            self.generations[generation] = mirror;
            self.dirty[generation] = DirtyLines::full();
            self.mirror_overflow = false;
            self.pending_mirror_len = 0;
        } else {
            for index in 0..self.pending_mirror_len {
                if let Some(op) = self.pending_mirror[index] {
                    match op {
                        MirrorOp::Cmd(cmd) => self.apply_to_generation(generation, cmd),
                        MirrorOp::Write { handle, shingle } => {
                            let idx = handle.0 as usize;
                            if handle.0 < self.active && idx < N {
                                self.generations[generation][idx] = shingle;
                                self.dirty[generation].mark(handle.0);
                            }
                        }
                    }
                }
            }
            self.pending_mirror_len = 0;
        }
        Ok(generation)
    }

    /// Reserve the next high-water slot without writing it. Reused slots do
    /// not need this call; they are written directly with [`Self::write_shingle`].
    #[inline]
    pub fn reserve_handle(&mut self) -> Option<Handle> {
        if self.active as usize >= N {
            return None;
        }
        let handle = Handle(self.active);
        self.active += 1;
        Some(handle)
    }

    /// Write a complete shingle line and queue it for the other generation.
    #[inline]
    pub fn write_shingle(&mut self, handle: Handle, shingle: Shingle) -> bool {
        let idx = handle.0 as usize;
        if handle.0 >= self.active || idx >= N {
            return false;
        }
        let generation = self.write_gen;
        self.generations[generation][idx] = shingle;
        self.dirty[generation].mark(handle.0);
        self.queue_mirror(MirrorOp::Write { handle, shingle });
        true
    }

    /// Apply one local O(1) edit and queue it to replay on the other generation.
    #[inline]
    pub fn apply(&mut self, cmd: Cmd) {
        let generation = self.write_gen;
        self.apply_to_generation(generation, cmd);
        self.queue_mirror(MirrorOp::Cmd(cmd));
    }

    #[inline]
    fn queue_mirror(&mut self, op: MirrorOp) {
        if !self.mirror_overflow {
            if self.pending_mirror_len < self.pending_mirror.len() {
                self.pending_mirror[self.pending_mirror_len] = Some(op);
                self.pending_mirror_len += 1;
            } else {
                self.mirror_overflow = true;
            }
        }
    }

    #[inline]
    fn apply_to_generation(&mut self, generation: usize, cmd: Cmd) {
        let target = match cmd {
            Cmd::SetOrigin(handle, _)
            | Cmd::Translate(handle, _)
            | Cmd::SetDiag(handle, _)
            | Cmd::SetScale(handle, _)
            | Cmd::SetColor(handle, _)
            | Cmd::SetParent(handle, _)
            | Cmd::Hide(handle)
            | Cmd::SetAtlasRegion(handle, _, _)
            | Cmd::SetSolid(handle, _) => handle,
        };
        let mut scene = Scene::from_existing(&mut self.generations[generation], self.active);
        scene.apply(cmd);
        self.dirty[generation].mark(target.0);
    }

    /// Call `flush(offset, 64)` for each changed shingle line in the current
    /// write generation, then clear that generation's dirty set.
    #[inline]
    pub fn flush_dirty_lines(&mut self, mut flush: impl FnMut(usize, usize)) {
        let generation = self.write_gen;
        self.dirty[generation].for_each_dirty_range(self.active, &mut flush);
        self.dirty[generation].clear();
    }

    /// Return one bounding dirty span for APIs that flush ranges rather than
    /// individual cache lines.
    #[inline]
    pub fn take_dirty_span(&mut self) -> Option<(usize, usize)> {
        let generation = self.write_gen;
        let span = self.dirty[generation].dirty_span(self.active);
        self.dirty[generation].clear();
        span
    }

    /// Record the returned GPU timeline point and switch to the other slab.
    #[inline]
    pub fn commit_submitted(&mut self, timeline_point: u64) -> usize {
        let submitted = self.write_gen;
        self.in_flight_timeline[submitted] = timeline_point;
        self.submitted_generation = Some(submitted);
        self.write_gen ^= 1;
        submitted
    }

    #[inline]
    pub const fn generation_index(&self) -> usize {
        self.write_gen
    }

    #[inline]
    pub fn submitted_scene(&mut self) -> Scene<'_> {
        let generation = self.submitted_generation.unwrap_or(self.write_gen);
        Scene::from_existing(&mut self.generations[generation], self.active)
    }

    #[inline]
    pub const fn generation_byte_offset(generation: usize) -> usize {
        generation * N * core::mem::size_of::<Shingle>()
    }

    #[inline]
    pub const fn generation_byte_len() -> usize {
        N * core::mem::size_of::<Shingle>()
    }

    #[inline]
    pub const fn active_count(&self) -> u32 {
        self.active
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        N
    }

    #[inline]
    pub fn current_slice(&self) -> &[Shingle] {
        &self.generations[self.write_gen][..self.active as usize]
    }

    #[inline]
    pub fn current_scene(&mut self) -> Scene<'_> {
        Scene::from_existing(&mut self.generations[self.write_gen], self.active)
    }

    #[inline]
    pub fn generation_bytes(&self, generation: usize) -> &[u8] {
        let active = &self.generations[generation][..self.active as usize];
        // SAFETY: `Shingle` is `#[repr(C, align(64))]` of initialized numeric
        // fields and explicit `_pad: [u32; 7]` with no uninitialized padding;
        // `active` bounds the pointer and byte count to the live slice.
        unsafe {
            core::slice::from_raw_parts(active.as_ptr().cast::<u8>(), core::mem::size_of_val(active))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{rgba, Handle, NO_PARENT};

    #[test]
    fn timeline_gates_reuse_and_edits_mirror_into_next_generation() {
        let mut ring = SlabRing::<8>::new();
        assert_eq!(
            ring.load_svg(
                br##"<svg><rect x="0" y="0" width="4" height="4" fill="#112233"/></svg>"##
            )
            .spawned,
            1
        );
        assert_eq!(ring.begin_write(u64::MAX), Ok(0));
        ring.apply(Cmd::SetColor(Handle(0), rgba(255, 0, 0, 255)));
        assert_eq!(ring.take_dirty_span(), Some((0, 64)));
        assert_eq!(ring.commit_submitted(7), 0);

        assert_eq!(ring.begin_write(u64::MAX), Ok(1));
        assert_eq!(ring.current_slice()[0].color, rgba(255, 0, 0, 255));
        ring.apply(Cmd::SetOrigin(Handle(0), [9.0, 0.0, 0.0]));
        assert_eq!(ring.commit_submitted(9), 1);

        assert_eq!(
            ring.begin_write(6),
            Err(RingAcquireError::AllGenerationsBusy)
        );
        assert_eq!(ring.begin_write(7), Ok(0));
        assert_eq!(ring.current_slice()[0].origin[0], 9.0);
    }

    #[test]
    fn whole_line_writes_mirror_and_recycle_released_slots() {
        let mut ring = SlabRing::<2>::new();
        assert_eq!(ring.begin_write(u64::MAX), Ok(0));
        let handle = ring.reserve_handle().unwrap();
        assert!(ring.write_shingle(
            handle,
            Shingle::rect(1.0, 2.0, 0.0, 10.0, 20.0, rgba(10, 20, 30, 255), NO_PARENT)
        ));
        assert_eq!(ring.take_dirty_span(), Some((0, 64)));
        ring.commit_submitted(1);

        assert_eq!(ring.begin_write(1), Ok(1));
        assert_eq!(ring.current_slice()[0].diag, [10.0, 20.0]);
        ring.apply(Cmd::Hide(handle));
        assert_eq!(ring.take_dirty_span(), Some((0, 64)));
        assert_eq!(ring.current_slice()[0].diag, [0.0, 0.0]);
        ring.commit_submitted(2);

        assert_eq!(ring.begin_write(2), Ok(0));
        assert_eq!(ring.current_slice()[0].diag, [0.0, 0.0]);
        assert!(ring.write_shingle(
            handle,
            Shingle::rect(3.0, 4.0, 0.0, 30.0, 40.0, rgba(200, 100, 50, 255), NO_PARENT)
        ));
        assert_eq!(ring.current_slice()[0].origin, [3.0, 4.0, 0.0]);
        assert_eq!(ring.active_count(), 1);
        assert_eq!(ring.take_dirty_span(), Some((0, 64)));
    }
}
