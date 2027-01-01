//! Durable Object IDs, as workerd computes them (`server/actor-id-impl.c++`).
//!
//! The second half of an ID is a keyed digest of the first, which ties it to one class's
//! `uniqueKey`. The first half is random, or the same digest of the object's name.
//!
//! workerd takes a name of any length, the empty one too. It digests the name in WTF-8: UTF-8, in
//! which an unpaired surrogate is the three bytes of its code point, and not U+FFFD.

use std::fmt;

use ring::hmac;
use serde::{Serialize, Serializer};
use sha2::{Digest as _, Sha256};

const HALF: usize = 16;

/// The ID of an object, which needn't belong to any class known here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id([u8; 2 * HALF]);

impl Id {
    /// Reads 64 digits of lowercase hex, the only way workerd writes an ID.
    pub fn parse(text: &str) -> Option<Self> {
        let digit = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let text = text.as_bytes();
        if text.len() != 4 * HALF {
            return None;
        }
        let mut id = [0; 2 * HALF];
        for (byte, pair) in id.iter_mut().zip(text.as_chunks::<2>().0) {
            *byte = digit(pair[0])? << 4 | digit(pair[1])?;
        }
        Some(Self(id))
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// The IDs of one class's objects.
pub struct Ids(hmac::Key);

impl Ids {
    pub fn new(unique_key: &str) -> Self {
        let key = Sha256::digest(unique_key);
        Self(hmac::Key::new(hmac::HMAC_SHA256, &key))
    }

    /// The ID that `idFromName(name)` answers. `name` is in WTF-8, as any `str` is.
    pub fn of_name(&self, name: impl AsRef<[u8]>) -> Id {
        let first = self.half(name.as_ref());
        let mut id = [0; 2 * HALF];
        id[..HALF].copy_from_slice(&first);
        id[HALF..].copy_from_slice(&self.half(&first));
        Id(id)
    }

    /// Whether `idFromString` takes `id` for one of the class's.
    pub fn holds(&self, id: &Id) -> bool {
        self.half(&id.0[..HALF]) == id.0[HALF..]
    }

    fn half(&self, of: &[u8]) -> [u8; HALF] {
        let digest = hmac::sign(&self.0, of);
        std::array::from_fn(|i| digest.as_ref()[i])
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::Deserialize;
    use serde_json::value::RawValue;

    use super::*;
    use crate::objects::plan::name_bytes;

    #[derive(Deserialize)]
    struct Made {
        /// Each name as `JSON.stringify` writes it.
        names: Vec<(Box<RawValue>, String)>,
        unique: Vec<String>,
    }

    /// By `uniqueKey`, what workerd 1.20261229.1 answered to `idFromName` and `newUniqueId`.
    fn made_by_workerd() -> BTreeMap<String, Made> {
        serde_json::from_str(include_str!("fixtures/ids.json")).unwrap()
    }

    #[test]
    fn rust_and_workerd_derive_the_same_ids() {
        for (key, made) in made_by_workerd() {
            let ids = Ids::new(&key);
            assert!(made.names.len() >= 20);
            for (name, id) in made.names {
                let bytes = name_bytes(&name).unwrap();
                assert_eq!(ids.of_name(bytes).to_string(), id, "{key}: {name}");
            }
        }
    }

    #[test]
    fn an_id_belongs_to_its_own_key_only() {
        let made = made_by_workerd();
        for (key, own) in &made {
            let named = own.names.iter().map(|(_, id)| id);
            for id in named.chain(&own.unique) {
                let id = Id::parse(id).unwrap();
                for other in made.keys() {
                    assert_eq!(Ids::new(other).holds(&id), other == key, "{id}: {other}");
                }
                for byte in 0..id.0.len() {
                    let mut changed = id;
                    changed.0[byte] ^= 1;
                    assert!(!Ids::new(key).holds(&changed), "{changed}");
                }
            }
        }
    }

    #[test]
    fn only_64_digits_of_lowercase_hex_are_an_id() {
        let id = "0123456789abcdef".repeat(4);
        assert_eq!(Id::parse(&id).unwrap().to_string(), id);
        for other in [
            "",
            &id[1..],
            &format!("{id}0"),
            &id.to_uppercase(),
            &id.replace('0', "g"),
            &id.replace('0', " "),
            &id.replace("01", "é"),
        ] {
            assert_eq!(Id::parse(other), None, "{other:?}");
        }
    }
}
