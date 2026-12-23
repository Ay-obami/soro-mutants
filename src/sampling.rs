//! Reproducible, seeded, fixed-count sampling for exploratory runs.
//!
//! Every item is ranked by a hash of the seed and its own identity, and the
//! lowest ranks are kept. The choice therefore depends only on the seed, the
//! count, and the population, never on time, platform, or thread scheduling.
//! The hash is part of the reproducibility contract: changing it changes which
//! mutants an existing seed selects.

use serde::Serialize;
use std::num::NonZeroUsize;

/// A validated `--sample COUNT --sample-seed SEED` request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleSpec {
    pub count: NonZeroUsize,
    pub seed: u64,
}

impl SampleSpec {
    /// Sampling is opt-in and never uses an implicit seed: both options are needed.
    pub fn from_options(count: Option<NonZeroUsize>, seed: Option<u64>) -> Option<Self> {
        Some(Self {
            count: count?,
            seed: seed?,
        })
    }
}

/// Report metadata describing how a sampled selection was made.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SamplingMetadata {
    /// Decimal string, because JSON consumers may round integers above 2^53.
    pub seed: String,
    pub requested: usize,
    /// Mutants available after every filter, before sampling and sharding.
    pub population: usize,
    /// Mutants kept by sampling, before sharding.
    pub selected: usize,
    /// True only when the sample kept the whole filtered population.
    pub complete: bool,
}

impl SamplingMetadata {
    /// One-line explanation used by every human-readable output.
    pub fn summary(&self) -> String {
        let Self {
            seed,
            population,
            selected,
            ..
        } = self;
        if self.complete {
            format!("sample kept all {population} filtered mutants (seed {seed})")
        } else {
            format!(
                "sampled {selected} of {population} filtered mutants (seed {seed}); results and any score describe this sample only, not full coverage"
            )
        }
    }
}

/// Accumulates the identity of one item. Fields are length-delimited, so
/// adjacent fields cannot be confused with each other.
pub struct Rank(u64);

impl Rank {
    fn new(seed: u64) -> Self {
        let mut rank = Self(0xcbf2_9ce4_8422_2325);
        rank.write(&seed.to_le_bytes());
        rank
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    pub fn field(&mut self, bytes: &[u8]) {
        self.write(&(bytes.len() as u64).to_le_bytes());
        self.write(bytes);
    }

    /// SplitMix64 finalizer: FNV-1a alone mixes its high bits poorly.
    fn finish(self) -> u64 {
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

/// Keeps at most `spec.count` items, preserving their original relative order.
pub fn select<T>(
    items: Vec<T>,
    spec: SampleSpec,
    identity: impl Fn(&T, &mut Rank),
) -> (Vec<T>, SamplingMetadata) {
    let population = items.len();
    let mut ranked: Vec<(u64, usize, T)> = items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let mut rank = Rank::new(spec.seed);
            identity(&item, &mut rank);
            (rank.finish(), index, item)
        })
        .collect();
    // The index breaks hash ties, keeping the order total and deterministic.
    ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
    ranked.truncate(spec.count.get());
    ranked.sort_by_key(|(_, index, _)| *index);

    let selected = ranked.len();
    let metadata = SamplingMetadata {
        seed: spec.seed.to_string(),
        requested: spec.count.get(),
        population,
        selected,
        complete: selected == population,
    };
    (
        ranked.into_iter().map(|(_, _, item)| item).collect(),
        metadata,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(population: u32, count: usize, seed: u64) -> (Vec<u32>, SamplingMetadata) {
        let spec = SampleSpec::from_options(NonZeroUsize::new(count), Some(seed)).unwrap();
        select((0..population).collect(), spec, |item, rank| {
            rank.field(&item.to_le_bytes())
        })
    }

    #[test]
    fn same_inputs_select_the_same_ordered_items() {
        let (first, metadata) = sample(100, 10, 42);
        assert_eq!(first, sample(100, 10, 42).0);
        assert_eq!(first.len(), 10);
        assert!(first.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!((metadata.population, metadata.selected), (100, 10));
        assert!(!metadata.complete);
        assert!(metadata.summary().contains("not full coverage"));
    }

    #[test]
    fn seeds_change_the_selection_and_larger_counts_extend_it() {
        let (small, _) = sample(100, 10, 42);
        assert_ne!(small, sample(100, 10, 43).0);
        let (large, _) = sample(100, 30, 42);
        assert!(small.iter().all(|item| large.contains(item)));
    }

    #[test]
    fn oversized_and_empty_populations_are_reported_as_complete() {
        let (all, metadata) = sample(3, 10, u64::MAX);
        assert_eq!(all, [0, 1, 2]);
        assert!(metadata.complete);
        assert_eq!(metadata.requested, 10);
        assert_eq!(metadata.seed, "18446744073709551615");
        assert!(sample(0, 1, 0).0.is_empty());
    }

    #[test]
    fn both_options_are_required() {
        assert_eq!(SampleSpec::from_options(NonZeroUsize::new(1), None), None);
        assert_eq!(SampleSpec::from_options(None, Some(1)), None);
        assert_eq!(
            SampleSpec::from_options(NonZeroUsize::new(0), Some(1)),
            None
        );
    }
}
