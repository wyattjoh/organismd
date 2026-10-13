//! Sealed State values (ADR 0017): every sensitive subtree of an Alchemy
//! State value, age-encrypted with the secrets identity before the State
//! service writes it, and opened again before the State API answers, so the
//! bucket never holds a Redacted value in plaintext and Alchemy reads back
//! exactly what it wrote.
//!
//! A subtree is sensitive when it is
//!
//! - an object whose only key is `__redacted__`, Alchemy's encoding of a
//!   `Redacted` value (sealed whole, so the marker comes back intact);
//! - an object `{"_tag": "Redacted", "value": …}`, Effect's JSON shape;
//! - the `text` of a `secret_text` binding item, or the `keyBase64` and
//!   `keyJwk` of a `secret_key` one, which producers unwrap to plain strings.
//!
//! Each becomes `{"__organism_sealed__": {"v": 1, "age": "<base64>"}}`, whose
//! ciphertext holds `{"k": <State key>, "v": <subtree>}`: age has no
//! associated data, so the State key it belongs to rides inside it, and a
//! sealed value copied to another key doesn't open there. Sealing skips
//! what is sealed already, so it is idempotent and leaves those bytes
//! unchanged; opening passes unsealed subtrees through.

use anyhow::{Context as _, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::secrets::Sealer;

/// The key of a sealed subtree's envelope, which no State value written
/// through the API may hold.
pub const SEALED: &str = "__organism_sealed__";
/// Alchemy's `REDACTED_MARKER`.
const REDACTED: &str = "__redacted__";
const VERSION: u64 = 1;

/// One plaintext secret a seal or a scan found, named by the env key, the
/// binding or the secret-set entry that holds it. Kept in memory only, to
/// fingerprint for the reseal report.
pub struct Found {
    pub name: String,
    pub value: String,
}

/// The envelope's body.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    v: u64,
    age: String,
}

/// The sealed plaintext: the subtree, bound to its State key.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    k: String,
    v: Value,
}

/// Which part of an object is sensitive.
enum Sensitive {
    /// The whole object.
    Whole,
    /// These fields of a binding item.
    Fields(&'static [&'static str]),
}

fn sensitive(object: &Map<String, Value>) -> Option<Sensitive> {
    if object.len() == 1 && object.contains_key(REDACTED) {
        return Some(Sensitive::Whole);
    }
    if object.get("_tag").and_then(Value::as_str) == Some("Redacted")
        && object.contains_key("value")
    {
        return Some(Sensitive::Whole);
    }
    match object.get("type").and_then(Value::as_str) {
        Some("secret_text") => Some(Sensitive::Fields(&["text"])),
        Some("secret_key") => Some(Sensitive::Fields(&["keyBase64", "keyJwk"])),
        _ => None,
    }
}

fn is_envelope(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key(SEALED))
}

/// Calls `on` with every sensitive subtree of `value` not sealed yet, and
/// the name it goes by: the nearest object key above it, or a binding
/// item's `name`.
fn visit(
    value: &mut Value,
    name: &str,
    on: &mut dyn FnMut(&mut Value, &str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if is_envelope(value) {
        return Ok(());
    }
    match value {
        Value::Array(items) => {
            for item in items {
                visit(item, name, on)?;
            }
            Ok(())
        }
        Value::Object(object) => match sensitive(object) {
            Some(Sensitive::Whole) => on(value, name),
            Some(Sensitive::Fields(fields)) => {
                let name = (object.get("name").and_then(Value::as_str))
                    .unwrap_or(name)
                    .to_string();
                for field in fields {
                    if let Some(inner) = object.get_mut(*field)
                        && !is_envelope(inner)
                    {
                        on(inner, &name)?;
                    }
                }
                Ok(())
            }
            None => {
                for (key, inner) in object.iter_mut() {
                    visit(inner, key, on)?;
                }
                Ok(())
            }
        },
        _ => Ok(()),
    }
}

/// The plaintext secrets a sensitive subtree holds: a Redacted secret set
/// (an object of strings, as a Worker's `secrets` attribute) gives one per
/// entry, anything else one under `name`.
fn leaves(subtree: &Value, name: &str, found: &mut Vec<Found>) {
    let (inner, redacted) = match subtree.as_object() {
        Some(object) if object.len() == 1 && object.contains_key(REDACTED) => {
            (&object[REDACTED], true)
        }
        Some(object) if object.get("_tag").and_then(Value::as_str) == Some("Redacted") => {
            (&object["value"], true)
        }
        _ => (subtree, false),
    };
    match inner {
        Value::String(value) => found.push(Found {
            name: name.to_string(),
            value: value.clone(),
        }),
        Value::Object(set) if redacted && !set.is_empty() && set.values().all(Value::is_string) => {
            found.extend(set.iter().map(|(name, value)| Found {
                name: name.clone(),
                value: value.as_str().unwrap_or_default().to_string(),
            }));
        }
        other => found.push(Found {
            name: name.to_string(),
            value: other.to_string(),
        }),
    }
}

/// Seals every sensitive subtree of `value` not sealed yet, bound to
/// `key`, adding the plaintext it held to `found`. Returns how many it
/// sealed.
pub fn seal(
    key: &str,
    value: &mut Value,
    sealer: &Sealer,
    found: &mut Vec<Found>,
) -> anyhow::Result<usize> {
    let mut sealed = 0;
    visit(value, "", &mut |subtree, name| {
        leaves(subtree, name, found);
        let bound = Bound {
            k: key.to_string(),
            v: subtree.take(),
        };
        let ciphertext = sealer
            .seal(&serde_json::to_vec(&bound)?)
            .context("seal a Redacted State value")?;
        *subtree = envelope(&ciphertext);
        sealed += 1;
        Ok(())
    })?;
    Ok(sealed)
}

fn envelope(ciphertext: &[u8]) -> Value {
    let body = Envelope {
        v: VERSION,
        age: BASE64.encode(ciphertext),
    };
    let mut object = Map::new();
    object.insert(
        SEALED.to_string(),
        serde_json::to_value(body).expect("an envelope serializes"),
    );
    Value::Object(object)
}

/// Replaces every sealed subtree of `value` with what was sealed, refusing
/// one sealed for another key than `key`. Unsealed subtrees pass through.
pub fn open(key: &str, value: &mut Value, sealer: Option<&Sealer>) -> anyhow::Result<()> {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .try_for_each(|item| open(key, item, sealer)),
        Value::Object(object) if object.len() == 1 && object.contains_key(SEALED) => {
            let Some(sealer) = sealer else {
                bail!(
                    "State value {key} is sealed, but organismd has no secrets identity to open it; restore the identity in secrets.identityFile or the systemd credential {}",
                    crate::secrets::IDENTITY_CREDENTIAL
                );
            };
            let body: Envelope = serde_json::from_value(object[SEALED].clone())
                .with_context(|| format!("read a sealed value of State value {key}"))?;
            if body.v != VERSION {
                bail!(
                    "State value {key} holds a sealed value of unknown version {}",
                    body.v
                );
            }
            let ciphertext = BASE64
                .decode(body.age)
                .with_context(|| format!("decode a sealed value of State value {key}"))?;
            let plaintext = sealer
                .open(&ciphertext)
                .with_context(|| format!("open a sealed value of State value {key}"))?;
            let bound: Bound = serde_json::from_slice(&plaintext)
                .with_context(|| format!("read an opened value of State value {key}"))?;
            if bound.k != key {
                bail!("State value {key} holds a value sealed for another State value");
            }
            *value = bound.v;
            Ok(())
        }
        Value::Object(object) => object
            .values_mut()
            .try_for_each(|inner| open(key, inner, sealer)),
        _ => Ok(()),
    }
}

/// Whether `value` holds the envelope key anywhere, which only organismd
/// may write.
pub fn reserved(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(reserved),
        Value::Object(object) => object.contains_key(SEALED) || object.values().any(reserved),
        _ => false,
    }
}

/// Whether `value` holds a sensitive subtree that isn't sealed.
pub fn unsealed(value: &Value) -> bool {
    let mut copy = value.clone();
    let mut any = false;
    let _ = visit(&mut copy, "", &mut |_, _| {
        any = true;
        Ok(())
    });
    any
}

/// The plaintext secrets `value` holds, sealed or not, opening sealed ones
/// with `sealer`.
pub fn secrets(key: &str, value: &Value, sealer: &Sealer) -> anyhow::Result<Vec<Found>> {
    let mut opened = value.clone();
    open(key, &mut opened, Some(sealer))?;
    let mut found = Vec::new();
    visit(&mut opened, "", &mut |subtree, name| {
        leaves(subtree, name, &mut found);
        Ok(())
    })?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const CANARY: &str = "sk-live-canary-7f3a";

    fn sealer() -> Sealer {
        Sealer::new(age::x25519::Identity::generate())
    }

    /// A Worker row as Alchemy's state encoding persists one, a Brokered
    /// secret in its props, its attributes, its bindings and its `old`.
    fn row() -> Value {
        json!({
            "status": "updating",
            "logicalId": "Api",
            "props": { "env": { "API_KEY": { "__redacted__": CANARY }, "GREETING": "hello" } },
            "attr": {
                "secrets": { "__redacted__": { "API_KEY": CANARY, "OTHER": "o-1" } },
                "url": "http://x",
            },
            "bindings": [
                { "data": [
                    { "type": "secret_text", "name": "TOKEN", "text": CANARY },
                    { "type": "plain_text", "name": "PLAIN", "text": "visible" },
                    { "type": "secret_key", "name": "SIGNING", "keyBase64": CANARY, "keyJwk": { "k": CANARY } },
                ] },
            ],
            "old": { "props": { "env": { "API_KEY": { "_tag": "Redacted", "value": CANARY } } } },
        })
    }

    #[test]
    fn seals_every_shape_and_opens_to_the_same_json() {
        let sealer = sealer();
        let original = row();
        let mut value = original.clone();
        let mut found = Vec::new();
        let sealed = seal("resources/Api.json", &mut value, &sealer, &mut found).unwrap();
        assert_eq!(sealed, 6);
        let text = value.to_string();
        assert!(!text.contains(CANARY), "{text}");
        assert!(!text.contains("o-1"), "{text}");
        // What isn't sensitive stays readable, `status` included.
        assert_eq!(value["status"], "updating");
        assert_eq!(value["props"]["env"]["GREETING"], "hello");
        assert_eq!(value["bindings"][0]["data"][1]["text"], "visible");
        assert_eq!(value["bindings"][0]["data"][0]["name"], "TOKEN");
        let mut names: Vec<_> = found.iter().map(|found| found.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "API_KEY", "API_KEY", "API_KEY", "OTHER", "SIGNING", "SIGNING", "TOKEN"
            ]
        );
        open("resources/Api.json", &mut value, Some(&sealer)).unwrap();
        assert_eq!(value, original);
    }

    #[test]
    fn sealing_is_idempotent_and_leaves_sealed_bytes_alone() {
        let sealer = sealer();
        let mut value = row();
        seal("output", &mut value, &sealer, &mut Vec::new()).unwrap();
        let once = value.to_string();
        let mut found = Vec::new();
        assert_eq!(seal("output", &mut value, &sealer, &mut found).unwrap(), 0);
        assert!(found.is_empty());
        assert_eq!(value.to_string(), once);
        assert!(!unsealed(&value));
        assert!(unsealed(&row()));
    }

    #[test]
    fn open_passes_unsealed_values_through() {
        let mut value = row();
        open("output", &mut value, None).unwrap();
        assert_eq!(value, row());
        let mut plain = json!({ "a": [1, "b", null], "c": { "d": true } });
        seal("output", &mut plain, &sealer(), &mut Vec::new()).unwrap();
        assert_eq!(plain, json!({ "a": [1, "b", null], "c": { "d": true } }));
    }

    #[test]
    fn refuses_a_value_sealed_for_another_key() {
        let sealer = sealer();
        let mut value = row();
        seal("resources/Api.json", &mut value, &sealer, &mut Vec::new()).unwrap();
        let error = open("resources/Other.json", &mut value.clone(), Some(&sealer)).unwrap_err();
        assert!(
            format!("{error:#}").contains("sealed for another"),
            "{error:#}"
        );
        let error = open("resources/Api.json", &mut value, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("no secrets identity"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains(CANARY));
    }

    #[test]
    fn another_identity_cannot_open() {
        let mut value = row();
        seal("output", &mut value, &sealer(), &mut Vec::new()).unwrap();
        assert!(open("output", &mut value, Some(&sealer())).is_err());
    }

    #[test]
    fn finds_the_reserved_key_anywhere() {
        assert!(!reserved(&row()));
        assert!(reserved(&json!({ "a": [{ "b": { SEALED: {} } }] })));
        assert!(reserved(&json!({ SEALED: { "v": 1, "age": "" } })));
    }

    #[test]
    fn lists_the_secrets_a_sealed_value_holds() {
        let sealer = sealer();
        let mut value = row();
        seal("output", &mut value, &sealer, &mut Vec::new()).unwrap();
        let found = secrets("output", &value, &sealer).unwrap();
        assert_eq!(found.len(), 7);
        assert!(
            found
                .iter()
                .any(|found| found.name == "OTHER" && found.value == "o-1")
        );
    }
}
