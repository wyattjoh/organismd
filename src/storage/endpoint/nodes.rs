use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;

use axum::http::{HeaderMap, HeaderValue, header};
use bytes::Bytes;

use super::LEASE;
use crate::storage::aws::elements;
use crate::storage::minio::amz_date;

/// What organismd knows of an App's `v1/nodes/`, from one listing and every
/// write since. Whatever may have changed unseen is `Unknown`, and the next
/// read of it goes to the store.
///
/// A renewal that changes only how long the lease lasts stays here, so what
/// the store holds of a running node may have run out long ago. Nobody else
/// reads it while the Bucket lease holds; what is read back from the store
/// gets the time granted here ([`Nodes::as_granted`]).
#[derive(Default)]
pub(super) struct Nodes(Mutex<Seen>);

#[derive(Default)]
struct Seen {
    /// Whether `records` holds every record there is.
    listed: bool,
    records: HashMap<String, Slot>,
    /// The latest ends of the leases renewed here and not in the store, by
    /// node, in ms since the epoch. Only time removes one: a later end in the
    /// store counts over it, and so does a lease given up.
    granted: HashMap<String, u64>,
    /// How often all this was forgotten.
    forgotten: u64,
    /// Counts the writes as they start and end, and the renewals here, so a
    /// read that one of them overtook is not kept.
    changes: u64,
}

struct Slot {
    known: Known,
    /// The writes under way.
    writing: usize,
    /// Two writes overlapped, as workerd's copies of one do, and the order
    /// they landed in is unknown.
    overlapped: bool,
}

pub(super) enum Known {
    Unknown,
    Absent,
    Present(Record),
}

pub(super) struct Record {
    etag: String,
    modified: String,
    size: usize,
    /// None when only a listing named it.
    body: Option<Bytes>,
}

impl Record {
    /// A record read or written just now.
    pub(super) fn of(headers: &HeaderMap, body: Bytes) -> Option<Self> {
        let (_, now) = amz_date(SystemTime::now());
        // From `YYYYMMDDTHHMMSSZ`.
        let part = |range: std::ops::Range<usize>| &now[range];
        Some(Self {
            etag: headers.get(header::ETAG)?.to_str().ok()?.to_owned(),
            modified: format!(
                "{}-{}-{}T{}:{}:{}.000Z",
                part(0..4),
                part(4..6),
                part(6..8),
                part(9..11),
                part(11..13),
                part(13..15)
            ),
            size: body.len(),
            body: Some(body),
        })
    }
}

/// A node's record as far as organismd reads it: when its lease ends, and
/// everything else but the count of its writes, which every one changes.
fn lease_of(body: &[u8]) -> Option<(u64, serde_json::Map<String, serde_json::Value>)> {
    let mut record: serde_json::Map<_, _> = serde_json::from_slice(body).ok()?;
    let expires = record.remove("expires_ms")?.as_u64()?;
    record.remove("write")?;
    Some((expires, record))
}

impl Nodes {
    /// Forgets all but the leases granted: an Instance whose end is unsure
    /// keeps its objects until then.
    pub(super) fn forget(&self) {
        let mut seen = self.0.lock().unwrap();
        seen.changes += 1;
        seen.forgotten += 1;
        seen.listed = false;
        seen.records.clear();
        let now = crate::lease::now_ms();
        seen.granted.retain(|_, expires| *expires > now);
    }

    /// Whether a lease granted here still runs.
    pub(super) fn granted(&self) -> bool {
        let (seen, now) = (self.0.lock().unwrap(), crate::lease::now_ms());
        seen.granted.values().any(|expires| *expires > now)
    }

    /// Renews a lease here, if `body` replaces `version` and changes nothing
    /// but a lease's end, to no later than workerd's own lease lasts. The
    /// version stays the store's, which the next write there must name.
    pub(super) fn renew(&self, name: &str, version: &HeaderValue, body: &Bytes) -> bool {
        let mut seen = self.0.lock().unwrap();
        let Some(slot) = seen.records.get_mut(name) else {
            return false;
        };
        let Known::Present(record) = &mut slot.known else {
            return false;
        };
        let current = record.body.as_deref().and_then(lease_of);
        let (Some((before, kept)), Some((expires, renewed))) = (current, lease_of(body)) else {
            return false;
        };
        let now = crate::lease::now_ms();
        let latest = now + LEASE.as_millis() as u64;
        if slot.writing > 0
            || version.as_bytes() != record.etag.as_bytes()
            || kept != renewed
            || expires <= before
            || expires > latest
        {
            return false;
        }
        record.size = body.len();
        record.body = Some(body.clone());
        seen.changes += 1;
        seen.granted.retain(|_, expires| *expires > now);
        let granted = seen.granted.entry(name.to_owned()).or_default();
        *granted = expires.max(*granted);
        true
    }

    /// A record the store holds or is about to, with the end of its lease as
    /// it was last granted here. One whose node gave its lease up ends at 0 and stays so.
    pub(super) fn as_granted(&self, name: &str, body: Bytes) -> Bytes {
        let seen = self.0.lock().unwrap();
        let granted = seen.granted.get(name).copied();
        let record = serde_json::from_slice::<serde_json::Map<_, _>>(&body);
        let (Some(granted), Ok(mut record)) = (granted, record) else {
            return body;
        };
        match record
            .get("expires_ms")
            .and_then(|expires| expires.as_u64())
        {
            Some(expires) if expires != 0 && expires < granted => {
                record.insert("expires_ms".into(), granted.into());
                serde_json::to_vec(&record).map_or(body, Bytes::from)
            }
            _ => body,
        }
    }

    pub(super) fn changes(&self) -> u64 {
        self.0.lock().unwrap().changes
    }

    /// The listing as the store would answer it, if every record is known.
    pub(super) fn listing(&self, prefix: &str) -> Option<String> {
        let seen = self.0.lock().unwrap();
        if !seen.listed {
            return None;
        }
        let mut listed = Vec::new();
        for (name, slot) in &seen.records {
            match &slot.known {
                Known::Unknown => return None,
                Known::Absent => {}
                Known::Present(record) => listed.push((name, record)),
            }
        }
        listed.sort_by_key(|(name, _)| *name);
        let contents: String = (listed.iter())
            .map(|(name, record)| {
                format!(
                    "<Contents><Key>{prefix}{name}</Key><LastModified>{}</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                    record.modified,
                    record.etag.replace('&', "&amp;").replace('"', "&quot;"),
                    record.size
                )
            })
            .collect();
        Some(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Prefix>{prefix}</Prefix><KeyCount>{}</KeyCount><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>",
            listed.len()
        ))
    }

    /// The record's version and body, `Some(None)` when there is none, and
    /// `None` when only the store can tell.
    pub(super) fn read(&self, name: &str) -> Option<Option<(String, Bytes)>> {
        let seen = self.0.lock().unwrap();
        match seen.records.get(name).map(|slot| &slot.known) {
            None if seen.listed => Some(None),
            None | Some(Known::Unknown) => None,
            Some(Known::Absent) => Some(None),
            Some(Known::Present(record)) => {
                let body = record.body.clone()?;
                Some(Some((record.etag.clone(), body)))
            }
        }
    }

    /// Keeps a listing sent when `changes` was `at`.
    pub(super) fn listed(&self, at: u64, listed: Vec<(String, Record)>) {
        let mut seen = self.0.lock().unwrap();
        if seen.changes != at {
            return;
        }
        // A write under way settles its own record as it ends.
        seen.records.retain(|_, slot| slot.writing > 0);
        for (name, record) in listed {
            seen.records.entry(name).or_insert(Slot {
                known: Known::Present(record),
                writing: 0,
                overlapped: false,
            });
        }
        seen.listed = true;
    }

    /// Keeps a record read when `changes` was `at`.
    pub(super) fn found(&self, at: u64, name: &str, record: Record) {
        let mut seen = self.0.lock().unwrap();
        if seen.changes == at
            && let Some(slot) = seen.records.get_mut(name)
            && slot.writing == 0
        {
            slot.known = Known::Present(record);
        }
    }

    pub(super) fn write(&self, name: &str) -> Write<'_> {
        let mut seen = self.0.lock().unwrap();
        seen.changes += 1;
        let listed = seen.listed;
        let slot = (seen.records.entry(name.to_owned())).or_insert_with(|| Slot {
            known: if listed {
                Known::Absent
            } else {
                Known::Unknown
            },
            writing: 0,
            overlapped: false,
        });
        slot.overlapped |= slot.writing > 0;
        slot.writing += 1;
        Write {
            nodes: self,
            name: name.to_owned(),
            forgotten: seen.forgotten,
            outcome: Known::Unknown,
        }
    }
}

/// A write under way: until it is `done`, its record is unknown after it.
pub(super) struct Write<'a> {
    nodes: &'a Nodes,
    name: String,
    /// [`Seen::forgotten`] as it began.
    forgotten: u64,
    outcome: Known,
}

impl Write<'_> {
    pub(super) fn done(mut self, outcome: Known) {
        self.outcome = outcome;
    }
}

impl Drop for Write<'_> {
    fn drop(&mut self) {
        let mut seen = self.nodes.0.lock().unwrap();
        seen.changes += 1;
        if seen.forgotten != self.forgotten {
            // A listing or a read since may be of before it, and a slot of this
            // name is not this write's.
            seen.listed = false;
            if let Some(slot) = seen.records.get_mut(&self.name) {
                slot.known = Known::Unknown;
                slot.overlapped |= slot.writing > 0;
            }
            return;
        }
        let Some(slot) = seen.records.get_mut(&self.name) else {
            return;
        };
        slot.writing -= 1;
        slot.known = match slot.overlapped {
            true => Known::Unknown,
            false => std::mem::replace(&mut self.outcome, Known::Unknown),
        };
        if slot.writing == 0 {
            slot.overlapped = false;
            if matches!(slot.known, Known::Absent) {
                seen.records.remove(&self.name);
            }
        }
    }
}

/// A complete listing's records below `prefix`; `None` for one that goes on
/// or names anything organismd would not recognise in a request.
pub(super) fn parse_listing(xml: &str, prefix: &str) -> Option<Vec<(String, Record)>> {
    let first = |xml: &str, name| elements(xml, name).into_iter().next();
    if !xml.contains("<ListBucketResult") || first(xml, "IsTruncated")? != "false" {
        return None;
    }
    let record = |contents: &String| {
        let name = first(contents, "Key")?.strip_prefix(prefix)?.to_owned();
        let etag = first(contents, "ETag")?
            .replace("&quot;", "\"")
            .replace("&#34;", "\"");
        let record = Record {
            etag,
            modified: first(contents, "LastModified")?,
            size: first(contents, "Size")?.parse().ok()?,
            body: None,
        };
        plain(&name).then_some((name, record))
    };
    elements(xml, "Contents").iter().map(record).collect()
}

/// Whether a node record's name reads the same in a URL and in a listing.
pub(super) fn plain(name: &str) -> bool {
    !name.is_empty()
        && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}
