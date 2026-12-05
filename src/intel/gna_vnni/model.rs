use alloc::vec::Vec;

type Result<T> = core::result::Result<T, &'static str>;

pub(crate) const FEATURES: usize = 143;
pub(crate) const PADDED_FEATURES: usize = 144;
pub(crate) const HIDDEN: usize = 1024;
pub(crate) const SCORES: usize = 3312;
pub(crate) const WORDS_PER_VECTOR: usize = 16;

// The prepared OpenVINO 2023.3 GNAM 2.9 export has two endpoints and five
// fixed-size affine records. This demo accepts that graph and tensor layout.
const OPERATIONS: usize = 0x14c;
const OPERATION_BYTES: usize = 400;
const LAYER_COUNT: usize = 5;
const ARENA: usize = 0x920;
const TENSOR_BYTES: usize = 64;
const I16: u32 = 4;
const I32: u32 = 5;
const PWL: u32 = 13;

pub(crate) struct Model {
    pub(super) input_scale: f32,
    pub(super) output_scale: f32,
    pub(super) layers: Vec<Layer>,
    pub(crate) captured_input: Vec<i16>,
    pub(crate) captured_scores: Vec<i32>,
}

pub(super) struct Layer {
    pub(super) width: usize,
    pub(super) weights: Vec<i16>,
    pub(super) biases: Vec<i32>,
    pub(super) activation: Vec<Segment>,
}

pub(super) struct Segment {
    x_base: i32,
    y_base: i16,
    slope: i16,
}

impl Segment {
    fn start(&self) -> i32 {
        self.x_base & !3
    }

    fn value(&self, x: i32) -> i16 {
        let delta = i64::from(x) - i64::from(self.start());
        let shift = 8 * ((self.x_base & 3) + 1);
        let result = ((delta * i64::from(self.slope)) >> shift) + i64::from(self.y_base);
        result.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
    }
}

pub(super) fn activate(segments: &[Segment], x: i32) -> i16 {
    segments[segments.partition_point(|segment| segment.start() <= x) - 1].value(x)
}

impl Model {
    pub(crate) fn load(blob: &[u8]) -> Result<Self> {
        if blob.len() < ARENA
            || &blob[..12] != b"GNAMD\0\0\0\x02\0\x09\0"
            || u64_at(blob, 0x16) != LAYER_COUNT as u64
            || u32_at(blob, ARENA - 4) != 0
        {
            return Err("expected the five-layer GNAM 2.9 export");
        }
        let arena = (&blob[ARENA..])
            .get(..u64_at(blob, 0x0e) as usize)
            .ok_or("truncated GNAM arena")?;
        let input_scale = f32::from_bits(u32_at(blob, 0x52));
        let output_scale = f32::from_bits(u32_at(blob, 0xd6));
        if !input_scale.is_finite()
            || input_scale <= 0.0
            || !output_scale.is_finite()
            || output_scale <= 0.0
        {
            return Err("invalid GNAM endpoint scales");
        }

        let mut layers = Vec::with_capacity(LAYER_COUNT);
        let mut input_bound = i64::from(i16::MIN.unsigned_abs());
        let mut previous_offset = 0;
        for index in 0..LAYER_COUNT {
            let start = OPERATIONS + index * OPERATION_BYTES;
            let op = &blob[start..start + OPERATION_BYTES];
            if u32_at(op, 0) != 3 || u32_at(op, 4) != 6 || u64_at(op, 392) != 1 {
                return Err("unsupported GNAM affine operation");
            }
            let width = if index == 0 { PADDED_FEATURES } else { HIDDEN };
            let last = index == LAYER_COUNT - 1;
            let rows = if last { SCORES } else { HIDDEN };
            let input_offset = tensor_offset(op, 0, I16, &[width, 1])?;
            let output_offset = tensor_offset(op, 1, if last { I32 } else { I16 }, &[rows, 1])?;
            let weights_offset = tensor_offset(op, 2, I16, &[rows, width])?;
            let biases_offset = tensor_offset(op, 3, I32, &[rows])?;
            if input_offset != previous_offset {
                return Err("non-sequential GNAM affine inputs");
            }
            tensor_offset(op, 5, 0, &[])?;
            previous_offset = output_offset;

            let weights = words(arena, weights_offset, rows * width)?;
            let biases = dwords(arena, biases_offset, rows)?;
            let activation = if last {
                tensor_offset(op, 4, 0, &[])?;
                Vec::new()
            } else {
                let offset = tensor_offset(op, 4, PWL, &[12])?;
                let raw = bytes_at(arena, offset, 12 * 8)?;
                let segments = raw
                    .chunks_exact(8)
                    .map(|part| Segment {
                        x_base: i32::from_le_bytes(part[..4].try_into().unwrap()),
                        y_base: i16::from_le_bytes(part[4..6].try_into().unwrap()),
                        slope: i16::from_le_bytes(part[6..8].try_into().unwrap()),
                    })
                    .collect::<Vec<_>>();
                if segments[0].start() != i32::MIN
                    || segments
                        .windows(2)
                        .any(|pair| pair[0].start() >= pair[1].start())
                {
                    return Err("unsorted GNAM activation segments");
                }
                segments
            };

            // VPDPWSSD wraps each i32 lane. Bound every intermediate sum by
            // the maximum input magnitude times the row/lane sum of |weights|.
            if lane_weight_bound(&weights, width) * input_bound > i64::from(i32::MAX) {
                return Err("GNAM affine can overflow a VNNI accumulator lane");
            }
            input_bound = activation_bound(&activation);
            layers.push(Layer {
                width,
                weights,
                biases,
                activation,
            });
        }

        Ok(Self {
            input_scale,
            output_scale,
            layers,
            captured_input: words(arena, 0, PADDED_FEATURES)?,
            captured_scores: dwords(arena, previous_offset, SCORES)?,
        })
    }
}

fn lane_weight_bound(weights: &[i16], width: usize) -> i64 {
    weights
        .chunks_exact(width)
        .map(|row| {
            let mut sums = [0i64; WORDS_PER_VECTOR / 2];
            for block in row.chunks_exact(WORDS_PER_VECTOR) {
                for (sum, pair) in sums.iter_mut().zip(block.chunks_exact(2)) {
                    *sum += i64::from(pair[0].unsigned_abs()) + i64::from(pair[1].unsigned_abs());
                }
            }
            sums.into_iter().max().unwrap()
        })
        .max()
        .unwrap()
}

fn activation_bound(segments: &[Segment]) -> i64 {
    // Each segment is monotonic. Its inclusive endpoints bound the output.
    segments
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            let last = segments
                .get(index + 1)
                .map_or(i32::MAX, |next| next.start() - 1);
            i64::from(
                segment
                    .value(segment.start())
                    .unsigned_abs()
                    .max(segment.value(last).unsigned_abs()),
            )
        })
        .max()
        .unwrap_or(0)
}

fn tensor_offset(op: &[u8], index: usize, element: u32, shape: &[usize]) -> Result<usize> {
    let start = 8 + index * TENSOR_BYTES;
    let tensor = &op[start..start + TENSOR_BYTES];
    if u32_at(tensor, 0) as usize != shape.len()
        || u32_at(tensor, 48) != element
        || u32_at(tensor, 52) != 0
        || shape
            .iter()
            .enumerate()
            .any(|(i, &dim)| u32_at(tensor, 4 + 4 * i) as usize != dim)
    {
        return Err("unsupported GNAM tensor layout");
    }
    Ok(u64_at(tensor, 56) as usize)
}

fn words(arena: &[u8], offset: usize, count: usize) -> Result<Vec<i16>> {
    Ok(bytes_at(arena, offset, count * 2)?
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes(pair.try_into().unwrap()))
        .collect())
}

fn dwords(arena: &[u8], offset: usize, count: usize) -> Result<Vec<i32>> {
    Ok(bytes_at(arena, offset, count * 4)?
        .chunks_exact(4)
        .map(|chunk| i32::from_le_bytes(chunk.try_into().unwrap()))
        .collect())
}

fn bytes_at(bytes: &[u8], offset: usize, count: usize) -> Result<&[u8]> {
    bytes
        .get(offset..offset.saturating_add(count))
        .ok_or("GNAM tensor outside its arena")
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
