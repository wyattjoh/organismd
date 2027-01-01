//! How much memory the copier takes to import a file, and so what an App's Ceiling allows. The
//! figures were measured with workerd 1.20261229.1. Know them before the App stops: a copier that
//! is killed for its memory halfway leaves the App stopped.

use super::check::Checked;

const MIB: u64 = 1 << 20;
/// Without any large value, but with a batch and the indexes built after the rows.
const BASE_MB: u64 = 160;
/// For each MiB of the largest row or value.
const ELEMENT_MB: u64 = 19;
const LEAST_MB: u64 = 256;
/// For each MiB of text in an object whose FTS5 tables have external content: `write.js` has both
/// this and [`MAX_EXTERNAL`] too, to say what would help.
const EXTERNAL_MB: u64 = 33;
/// From about twice this on, workerd may cut off the transaction that builds such an index.
const MAX_EXTERNAL: u64 = 64 * MIB;

impl Checked {
    /// The Ceiling in MB that an import of the file needs.
    pub fn memory_mb(&self) -> u64 {
        let element = (self.largest.saturating_mul(ELEMENT_MB)).div_ceil(MIB);
        (BASE_MB + element).max(LEAST_MB)
    }

    /// Why `app` can't import the file under its Ceiling, which is `None` if nothing enforces one.
    pub fn over_ceiling(&self, app: &str, ceiling_mb: Option<u64>) -> Option<String> {
        let (needed, ceiling) = (self.memory_mb(), ceiling_mb?);
        if ceiling >= needed {
            return None;
        }
        let cause = if needed > LEAST_MB {
            let element = self.largest.div_ceil(MIB);
            format!(" for the file's largest row or key-value value, of {element} MiB")
        } else {
            String::new()
        };
        Some(format!(
            "App {app} has {ceiling} MB of memory, and the import needs {needed} MB{cause}: first \
             run `organismctl app update {app} --memory-mb {needed}`"
        ))
    }
}

/// The most text an object with external-content FTS5 may hold under this Ceiling.
pub fn external(ceiling_mb: Option<u64>) -> u64 {
    ceiling_mb.map_or(MAX_EXTERNAL, |ceiling| {
        let spare = ceiling.saturating_sub(BASE_MB);
        (spare.saturating_mul(MIB) / EXTERNAL_MB).min(MAX_EXTERNAL)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::check::check;

    #[test]
    fn a_large_value_needs_more_memory() {
        let mut checked = check(&include_bytes!("fixtures/room.ndjson")[..]).unwrap();
        for (largest, needed) in [
            (0, 256),
            (5 * MIB, 256),
            (5 * MIB + MIB / 19, 256),
            (5 * MIB + MIB / 19 + 1, 257),
            (32 * MIB, 768),
        ] {
            checked.largest = largest;
            assert_eq!(checked.memory_mb(), needed, "{largest}");
            assert_eq!(checked.over_ceiling("shop", Some(needed)), None);
            assert_eq!(checked.over_ceiling("shop", None), None);
            assert!(checked.over_ceiling("shop", Some(needed - 1)).is_some());
        }
        assert_eq!(
            checked.over_ceiling("shop", Some(512)).unwrap(),
            "App shop has 512 MB of memory, and the import needs 768 MB for the file's largest row \
             or key-value value, of 32 MiB: first run `organismctl app update shop --memory-mb 768`"
        );
        checked.largest = 1;
        assert_eq!(
            checked.over_ceiling("shop", Some(128)).unwrap(),
            "App shop has 128 MB of memory, and the import needs 256 MB: first run `organismctl \
             app update shop --memory-mb 256`"
        );
    }

    #[test]
    fn an_external_index_gets_what_the_ceiling_leaves() {
        for (ceiling, most) in [
            (None, 64 * MIB),
            (Some(0), 0),
            (Some(160), 0),
            (Some(193), MIB),
            (Some(160 + 33 * 64), 64 * MIB),
            (Some(u64::MAX), 64 * MIB),
        ] {
            assert_eq!(external(ceiling), most, "{ceiling:?}");
        }
    }
}
