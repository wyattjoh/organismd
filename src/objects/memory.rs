//! How much memory the copier takes to import a file, and so what an App's Ceiling allows. The
//! figures were measured with workerd 1.20261229.1. Know them before the App stops: a copier that
//! is killed for its memory halfway leaves the App stopped.

use super::check::Checked;

const MIB: u64 = 1 << 20;
/// Without any large value, but with a batch and the indexes built after the rows.
const BASE_MB: u64 = 160;
/// For each MiB of the largest row or value.
const ELEMENT_MB: u64 = 19;
/// For each MiB of a schema and its counters. Long lists of constants take the most.
const SCHEMA_MB: u64 = 72;
/// Each table and index starts with a page of its own, and the commit takes about 34 kB for it: this
/// leaves room for one more, as a `UNIQUE` column has.
const ENTRIES_PER_MB: u64 = 16;
const LEAST_MB: u64 = 256;
/// For each MiB of text in an object whose FTS5 tables have external content: `write.js` has both
/// this and [`MAX_EXTERNAL`] too, to say what would help. Content that is a view or has generated
/// columns can be far more than the object's text. That is accepted: it only ends the copier, in the
/// App's own cgroup, or its transaction after 30 seconds, and whoever may import may run any code
/// there anyway.
const EXTERNAL_MB: u64 = 33;
/// From about twice this on, workerd may cut off the transaction that builds such an index.
const MAX_EXTERNAL: u64 = 64 * MIB;

impl Checked {
    /// The Ceiling in MB that an import of the file needs.
    pub fn memory_mb(&self) -> u64 {
        let needed = (self.element() + self.schema_need()).div_ceil(MIB);
        (BASE_MB + needed).max(LEAST_MB)
    }

    /// The bytes of memory for the largest row or value.
    fn element(&self) -> u64 {
        self.largest * ELEMENT_MB
    }

    /// The same for the largest schema, which stays in memory while the rows are written.
    fn schema_need(&self) -> u64 {
        self.schema * SCHEMA_MB + self.entries * MIB / ENTRIES_PER_MB
    }

    /// Why `app` can't import the file under its Ceiling, which is `None` if nothing enforces one.
    pub fn over_ceiling(&self, app: &str, ceiling_mb: Option<u64>) -> Option<String> {
        let (needed, ceiling) = (self.memory_mb(), ceiling_mb?);
        if ceiling >= needed {
            return None;
        }
        let cause = if needed == LEAST_MB {
            String::new()
        } else if self.schema_need() > self.element() {
            let (entries, size) = (self.entries, self.schema.div_ceil(MIB));
            format!(" for a schema of up to {entries} entries and, with its counters, {size} MiB")
        } else {
            let element = self.largest.div_ceil(MIB);
            format!(" for the file's largest row or key-value value, of {element} MiB")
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
    use crate::objects::ids::Ids;
    use crate::objects::made::{self, KEY, Made};
    use crate::objects::{ObjectEnd, line};
    use serde_json::json;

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
            (checked.largest, checked.schema, checked.entries) = (largest, 0, 0);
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
    fn a_large_schema_needs_more_memory() {
        let tables = |count| -> Vec<_> {
            (0..count)
                .map(|i| {
                    let (name, sql) = (format!("t{i}"), format!("CREATE TABLE t{i}(a)"));
                    json!({"type": "table", "name": name, "sql": sql})
                })
                .collect()
        };
        let many = made::file(&[
            Made::new("many", json!(tables(4000))),
            Made::new("few", json!(tables(1))),
        ]);
        let many = check(&*many).unwrap();
        assert_eq!((many.entries, many.memory_mb()), (4000, 427));
        assert_eq!(many.over_ceiling("shop", Some(427)), None);
        assert_eq!(
            many.over_ceiling("shop", Some(256)).unwrap(),
            "App shop has 256 MB of memory, and the import needs 427 MB for a schema of up to 4000 \
             entries and, with its counters, 1 MiB: first run `organismctl app update shop \
             --memory-mb 427`"
        );

        let long = format!("CREATE TABLE t(a /*{}*/)", "x".repeat(99_000));
        let long: Vec<_> = (0..40)
            .map(|i| json!({"type": "table", "name": format!("t{i}"), "sql": long}))
            .collect();
        let long = check(&*made::file(&[Made::new("long", json!(long))])).unwrap();
        assert!(long.over_ceiling("shop", Some(256)).is_some());
    }

    #[test]
    fn whitespace_in_an_object_line_counts() {
        let spaces = " ".repeat(2 * MIB as usize);
        let entry = |spaces: &str| {
            let sql = "CREATE TABLE t(a)";
            format!(r#"[{{"type":"table",{spaces}"name":"t","sql":"{sql}"}}]"#)
        };
        let end = ObjectEnd {
            id: Ids::new(KEY).of_name("a").to_string(),
            rows: 0,
            keys: 0,
            alarm: None,
        };
        let needs = |schema: &str, spaces: &str| {
            let lines = format!(
                "{{\"kind\":\"object\",\"id\":\"{}\",\"schema\":{schema},{spaces}\"sequence\":[]}}\n{}",
                end.id,
                String::from_utf8(line(&end).unwrap()).unwrap()
            );
            let file = made::sealed(&[(lines, end.clone())]);
            check(&*file).unwrap().memory_mb()
        };
        assert_eq!(needs(&entry(""), ""), 256);
        assert_eq!(needs(&entry(&spaces), ""), 305);
        assert_eq!(needs(&entry(""), &spaces), 305);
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
