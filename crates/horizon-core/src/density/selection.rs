use super::*;

#[derive(Clone, Debug)]
pub struct RangeChoiceSampler {
    pub input: Arc<dyn DensitySampler>,
    pub min_inclusive: f32,
    pub max_exclusive: f32,
    pub when_in_range: Arc<dyn DensitySampler>,
    pub when_out_of_range: Arc<dyn DensitySampler>,
}
impl RangeChoiceSampler {
    fn contains(&self, value: f32) -> bool {
        value >= self.min_inclusive && value < self.max_exclusive
    }
}
impl DensitySampler for RangeChoiceSampler {
    fn cell_range(
        &self,
        context: &SamplerContext,
        cell: DensityVolume,
        memo: &mut CellRangeMemo,
    ) -> Option<Interval> {
        let a = self.input.cell_range_shared(context, cell, memo)?;
        if context.tiles.is_some() && a.min() >= self.min_inclusive && a.max() < self.max_exclusive
        {
            return self.when_in_range.cell_range_shared(context, cell, memo);
        }
        if context.tiles.is_some()
            && (a.max() < self.min_inclusive || a.min() >= self.max_exclusive)
        {
            return self
                .when_out_of_range
                .cell_range_shared(context, cell, memo);
        }
        let inside = self.when_in_range.cell_range_shared(context, cell, memo)?;
        let outside = self
            .when_out_of_range
            .cell_range_shared(context, cell, memo)?;
        if a.is_nai() || inside.is_nai() || outside.is_nai() {
            return Some(Interval::NAI);
        }
        Some(Interval::encapsulating(&[inside, outside]).ok()?.widened())
    }

    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        if self.contains(self.input.sample_value(context, position)?) {
            self.when_in_range.sample_value(context, position)
        } else {
            self.when_out_of_range.sample_value(context, position)
        }
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        self.sample_choice(context, buffer, volume, None)
    }
    fn sample_needed(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
        needed: &[u64],
    ) -> Result<(), SampleError> {
        self.sample_choice(context, buffer, volume, usable_mask(needed, volume))
    }
}
impl RangeChoiceSampler {
    /// The volume, or with `needed` only the Ys it sets.
    fn sample_choice(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
        needed: Option<&[u64]>,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        context.with_buffer(volume.size(), |context, input| {
            sample_with(&*self.input, context, input, volume, needed)?;
            // The first cell selects the branch that writes directly into the result.
            // A uniform selector never evaluates the other branch.
            let inside = self.contains(input[0]);
            let (first, other) = if inside {
                (&self.when_in_range, &self.when_out_of_range)
            } else {
                (&self.when_out_of_range, &self.when_in_range)
            };
            sample_with(&**first, context, buffer, volume, needed)?;
            let use_other = |value| self.contains(value) != inside;
            if !input.iter().copied().any(use_other) {
                return Ok(());
            }
            let mask = needed_where(input, volume, needed, use_other);
            context.with_buffer(volume.size(), |context, scratch| {
                sample_with(&**other, context, scratch, volume, mask.as_deref())?;
                for ((value, &selector), &replacement) in
                    buffer.iter_mut().zip(input.iter()).zip(scratch.iter())
                {
                    if use_other(selector) {
                        *value = replacement;
                    }
                }
                Ok(())
            })
        })
    }
}

/// An explicitly compiled value. Distinguishing literal constants here avoids
/// scratch allocation in the constant-endpoint interpolation specializations.
#[derive(Clone, Debug)]
pub enum DensityValue {
    Constant(f32),
    Sampler(Arc<dyn DensitySampler>),
}
impl DensityValue {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        match self {
            Self::Constant(value) => Ok(*value),
            Self::Sampler(sampler) => sampler.sample_value(context, position),
        }
    }
    /// Samples the volume, or with `needed` only the Ys it sets ([`DensitySampler::sample_needed`]).
    fn with_volume<T>(
        &self,
        context: &mut SamplerContext,
        volume: DensityVolume,
        needed: Option<&[u64]>,
        use_values: impl FnOnce(&mut SamplerContext, Values<'_>) -> Result<T, SampleError>,
    ) -> Result<T, SampleError> {
        match self {
            Self::Constant(value) => use_values(context, Values::Constant(*value)),
            Self::Sampler(sampler) => context.with_buffer(volume.size(), |context, buffer| {
                match needed {
                    Some(needed) => sampler.sample_needed(context, buffer, volume, needed)?,
                    None => sampler.sample_volume(context, buffer, volume)?,
                }
                use_values(context, Values::Buffer(buffer))
            }),
        }
    }
    /// For a sampled value, the Ys of each column (one bit per Y, if at most 64) that a caller
    /// needing `needed` reads through an `alpha` that `reads` it.
    fn needed(
        &self,
        alpha: &[f32],
        volume: DensityVolume,
        needed: Option<&[u64]>,
        reads: fn(f32) -> bool,
    ) -> Option<Vec<u64>> {
        if matches!(self, Self::Constant(_)) {
            return None;
        }
        needed_where(alpha, volume, needed, reads)
    }
}
#[derive(Clone, Copy)]
enum Values<'a> {
    Constant(f32),
    Buffer(&'a [f32]),
}

#[derive(Clone, Debug)]
pub struct LerpSampler {
    pub alpha: Arc<dyn DensitySampler>,
    pub first: DensityValue,
    pub second: DensityValue,
}
fn interpolate(alpha: f32, first: f32, second: f32) -> f32 {
    if alpha == 0.0 {
        first
    } else if alpha == 1.0 {
        second
    } else {
        first + alpha * (second - first)
    }
}
impl DensitySampler for LerpSampler {
    fn cell_range(
        &self,
        context: &SamplerContext,
        cell: DensityVolume,
        memo: &mut CellRangeMemo,
    ) -> Option<Interval> {
        let bound = |v: &DensityValue, memo: &mut CellRangeMemo| match v {
            DensityValue::Constant(c) => Some(Interval::exact(*c).ok()?.widened()),
            DensityValue::Sampler(s) => s.cell_range_shared(context, cell, memo),
        };
        let alpha = self.alpha.cell_range_shared(context, cell, memo)?;
        let first = bound(&self.first, memo)?;
        let second = bound(&self.second, memo)?;
        // Follow the bulk expression, including its intermediate rounding.
        let delta = second.subtract_range(first).widened();
        let product = alpha.multiply_range(delta).widened();
        Some(first.add_range(product).widened())
    }

    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        let alpha = self.alpha.sample_value(context, position)?;
        if alpha == 0.0 {
            return self.first.sample_value(context, position);
        }
        if alpha == 1.0 {
            return self.second.sample_value(context, position);
        }
        let first = self.first.sample_value(context, position)?;
        let second = self.second.sample_value(context, position)?;
        Ok(interpolate(alpha, first, second))
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        self.sample_lerp(context, buffer, volume, None)
    }
    fn sample_needed(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
        needed: &[u64],
    ) -> Result<(), SampleError> {
        self.sample_lerp(context, buffer, volume, usable_mask(needed, volume))
    }
}
impl LerpSampler {
    /// The volume, or with `needed` only the Ys it sets.
    fn sample_lerp(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
        needed: Option<&[u64]>,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        sample_with(&*self.alpha, context, buffer, volume, needed)?;
        // `interpolate` reads `first` only where alpha is not 1 and `second` only where it is
        // not 0, so they need not be sampled elsewhere.
        let first_needed = (self.first).needed(buffer, volume, needed, |alpha| alpha != 1.0);
        let second_needed = (self.second).needed(buffer, volume, needed, |alpha| alpha != 0.0);
        let (first_needed, second_needed) = (first_needed.as_deref(), second_needed.as_deref());
        self.first
            .with_volume(context, volume, first_needed, |context, first| {
                self.second
                    .with_volume(context, volume, second_needed, |_, second| {
                        match (first, second) {
                            (Values::Constant(a), Values::Constant(b)) => {
                                for alpha in buffer.iter_mut() {
                                    *alpha = interpolate(*alpha, a, b);
                                }
                            }
                            (Values::Constant(a), Values::Buffer(bs)) => {
                                for (alpha, &b) in buffer.iter_mut().zip(bs) {
                                    *alpha = interpolate(*alpha, a, b);
                                }
                            }
                            (Values::Buffer(as_), Values::Constant(b)) => {
                                for (alpha, &a) in buffer.iter_mut().zip(as_) {
                                    *alpha = interpolate(*alpha, a, b);
                                }
                            }
                            (Values::Buffer(as_), Values::Buffer(bs)) => {
                                for ((alpha, &a), &b) in buffer.iter_mut().zip(as_).zip(bs) {
                                    *alpha = interpolate(*alpha, a, b);
                                }
                            }
                        }
                        Ok(())
                    })
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidIntervals;
impl std::fmt::Display for InvalidIntervals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("compiled interval selection requires one more branch than thresholds, at most 256 branches")
    }
}
impl std::error::Error for InvalidIntervals {}

/// Compiled interval selection. Threshold order is preserved, including NaNs
/// and equal thresholds; sorting and codec validation belong to the compiler.
/// `single_threshold` selects vanilla's one-threshold sampler, whose bulk
/// path samples the other branch into one scratch buffer before copying any
/// differing cells; the multi-threshold sampler instead samples each other
/// branch lazily at its first differing cell and copies as it goes.
#[derive(Clone, Debug)]
pub struct IntervalSelectSampler {
    input: Arc<dyn DensitySampler>,
    thresholds: Vec<f32>,
    branches: Vec<Arc<dyn DensitySampler>>,
    single_threshold: bool,
}
impl IntervalSelectSampler {
    pub fn new(
        input: Arc<dyn DensitySampler>,
        thresholds: Vec<f32>,
        branches: Vec<Arc<dyn DensitySampler>>,
    ) -> Result<Self, InvalidIntervals> {
        if branches.len() > 256 || thresholds.len().checked_add(1) != Some(branches.len()) {
            return Err(InvalidIntervals);
        }
        Ok(Self {
            input,
            thresholds,
            branches,
            single_threshold: false,
        })
    }
    /// Vanilla's `SingleThresholdSampler`: one threshold, an if-below branch
    /// (index 0) and an if-above branch (index 1).
    pub fn new_single_threshold(
        input: Arc<dyn DensitySampler>,
        threshold: f32,
        if_below: Arc<dyn DensitySampler>,
        if_above: Arc<dyn DensitySampler>,
    ) -> Self {
        Self {
            input,
            thresholds: vec![threshold],
            branches: vec![if_below, if_above],
            single_threshold: true,
        }
    }
    fn select(&self, value: f32) -> usize {
        self.thresholds
            .iter()
            .position(|threshold| value < *threshold)
            .unwrap_or(self.branches.len() - 1)
    }
}
impl DensitySampler for IntervalSelectSampler {
    fn sample_value(
        &self,
        context: &mut SamplerContext,
        position: [i32; 3],
    ) -> Result<f32, SampleError> {
        let value = self.input.sample_value(context, position)?;
        self.branches[self.select(value)].sample_value(context, position)
    }
    fn sample_volume(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        self.sample_select_vanilla(context, buffer, volume)
    }
    fn sample_needed(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
        needed: &[u64],
    ) -> Result<(), SampleError> {
        match usable_mask(needed, volume) {
            Some(needed) => self.sample_select(context, buffer, volume, Some(needed)),
            None => self.sample_select_vanilla(context, buffer, volume),
        }
    }
}
impl IntervalSelectSampler {
    /// Vanilla's bulk path: sample the input into scratch, write the first
    /// cell's branch straight into the output, then handle the rest starting
    /// at the first cell selecting a different branch. A branch that another
    /// cell selects is sampled only when that cell is reached; a failure
    /// leaves the cells written so far in the output. The single-threshold
    /// sampler instead completes the other branch into scratch before
    /// copying any differing cell.
    fn sample_select_vanilla(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        let volume_size = volume.size();
        context.with_buffer(volume_size, |context, input| {
            sample_with(&*self.input, context, input, volume, None)?;
            let first = self.select(input[0]);
            sample_with(&*self.branches[first], context, buffer, volume, None)?;
            let first_diff = (1..volume_size)
                .find(|&index| self.select(input[index]) != first)
                .unwrap_or(volume_size);
            if first_diff == volume_size {
                return Ok(());
            }
            if self.single_threshold {
                let other = 1 - first;
                return context.with_buffer(volume_size, |context, scratch| {
                    sample_with(&*self.branches[other], context, scratch, volume, None)?;
                    for index in first_diff..volume_size {
                        if self.select(input[index]) != first {
                            buffer[index] = scratch[index];
                        }
                    }
                    Ok(())
                });
            }
            let others = self.branches.len() - 1;
            let total = volume_size
                .checked_mul(others)
                .filter(|count| *count <= isize::MAX as usize / size_of::<f32>())
                .ok_or(DensityError::VolumeTooLarge)?;
            context.with_buffer(total, |context, values| {
                let mut sampled = vec![false; self.branches.len()];
                for index in first_diff..volume_size {
                    let selected = self.select(input[index]);
                    if selected == first {
                        continue;
                    }
                    let slot = if selected < first {
                        selected
                    } else {
                        selected - 1
                    };
                    if !sampled[selected] {
                        sampled[selected] = true;
                        let chunk =
                            &mut values[slot * volume_size..(slot + 1) * volume_size];
                        sample_with(&*self.branches[selected], context, chunk, volume, None)?;
                    }
                    buffer[index] = values[slot * volume_size + index];
                }
                Ok(())
            })
        })
    }
    /// The volume, or with `needed` only the Ys it sets.
    fn sample_select(
        &self,
        context: &mut SamplerContext,
        buffer: &mut [f32],
        volume: DensityVolume,
        needed: Option<&[u64]>,
    ) -> Result<(), SampleError> {
        check_exact_buffer(buffer, volume)?;
        let total = volume
            .size()
            .checked_mul(self.branches.len())
            .filter(|count| *count <= isize::MAX as usize / size_of::<f32>())
            .ok_or(DensityError::VolumeTooLarge)?;
        sample_with(&*self.input, context, buffer, volume, needed)?;
        let volume_size = volume.size();
        // Select each cell's branch once (at most 256 branches) and build the per-branch
        // needed masks in the same pass, avoiding a second threshold scan during gather.
        let mut selected_stack = [0u8; 4096];
        let mut selected_heap = Vec::new();
        let selected: &mut [u8] = if volume_size <= selected_stack.len() {
            &mut selected_stack[..volume_size]
        } else {
            selected_heap.resize(volume_size, 0);
            &mut selected_heap
        };
        let branch_needed = self.classify(buffer, volume, needed, selected);
        let columns = volume_size / volume.sizes()[1];
        // Contiguous retained storage replaces a separate allocation per branch.
        // Each child still receives a slice with exactly the logical volume size.
        context.with_buffer(total, |context, values| {
            for (index, (branch, output)) in self
                .branches
                .iter()
                .zip(values.chunks_exact_mut(volume_size))
                .enumerate()
            {
                let needed = branch_needed
                    .as_ref()
                    .map(|masks| &masks[index * columns..(index + 1) * columns]);
                sample_with(&**branch, context, output, volume, needed)?;
            }
            // Delay every output selection until all child volumes have returned.
            for (index, (slot, &branch)) in buffer.iter_mut().zip(selected.iter()).enumerate() {
                *slot = values[usize::from(branch) * volume_size + index];
            }
            Ok(())
        })
    }

    /// Classifies every cell into its selected branch index (`0..branches.len()`) and,
    /// when `size_y <= 64`, builds the per-branch needed bitmasks in the same pass.
    fn classify(
        &self,
        input: &[f32],
        volume: DensityVolume,
        needed: Option<&[u64]>,
        selected: &mut [u8],
    ) -> Option<Vec<u64>> {
        let volume_size = volume.size();
        let size_y = volume.sizes()[1];
        if size_y > 64 {
            for (slot, &value) in selected.iter_mut().zip(&input[..volume_size]) {
                *slot = self.select(value) as u8;
            }
            return None;
        }
        let columns = volume_size / size_y;
        let mut masks = vec![0_u64; self.branches.len() * columns];
        for (column, (values, out_sel)) in input[..volume_size]
            .chunks_exact(size_y)
            .zip(selected.chunks_exact_mut(size_y))
            .enumerate()
        {
            let wanted = needed.map_or(u64::MAX, |needed| needed[column]);
            for (y, (&value, slot)) in values.iter().zip(out_sel.iter_mut()).enumerate() {
                let branch = self.select(value);
                *slot = branch as u8;
                if (wanted >> y) & 1 == 1 {
                    masks[branch * columns + column] |= 1 << y;
                }
            }
        }
        Some(masks)
    }
}
