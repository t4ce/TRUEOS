//! Personalized single-keyword spotting over RTP PCM on a VNNI-enabled core.

use alloc::vec::Vec;
use core::arch::x86_64::{
    _mm256_loadu_si256, _mm256_setzero_si256, _mm256_storeu_si256, _mm256_sub_epi16,
};

#[cfg(target_os = "trueos")]
use crate::turbo::vnni;
#[cfg(not(target_os = "trueos"))]
use crate::vnni;

const HEADER_BYTES: usize = 16;
const MAGIC: &[u8; 8] = b"TOSKWD01";
const MIN_FRAMES: usize = 25;
const MAX_FRAMES: usize = 180;
const BANDS: usize = 24;
const WORDS: usize = 32;
#[cfg(target_os = "trueos")]
pub(crate) const MAX_TEMPLATE_BYTES: usize = HEADER_BYTES + MAX_FRAMES * WORDS * 2;
const MAX_FEATURE: i16 = 512;
const MAX_DISTANCE: u32 = 4 * (MAX_FEATURE as u32) * (MAX_FEATURE as u32);
const HOP: usize = 160;
const WINDOW: usize = 400;
const FFT: usize = 512;
const HOP_RTP: u64 = 3 * HOP as u64;
const WINDOW_RTP: u64 = 3 * WINDOW as u64;
const LOOKAHEAD: u64 = 10 * HOP_RTP;
const WARP_PENALTY: u32 = 512;

// Triangular, equally mel-spaced filters spanning 80 Hz to 7.5 kHz at 16 kHz.
const BAND_BINS: [usize; BANDS + 2] = [
    3, 5, 8, 11, 14, 18, 21, 26, 31, 36, 42, 48, 55, 62, 71, 80, 90, 101, 113, 127, 142, 158, 175,
    195, 216, 240,
];
// Symmetric Hamming-windowed low-pass at 7.2 kHz on a 48 kHz input, Q15.
const DECIMATOR: [i32; 21] = [
    0, 96, 208, 124, -406, -1125, -1044, 869, 4518, 8236, 9816, 8236, 4518, 869, -1044, -1125,
    -406, 124, 208, 96, 0,
];

type Spectrum = [i16; WORDS];

pub(crate) struct Detection {
    pub(crate) start_sample: u64,
    pub(crate) end_sample: u64,
    pub(crate) distance: u32,
}

pub(crate) struct Detector {
    template: Vec<Spectrum>,
    frontend: Frontend,
    previous: Vec<Alignment>,
    current: Vec<Alignment>,
    distances: Vec<u32>,
    threshold: u32,
    pending: Option<Pending>,
    resume_sample: u64,
    #[cfg(not(target_os = "trueos"))]
    best_distance: Option<u32>,
}

impl Detector {
    pub(crate) fn load(bytes: &[u8]) -> Result<Self, &'static str> {
        let header = bytes
            .get(..HEADER_BYTES)
            .ok_or("truncated keyword template header")?;
        if &header[..8] != MAGIC {
            return Err("unsupported keyword template");
        }
        let frames = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        let threshold = u32::from_le_bytes(header[12..16].try_into().unwrap());
        if !(MIN_FRAMES..=MAX_FRAMES).contains(&frames)
            || !(1..=MAX_DISTANCE).contains(&threshold)
            || bytes.len() != HEADER_BYTES + frames * WORDS * 2
        {
            return Err("invalid keyword template dimensions or threshold");
        }
        let mut template = allocate(frames, [0; WORDS])?;
        for (frame, row) in template
            .iter_mut()
            .zip(bytes[HEADER_BYTES..].chunks_exact(WORDS * 2))
        {
            for (coefficient, word) in frame.iter_mut().zip(row.chunks_exact(2)) {
                *coefficient = i16::from_le_bytes(word.try_into().unwrap());
            }
            if frame[..BANDS]
                .iter()
                .any(|&value| !(-MAX_FEATURE..=MAX_FEATURE).contains(&value))
                || frame[BANDS..].iter().any(|&value| value != 0)
            {
                return Err("invalid keyword template coefficients");
            }
        }
        Ok(Self {
            template,
            frontend: Frontend::new(),
            previous: allocate(frames, Alignment::EMPTY)?,
            current: allocate(frames, Alignment::EMPTY)?,
            distances: allocate(frames, 0)?,
            threshold,
            pending: None,
            resume_sample: 0,
            #[cfg(not(target_os = "trueos"))]
            best_distance: None,
        })
    }

    pub(crate) fn threshold(&self) -> u32 {
        self.threshold
    }

    pub(crate) fn reset(&mut self) {
        self.frontend.reset();
        self.previous.fill(Alignment::EMPTY);
        self.pending = None;
        self.resume_sample = 0;
        #[cfg(not(target_os = "trueos"))]
        {
            self.best_distance = None;
        }
    }

    /// Feed one contiguous stereo RTP L16 frame at 48 kHz. Reset after a gap.
    ///
    /// The caller must admit AVX2, AVX-VNNI and XMM/YMM state on the executor AP.
    pub(crate) unsafe fn push_pcm48(
        &mut self,
        frame: [i16; 2],
        source_sample: u64,
    ) -> Option<Detection> {
        let feature = self.frontend.push(frame, source_sample)?;
        let start = feature.end_sample.saturating_sub(WINDOW_RTP);
        if start < self.resume_sample {
            return None;
        }
        // SAFETY: the caller checked the core and the template and frontend
        // bound the difference to 1024 per word.
        unsafe { distances(&feature.spectrum, &self.template, &mut self.distances) };
        let mut left = Alignment::EMPTY;
        let mut diagonal = Alignment::EMPTY;
        for (index, ((current, &above), &cost)) in self
            .current
            .iter_mut()
            .zip(&self.previous)
            .zip(&self.distances)
            .enumerate()
        {
            let from_diagonal = diagonal.advance(cost, 0, start, index);
            let from_above = above.advance(cost, 1, start, index);
            let from_left = left.advance(cost, -1, start, index);
            let initial = if index == 0 && feature.power >= 900 {
                Alignment {
                    cost,
                    start,
                    steps: 1,
                    stretch: 0,
                }
            } else {
                Alignment::EMPTY
            };
            *current = [from_diagonal, from_above, from_left, initial]
                .into_iter()
                .min_by_key(|path| path.cost)
                .unwrap();
            diagonal = above;
            left = *current;
        }
        core::mem::swap(&mut self.previous, &mut self.current);
        let duration = (self.template.len() as u64 - 1) * HOP_RTP + WINDOW_RTP;
        let aligned = feature.end_sample - left.start;
        if left.steps != 0 && aligned >= duration * 7 / 10 && aligned <= duration * 14 / 10 {
            let distance = left.cost / u32::from(left.steps);
            #[cfg(not(target_os = "trueos"))]
            {
                self.best_distance = Some(
                    self.best_distance
                        .map_or(distance, |best| best.min(distance)),
                );
            }
            if distance <= self.threshold {
                let detection = Detection {
                    start_sample: left.start,
                    end_sample: feature.end_sample,
                    distance,
                };
                match &mut self.pending {
                    Some(pending) if distance < pending.detection.distance => {
                        pending.detection = detection
                    }
                    Some(_) => {}
                    None => {
                        self.pending = Some(Pending {
                            detection,
                            report_at: feature.end_sample.saturating_add(LOOKAHEAD),
                        });
                    }
                }
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| feature.end_sample >= pending.report_at)
        {
            let detection = self.pending.take().unwrap().detection;
            self.previous.fill(Alignment::EMPTY);
            self.resume_sample = detection.end_sample;
            return Some(detection);
        }
        None
    }

    #[cfg(not(target_os = "trueos"))]
    pub(crate) fn best_distance(&self) -> Option<u32> {
        self.best_distance
    }
}

fn allocate<T: Clone>(size: usize, value: T) -> Result<Vec<T>, &'static str> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(size)
        .map_err(|_| "keyword template allocation failed")?;
    buffer.resize(size, value);
    Ok(buffer)
}

struct Pending {
    detection: Detection,
    report_at: u64,
}

#[derive(Clone, Copy)]
struct Alignment {
    cost: u32,
    start: u64,
    steps: u16,
    stretch: i8,
}

impl Alignment {
    const EMPTY: Self = Self {
        cost: u32::MAX,
        start: 0,
        steps: 0,
        stretch: 0,
    };

    fn advance(self, cost: u32, direction: i8, frame_start: u64, index: usize) -> Self {
        if self.steps == 0 {
            return Self::EMPTY;
        }
        let stretch = if direction != 0 && self.stretch.signum() == direction {
            self.stretch + direction
        } else {
            direction
        };
        let observed = (frame_start - self.start) / HOP_RTP + 1;
        let expected = index as u64 + 1;
        if stretch.abs() > 2 || observed * 3 > expected * 5 + 6 || expected * 3 > observed * 5 + 6 {
            return Self::EMPTY;
        }
        let penalty = u32::from(direction != 0) * WARP_PENALTY;
        Self {
            cost: self.cost + cost + penalty,
            steps: self.steps + 1,
            stretch,
            ..self
        }
    }
}

unsafe fn distances(input: &Spectrum, template: &[Spectrum], output: &mut [u32]) {
    #[cfg(target_os = "trueos")]
    for (reference, destination) in template.chunks(16).zip(output.chunks_mut(16)) {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            vnni_distances(input, reference, destination)
        });
    }
    #[cfg(not(target_os = "trueos"))]
    unsafe {
        vnni_distances(input, template, output);
    }
}

#[inline(never)]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn vnni_distances(input: &Spectrum, template: &[Spectrum], output: &mut [u32]) {
    let (a, b) = unsafe {
        (
            _mm256_loadu_si256(input.as_ptr().cast()),
            _mm256_loadu_si256(input.as_ptr().add(16).cast()),
        )
    };
    for (reference, distance) in template.iter().zip(output) {
        let d0 = _mm256_sub_epi16(a, unsafe { _mm256_loadu_si256(reference.as_ptr().cast()) });
        let d1 = _mm256_sub_epi16(b, unsafe {
            _mm256_loadu_si256(reference.as_ptr().add(16).cast())
        });
        let squares =
            unsafe { vnni::dpwssd_256(vnni::dpwssd_256(_mm256_setzero_si256(), d0, d0), d1, d1) };
        let mut lanes = [0u32; 8];
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), squares) };
        *distance = lanes.into_iter().sum::<u32>() / BANDS as u32;
    }
}

struct Feature {
    spectrum: Spectrum,
    end_sample: u64,
    power: u32,
}

struct Frontend {
    taps: [i32; DECIMATOR.len() * 2],
    filter_cursor: usize,
    filter_fill: usize,
    decimate_phase: usize,
    samples: [i16; WINDOW],
    cursor: usize,
    until_feature: usize,
    hann: [i32; WINDOW],
    roots: [(i32, i32); FFT / 2],
}

impl Frontend {
    fn new() -> Self {
        let mut hann = [0; WINDOW];
        let mut roots = [(0, 0); FFT / 2];
        // Successive complex rotations in Q30. Their real parts also give the
        // Hann taper. The FFT uses Q15 twiddles after the initialization.
        rotations(&mut hann, (1_073_608_694, -16_907_870), |real, _| {
            ((1 << 30) - real) >> 16
        });
        rotations(&mut roots, (1_073_660_973, -13_176_464), |real, imag| {
            (real >> 15, imag >> 15)
        });
        Self {
            taps: [0; DECIMATOR.len() * 2],
            filter_cursor: 0,
            filter_fill: 0,
            decimate_phase: 0,
            samples: [0; WINDOW],
            cursor: 0,
            until_feature: WINDOW,
            hann,
            roots,
        }
    }

    fn reset(&mut self) {
        self.filter_cursor = 0;
        self.filter_fill = 0;
        self.decimate_phase = 0;
        self.cursor = 0;
        self.until_feature = WINDOW;
    }

    fn push(&mut self, frame: [i16; 2], source_sample: u64) -> Option<Feature> {
        let cursor = self.filter_cursor;
        let sample = (i32::from(frame[0]) + i32::from(frame[1])) / 2;
        self.taps[cursor] = sample;
        self.taps[cursor + DECIMATOR.len()] = sample;
        self.filter_cursor = (cursor + 1) % DECIMATOR.len();
        if self.filter_fill < DECIMATOR.len() {
            self.filter_fill += 1;
            return None;
        }
        self.decimate_phase = (self.decimate_phase + 1) % 3;
        if self.decimate_phase != 0 {
            return None;
        }
        let filtered = self.taps[self.filter_cursor..][..DECIMATOR.len()]
            .iter()
            .zip(DECIMATOR)
            .map(|(&sample, weight)| sample * weight)
            .sum::<i32>();
        self.samples[self.cursor] = (filtered >> 15).clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        self.cursor = (self.cursor + 1) % WINDOW;
        self.until_feature -= 1;
        if self.until_feature != 0 {
            return None;
        }
        self.until_feature = HOP;
        let end_sample = source_sample - (DECIMATOR.len() / 2) as u64 + 3;
        Some(self.feature(end_sample))
    }

    fn feature(&self, end_sample: u64) -> Feature {
        let mut bins = [(0i32, 0i32); FFT];
        let mut previous = i32::from(self.samples[self.cursor]);
        let mut power = 0u64;
        let samples = self.samples[self.cursor..]
            .iter()
            .chain(&self.samples[..self.cursor]);
        for (index, (&sample, &weight)) in samples.zip(&self.hann).enumerate() {
            let sample = i32::from(sample);
            power += (sample * sample) as u64;
            let emph = sample - (previous * 15 / 16);
            previous = sample;
            let bit_reversed = index.reverse_bits() >> (usize::BITS - FFT.ilog2());
            bins[bit_reversed].0 = ((i64::from(emph) * i64::from(weight)) >> 15) as i32;
        }
        for width in [2, 4, 8, 16, 32, 64, 128, 256, FFT] {
            let half = width / 2;
            for batch in bins.chunks_exact_mut(width) {
                let (low, high) = batch.split_at_mut(half);
                for (offset, (a, b)) in low.iter_mut().zip(high).enumerate() {
                    let t = rotate(*b, self.roots[offset * FFT / width], 15);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
        }
        let mut energy = [0u64; BAND_BINS[BANDS + 1]];
        for (power, (real, imag)) in energy.iter_mut().zip(bins) {
            let (real, imag) = (i64::from(real), i64::from(imag));
            *power = (real * real + imag * imag) as u64;
        }
        let mut logs = [0i32; BANDS];
        for (band, log) in logs.iter_mut().enumerate() {
            let [low, center, high] = BAND_BINS[band..band + 3].try_into().unwrap();
            let rising = energy[low..center]
                .iter()
                .enumerate()
                .map(|(i, &bin)| bin * (i as u64) / (center - low) as u64);
            let falling = energy[center..high]
                .iter()
                .enumerate()
                .map(|(i, &bin)| bin * (high - center - i) as u64 / (high - center) as u64);
            let band_power = 2 * rising.chain(falling).sum::<u64>() / (high - low) as u64;
            *log = log2_q6(band_power.max(1));
        }
        let peak = *logs.iter().max().unwrap();
        for log in &mut logs {
            *log = (*log).max(peak - 640);
        }
        let mean = logs.iter().sum::<i32>() / BANDS as i32;
        let mut spectrum = [0; WORDS];
        for (target, log) in spectrum.iter_mut().zip(logs) {
            *target = (log - mean).clamp(-i32::from(MAX_FEATURE), i32::from(MAX_FEATURE)) as i16;
        }
        Feature {
            spectrum,
            end_sample,
            power: (power / WINDOW as u64) as u32,
        }
    }
}

fn rotate((ar, ai): (i32, i32), (br, bi): (i32, i32), fraction: u32) -> (i32, i32) {
    let (ar, ai, br, bi) = (i64::from(ar), i64::from(ai), i64::from(br), i64::from(bi));
    (
        ((ar * br - ai * bi) >> fraction) as i32,
        ((ar * bi + ai * br) >> fraction) as i32,
    )
}

fn rotations<T>(out: &mut [T], root: (i32, i32), map: impl Fn(i32, i32) -> T) {
    let mut angle = (1 << 30, 0);
    for value in out {
        *value = map(angle.0, angle.1);
        angle = rotate(angle, root, 30);
    }
}

fn log2_q6(value: u64) -> i32 {
    let exponent = value.ilog2();
    let fraction = (value << value.leading_zeros()) >> 57;
    (exponent as i32) * 64 + (fraction as i32 - 64)
}

/// Build the same deterministic front-end features as the live kernel.
#[cfg(not(target_os = "trueos"))]
pub(crate) fn enroll(pcm: &[[i16; 2]], threshold: u32) -> Result<Vec<u8>, &'static str> {
    if pcm.len() > 48_000 * 3 || !(1..=MAX_DISTANCE).contains(&threshold) {
        return Err("enrollment needs a short isolated word and a valid threshold");
    }
    let mut frontend = Frontend::new();
    let features: Vec<_> = pcm
        .iter()
        .enumerate()
        .filter_map(|(index, &frame)| frontend.push(frame, index as u64))
        .collect();
    let peak = features
        .iter()
        .map(|feature| feature.power)
        .max()
        .unwrap_or(0);
    let voice_floor = (peak / 225).max(900);
    let onset = features
        .iter()
        .position(|feature| feature.power >= voice_floor)
        .ok_or("enrollment does not contain audible speech")?;
    let offset = features
        .iter()
        .rposition(|feature| feature.power >= voice_floor)
        .unwrap();
    let features = &features[onset.saturating_sub(1)..=(offset + 1).min(features.len() - 1)];
    if !(MIN_FRAMES..=MAX_FRAMES).contains(&features.len()) {
        return Err("enrollment must contain 250 ms to 1.8 s of features");
    }
    let mut template = Vec::with_capacity(HEADER_BYTES + features.len() * WORDS * 2);
    template.extend(MAGIC);
    template.extend((features.len() as u32).to_le_bytes());
    template.extend(threshold.to_le_bytes());
    for feature in features {
        for coefficient in feature.spectrum {
            template.extend(coefficient.to_le_bytes());
        }
    }
    Ok(template)
}
