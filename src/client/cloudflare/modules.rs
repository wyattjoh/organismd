//! The modules of the copier Worker that stands in for a Worker on Cloudflare.

use std::borrow::Cow;

use anyhow::ensure;

pub(super) struct Module {
    pub name: &'static str,
    pub source: Cow<'static, str>,
}

/// Whether the copier can export a class of this name: it goes into JavaScript, and `default` is
/// the Worker's handlers.
pub(super) fn exportable(class: &str) -> bool {
    let letter = |c: char| c.is_ascii_alphabetic() || c == '_' || c == '$';
    class.starts_with(letter)
        && class.chars().all(|c| letter(c) || c.is_ascii_digit())
        && class != "default"
}

/// The copier's modules, the main one first. `classes` are all the Durable Object classes of the
/// Worker, each of which the main module exports as the copier, or its alarms would be lost.
pub(super) fn modules(classes: &[&str]) -> anyhow::Result<Vec<Module>> {
    let mut exports = String::from("default");
    for class in classes {
        ensure!(
            exportable(class),
            "a Durable Object class can't be exported under the name {class:?}"
        );
        exports.push_str(", CloudflareCopier as ");
        exports.push_str(class);
    }
    let module = |name, source| Module {
        name,
        source: Cow::Borrowed(source),
    };
    Ok(vec![
        Module {
            name: "worker.js",
            source: format!("export {{ {exports} }} from \"./cloudflare.js\";\n").into(),
        },
        module(
            "cloudflare.js",
            include_str!("../../workerd/config/copier/cloudflare.js"),
        ),
        module(
            "copier.js",
            include_str!("../../workerd/config/copier/copier.js"),
        ),
        module(
            "codec.js",
            include_str!("../../workerd/config/copier/codec.js"),
        ),
    ])
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
