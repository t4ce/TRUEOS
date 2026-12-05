//! Personalized single-keyword spotting over RTP PCM.

use alloc::vec::Vec;
#[cfg(not(target_os = "trueos"))]
use core::arch::x86_64::{
    _mm256_loadu_si256, _mm256_setzero_si256, _mm256_storeu_si256, _mm256_sub_epi16,
};

#[cfg(target_os = "trueos")]
use super::gna::{Device, keyword_affine::Model};
#[cfg(not(target_os = "trueos"))]
use crate::vnni;

const HEADER_BYTES: usize = 16;
const MAGIC: &[u8; 8] = b"TOSKWD01";
const BANK_MAGIC: &[u8; 8] = b"TOSKWB01";
const BANK_HEADER_BYTES: usize = 12;
pub(crate) const MAX_TEMPLATES: usize = 8;
const MIN_FRAMES: usize = 25;
const MAX_FRAMES: usize = 180;
const BANDS: usize = 24;
const WORDS: usize = 32;
const MAX_TEMPLATE_BYTES: usize = HEADER_BYTES + MAX_FRAMES * WORDS * 2;
pub(crate) const MAX_ENROLLMENT_BYTES: usize =
    BANK_HEADER_BYTES + MAX_TEMPLATES * (4 + MAX_TEMPLATE_BYTES);
const MAX_FEATURE: i16 = 512;
const MAX_DISTANCE: u32 = 4 * (MAX_FEATURE as u32) * (MAX_FEATURE as u32);
const HOP: usize = 160;
const WINDOW: usize = 400;
const FFT: usize = 512;
const HOP_RTP: u64 = 3 * HOP as u64;
const WINDOW_RTP: u64 = 3 * WINDOW as u64;
const LOOKAHEAD: u64 = 10 * HOP_RTP;
const WARP_PENALTY: u32 = 512;
const VOICE_POWER_FLOOR: u32 = 900;
pub(crate) const MAX_SAMPLE_FRAMES: usize = 48_000 * 3;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Detection {
    pub(crate) start_sample: u64,
    pub(crate) end_sample: u64,
    pub(crate) distance: u32,
    pub(crate) threshold: u32,
    pub(crate) template_index: usize,
}

struct Template {
    spectra: Vec<Spectrum>,
    previous: Vec<Alignment>,
    current: Vec<Alignment>,
    distances: Vec<u32>,
    threshold: u32,
    best_distance: Option<u32>,
}

impl Template {
    fn new(spectra: Vec<Spectrum>, threshold: u32) -> Result<Self, &'static str> {
        validate_threshold(threshold)?;
        validate_spectra(&spectra)?;
        let frames = spectra.len();
        Ok(Self {
            spectra,
            previous: allocate(frames, Alignment::EMPTY)?,
            current: allocate(frames, Alignment::EMPTY)?,
            distances: allocate(frames, 0)?,
            threshold,
            best_distance: None,
        })
    }

    fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        let header = bytes
            .get(..HEADER_BYTES)
            .ok_or("truncated keyword template header")?;
        if &header[..8] != MAGIC {
            return Err("unsupported keyword template");
        }
        let frames = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        let threshold = u32::from_le_bytes(header[12..16].try_into().unwrap());
        if !(MIN_FRAMES..=MAX_FRAMES).contains(&frames)
            || bytes.len() != HEADER_BYTES + frames * WORDS * 2
        {
            return Err("invalid keyword template dimensions");
        }
        let mut spectra = allocate(frames, [0; WORDS])?;
        for (frame, row) in spectra
            .iter_mut()
            .zip(bytes[HEADER_BYTES..].chunks_exact(WORDS * 2))
        {
            for (coefficient, word) in frame.iter_mut().zip(row.chunks_exact(2)) {
                *coefficient = i16::from_le_bytes(word.try_into().unwrap());
            }
        }
        Self::new(spectra, threshold)
    }

    fn align(
        &mut self,
        feature: &Feature,
        start: u64,
        can_start: bool,
        measure: &mut impl FnMut(&Spectrum, &[Spectrum], &mut [u32]),
    ) -> Option<(u64, u32)> {
        measure(&feature.spectrum, &self.spectra, &mut self.distances);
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
            let initial = if index == 0 && can_start {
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
                .fold(Alignment::EMPTY, |best, path| {
                    if path.is_better_than(best) {
                        path
                    } else {
                        best
                    }
                });
            diagonal = above;
            left = *current;
        }
        core::mem::swap(&mut self.previous, &mut self.current);
        let observed = feature.end_sample.saturating_sub(left.start);
        if left.steps == 0 || !self.accepts_duration(observed) {
            return None;
        }
        let distance = left.cost / u32::from(left.steps);
        self.best_distance = Some(
            self.best_distance
                .map_or(distance, |best| best.min(distance)),
        );
        Some((left.start, distance))
    }

    fn accepts_duration(&self, observed: u64) -> bool {
        let expected = (self.spectra.len() as u64 - 1) * HOP_RTP + WINDOW_RTP;
        (expected * 7 / 10..=expected * 14 / 10).contains(&observed)
    }
}

pub(crate) struct Detector {
    templates: Vec<Template>,
    frontend: Frontend,
    pending: Option<Pending>,
    resume_sample: u64,
    last_sample: Option<u64>,
}

impl Detector {
    pub(crate) fn load(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut templates = Vec::new();
        if bytes.starts_with(MAGIC) {
            templates
                .try_reserve_exact(1)
                .map_err(|_| "keyword template allocation failed")?;
            templates.push(Template::decode(bytes)?);
        } else {
            let header = bytes
                .get(..BANK_HEADER_BYTES)
                .ok_or("truncated keyword bank header")?;
            if !header.starts_with(BANK_MAGIC) || bytes.len() > MAX_ENROLLMENT_BYTES {
                return Err("unsupported keyword bank");
            }
            let count = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
            reserve_templates(&mut templates, count)?;
            let mut remaining = &bytes[BANK_HEADER_BYTES..];
            for _ in 0..count {
                let length = remaining.get(..4).ok_or("truncated keyword bank length")?;
                let length = u32::from_le_bytes(length.try_into().unwrap()) as usize;
                let (template, tail) = remaining[4..]
                    .split_at_checked(length)
                    .ok_or("truncated keyword bank entry")?;
                push_template(&mut templates, Template::decode(template)?)?;
                remaining = tail;
            }
            if !remaining.is_empty() {
                return Err("trailing data in keyword bank");
            }
        }
        Ok(Self::new(templates))
    }

    /// Encode the validated templates and thresholds without persisting matcher state.
    #[cfg(any(test, target_os = "trueos"))]
    pub(crate) fn encode_bank(&self) -> Result<Vec<u8>, &'static str> {
        let count = self.templates.len();
        if !(1..=MAX_TEMPLATES).contains(&count) {
            return Err("keyword enrollment requires one to eight distinct examples");
        }
        let size = BANK_HEADER_BYTES
            + self
                .templates
                .iter()
                .map(|template| 4 + encoded_template_len(&template.spectra))
                .sum::<usize>();
        let mut bank = Vec::new();
        bank.try_reserve_exact(size)
            .map_err(|_| "keyword bank allocation failed")?;
        bank.extend(BANK_MAGIC);
        bank.extend((count as u32).to_le_bytes());
        for template in &self.templates {
            bank.extend((encoded_template_len(&template.spectra) as u32).to_le_bytes());
            append_encoded_template(&mut bank, &template.spectra, template.threshold);
        }
        Ok(bank)
    }

    #[cfg(target_os = "trueos")]
    pub(crate) fn for_enrollment(capacity: usize) -> Result<Self, &'static str> {
        let mut templates = Vec::new();
        reserve_templates(&mut templates, capacity)?;
        Ok(Self::new(templates))
    }

    #[cfg(target_os = "trueos")]
    pub(crate) fn add_sample(
        &mut self,
        pcm: &[[i16; 2]],
        threshold: u32,
    ) -> Result<(), &'static str> {
        push_template(
            &mut self.templates,
            Template::new(extract_spectra(pcm)?, threshold)?,
        )
    }

    fn new(templates: Vec<Template>) -> Self {
        Self {
            templates,
            frontend: Frontend::new(),
            pending: None,
            resume_sample: 0,
            last_sample: None,
        }
    }

    pub(crate) fn template_count(&self) -> usize {
        self.templates.len()
    }

    #[cfg(target_os = "trueos")]
    pub(crate) async fn into_gna(self, device: &mut Device) -> Result<GnaDetector, &'static str> {
        let rows = self
            .templates
            .iter()
            .map(|template| template.spectra.len())
            .sum();
        let references = || self.templates.iter().flat_map(|template| &template.spectra);
        let mut model = Model::new(rows, references())?;
        let first = &self
            .templates
            .first()
            .ok_or("Wake word has no templates")?
            .spectra[0];
        let actual = model.measure(device, first).await?;
        if actual
            .iter()
            .zip(references())
            .any(|(&distance, reference)| distance != distance_scalar(first, reference))
        {
            return Err("GNA wake-word model disagrees with the reference distances");
        }
        Ok(GnaDetector {
            detector: self,
            model,
        })
    }

    pub(crate) fn best_distances(&self) -> impl Iterator<Item = Option<u32>> + '_ {
        self.templates.iter().map(|template| template.best_distance)
    }

    pub(crate) fn reset(&mut self) {
        self.frontend.reset();
        self.clear_alignment();
        for template in &mut self.templates {
            template.best_distance = None;
        }
        self.resume_sample = 0;
        self.last_sample = None;
    }

    fn clear_alignment(&mut self) {
        for template in &mut self.templates {
            template.previous.fill(Alignment::EMPTY);
        }
        self.pending = None;
    }

    /// Feed one contiguous stereo RTP L16 frame at 48 kHz. A gap resets alignment.
    ///
    /// The caller must admit AVX2, AVX-VNNI and XMM/YMM state on the executor AP.
    #[cfg(not(target_os = "trueos"))]
    pub(crate) unsafe fn push_pcm48(
        &mut self,
        frame: [i16; 2],
        source_sample: u64,
    ) -> Option<Detection> {
        self.process_pcm48(frame, source_sample, true, |input, template, output| {
            // SAFETY: the caller checked the executor's vector capabilities.
            unsafe { distances(input, template, output) }
        })
    }

    /// Accumulate the best score against each template without emitting or deduplicating hits.
    ///
    /// The caller must admit AVX2, AVX-VNNI and XMM/YMM state on the executor AP.
    #[cfg(not(target_os = "trueos"))]
    pub(crate) unsafe fn score_pcm48(&mut self, frame: [i16; 2], source_sample: u64) {
        self.process_pcm48(frame, source_sample, false, |input, template, output| {
            // SAFETY: the caller checked the executor's vector capabilities.
            unsafe { distances(input, template, output) }
        });
    }

    #[cfg(not(target_os = "trueos"))]
    pub(crate) fn replay_scalar(
        &mut self,
        frame: [i16; 2],
        source_sample: u64,
        report: bool,
    ) -> Option<Detection> {
        self.process_pcm48(frame, source_sample, report, |input, template, output| {
            for (reference, distance) in template.iter().zip(output) {
                *distance = distance_scalar(input, reference);
            }
        })
    }

    #[cfg(not(target_os = "trueos"))]
    fn process_pcm48(
        &mut self,
        frame: [i16; 2],
        source_sample: u64,
        report: bool,
        measure: impl FnMut(&Spectrum, &[Spectrum], &mut [u32]),
    ) -> Option<Detection> {
        let feature = self.push_frame(frame, source_sample)?;
        self.process_feature(feature, report, measure)
    }

    fn push_frame(&mut self, frame: [i16; 2], source_sample: u64) -> Option<Feature> {
        if self
            .last_sample
            .is_some_and(|last| last.checked_add(1) != Some(source_sample))
        {
            self.reset();
        }
        self.last_sample = Some(source_sample);
        self.frontend
            .push(frame, source_sample)
            .filter(|feature| feature.end_sample.saturating_sub(WINDOW_RTP) >= self.resume_sample)
    }

    fn process_feature(
        &mut self,
        feature: Feature,
        report: bool,
        mut measure: impl FnMut(&Spectrum, &[Spectrum], &mut [u32]),
    ) -> Option<Detection> {
        let start = feature.end_sample.saturating_sub(WINDOW_RTP);
        for (index, template) in self.templates.iter_mut().enumerate() {
            let Some((start_sample, distance)) = template.align(
                &feature,
                start,
                feature.power >= VOICE_POWER_FLOOR,
                &mut measure,
            ) else {
                continue;
            };
            if !report || distance > template.threshold {
                continue;
            }
            let detection = Detection {
                start_sample,
                end_sample: feature.end_sample,
                distance,
                threshold: template.threshold,
                template_index: index,
            };
            match &mut self.pending {
                Some(pending)
                    if u64::from(distance) * u64::from(pending.detection.threshold)
                        < u64::from(pending.detection.distance) * u64::from(template.threshold) =>
                {
                    pending.detection = detection;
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
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| feature.end_sample >= pending.report_at)
        {
            let detection = self.pending.take().unwrap().detection;
            self.clear_alignment();
            self.resume_sample = detection.end_sample;
            Some(detection)
        } else {
            None
        }
    }
}

#[cfg(target_os = "trueos")]
pub(crate) struct GnaDetector {
    detector: Detector,
    model: Model,
}

#[cfg(target_os = "trueos")]
impl GnaDetector {
    /// Score one quiet-delimited utterance, using its voiced edges as DTW endpoints.
    pub(crate) async fn match_utterance(
        &mut self,
        device: &mut Device,
        pcm: &[[i16; 2]],
        start_sample: u64,
    ) -> Result<Option<Detection>, &'static str> {
        let analysis = extract_features(pcm, start_sample)?;
        let Ok(features) = voiced_features(&analysis) else {
            return Ok(None);
        };
        let start = features[0].end_sample.saturating_sub(WINDOW_RTP);
        let end = features.last().unwrap().end_sample;
        if !self
            .detector
            .templates
            .iter()
            .any(|template| template.accepts_duration(end - start))
        {
            return Ok(None);
        }
        self.detector.clear_alignment();
        let mut best: Option<Detection> = None;
        for (frame, feature) in features.iter().enumerate() {
            let frame_start = feature.end_sample.saturating_sub(WINDOW_RTP);
            let mut distances = self.model.measure(device, &feature.spectrum).await?;
            let mut measure = |_: &Spectrum, _: &[Spectrum], output: &mut [u32]| {
                let (rows, rest) = distances.split_at(output.len());
                output.copy_from_slice(rows);
                distances = rest;
            };
            for (template_index, template) in self.detector.templates.iter_mut().enumerate() {
                let Some((start_sample, distance)) =
                    template.align(feature, frame_start, frame == 0, &mut measure)
                else {
                    continue;
                };
                if feature.end_sample == end
                    && distance <= template.threshold
                    && best.is_none_or(|hit| distance < hit.distance)
                {
                    best = Some(Detection {
                        start_sample,
                        end_sample: end,
                        distance,
                        threshold: template.threshold,
                        template_index,
                    });
                }
            }
        }
        Ok(best)
    }
}

fn reserve_templates(templates: &mut Vec<Template>, count: usize) -> Result<(), &'static str> {
    if !(1..=MAX_TEMPLATES).contains(&count) {
        return Err("keyword enrollment requires one to eight distinct examples");
    }
    templates
        .try_reserve_exact(count)
        .map_err(|_| "keyword template allocation failed")
}

fn push_template(templates: &mut Vec<Template>, template: Template) -> Result<(), &'static str> {
    if templates
        .iter()
        .any(|other| other.spectra == template.spectra)
    {
        return Err("keyword enrollment examples must be distinct recordings");
    }
    templates.push(template);
    Ok(())
}

fn validate_threshold(threshold: u32) -> Result<(), &'static str> {
    if !(1..=MAX_DISTANCE).contains(&threshold) {
        return Err("invalid keyword distance threshold");
    }
    Ok(())
}

fn distance_scalar(input: &Spectrum, reference: &Spectrum) -> u32 {
    input[..BANDS]
        .iter()
        .zip(&reference[..BANDS])
        .map(|(&left, &right)| {
            let difference = i32::from(left) - i32::from(right);
            (difference * difference) as u32
        })
        .sum::<u32>()
        / BANDS as u32
}

fn validate_spectra(spectra: &[Spectrum]) -> Result<(), &'static str> {
    if !(MIN_FRAMES..=MAX_FRAMES).contains(&spectra.len()) {
        return Err("enrollment requires 25 to 180 speech features at a 10 ms hop");
    }
    for frame in spectra {
        if frame[..BANDS]
            .iter()
            .any(|&value| !(-MAX_FEATURE..=MAX_FEATURE).contains(&value))
            || frame[BANDS..].iter().any(|&value| value != 0)
        {
            return Err("invalid keyword template coefficients");
        }
    }
    // A stationary spectrum, even if loud, supplies no keyword shape.
    if spectra
        .windows(9)
        .filter(|window| distance_scalar(&window[0], &window[8]) >= 24 * 24)
        .take(3)
        .count()
        < 3
    {
        return Err("enrollment has insufficient spectral change");
    }
    Ok(())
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

    fn is_better_than(self, other: Self) -> bool {
        if self.steps == 0 {
            return false;
        }
        if other.steps == 0 {
            return true;
        }
        let left = u64::from(self.cost) * u64::from(other.steps);
        let right = u64::from(other.cost) * u64::from(self.steps);
        (left, self.cost) < (right, other.cost)
    }

    fn advance(self, cost: u32, direction: i8, frame_start: u64, index: usize) -> Self {
        if self.steps == 0 {
            return Self::EMPTY;
        }
        let stretch = if direction != 0 && self.stretch.signum() == direction {
            self.stretch + direction
        } else {
            direction
        };
        let observed = frame_start.saturating_sub(self.start) / HOP_RTP + 1;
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

#[cfg(not(target_os = "trueos"))]
#[inline(never)]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn distances(input: &Spectrum, template: &[Spectrum], output: &mut [u32]) {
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
        let end_sample = source_sample
            .saturating_sub((DECIMATOR.len() / 2) as u64)
            .saturating_add(3);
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

fn extract_features(pcm: &[[i16; 2]], start: u64) -> Result<Vec<Feature>, &'static str> {
    if pcm.len() > MAX_SAMPLE_FRAMES {
        return Err("enrollment requires an isolated word in no more than three seconds");
    }
    let mut features = Vec::new();
    features
        .try_reserve_exact(pcm.len() / HOP / 3)
        .map_err(|_| "keyword feature allocation failed")?;
    let mut frontend = Frontend::new();
    features.extend(
        pcm.iter()
            .enumerate()
            .filter_map(|(index, &frame)| frontend.push(frame, start + index as u64)),
    );
    Ok(features)
}

fn voiced_features(features: &[Feature]) -> Result<&[Feature], &'static str> {
    let peak = features
        .iter()
        .map(|feature| feature.power)
        .max()
        .unwrap_or(0);
    let voice_floor = (peak / 225).max(VOICE_POWER_FLOOR);
    // Two audible hops establish either edge. Ignore one-hop power spikes.
    let audible = |window: &[Feature]| window.iter().all(|feature| feature.power >= voice_floor);
    let onset = features
        .windows(2)
        .position(audible)
        .ok_or("enrollment does not contain sustained audible speech")?;
    let offset = features.windows(2).rposition(audible).unwrap() + 1;
    let features = &features[onset..=offset];
    if features
        .windows(18)
        .any(|window| window.iter().all(|feature| feature.power < voice_floor))
    {
        return Err("enrollment contains separate speech segments");
    }
    Ok(features)
}

fn extract_spectra(pcm: &[[i16; 2]]) -> Result<Vec<Spectrum>, &'static str> {
    let features = extract_features(pcm, 0)?;
    let features = voiced_features(&features)?;
    let mut spectra = Vec::new();
    spectra
        .try_reserve_exact(features.len())
        .map_err(|_| "keyword feature allocation failed")?;
    spectra.extend(features.iter().map(|feature| feature.spectrum));
    validate_spectra(&spectra)?;
    Ok(spectra)
}

fn encoded_template_len(spectra: &[Spectrum]) -> usize {
    HEADER_BYTES + spectra.len() * size_of::<Spectrum>()
}

fn append_encoded_template(bytes: &mut Vec<u8>, spectra: &[Spectrum], threshold: u32) {
    bytes.extend(MAGIC);
    bytes.extend((spectra.len() as u32).to_le_bytes());
    bytes.extend(threshold.to_le_bytes());
    for frame in spectra {
        for coefficient in frame {
            bytes.extend(coefficient.to_le_bytes());
        }
    }
}

/// Encode an isolated speech sample using the same front end as the live detector.
pub(crate) fn enroll(pcm: &[[i16; 2]], threshold: u32) -> Result<Vec<u8>, &'static str> {
    validate_threshold(threshold)?;
    let spectra = extract_spectra(pcm)?;
    let mut template = Vec::new();
    template
        .try_reserve_exact(encoded_template_len(&spectra))
        .map_err(|_| "keyword template allocation failed")?;
    append_encoded_template(&mut template, &spectra, threshold);
    Ok(template)
}

/// Pack separately validated templates for optional, explicit host replay.
#[cfg(not(target_os = "trueos"))]
pub(crate) fn pack_bank(templates: &[Vec<u8>]) -> Result<Vec<u8>, &'static str> {
    if !(1..=MAX_TEMPLATES).contains(&templates.len()) {
        return Err("keyword enrollment requires one to eight distinct examples");
    }
    let mut bank = Vec::new();
    bank.extend(BANK_MAGIC);
    bank.extend((templates.len() as u32).to_le_bytes());
    for template in templates {
        if template.len() > MAX_TEMPLATE_BYTES {
            return Err("oversized keyword template");
        }
        bank.extend((template.len() as u32).to_le_bytes());
        bank.extend(template);
    }
    Detector::load(&bank)?;
    Ok(bank)
}

#[cfg(all(test, not(target_os = "trueos")))]
mod tests {
    use super::*;

    #[test]
    fn enrolled_bank_restores_templates_and_thresholds() {
        let spectra = |offset: i16| {
            (0..MIN_FRAMES)
                .map(|frame| {
                    core::array::from_fn(|band| {
                        if band >= BANDS {
                            0
                        } else if frame % 16 < 8 {
                            180 + offset
                        } else {
                            -180 + offset
                        }
                    })
                })
                .collect()
        };
        let detector = Detector::new(alloc::vec![
            Template::new(spectra(0), 12_000).unwrap(),
            Template::new(spectra(25), 9_000).unwrap(),
        ]);
        let encoded = detector.encode_bank().unwrap();
        let host_templates: Vec<_> = detector
            .templates
            .iter()
            .map(|template| {
                let mut bytes = Vec::new();
                append_encoded_template(&mut bytes, &template.spectra, template.threshold);
                bytes
            })
            .collect();
        assert_eq!(encoded, pack_bank(&host_templates).unwrap());

        let restored = Detector::load(&encoded).unwrap();
        assert_eq!(restored.template_count(), detector.template_count());
        for (stored, original) in restored.templates.iter().zip(&detector.templates) {
            assert_eq!(stored.spectra, original.spectra);
            assert_eq!(stored.threshold, original.threshold);
        }
        assert!(Detector::load(&encoded[..encoded.len() - 1]).is_err());
    }
}
