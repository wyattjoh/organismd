//! A re-upload of a version of the Worker's own, so that the copier is never its latest version.
//!
//! `wrangler versions secret put` and a deployment of the latest version build on whatever was
//! uploaded last, and Cloudflare deletes neither that version nor a live one.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context as _, bail};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::time::sleep;

use super::api::{self, Api};
use super::swap::{Deployments, Share, among};
use super::{UPLOAD, Upload, is_copier, plain, text, upload_version};

/// What a version has that an upload takes as it is.
const COPIED: [&str; 9] = [
    "main_module",
    "compatibility_date",
    "compatibility_flags",
    "limits",
    "placement",
    "usage_model",
    "cache_options",
    "package_dependencies",
    "exports",
];

/// What the API only reads.
const READ: [&str; 12] = [
    "annotations",
    "author_email",
    "author_id",
    "created_on",
    "env",
    "exports_reconciliation",
    "id",
    "migration_tag",
    "number",
    "source",
    "startup_time_ms",
    "urls",
];

pub struct StandIn {
    /// The version that it is a copy of.
    pub source: String,
    body: Value,
    /// The source's fields that aren't known, which the copy may lack.
    unknown: Vec<String>,
    /// The name and type of each of the source's bindings.
    bindings: BTreeSet<(String, String)>,
}

fn bindings(version: &Value) -> BTreeSet<(String, String)> {
    let bindings = version["bindings"].as_array().into_iter().flatten();
    bindings
        .map(|binding| (text(&binding["name"]), text(&binding["type"])))
        .collect()
}

/// A stand-in for the Worker's latest version, or for `main` if that is a copier, and the ID of
/// the latest. The inner error says why there can't be one.
pub async fn look(
    api: &Api,
    worker: &str,
    recorded: &[Share],
    main: &str,
) -> anyhow::Result<(Result<StandIn, String>, String)> {
    let read = async |id: &str| {
        let path = format!("workers/workers/{worker}/versions/{id}?include=modules");
        let answer = api.send(Method::GET, &path, None, UPLOAD).await?;
        anyhow::Ok(answer.result)
    };
    let mut source = read("latest").await?;
    let latest = text(&source["id"]);
    if !plain(&latest) {
        bail!("Cloudflare names no latest version of Worker {worker}");
    }
    if is_copier(&source) {
        source = read(main).await?;
    }
    let live = among(recorded, &text(&source["id"]));
    Ok((StandIn::of(&source, live), latest))
}

impl StandIn {
    /// Or why an upload can't make the same as `source` again.
    fn of(source: &Value, live: bool) -> Result<Self, String> {
        let id = text(&source["id"]);
        let not = |why: &str| Err(format!("version {id} {why}"));
        let Some(fields) = source.as_object() else {
            return not("can't be read");
        };
        let empty = |value: &Value| value.is_null() || value.as_array().is_some_and(Vec::is_empty);
        let assets = bindings(source).iter().any(|(_, kind)| kind == "assets");
        if assets || !empty(&source["assets"]) {
            return not("has static assets");
        }
        if !empty(&source["containers"]) {
            return not("has containers");
        }
        if empty(&source["modules"]) || source["main_module"].is_null() {
            return not("has no modules");
        }
        if !live && !empty(&source["migrations"]) {
            return not("has migrations that no deployment has run");
        }
        // Cloudflare's answers differ from its schema, so none of these refuses an export.
        let handled = ["assets", "bindings", "containers", "migrations", "modules"];
        let known = [&COPIED[..], &READ, &handled].concat();
        let unknown = (fields.iter())
            .filter(|(name, value)| !value.is_null() && !known.contains(&name.as_str()))
            .map(|(name, _)| name.clone())
            .collect();
        let modules: Vec<Value> = (source["modules"].as_array().into_iter().flatten())
            .map(|module| {
                json!({
                    "name": module["name"],
                    "content_type": module["content_type"],
                    "content_base64": module["content_base64"],
                })
            })
            .collect();
        let bindings = bindings(source);
        let inherited: Vec<Value> = (bindings.iter())
            .map(|(name, _)| json!({ "type": "inherit", "name": name, "version_id": id }))
            .collect();
        let message = format!("the same as version {id}, uploaded again by organismctl");
        let mut body = json!({
            "modules": modules,
            "bindings": inherited,
            "annotations": { "workers/message": message },
        });
        for name in COPIED {
            if !source[name].is_null() {
                body[name] = source[name].clone();
            }
        }
        Ok(Self {
            source: id,
            body,
            unknown,
            bindings,
        })
    }

    /// The names of the fields that the copy may lack, to say them.
    pub fn lacks(&self) -> Option<String> {
        let names: Vec<String> = (self.unknown.iter())
            .map(|name| format!("{name:?}"))
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    }

    /// Uploads it once, and answers its ID.
    pub async fn upload(
        &self,
        api: &Api,
        worker: &str,
        timeout: Duration,
    ) -> Result<String, api::Error> {
        upload_version(api, worker, &self.body, timeout).await
    }

    /// Uploads it over `before`, which has to be the latest version, until it is the latest itself.
    pub async fn make_latest(
        &self,
        api: &Api,
        worker: &str,
        before: &str,
        made: &mut Upload,
    ) -> anyhow::Result<()> {
        expect_latest(api, worker, before).await?;
        let id = made.note(self.upload(api, worker, UPLOAD)).await?;
        let latest = expect_latest(api, worker, &id).await?;
        if bindings(&latest) != self.bindings {
            bail!(
                "version {id} hasn't the bindings of version {}",
                self.source
            );
        }
        Ok(())
    }
}

/// The latest version, if it is `expected`. Asked a few times, as an upload may take a moment to
/// show.
pub async fn expect_latest(api: &Api, worker: &str, expected: &str) -> anyhow::Result<Value> {
    if !plain(expected) {
        bail!("{expected:?} is no version ID");
    }
    let deployments = Deployments { api, worker };
    let mut latest = deployments.version("latest").await;
    for _ in 0..4 {
        if matches!(&latest, Ok(latest) if latest["id"] == expected) {
            break;
        }
        sleep(Duration::from_secs(1)).await;
        latest = deployments.version("latest").await;
    }
    let latest = latest.context("can't read the Worker's latest version")?;
    let id = text(&latest["id"]);
    if !plain(&id) {
        bail!("Cloudflare names no latest version of Worker {worker}");
    }
    if id != expected {
        bail!("Worker {worker} got a new version meanwhile: {id} is the latest");
    }
    Ok(latest)
}
