//! Fixed-point CPU scoring for the prepared GNA 3.0 acoustic model.

use core::arch::x86_64::{_mm256_loadu_si256, _mm256_setzero_si256, _mm256_storeu_si256};

#[cfg(target_os = "trueos")]
use crate::turbo::vnni;
#[cfg(not(target_os = "trueos"))]
use crate::vnni;

#[cfg(target_os = "trueos")]
pub(crate) mod enrollment;
#[cfg(target_os = "trueos")]
pub(crate) mod keyword;
mod model;
pub(crate) use model::{FEATURES, Model, PADDED_FEATURES, SCORES};
use model::{HIDDEN, Layer, WORDS_PER_VECTOR};

impl Model {
    #[cfg(not(target_os = "trueos"))]
    pub(crate) fn layer_count(&self) -> usize {
        self.layers.len()
    }

    pub(crate) fn quantize(&self, frame: &[f32; FEATURES], out: &mut [i16; PADDED_FEATURES]) {
        for (sample, &value) in out.iter_mut().zip(frame) {
            let scaled = value * self.input_scale;
            #[cfg(target_os = "trueos")]
            let rounded = libm::roundf(scaled);
            #[cfg(not(target_os = "trueos"))]
            let rounded = scaled.round();
            *sample = rounded as i16;
        }
        out[FEATURES] = 0;
    }

    pub(crate) fn dequantize(&self, score: i32) -> f32 {
        score as f32 / self.output_scale
    }

    /// The executing core must have AVX2, AVX-VNNI and enabled XMM/YMM state.
    pub(crate) unsafe fn score(
        &self,
        features: &[i16; PADDED_FEATURES],
        scores: &mut [i32; SCORES],
    ) {
        let mut activations = [0i16; HIDDEN];
        let mut accum = [0i32; HIDDEN];
        let mut input: &[i16] = features;
        let (last, hidden) = self.layers.split_last().unwrap();
        for layer in hidden {
            unsafe { affine_layer(layer, input, &mut accum) };
            for (activation, &value) in activations.iter_mut().zip(&accum) {
                *activation = model::activate(&layer.activation, value);
            }
            input = &activations;
        }
        unsafe { affine_layer(last, input, scores) };
    }
}

unsafe fn affine_layer(layer: &Layer, input: &[i16], output: &mut [i32]) {
    debug_assert_eq!(input.len(), layer.width);
    debug_assert_eq!(output.len(), layer.biases.len());

    #[cfg(target_os = "trueos")]
    {
        // Keep the YMM region synchronous with no interrupt window or executor
        // handoff. Chunk rows to bound the guard independently of layer size.
        const ROWS_PER_GUARD: usize = 16;
        let weights = layer.weights.chunks(layer.width * ROWS_PER_GUARD);
        let biases = layer.biases.chunks(ROWS_PER_GUARD);
        for ((weights, biases), destination) in
            weights.zip(biases).zip(output.chunks_mut(ROWS_PER_GUARD))
        {
            x86_64::instructions::interrupts::without_interrupts(|| unsafe {
                affine(weights, biases, input, destination);
            });
        }
    }
    #[cfg(not(target_os = "trueos"))]
    unsafe {
        affine(&layer.weights, &layer.biases, input, output);
    }
}

#[inline(never)]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn affine(weights: &[i16], biases: &[i32], input: &[i16], output: &mut [i32]) {
    for ((weights, &bias), result) in weights.chunks_exact(input.len()).zip(biases).zip(output) {
        let mut dots = _mm256_setzero_si256();
        for (features, coefficients) in input
            .chunks_exact(WORDS_PER_VECTOR)
            .zip(weights.chunks_exact(WORDS_PER_VECTOR))
        {
            // SAFETY: both slices have all 16 words required by the unaligned load.
            let x = unsafe { _mm256_loadu_si256(features.as_ptr().cast()) };
            let w = unsafe { _mm256_loadu_si256(coefficients.as_ptr().cast()) };
            dots = unsafe { vnni::dpwssd_256(dots, x, w) };
        }
        let mut lanes = [0i32; 8];
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), dots) };
        // Grouping one on GNA 3.0 fits these 144/1024-element rows in one
        // accumulation group. Saturate after the entire dot and bias.
        let sum = lanes.into_iter().map(i64::from).sum::<i64>() + i64::from(bias);
        *result = sum.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    }
}
