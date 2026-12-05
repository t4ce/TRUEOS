//! One GNA 3.0 affine layer for all enrolled spectral distances.

use alloc::vec::Vec;

use super::Device;

const BANDS: usize = 24;
const WORDS: usize = 32;
const MAX_FEATURE: i16 = 512;
const MAX_SQUARED_DISTANCE: i32 = BANDS as i32 * (2 * MAX_FEATURE as i32).pow(2);
const INPUT: usize = 128;
const INPUT_BYTES: usize = WORDS * size_of::<i16>();
const WEIGHTS: usize = INPUT + INPUT_BYTES;
const TENSOR_ALIGNMENT: usize = 64;

pub(crate) struct Model {
    arena: Vec<u8>,
    output: usize,
    distances: Vec<u32>,
}

pub(crate) async fn probe(device: &mut Device) -> Result<(), &'static str> {
    let mut input = [0; WORDS];
    input[..4].copy_from_slice(&[512, -512, 16, -24]);
    let references = [input, input.map(|value| -value), [0; WORDS]];
    let mut model = Model::new(references.len(), references.iter())?;
    model.measure(device, &input).await?;

    let norm = spectrum_norm(&input)?;
    for (reference, output) in references.iter().zip(model.raw_outputs()) {
        let expected = input
            .iter()
            .zip(reference)
            .map(|(&left, &right)| i32::from(left.abs_diff(right)).pow(2))
            .sum::<i32>();
        if i32::from_le_bytes(output.try_into().unwrap()).checked_add(norm) != Some(expected) {
            return Err("GNA keyword affine probe did not match software");
        }
    }
    Ok(())
}

impl Model {
    pub(crate) fn new<'a>(
        count: usize,
        mut references: impl Iterator<Item = &'a [i16; WORDS]>,
    ) -> Result<Self, &'static str> {
        if !(1..=usize::from(u16::MAX)).contains(&count) {
            return Err("invalid GNA keyword template frame count");
        }
        let biases = WEIGHTS + count * INPUT_BYTES;
        let output = (biases + count * size_of::<i32>()).next_multiple_of(TENSOR_ALIGNMENT);
        let arena_len = (output + count * size_of::<i32>()).next_multiple_of(TENSOR_ALIGNMENT);
        let mut arena = Vec::new();
        arena
            .try_reserve_exact(arena_len)
            .map_err(|_| "GNA keyword arena allocation failed")?;
        arena.resize(arena_len, 0);

        // GNA3 affine opcode 0, signed i16 inputs and weights, i32 biases and sums.
        // There is one group and one iteration with no activation function.
        arena[1] = 0x0a;
        arena[2..4].copy_from_slice(&(WORDS as u16).to_le_bytes());
        arena[4..6].copy_from_slice(&(count as u16).to_le_bytes());
        arena[6..8].copy_from_slice(&[1, 1]);
        arena[8..10].copy_from_slice(&(WORDS as u16).to_le_bytes());
        arena[0x0b] = 3;
        for (index, address) in [INPUT, output, output, 0, WEIGHTS, biases]
            .into_iter()
            .enumerate()
        {
            let offset = 0x20 + index * size_of::<u32>();
            arena[offset..offset + size_of::<u32>()]
                .copy_from_slice(&(address as u32).to_le_bytes());
        }

        let (weights, bias_data) = arena[WEIGHTS..output].split_at_mut(biases - WEIGHTS);
        for (row, bias) in weights
            .chunks_exact_mut(INPUT_BYTES)
            .zip(bias_data.chunks_exact_mut(size_of::<i32>()))
        {
            let reference = references
                .next()
                .ok_or("incorrect GNA keyword template frame count")?;
            let norm = spectrum_norm(reference)?;
            // ||x - r||² = ||x||² + (||r||² - 2x·r). This layer computes the
            // parenthesized term. The host adds the input norm after scoring.
            for (weight, &coefficient) in row.chunks_exact_mut(size_of::<i16>()).zip(reference) {
                weight.copy_from_slice(&(-2 * coefficient).to_le_bytes());
            }
            bias.copy_from_slice(&norm.to_le_bytes());
        }
        if references.next().is_some() {
            return Err("incorrect GNA keyword template frame count");
        }

        let mut distances = Vec::new();
        distances
            .try_reserve_exact(count)
            .map_err(|_| "GNA keyword distances allocation failed")?;
        distances.resize(count, 0);
        Ok(Self {
            arena,
            output,
            distances,
        })
    }

    pub(crate) async fn measure(
        &mut self,
        device: &mut Device,
        input: &[i16; WORDS],
    ) -> Result<&[u32], &'static str> {
        let norm = self.prepare_input(input)?;
        let output = self.output..self.output + self.distances.len() * size_of::<i32>();
        // SAFETY: Model::new builds the sole descriptor and all tensor addresses
        // from bounded dimensions. Only input and output tensor bytes vary here.
        unsafe { device.score(&mut self.arena, 0, 1, output).await? };
        self.read_distances(norm)
    }

    fn prepare_input(&mut self, input: &[i16; WORDS]) -> Result<i32, &'static str> {
        let norm = spectrum_norm(input)?;
        for (word, &coefficient) in self.arena[INPUT..WEIGHTS]
            .chunks_exact_mut(size_of::<i16>())
            .zip(input)
        {
            word.copy_from_slice(&coefficient.to_le_bytes());
        }
        // An unwritten output row must fail validation even after a successful score.
        for word in self.arena[self.output..]
            .chunks_exact_mut(size_of::<i32>())
            .take(self.distances.len())
        {
            word.copy_from_slice(&i32::MIN.to_le_bytes());
        }
        Ok(norm)
    }

    fn read_distances(&mut self, norm: i32) -> Result<&[u32], &'static str> {
        let outputs = self.arena[self.output..].chunks_exact(size_of::<i32>());
        for (distance, value) in self.distances.iter_mut().zip(outputs) {
            let affine = i32::from_le_bytes(value.try_into().unwrap());
            let squared = affine
                .checked_add(norm)
                .filter(|value| (0..=MAX_SQUARED_DISTANCE).contains(value))
                .ok_or("invalid GNA keyword distance")?;
            *distance = squared as u32 / BANDS as u32;
        }
        Ok(&self.distances)
    }

    fn raw_outputs(&self) -> impl Iterator<Item = &[u8]> {
        self.arena[self.output..]
            .chunks_exact(size_of::<i32>())
            .take(self.distances.len())
    }
}

fn spectrum_norm(spectrum: &[i16; WORDS]) -> Result<i32, &'static str> {
    if spectrum[..BANDS]
        .iter()
        .any(|value| !(-MAX_FEATURE..=MAX_FEATURE).contains(value))
        || spectrum[BANDS..].iter().any(|&value| value != 0)
    {
        return Err("invalid GNA keyword spectrum");
    }
    Ok(spectrum[..BANDS]
        .iter()
        .map(|&coefficient| i32::from(coefficient).pow(2))
        .sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_affine_distances_match_direct_squared_differences() {
        let opposite = |value| core::array::from_fn(|i| if i < 24 { value } else { 0 });
        let mixed = core::array::from_fn(|i| if i < 24 { (i as i16 - 12) * 31 } else { 0 });
        let references = [opposite(-512), opposite(512), [0; 32], mixed];
        let mut model = Model::new(references.len(), references.iter()).unwrap();
        assert_eq!(&model.arena[..12], &[0, 10, 32, 0, 4, 0, 1, 1, 32, 0, 0, 3]);
        let offset = |index: usize| {
            let start = 0x20 + index * 4;
            u32::from_le_bytes(model.arena[start..start + 4].try_into().unwrap()) as usize
        };
        let (input, output, weights, biases) = (offset(0), offset(1), offset(4), offset(5));
        assert_eq!(output, offset(2));
        for tensor in [input, output, weights, biases] {
            assert_eq!(tensor % 64, 0);
        }

        for sample in references {
            let norm = model.prepare_input(&sample).unwrap();
            assert!(model.read_distances(norm).is_err());
            let expected = references.map(|reference| {
                reference
                    .iter()
                    .zip(sample)
                    .map(|(&left, right)| u32::from(left.abs_diff(right)).pow(2))
                    .sum::<u32>()
                    / 24
            });
            for row in 0..references.len() {
                let bias_at = biases + row * 4;
                let bias =
                    i32::from_le_bytes(model.arena[bias_at..bias_at + 4].try_into().unwrap());
                let read_word = |offset: usize| {
                    i16::from_le_bytes(model.arena[offset..offset + 2].try_into().unwrap()) as i32
                };
                let score = (0..32).fold(bias, |sum, word| {
                    sum + read_word(input + word * 2) * read_word(weights + (row * 32 + word) * 2)
                });
                model.arena[output + row * 4..output + row * 4 + 4]
                    .copy_from_slice(&score.to_le_bytes());
            }
            assert_eq!(model.read_distances(norm).unwrap(), &expected);
        }
    }

    #[test]
    fn rejects_invalid_rows_before_building_a_model() {
        let valid = [0; 32];
        let mut nonzero_padding = valid;
        nonzero_padding[24] = 1;
        assert!(Model::new(0, core::iter::empty()).is_err());
        assert!(Model::new(2, [&valid].into_iter()).is_err());
        assert!(Model::new(1, [&valid, &valid].into_iter()).is_err());
        assert!(Model::new(1, [&nonzero_padding].into_iter()).is_err());
    }
}
