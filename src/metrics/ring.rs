//! The stored form of an App's metrics (ADR 0036): two rings of fixed keys
//! under `_organism/metrics/<app>/`, outside its Prefix. An hourly object
//! holds one hour's minute cells, a daily object one day's hourly cells, and
//! a later period of the same slot overwrites it.
//!
//! An object is [`MAGIC`], a format byte, and zlib-compressed JSON naming its
//! own hour or day, the histogram scale and the App's incarnation, with each
//! Worker and Version name once. What is read back is bounded before it is
//! decoded: a damaged object is ignored, never a reason to stop.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::sync::Arc;

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use object_store::path::Path;
use serde::{Deserialize, Serialize};

use super::errors::{Errors, OTHER};
use super::histogram::{Histogram, SCALE};
use super::store::{Counts, InstanceKey, SeriesKey, Usage};

const DIR: &str = "_organism/metrics";
const MAGIC: &[u8; 4] = b"OMTR";
const FORMAT: u8 = 1;

/// How many hourly and daily objects an App has at most: a day of hours and
/// the one being counted, and a month of days.
pub const HOUR_SLOTS: u64 = 25;
pub const DAY_SLOTS: u64 = 31;

/// The most an object may take as stored, and inflated.
pub const MAX_STORED_BYTES: usize = 4 * 1024 * 1024;
const MAX_INFLATED_BYTES: usize = 16 * 1024 * 1024;
/// The most cells and Instance entries an object may hold.
const MAX_CELLS: usize = 1 << 16;
const MAX_NAME_BYTES: usize = 256;
/// The bucket indexes a `u64` of microseconds can have.
const INDEXES: std::ops::RangeInclusive<i16> = -1..=511;

/// What was counted in one minute or hour.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Slice {
    pub cells: BTreeMap<SeriesKey, Counts>,
    /// Batches not counted, in whole or in part.
    pub dropped: u32,
    /// workerd dropped spans before they were sent.
    pub exporter: bool,
    /// What each Instance was sampled at.
    pub instances: BTreeMap<InstanceKey, Usage>,
    /// What the errors were. Memory keeps them by hour, so one minute's
    /// slice of an hour carries the whole hour's, and the rest none.
    pub errors: Errors,
}

/// Slices by the minute or the hour since the Unix epoch.
pub type Slices = BTreeMap<u64, Slice>;

impl Slice {
    pub fn merge(&mut self, other: &Self) {
        for (key, counts) in &other.cells {
            self.cells.entry(key.clone()).or_default().merge(counts);
        }
        self.dropped = self.dropped.saturating_add(other.dropped);
        self.exporter |= other.exporter;
        for (key, usage) in &other.instances {
            self.instances.entry(key.clone()).or_default().merge(usage);
        }
        self.errors.merge(&other.errors, &mut { usize::MAX });
    }

    /// How much was counted, to tell which of two copies of a period holds
    /// more of it.
    pub fn weight(&self) -> u64 {
        let counted = self.cells.values().map(|counts| u64::from(counts.count));
        let sampled = self
            .instances
            .values()
            .map(|usage| u64::from(usage.samples));
        counted.sum::<u64>() + sampled.sum::<u64>() + u64::from(self.dropped)
    }
}

/// Every slice of `slices` as one, as an hour's minutes roll up into it.
pub fn roll_up(slices: &Slices) -> Slice {
    let mut all = Slice::default();
    for slice in slices.values() {
        all.merge(slice);
    }
    all
}

/// The Prefix every object of `app`'s rings is under.
pub fn prefix(app: &str) -> String {
    format!("{DIR}/{app}")
}

pub fn hour_path(app: &str, hour: u64) -> Path {
    Path::from(format!("{DIR}/{app}/hour-{:02}", hour % HOUR_SLOTS))
}

pub fn day_path(app: &str, day: u64) -> Path {
    Path::from(format!("{DIR}/{app}/day-{:02}", day % DAY_SLOTS))
}

/// What an object holds: minutes of an hour, or hours of a day.
#[derive(Clone, Copy)]
pub enum Unit {
    Hour,
    Day,
}

impl Unit {
    /// How many slices the period has.
    fn slices(self) -> u64 {
        match self {
            Self::Hour => 60,
            Self::Day => 24,
        }
    }
}

/// One object, its slices keyed as [`Slices`] are.
#[derive(Debug, PartialEq)]
pub struct Document {
    /// Its hour or day since the Unix epoch.
    pub at: u64,
    pub created: u64,
    /// The minute the App's figures are kept from, as organismd knew when it
    /// wrote the object; an older one didn't say.
    pub since: Option<u64>,
    pub slices: Slices,
}

#[derive(Debug)]
pub enum Unreadable {
    /// Written by a later organismd: never overwritten.
    Newer(u8),
    Invalid,
}

/// Worker, Version, count, errors, by trigger, by status class, then the
/// histogram's zero count and buckets.
type Cell = (u16, u16, u32, u32, [u32; 5], [u32; 6], u32, Vec<(i16, u32)>);

/// Generation, Version and Ceiling, then the samples, and the sum and maximum
/// of CPU and of memory: sums, so minutes and hours add up exactly.
type Instance = (u64, u16, u32, u32, u64, u32, u64, u64);

/// A minute of the hour or an hour of the day. A slice and the object have
/// named fields, unlike a cell: one added later, with `serde(default)`, reads
/// an older object as it is, and an older organismd ignores it (and leaves it
/// out when it writes the period again).
#[derive(Deserialize, Serialize)]
struct Stored {
    /// Its place in the object's period.
    offset: u32,
    dropped: u32,
    /// workerd dropped spans.
    exporter: bool,
    cells: Vec<Cell>,
    instances: Vec<Instance>,
    #[serde(default, skip_serializing_if = "StoredErrors::is_empty")]
    errors: StoredErrors,
}

/// A slice's [`Errors`]: each type, and each type and message, with how often,
/// and what was counted past the bounds.
#[derive(Default, Deserialize, Serialize)]
struct StoredErrors {
    types: Vec<(String, u32)>,
    messages: Vec<(String, String, u32)>,
    other_types: u32,
    other_messages: u32,
}

impl StoredErrors {
    fn of(errors: &Errors) -> Self {
        let mut stored = Self {
            other_messages: errors.other_messages(),
            ..Self::default()
        };
        for (kind, count) in errors.types() {
            match kind {
                OTHER => stored.other_types = count,
                _ => stored.types.push((kind.into(), count)),
            }
        }
        stored.messages = (errors.messages())
            .map(|(kind, message, count)| (kind.into(), message.into(), count))
            .collect();
        stored
    }

    fn is_empty(&self) -> bool {
        self.types.is_empty() && self.other_types == 0
    }
}

#[derive(Deserialize, Serialize)]
struct Body {
    at: u64,
    scale: u32,
    created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<u64>,
    names: Vec<Arc<str>>,
    slices: Vec<Stored>,
}

/// The object of the period `at`. Cells past what a reader takes are left
/// out.
pub fn encode(unit: Unit, at: u64, created: u64, since: Option<u64>, slices: &Slices) -> Vec<u8> {
    let mut names = Vec::new();
    let mut ids = BTreeMap::new();
    let mut id = |name: &Arc<str>| {
        *ids.entry(name.clone()).or_insert_with(|| {
            names.push(name.clone());
            (names.len() - 1) as u16
        })
    };
    let first = at * unit.slices();
    // Room for the JSON of every cell kept, at its longest.
    let (mut cells_left, mut bytes_left) = (MAX_CELLS, MAX_INFLATED_BYTES / 2);
    let slices = (slices.range(first..first + unit.slices()))
        .map(|(&key, slice)| {
            let cells = (slice.cells.iter())
                .take_while(|(_, counts)| {
                    let size = 160 + counts.duration.len() * 18;
                    let fits = cells_left > 0 && size <= bytes_left;
                    if fits {
                        cells_left -= 1;
                        bytes_left -= size;
                    }
                    fits
                })
                .map(|((worker, version), counts)| {
                    (
                        id(worker),
                        id(version),
                        counts.count,
                        counts.errors,
                        counts.triggers,
                        counts.statuses,
                        counts.duration.zero(),
                        counts.duration.buckets().collect(),
                    )
                })
                .collect();
            let instances = (slice.instances.iter())
                .take_while(|_| {
                    let fits = cells_left > 0;
                    cells_left = cells_left.saturating_sub(1);
                    fits
                })
                .map(|(key, usage)| {
                    (
                        key.generation,
                        id(&key.version),
                        key.ceiling_mb,
                        usage.samples,
                        usage.cpu_sum,
                        usage.cpu_max,
                        usage.memory_sum,
                        usage.memory_max,
                    )
                })
                .collect();
            let offset = (key - first) as u32;
            Stored {
                offset,
                dropped: slice.dropped,
                exporter: slice.exporter,
                cells,
                instances,
                errors: StoredErrors::of(&slice.errors),
            }
        })
        .collect();
    let body = Body {
        at,
        scale: SCALE,
        created,
        since,
        names,
        slices,
    };
    let json = serde_json::to_vec(&body).expect("metrics serialize");
    let mut object = MAGIC.to_vec();
    object.push(FORMAT);
    let mut encoder = ZlibEncoder::new(object, Compression::default());
    encoder.write_all(&json).expect("writing to memory");
    encoder.finish().expect("writing to memory")
}

pub fn decode(unit: Unit, bytes: &[u8]) -> Result<Document, Unreadable> {
    if bytes.len() > MAX_STORED_BYTES {
        return Err(Unreadable::Invalid);
    }
    let rest = bytes.strip_prefix(MAGIC).ok_or(Unreadable::Invalid)?;
    let (&format, compressed) = rest.split_first().ok_or(Unreadable::Invalid)?;
    if format > FORMAT {
        return Err(Unreadable::Newer(format));
    }
    if format != FORMAT {
        return Err(Unreadable::Invalid);
    }
    let mut json = Vec::new();
    ZlibDecoder::new(compressed)
        .take(MAX_INFLATED_BYTES as u64 + 1)
        .read_to_end(&mut json)
        .map_err(|_| Unreadable::Invalid)?;
    if json.len() > MAX_INFLATED_BYTES {
        return Err(Unreadable::Invalid);
    }
    let body: Body = serde_json::from_slice(&json).map_err(|_| Unreadable::Invalid)?;
    document(unit, body).ok_or(Unreadable::Invalid)
}

/// `body` checked, or `None` when anything in it is out of bounds.
fn document(unit: Unit, body: Body) -> Option<Document> {
    let cells: usize = (body.slices.iter())
        .map(|slice| slice.cells.len() + slice.instances.len())
        .sum();
    let names = body.names.iter().all(|name| name.len() <= MAX_NAME_BYTES);
    // Far enough from the end of time that no arithmetic on it overflows.
    if body.scale != SCALE || body.at >= 1 << 40 || cells > MAX_CELLS || !names {
        return None;
    }
    let first = body.at * unit.slices();
    let mut slices = Slices::new();
    for stored in body.slices {
        let Stored {
            offset,
            dropped,
            exporter,
            cells,
            instances,
            errors,
        } = stored;
        if u64::from(offset) >= unit.slices() {
            return None;
        }
        let slice = slices.entry(first + u64::from(offset)).or_default();
        slice.dropped = slice.dropped.saturating_add(dropped);
        slice.exporter |= exporter;
        let others = (errors.other_types, errors.other_messages);
        let errors = Errors::restored(errors.types, errors.messages, others);
        slice.errors.merge(&errors, &mut { usize::MAX });
        for (worker, version, count, errors, triggers, statuses, zero, buckets) in cells {
            let name = |id: u16| body.names.get(usize::from(id)).cloned();
            let indexed = buckets.iter().all(|(index, _)| INDEXES.contains(index));
            if !indexed || buckets.len() > INDEXES.len() {
                return None;
            }
            let counts = Counts {
                count,
                errors,
                triggers,
                statuses,
                duration: Histogram::from_parts(zero, buckets),
            };
            let key = (name(worker)?, name(version)?);
            slice.cells.entry(key).or_default().merge(&counts);
        }
        for instance in instances {
            let (generation, version, ceiling_mb, samples, cpu_sum, cpu_max, sum, max) = instance;
            let key = InstanceKey {
                generation,
                version: body.names.get(usize::from(version))?.clone(),
                ceiling_mb,
            };
            let usage = Usage {
                samples,
                cpu_sum,
                cpu_max,
                memory_sum: sum,
                memory_max: max,
            };
            slice.instances.entry(key).or_default().merge(&usage);
        }
    }
    Some(Document {
        at: body.at,
        created: body.created,
        since: body.since,
        slices,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn counts(durations: &[u64]) -> Counts {
        let mut counts = Counts {
            count: durations.len() as u32,
            errors: 1,
            triggers: [durations.len() as u32, 0, 0, 0, 0],
            statuses: [0, durations.len() as u32, 0, 0, 0, 0],
            ..Counts::default()
        };
        for &duration in durations {
            counts.duration.record(duration);
        }
        counts
    }

    fn instance(version: &str, ceiling_mb: u32) -> InstanceKey {
        InstanceKey {
            generation: 3,
            version: version.into(),
            ceiling_mb,
        }
    }

    fn usage(cpu: u32) -> Usage {
        Usage {
            samples: 2,
            cpu_sum: u64::from(cpu) * 2,
            cpu_max: cpu + 1,
            memory_sum: 5 << 40,
            memory_max: u64::MAX,
        }
    }

    fn slices(first: u64) -> Slices {
        let key = |worker: &str| (worker.into(), "v1".into());
        let slice = Slice {
            cells: BTreeMap::from([
                (key("shop"), counts(&[0, 1500, 1500, 90_000])),
                (key("api"), counts(&[u64::from(u32::MAX)])),
            ]),
            dropped: 2,
            exporter: true,
            // One generation twice, told apart by Version and by Ceiling.
            instances: BTreeMap::from([
                (instance("v1", 128), usage(10)),
                (instance("v2", 128), usage(20)),
                (instance("v2", 256), usage(30)),
            ]),
            errors: Errors::default(),
        };
        let mut slice = slice;
        for (kind, message) in [("TypeError", "no <text>"), ("HTTP 5xx", ""), ("other", "x")] {
            slice.errors.record(kind, message, &mut { usize::MAX });
        }
        let drops = Slice {
            dropped: 1,
            ..Slice::default()
        };
        BTreeMap::from([(first + 3, slice), (first + 23, drops)])
    }

    #[test]
    fn an_object_reads_back_as_written() {
        for (unit, at, first) in [(Unit::Hour, 500, 30_000), (Unit::Day, 20, 480)] {
            let written = slices(first);
            let object = encode(unit, at, 7, Some(12), &written);
            let read = decode(unit, &object).unwrap();
            assert_eq!((read.at, read.created, read.since), (at, 7, Some(12)));
            assert_eq!(read.slices, written);
        }
        // Slices outside the period are no part of its object.
        let outside = encode(Unit::Hour, 1, 7, None, &slices(30_000));
        assert!(decode(Unit::Hour, &outside).unwrap().slices.is_empty());
    }

    #[test]
    fn a_damaged_or_newer_object_is_told_apart() {
        let object = encode(Unit::Hour, 500, 7, None, &slices(30_000));
        let mut newer = object.clone();
        newer[4] = FORMAT + 1;
        assert!(matches!(
            decode(Unit::Hour, &newer),
            Err(Unreadable::Newer(2))
        ));
        let mut older = object.clone();
        older[4] = 0;
        let cut = &object[..object.len() - 6];
        let damaged: [&[u8]; 5] = [b"", b"OMTR", b"{\"format\":1}", cut, &older];
        for bytes in damaged {
            assert!(matches!(
                decode(Unit::Hour, bytes),
                Err(Unreadable::Invalid)
            ));
        }
    }

    fn object(json: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(b"OMTR\x01".to_vec(), Compression::best());
        encoder.write_all(json).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn what_is_out_of_bounds_is_refused() {
        let body = |scale: u32, at: u64, slices: &str| {
            let json = format!(
                r#"{{"at":{at},"scale":{scale},"created":1,"names":["a"],"slices":{slices}}}"#
            );
            decode(Unit::Hour, &object(json.as_bytes())).is_ok()
        };
        let slice = |offset: u32, cells: &str, instances: &str| {
            format!(
                r#"[{{"offset":{offset},"dropped":0,"exporter":false,"cells":[{cells}],"instances":[{instances}]}}]"#
            )
        };
        let cell = |worker: u32, index: i32| {
            let cell = format!("[{worker},0,1,0,[1,0,0,0,0],[0,1,0,0,0,0],0,[[{index},1]]]");
            slice(0, &cell, "")
        };
        assert!(body(SCALE, 1, &cell(0, 511)));
        assert!(!body(SCALE + 1, 1, "[]"));
        assert!(!body(SCALE, 1 << 40, "[]"));
        assert!(!body(SCALE, 1, &slice(60, "", "")));
        assert!(!body(SCALE, 1, &slice(0, "", "[1,1,0,1,0,0,0,0]")));
        assert!(!body(SCALE, 1, &cell(1, 0)));
        assert!(!body(SCALE, 1, &cell(0, 512)));
        assert!(!body(SCALE, 1, &cell(0, -2)));
        // A small object that inflates past the bound.
        let bomb = vec![b' '; MAX_INFLATED_BYTES + 1];
        assert!(object(&bomb).len() < MAX_STORED_BYTES);
        assert!(decode(Unit::Hour, &object(&bomb)).is_err());
    }

    #[test]
    fn fields_added_later_are_no_reason_to_refuse_an_object() {
        let json = br#"{"at":1,"scale":3,"created":1,"names":[],"later":[1],"slices":[
            {"offset":0,"dropped":2,"exporter":false,"cells":[],"instances":[],"newer":{}}]}"#;
        let read = decode(Unit::Hour, &object(json)).unwrap();
        assert_eq!(read.slices[&60].dropped, 2);
        // One written before errors were kept.
        assert_eq!(read.slices[&60].errors, Errors::default());
    }

    #[test]
    fn rolling_up_keeps_sums_and_instances_apart() {
        let mut minutes = slices(30_000);
        minutes.extend(slices(30_010));
        let hour = roll_up(&minutes);
        assert_eq!(hour.instances.len(), 3);
        let first = hour.instances[&instance("v1", 128)];
        assert_eq!((first.samples, first.cpu_sum, first.cpu_max), (4, 40, 11));
    }

    #[test]
    fn slots_wrap() {
        assert_eq!(
            hour_path("shop", 27).as_ref(),
            "_organism/metrics/shop/hour-02"
        );
        assert_eq!(
            day_path("shop", 31).as_ref(),
            "_organism/metrics/shop/day-00"
        );
        assert_eq!(hour_path("shop", 3), hour_path("shop", 3 + HOUR_SLOTS));
    }
}
