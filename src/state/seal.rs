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
//!   `keyJwk` of a `secret_key` binding item or stock Alchemy SecretKey
//!   prop, which Alchemy unwraps before persisting State.
//!
//! Each becomes `{"__organism_sealed__": {"v": 1, "age": "<base64>"}}`, whose
//! ciphertext holds `{"at": {"stack", "stage", "key", "path"}, "v": <subtree>}`.
//! age has no associated data, so where the subtree belongs rides inside the
//! ciphertext, as JSON (whose strings can't be forged into another field):
//! the stack and stage (as their percent-encoded path segments), the State
//! key (`resources/<fqn>.json` or `output.json`) and the JSON path inside the
//! value (object keys as strings, array indices as numbers). Opening refuses
//! a ciphertext whose binding differs in any of them, so a sealed value
//! copied to another stack, stage, resource or field never opens there and
//! organismd never answers its plaintext to whoever can read that State.
//! There is one version, and no envelope opens without its binding. Sealing
//! skips what is sealed already, so it is idempotent and leaves those bytes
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
/// How many arrays and objects of a State value written through the API may
/// nest in each other. serde_json reads back at most 127, and a snapshot
/// wraps the value in a few of its own.
pub const MAX_LEVELS: usize = 64;
/// How many sensitive subtrees such a value may hold, each sealed on its own.
pub const MAX_SENSITIVE: usize = 1000;
/// How many bytes the JSON path of anything in such a value may take, its
/// object keys and array indices joined by `/`. Every sealed subtree carries
/// its own path.
pub const MAX_PATH: usize = 4096;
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

/// The State value a subtree belongs to: its stack and stage, as their
/// percent-encoded path segments, and its State key.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub stack: &'a str,
    pub stage: &'a str,
    pub key: &'a str,
}

impl std::fmt::Display for Scope<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} of stack {} stage {}",
            self.key, self.stack, self.stage
        )
    }
}

/// Where a sealed subtree belongs, as it rides in the ciphertext.
#[derive(PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct At {
    stack: String,
    stage: String,
    key: String,
    path: Vec<Value>,
}

impl At {
    fn of(scope: Scope, path: &[Value]) -> Self {
        Self {
            stack: scope.stack.to_string(),
            stage: scope.stage.to_string(),
            key: scope.key.to_string(),
            path: path.to_vec(),
        }
    }
}

/// The sealed plaintext: the subtree, bound to where it belongs.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    at: At,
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
        _ if object.get("kind").and_then(Value::as_str) == Some("Cloudflare.Workers.SecretKey") => {
            Some(Sensitive::Fields(&["keyBase64", "keyJwk"]))
        }
        _ => None,
    }
}

fn is_envelope(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key(SEALED))
}

/// What [`visit`] calls with each sensitive subtree, its name and its path.
type OnSensitive<'a> = dyn FnMut(&mut Value, &str, &[Value]) -> anyhow::Result<()> + 'a;

/// Calls `on` with every sensitive subtree of `value` not sealed yet, the
/// name it goes by (the nearest object key above it, or a binding item's
/// `name`) and its JSON path in the value.
fn visit(
    value: &mut Value,
    name: &str,
    path: &mut Vec<Value>,
    on: &mut OnSensitive,
) -> anyhow::Result<()> {
    if is_envelope(value) {
        return Ok(());
    }
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(Value::from(index));
                visit(item, name, path, on)?;
                path.pop();
            }
            Ok(())
        }
        Value::Object(object) => match sensitive(object) {
            Some(Sensitive::Whole) => on(value, name, path),
            Some(Sensitive::Fields(fields)) => {
                let name = (object.get("name").and_then(Value::as_str))
                    .unwrap_or(name)
                    .to_string();
                for (key, inner) in object.iter_mut() {
                    path.push(Value::from(key.as_str()));
                    if fields.contains(&key.as_str()) {
                        if !is_envelope(inner) {
                            on(inner, &name, path)?;
                        }
                    } else {
                        visit(inner, key, path, on)?;
                    }
                    path.pop();
                }
                Ok(())
            }
            None => {
                for (key, inner) in object.iter_mut() {
                    path.push(Value::from(key.as_str()));
                    visit(inner, key, path, on)?;
                    path.pop();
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
/// `scope` and its path in `value`, adding the plaintext it held to
/// `found`. Returns how many it sealed.
pub fn seal(
    scope: Scope,
    value: &mut Value,
    sealer: &Sealer,
    found: &mut Vec<Found>,
) -> anyhow::Result<usize> {
    let mut sealed = 0;
    visit(value, "", &mut Vec::new(), &mut |subtree, name, path| {
        leaves(subtree, name, found);
        let bound = Bound {
            at: At::of(scope, path),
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
/// one sealed for anywhere but `scope` and the path it sits at. Unsealed
/// subtrees pass through.
pub fn open(scope: Scope, value: &mut Value, sealer: Option<&Sealer>) -> anyhow::Result<()> {
    open_at(scope, value, &mut Vec::new(), sealer)
}

fn open_at(
    scope: Scope,
    value: &mut Value,
    path: &mut Vec<Value>,
    sealer: Option<&Sealer>,
) -> anyhow::Result<()> {
    let key = scope;
    match value {
        Value::Array(items) => items.iter_mut().enumerate().try_for_each(|(index, item)| {
            path.push(Value::from(index));
            let opened = open_at(scope, item, path, sealer);
            path.pop();
            opened
        }),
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
            if bound.at != At::of(scope, path) {
                bail!("State value {key} holds a value sealed for another State value or field");
            }
            *value = bound.v;
            Ok(())
        }
        Value::Object(object) => object.iter_mut().try_for_each(|(field, inner)| {
            path.push(Value::from(field.as_str()));
            let opened = open_at(scope, inner, path, sealer);
            path.pop();
            opened
        }),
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

/// How many sensitive subtrees `value` holds that aren't sealed.
fn count_unsealed(value: &Value) -> usize {
    let mut copy = value.clone();
    let mut count = 0;
    let _ = visit(&mut copy, "", &mut Vec::new(), &mut |_, _, _| {
        count += 1;
        Ok(())
    });
    count
}

/// Whether `value` holds a sensitive subtree that isn't sealed.
pub fn unsealed(value: &Value) -> bool {
    count_unsealed(value) > 0
}

/// Why a value written through the API is over a limit, if it is. It never
/// repeats any of the value. Only new writes are held to the limits: State
/// already stored is sealed, copied and opened whatever its size.
pub fn over_limit(value: &Value) -> Option<String> {
    over_shape(value, 0, 0).or_else(|| {
        (count_unsealed(value) > MAX_SENSITIVE).then(|| {
            format!("a State value may hold at most {MAX_SENSITIVE} Redacted values and secret binding fields")
        })
    })
}

/// Why `value`, inside `levels` arrays and objects at a path of `path`
/// bytes, nests too deep or holds too long a path.
fn over_shape(value: &Value, levels: usize, path: usize) -> Option<String> {
    // A Redacted value is sealed whole, so what it holds is at no path of
    // the value's own and is measured from the Redacted value.
    let path = match value.as_object().and_then(sensitive) {
        Some(Sensitive::Whole) => 0,
        _ => path,
    };
    let inner = |bytes: usize, item: &Value| {
        let path = path + usize::from(levels > 0) + bytes;
        if path > MAX_PATH {
            return Some(format!(
                "the path of a field in a State value may take at most {MAX_PATH} bytes"
            ));
        }
        over_shape(item, levels + 1, path)
    };
    match value {
        Value::Array(_) | Value::Object(_) if levels == MAX_LEVELS => Some(format!(
            "a State value may nest at most {MAX_LEVELS} levels deep"
        )),
        Value::Array(items) => (items.iter().enumerate())
            .find_map(|(index, item)| inner(index.to_string().len(), item)),
        Value::Object(object) => object.iter().find_map(|(key, item)| inner(key.len(), item)),
        _ => None,
    }
}

/// The plaintext secrets `value` holds, sealed or not, opening sealed ones
/// with `sealer`.
pub fn secrets(scope: Scope, value: &Value, sealer: &Sealer) -> anyhow::Result<Vec<Found>> {
    let mut opened = value.clone();
    open(scope, &mut opened, Some(sealer))?;
    let mut found = Vec::new();
    visit(&mut opened, "", &mut Vec::new(), &mut |subtree, name, _| {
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

    fn at(key: &str) -> Scope<'_> {
        Scope {
            stack: "shop",
            stage: "dev",
            key,
        }
    }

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
        let sealed = seal(at("resources/Api.json"), &mut value, &sealer, &mut found).unwrap();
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
        open(at("resources/Api.json"), &mut value, Some(&sealer)).unwrap();
        assert_eq!(value, original);
    }

    #[test]
    fn seals_secret_key_material_and_redacted_siblings() {
        let sealer = sealer();
        let original = json!({ "props": { "env": {
            "RAW": { "kind": "Cloudflare.Workers.SecretKey", "format": "raw", "keyBase64": CANARY,
                "algorithm": { "label": { "__redacted__": CANARY } } },
            "JWK": { "type": "secret_key", "format": "jwk", "keyJwk": { "k": CANARY },
                "algorithm": [{ "_tag": "Redacted", "value": CANARY }] },
        } } });
        let mut value = original.clone();
        let scope = at("resources/SecretKeys.json");
        assert_eq!(
            seal(scope, &mut value, &sealer, &mut Vec::new()).unwrap(),
            4
        );
        assert!(!value.to_string().contains(CANARY));
        open(scope, &mut value, Some(&sealer)).unwrap();
        assert!(value == original);
    }

    #[test]
    fn sealing_is_idempotent_and_leaves_sealed_bytes_alone() {
        let sealer = sealer();
        let mut value = row();
        seal(at("output"), &mut value, &sealer, &mut Vec::new()).unwrap();
        let once = value.to_string();
        let mut found = Vec::new();
        assert_eq!(
            seal(at("output"), &mut value, &sealer, &mut found).unwrap(),
            0
        );
        assert!(found.is_empty());
        assert_eq!(value.to_string(), once);
        assert!(!unsealed(&value));
        assert!(unsealed(&row()));
    }

    #[test]
    fn open_passes_unsealed_values_through() {
        let mut value = row();
        open(at("output"), &mut value, None).unwrap();
        assert_eq!(value, row());
        let mut plain = json!({ "a": [1, "b", null], "c": { "d": true } });
        seal(at("output"), &mut plain, &sealer(), &mut Vec::new()).unwrap();
        assert_eq!(plain, json!({ "a": [1, "b", null], "c": { "d": true } }));
    }

    #[test]
    fn refuses_a_value_sealed_for_another_key() {
        let sealer = sealer();
        let mut value = row();
        seal(
            at("resources/Api.json"),
            &mut value,
            &sealer,
            &mut Vec::new(),
        )
        .unwrap();
        let error = open(
            at("resources/Other.json"),
            &mut value.clone(),
            Some(&sealer),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("sealed for another"),
            "{error:#}"
        );
        let error = open(at("resources/Api.json"), &mut value, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("no secrets identity"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains(CANARY));
    }

    #[test]
    fn a_sealed_value_opens_nowhere_but_where_it_was_sealed() {
        let sealer = sealer();
        let mut value = row();
        let key = "resources/Api.json";
        seal(at(key), &mut value, &sealer, &mut Vec::new()).unwrap();
        // The same bytes under another stack, stage, State key or output.
        for scope in [
            Scope {
                stack: "other",
                stage: "dev",
                key,
            },
            Scope {
                stack: "shop",
                stage: "prod",
                key,
            },
            Scope {
                stack: "shop",
                stage: "dev",
                key: "resources/Other.json",
            },
            Scope {
                stack: "shop",
                stage: "dev",
                key: "output.json",
            },
            // An encoded segment can't be shifted into its neighbour.
            Scope {
                stack: "shop/dev",
                stage: "",
                key,
            },
        ] {
            let error = open(scope, &mut value.clone(), Some(&sealer)).unwrap_err();
            assert!(
                format!("{error:#}").contains("sealed for another"),
                "{error:#}"
            );
        }
        // Moved to another field of the same value.
        let mut moved = value.clone();
        moved["attr"]["url"] = moved["props"]["env"]["API_KEY"].take();
        moved["props"]["env"]["API_KEY"] = json!("x");
        let error = open(at(key), &mut moved, Some(&sealer)).unwrap_err();
        assert!(
            format!("{error:#}").contains("another State value or field"),
            "{error:#}"
        );
        // Where it was sealed, it opens.
        open(at(key), &mut value, Some(&sealer)).unwrap();
        assert_eq!(value, row());
    }

    #[test]
    fn an_envelope_of_another_version_or_shape_never_opens() {
        let sealer = sealer();
        let mut value = json!({ "t": { "__redacted__": CANARY } });
        seal(at("output.json"), &mut value, &sealer, &mut Vec::new()).unwrap();
        let mut downgraded = value.clone();
        downgraded["t"][SEALED]["v"] = json!(0);
        assert!(open(at("output.json"), &mut downgraded, Some(&sealer)).is_err());
        // A ciphertext of a bare subtree, without its binding, is refused.
        let bare = sealer
            .seal(&serde_json::to_vec(&json!({ "v": CANARY })).unwrap())
            .unwrap();
        let mut unbound = json!({ "t": envelope(&bare) });
        assert!(open(at("output.json"), &mut unbound, Some(&sealer)).is_err());
    }

    #[test]
    fn another_identity_cannot_open() {
        let mut value = row();
        seal(at("output"), &mut value, &sealer(), &mut Vec::new()).unwrap();
        assert!(open(at("output"), &mut value, Some(&sealer())).is_err());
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
        seal(at("output"), &mut value, &sealer, &mut Vec::new()).unwrap();
        let found = secrets(at("output"), &value, &sealer).unwrap();
        assert_eq!(found.len(), 7);
        assert!(
            found
                .iter()
                .any(|found| found.name == "OTHER" && found.value == "o-1")
        );
    }
}
