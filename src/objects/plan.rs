//! Where each object of a checked file goes.
//!
//! Under the class's own key an object keeps its ID. Under another key only its name leads to its
//! new ID, so the names come before the file, each as a line `{"control":"name","name":"…"}`.

use std::io::{BufRead, Read as _, Seek};

use serde::de::Visitor;
use serde::{Deserializer as _, Serialize, de};
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use super::check::{
    Checked, Failed, MAX_NAME, MAX_OBJECTS, MAX_REASON, all_fields, cut, kind, shown, starts_with,
    text, unplaced,
};
use super::ids::{Id, Ids};
use super::{Header, Kind, MAX_CONTROL};
use crate::token::hex;

/// The most bytes of all names together, which are held in memory. The command takes as much.
const MAX_TEXT: usize = 256 << 20;
const _: () = assert!(MAX_TEXT <= u32::MAX as usize, "Names::ends holds it");
/// The most refusals that are kept. Any more are counted.
const MAX_REFUSALS: usize = 1000;
/// How many bytes tell a control line from the header.
const CONTROL: usize = b"{\"control\":".len();

/// What the request asks for, from its query.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub names: bool,
    pub skip_unnamed: bool,
    pub replace: bool,
    #[cfg_attr(test, expect(dead_code, reason = "the import route will read it"))]
    pub check: bool,
}

/// Where each object of the file goes, in file order.
#[derive(Debug, Default)]
pub struct Plan {
    /// The objects to write.
    pub targets: Vec<Target>,
    /// Those without a name, which are left out or refused.
    pub unnamed: Vec<Id>,
    /// At most 1,000. With any, nothing may be written.
    pub refusals: Vec<Refusal>,
    /// How many more there were.
    pub more_refusals: u64,
    /// The same only for an import that would write the same, so that only that one goes on with
    /// what another began.
    pub digest: String,
}

/// An object to write. There may be a million, so this is small.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    /// Its index in [`Checked::objects`].
    pub object: usize,
    pub id: Id,
    /// To be shown, not digested: an unpaired surrogate is U+FFFD here.
    pub name: Option<Box<str>>,
}

/// Why an object can't be imported.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub reason: Reason,
    pub id: Option<Id>,
    pub name: Option<Box<str>>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    HoldsData,
    UnknownName,
    Unnamed,
    Schema,
    Value,
}

impl Refusal {
    /// Makes `name` and `message` short and printable, whatever they hold.
    pub fn new(reason: Reason, id: Option<Id>, name: Option<&str>, message: &str) -> Self {
        Self {
            reason,
            id,
            name: name.map(|name| cut(name, MAX_NAME).into()),
            message: cut(message, MAX_REASON),
        }
    }
}

impl Plan {
    /// Keeps `refusal`, or only counts it after the first 1,000.
    pub fn refuse(&mut self, refusal: Refusal) {
        if self.refusals.len() < MAX_REFUSALS {
            self.refusals.push(refusal);
        } else {
            self.more_refusals += 1;
        }
    }
}

/// The names that come before a file, in WTF-8 (see [`super::ids`]).
#[derive(Debug, Default)]
pub struct Names {
    /// One after the other, as a million strings would take more memory.
    text: Vec<u8>,
    /// Where each one ends.
    ends: Vec<u32>,
}

impl Names {
    /// Reads the name lines at the start of `file`, and leaves it where the exported file starts.
    /// [`Checked`] counts its offsets from there.
    pub fn read(file: &mut (impl BufRead + Seek)) -> Result<Self, Failed> {
        let mut names = Self::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            file.take(CONTROL as u64).read_until(b'\n', &mut line)?;
            if kind(&line) != Some(Kind::Control) {
                file.seek_relative(-(line.len() as i64))?;
                return Ok(names);
            }
            let rest = (MAX_CONTROL + 1 - CONTROL) as u64;
            file.take(rest).read_until(b'\n', &mut line)?;
            names.add(&line)?;
        }
    }

    /// Adds the name of a whole control line, newline included.
    pub fn add(&mut self, line: &[u8]) -> Result<(), Failed> {
        self.add_within(line, MAX_OBJECTS as usize, MAX_TEXT)
    }

    fn add_within(&mut self, line: &[u8], max: usize, max_text: usize) -> Result<(), Failed> {
        let name = name_of(line).and_then(|name| {
            if self.ends.len() == max {
                return Err(format!("over {max} names"));
            }
            if name.len() > max_text - self.text.len() {
                return Err(format!("the names are over {max_text} bytes together"));
            }
            Ok(name)
        });
        let name = name.map_err(|reason| {
            let reason = format!("name line {}: {reason}", self.ends.len() + 1);
            Failed::Refused(cut(&reason, MAX_REASON))
        })?;
        self.text.extend(name);
        self.ends.push(self.text.len() as u32);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    fn get(&self, index: usize) -> &[u8] {
        let start = index.checked_sub(1).map_or(0, |last| self.ends[last]);
        &self.text[start as usize..self.ends[index] as usize]
    }

    fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.ends.len()).map(|index| self.get(index))
    }
}

/// The name that a control line holds.
fn name_of(line: &[u8]) -> Result<Vec<u8>, String> {
    if line.len() > MAX_CONTROL {
        return Err(format!("it is over {MAX_CONTROL} bytes"));
    }
    if !line.ends_with(b"\n") {
        return Err("it is cut".into());
    }
    let line = str::from_utf8(line).map_err(|_| "it isn't UTF-8")?;
    let [control, name] = all_fields(line, ["control", "name"])?;
    text(control, |control| match control {
        "name" => Ok(()),
        _ => Err(format!("it holds {}, and no name", shown(control))),
    })?;
    name_bytes(name)
}

/// A name in WTF-8, from a JSON string that may hold unpaired surrogates, as JavaScript's may.
pub(super) fn name_bytes(string: &RawValue) -> Result<Vec<u8>, String> {
    struct Bytes;
    impl Visitor<'_> for Bytes {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string")
        }

        fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Vec<u8>, E> {
            Ok(bytes.to_vec())
        }
    }
    starts_with('"', string.get(), "a string")?;
    // Unlike `deserialize_str`, this takes an unpaired surrogate, as its code point's bytes.
    serde_json::Deserializer::from_str(string.get())
        .deserialize_bytes(Bytes)
        .map_err(|error| unplaced(&error))
}

/// A name to be shown, with U+FFFD for each unpaired surrogate.
fn readable(name: &[u8]) -> String {
    let mut name = name.to_vec();
    for at in 0..name.len().saturating_sub(2) {
        // No other character's bytes start like this.
        if name[at] == 0xed && name[at + 1] >= 0xa0 {
            name[at..at + 3].copy_from_slice("\u{fffd}".as_bytes());
        }
    }
    String::from_utf8_lossy(&name).into_owned()
}

/// Whether the objects of a file can keep their IDs under `unique_key`, or why not. Its header is
/// enough to tell.
pub fn same_key(header: &Header, unique_key: &str) -> Result<(), String> {
    if header.unique_key == unique_key {
        return Ok(());
    }
    Err(format!(
        "its objects have IDs of the key {}, and the class has the key {}, under which only an \
         object's name leads to its ID: give the names with --names",
        shown(&header.unique_key),
        shown(unique_key)
    ))
}

/// Finds where each object of `checked` goes in the class of `unique_key`. `names` are those that
/// came with the file, whether or not `options` ask for them.
pub fn plan(
    checked: &Checked,
    names: Option<&Names>,
    unique_key: &str,
    options: &Options,
) -> Result<Plan, Failed> {
    let names = names.filter(|names| !names.is_empty());
    let mut plan = match (options.names, names) {
        (true, Some(names)) => by_name(checked, names, unique_key, options.skip_unnamed)?,
        (true, None) => return Err(Failed::Refused("the list of names is empty".into())),
        (false, Some(_)) => {
            let reason = "names come with it, but the request doesn't say so";
            return Err(Failed::Refused(reason.into()));
        }
        (false, None) => {
            same_key(&checked.header, unique_key).map_err(Failed::Refused)?;
            let targets = checked.objects.iter().enumerate();
            Plan {
                targets: targets
                    .map(|(object, found)| Target {
                        object,
                        id: found.id,
                        name: None,
                    })
                    .collect(),
                ..Plan::default()
            }
        }
    };
    plan.digest = digest(checked, unique_key, &plan.targets, options.replace);
    Ok(plan)
}

fn by_name(
    checked: &Checked,
    names: &Names,
    unique_key: &str,
    skip_unnamed: bool,
) -> Result<Plan, Failed> {
    let (from, to) = (Ids::new(&checked.header.unique_key), Ids::new(unique_key));
    let mut sources: Vec<(Id, usize)> = (names.iter().enumerate())
        .map(|(index, name)| (from.of_name(name), index))
        .collect();
    sources.sort_unstable();
    // Two names with one ID are the same name: nobody knows two others.
    if let Some(twice) = sources.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        let name = shown(&readable(names.get(twice[0].1)));
        return Err(Failed::Refused(format!("the name {name} is given twice")));
    }

    let mut plan = Plan::default();
    let mut known = vec![false; sources.len()];
    for (object, found) in checked.objects.iter().enumerate() {
        let Ok(at) = sources.binary_search_by_key(&found.id, |(id, _)| *id) else {
            plan.unnamed.push(found.id);
            continue;
        };
        let index = sources[at].1;
        known[index] = true;
        let name = names.get(index);
        plan.targets.push(Target {
            object,
            id: to.of_name(name),
            name: Some(readable(name).into()),
        });
    }
    for (name, _) in names.iter().zip(known).filter(|(_, known)| !known) {
        let name = readable(name);
        let message = format!("the file holds no object of the name {}", shown(&name));
        plan.refuse(Refusal::new(
            Reason::UnknownName,
            None,
            Some(&name),
            &message,
        ));
    }
    if !skip_unnamed {
        for at in 0..plan.unnamed.len() {
            let id = plan.unnamed[at];
            let message = format!(
                "object {id} has none of the names, so it has no ID in the class: name it, or \
                 leave such objects out with --skip-unnamed"
            );
            plan.refuse(Refusal::new(Reason::Unnamed, Some(id), None, &message));
        }
    }
    Ok(plan)
}

/// The digest of what an import writes, and where. The `end` line's digest covers all else that the
/// file says, and the order of the targets is the file's.
fn digest(checked: &Checked, unique_key: &str, targets: &[Target], replace: bool) -> String {
    let mut digest = Sha256::new();
    digest.update(&checked.end.sha256);
    // With its length, so that no key runs into the targets.
    digest.update((unique_key.len() as u64).to_le_bytes());
    digest.update(unique_key);
    digest.update([u8::from(replace)]);
    for target in targets {
        digest.update(target.id.bytes());
    }
    hex(&digest.finalize())
}

#[cfg(test)]
mod tests;
