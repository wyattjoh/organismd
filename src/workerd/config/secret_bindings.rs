//! Encode Commit-only bindings without letting their values affect Version.

use base64::Engine as _;

use crate::secrets::commit_sets::{Algorithm, KeyUsage, SecretBinding};
use crate::workerd_capnp::worker::binding::{Builder, crypto_key};

pub(super) fn write(
    mut binding: Builder<'_>,
    name: &str,
    secret: &SecretBinding,
    redact: bool,
) -> Result<(), String> {
    binding.set_name(name);
    match secret {
        SecretBinding::SecretText { text } => binding.set_text(if redact { "" } else { text }),
        SecretBinding::Json { json } => binding.set_json(if redact {
            "null".into()
        } else {
            json.to_string()
        }),
        SecretBinding::SecretKey {
            key_base64,
            key_jwk,
            algorithm,
            extractable,
            usages,
        } => {
            let mut key = binding.init_crypto_key();
            if redact {
                // Preserve the binding kind and name, not any key material or
                // free-form import parameters (which can themselves carry data).
                key.set_raw(&[]);
                return Ok(());
            }
            match (key_base64, key_jwk) {
                (Some(encoded), None) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|_| format!("secret_key binding {name:?} has invalid base64"))?;
                    key.set_raw(&bytes);
                }
                (None, Some(jwk)) => {
                    key.set_jwk(serde_json::to_string(jwk).expect("JSON map serializes"))
                }
                _ => {
                    return Err(format!(
                        "secret_key binding {name:?} needs exactly one of keyBase64 and keyJwk"
                    ));
                }
            }
            match algorithm {
                Algorithm::Name(name) => key.reborrow().get_algorithm().set_name(name),
                Algorithm::Params(params) => key
                    .reborrow()
                    .get_algorithm()
                    .set_json(serde_json::to_string(params).expect("JSON map serializes")),
            }
            key.set_extractable(*extractable);
            let mut output = key.init_usages(usages.len() as u32);
            for (i, usage) in usages.iter().enumerate() {
                use crypto_key::Usage as To;
                let usage = match usage {
                    KeyUsage::Encrypt => To::Encrypt,
                    KeyUsage::Decrypt => To::Decrypt,
                    KeyUsage::Sign => To::Sign,
                    KeyUsage::Verify => To::Verify,
                    KeyUsage::DeriveKey => To::DeriveKey,
                    KeyUsage::DeriveBits => To::DeriveBits,
                    KeyUsage::WrapKey => To::WrapKey,
                    KeyUsage::UnwrapKey => To::UnwrapKey,
                };
                output.set(i as u32, usage);
            }
        }
    }
    Ok(())
}
