//! A sparse exponential histogram: bucket `i` holds the values in
//! (2^(i/8), 2^((i+1)/8)], and zero has a count of its own. Every histogram
//! shares these edges, so two merge exactly by adding.

/// Buckets per doubling, as a power of two: 2^3 = 8, a base of 2^(1/8).
pub const SCALE: u32 = 3;

const PER_DOUBLING: f64 = (1 << SCALE) as f64;

/// The memory one bucket takes.
pub const BUCKET_BYTES: usize = size_of::<Bucket>();

/// Packed to six bytes: most of a cell is its buckets.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C, packed(2))]
struct Bucket {
    index: i16,
    count: u32,
}

/// Its counts stop at `u32::MAX` rather than wrap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Histogram {
    zero: u32,
    /// The buckets holding anything, by index; no spare capacity, so the
    /// memory estimate holds.
    buckets: Box<[Bucket]>,
}

/// The bucket holding `value`; zero has none. 1 lies in bucket -1, the upper
/// edge of each bucket being its own. A `u64` needs no index past 511.
fn index(value: u64) -> Option<i16> {
    (value > 0).then(|| ((value as f64).log2() * PER_DOUBLING).ceil() as i16 - 1)
}

impl Histogram {
    /// The histogram of a zero count and (index, count) buckets, as stored.
    pub fn from_parts(zero: u32, buckets: impl IntoIterator<Item = (i16, u32)>) -> Self {
        let mut histogram = Self {
            zero,
            buckets: Box::default(),
        };
        for (index, count) in buckets {
            histogram.add(index, count);
        }
        histogram
    }

    pub fn record(&mut self, value: u64) {
        match index(value) {
            None => self.zero = self.zero.saturating_add(1),
            Some(index) => self.add(index, 1),
        }
    }

    fn add(&mut self, index: i16, count: u32) {
        match self
            .buckets
            .binary_search_by_key(&index, |bucket| bucket.index)
        {
            Ok(at) => self.buckets[at].count = { self.buckets[at].count }.saturating_add(count),
            Err(at) => {
                let mut buckets = std::mem::take(&mut self.buckets).into_vec();
                buckets.reserve_exact(1);
                buckets.insert(at, Bucket { index, count });
                self.buckets = buckets.into_boxed_slice();
            }
        }
    }

    /// Whether recording `value` takes a bucket the histogram doesn't hold.
    pub fn grows(&self, value: u64) -> bool {
        index(value).is_some_and(|index| {
            self.buckets
                .binary_search_by_key(&index, |bucket| bucket.index)
                .is_err()
        })
    }

    /// How many buckets merging `other` would add.
    pub fn missing(&self, other: &Self) -> usize {
        let new = other.buckets().filter(|(index, _)| {
            self.buckets
                .binary_search_by_key(index, |bucket| bucket.index)
                .is_err()
        });
        new.count()
    }

    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    pub fn zero(&self) -> u32 {
        self.zero
    }

    /// The buckets holding anything, as (index, count), by index.
    pub fn buckets(&self) -> impl Iterator<Item = (i16, u32)> + '_ {
        self.buckets
            .iter()
            .map(|bucket| (bucket.index, bucket.count))
    }

    pub fn merge(&mut self, other: &Self) {
        self.zero = self.zero.saturating_add(other.zero);
        for (index, count) in other.buckets() {
            self.add(index, count);
        }
    }

    /// The value at the `percentile`th percentile, within 4.5% of the true
    /// one: the middle, geometrically, of the bucket holding it. `None` when
    /// nothing was recorded.
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests read percentiles"))]
    pub fn percentile(&self, percentile: f64) -> Option<f64> {
        let zero = u64::from(self.zero);
        let count = zero
            + self
                .buckets()
                .map(|(_, count)| u64::from(count))
                .sum::<u64>();
        if count == 0 {
            return None;
        }
        let rank = ((percentile / 100.0 * count as f64).ceil() as u64).clamp(1, count);
        let mut seen = zero;
        if rank <= seen {
            return Some(0.0);
        }
        self.buckets()
            .find(|&(_, count)| {
                seen += u64::from(count);
                rank <= seen
            })
            .map(|(index, _)| ((f64::from(index) + 0.5) / PER_DOUBLING).exp2())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(values: impl IntoIterator<Item = u64>) -> Histogram {
        let mut histogram = Histogram::default();
        for value in values {
            histogram.record(value);
        }
        histogram
    }

    #[test]
    fn a_power_of_two_is_the_upper_edge_of_its_bucket() {
        assert_eq!(index(0), None);
        assert_eq!(index(1), Some(-1));
        for doubling in 1..=40u32 {
            let edge = 1u64 << doubling;
            let below = i16::try_from(doubling * 8).unwrap() - 1;
            assert_eq!(index(edge), Some(below), "2^{doubling}");
            if doubling >= 4 {
                assert_eq!(index(edge + 1), Some(below + 1), "2^{doubling} + 1");
            }
        }
        assert_eq!(index(u64::MAX), Some(511));
    }

    #[test]
    fn every_value_lies_between_its_bucket_edges() {
        for value in (1..5000).chain([86_400_000_000]) {
            let index = f64::from(index(value).unwrap());
            let value = value as f64;
            assert!((index / 8.0).exp2() < value * (1.0 + 1e-12), "{value}");
            assert!(
                value <= ((index + 1.0) / 8.0).exp2() * (1.0 + 1e-12),
                "{value}"
            );
        }
    }

    #[test]
    fn merging_is_exact() {
        let mut merged = of([0, 1, 100, 100, 5000]);
        merged.merge(&of([0, 3, 100, 1 << 30]));
        assert_eq!(merged, of([0, 1, 100, 100, 5000, 0, 3, 100, 1 << 30]));
        assert_eq!(merged.zero(), 2);
    }

    #[test]
    fn counts_stop_at_the_largest_rather_than_wrap() {
        let mut full = Histogram {
            zero: u32::MAX,
            buckets: Box::new([Bucket {
                index: index(100).unwrap(),
                count: u32::MAX,
            }]),
        };
        let before = full.clone();
        full.record(0);
        full.record(100);
        full.merge(&before);
        assert_eq!(full, before);
        assert!(full.percentile(99.0).unwrap() > 0.0);
        assert_eq!(BUCKET_BYTES, 6);
    }

    #[test]
    fn percentiles_are_within_a_buckets_error() {
        let histogram = of((1..=10_000).map(|value| value * 7));
        for percentile in [1.0, 50.0, 90.0, 99.0, 100.0] {
            let exact = percentile * 100.0 * 7.0;
            let estimate = histogram.percentile(percentile).unwrap();
            assert!(
                (estimate / exact - 1.0).abs() < 0.045,
                "p{percentile}: {estimate} for {exact}"
            );
        }
        assert_eq!(of([0, 0, 9]).percentile(50.0), Some(0.0));
        assert_eq!(Histogram::default().percentile(50.0), None);
    }
}
