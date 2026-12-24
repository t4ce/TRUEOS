//! Two-generation retained shingle storage with timeline-gated reuse and
//! exact 64-byte dirty-line tracking.

use crate::scene::{Cmd, Scene, Shingle, SvgLoadReport};

const DIRTY_WORDS: usize = 4;
const MAX_TRACKED_SLOTS: usize = DIRTY_WORDS * 64;
const MIRROR_CAPACITY: usize = 32;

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
        found.then_some((min_slot * 64, (max_slot - min_slot + 1) * 64))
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
    pending_mirror: [Option<Cmd>; MIRROR_CAPACITY],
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
                if let Some(cmd) = self.pending_mirror[index] {
                    self.apply_to_generation(generation, cmd);
                }
            }
            self.pending_mirror_len = 0;
        }
        Ok(generation)
    }

    /// Apply one local O(1) edit and queue it to replay on the other generation.
    #[inline]
    pub fn apply(&mut self, cmd: Cmd) {
        let generation = self.write_gen;
        self.apply_to_generation(generation, cmd);
        if !self.mirror_overflow {
            if self.pending_mirror_len < self.pending_mirror.len() {
                self.pending_mirror[self.pending_mirror_len] = Some(cmd);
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
            | Cmd::Hide(handle) => handle,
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
        let len = self.active as usize * core::mem::size_of::<Shingle>();
        unsafe {
            core::slice::from_raw_parts(self.generations[generation].as_ptr().cast::<u8>(), len)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{Handle, rgba};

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
}
