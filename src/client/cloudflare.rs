//! Copies of a Worker's Durable Objects on Cloudflare, without organismd.
//!
//! The Worker is deployed as a copier for as long as the copy takes, and its own versions are
//! deployed again afterwards ([`swap`]).

mod api;
mod export;
mod modules;
mod swap;

use std::collections::{BTreeSet, HashSet};
use std::io::{self, BufRead as _, BufReader, IsTerminal as _, Write as _};
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::pin;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
use reqwest::{Method, Url};
use serde_json::{Value, json};

use self::api::Api;
use self::export::{Copier, Exported};
use self::swap::{Deployments, Meanwhile, Restored, Share};
use super::objects::{Output, interrupted, printable, read_names};
use crate::objects::{self, FORMAT, Header};
use crate::token;

/// `eprintln!` panics on a closed stderr, and a panic would leave the copier deployed.
macro_rules! say {
    ($($arg:tt)*) => {{
        let line = crate::client::objects::printable(&format!($($arg)*));
        let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{line}\n"));
    }};
}
use say;

const TOKEN_ENV: &str = "CLOUDFLARE_API_TOKEN";
const ACCOUNT_ENV: &str = "CLOUDFLARE_ACCOUNT_ID";

/// The CPU time each request of the copier has.
const CPU_MS: u64 = 300_000;

/// The first compatibility date with RPC, which the copier needs.
const RPC_DATE: &str = "2024-04-03";

/// The bindings that only the copier's own versions have.
const OBJECTS: &str = "ORGANISM_OBJECTS";
const RUN: &str = "ORGANISM_RUN";

/// The copier's secret, which a later `wrangler deploy` may have carried into the Worker's own
/// version.
const SECRET: &str = "ORGANISM_SECRET";

/// The most names listed of those whose objects hold nothing.
const LISTED: usize = 20;

#[derive(Subcommand)]
pub enum Command {
    /// Copy the named objects of a Worker's class to a new file.
    ///
    /// The Worker is down meanwhile: a copier is deployed in its place, and then
    /// its own versions again. The file is one that `do import` takes, with the
    /// same --names. The API token is read from CLOUDFLARE_API_TOKEN.
    Export(Args),
}

#[derive(clap::Args)]
pub struct Args {
    /// The Worker's name.
    worker: String,
    /// The Durable Object class's name.
    class: String,
    /// A file with the objects' names, one on each line, as `do import` takes it.
    #[arg(long, value_name = "FILE")]
    names: PathBuf,
    /// The file to create, which must not exist.
    #[arg(long)]
    out: PathBuf,
    /// The account's ID [default: CLOUDFLARE_ACCOUNT_ID].
    #[arg(long)]
    account: Option<String>,
    /// Where the Worker answers [default: its workers.dev URL].
    #[arg(long)]
    url: Option<String>,
    /// Don't ask before the Worker is taken down.
    #[arg(long)]
    yes: bool,
}

/// Answers the exit code. Errors are shown here, as stderr may be closed.
pub async fn run(command: Command) -> i32 {
    let Command::Export(args) = command;
    match export_class(&args).await {
        Ok(()) => 0,
        Err(error) => {
            say!("error: {error:#}");
            1
        }
    }
}

/// What is known of the Worker before anything is changed.
struct Found {
    /// The live versions.
    recorded: Vec<Share>,
    /// The one of those with the most traffic, and its settings.
    main: String,
    version: Value,
    /// Every Durable Object class of the Worker.
    classes: BTreeSet<String>,
    /// The Cloudflare IDs of the class's objects that hold data.
    stored: Vec<String>,
    origin: String,
}

/// What became of the copier's version before it was ever deployed.
enum Upload {
    NotMade,
    /// The upload was sent, and no answer says whether it made a version.
    Unknown,
    Made(String),
}

/// A name that is safe in a URL's path.
fn plain(text: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    !text.is_empty() && !text.starts_with('-') && text.chars().all(plain)
}

fn is_copier(version: &Value) -> bool {
    let bindings = version["bindings"].as_array();
    let mut bindings = bindings.into_iter().flatten();
    bindings.any(|binding| binding["name"] == OBJECTS || binding["name"] == RUN)
}

/// Says `lead` and the commands that restore by hand, and fails if that couldn't be shown.
fn say_by_hand(lead: &str, by_hand: &[String]) -> io::Result<()> {
    let mut stderr = io::stderr();
    writeln!(stderr, "{}", printable(lead))?;
    for command in by_hand {
        writeln!(stderr, "  {}", printable(command))?;
    }
    Ok(())
}

async fn export_class(args: &Args) -> anyhow::Result<()> {
    let Args {
        worker, class, out, ..
    } = args;
    if !plain(worker) {
        bail!("{worker:?} is no Worker's name");
    }
    if !modules::exportable(class) {
        bail!("{class:?} is no class name that can be exported");
    }
    let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let account = (args.account.clone().or_else(|| set(ACCOUNT_ENV)))
        .with_context(|| format!("name the account with --account or {ACCOUNT_ENV}"))?;
    if !plain(&account) {
        bail!("{account:?} is no account ID");
    }
    let token = set(TOKEN_ENV).with_context(|| format!("set {TOKEN_ENV} to an API token"))?;
    let given = args.url.as_deref().map(origin).transpose()?;
    // Before there is a temporary file, so that it is always removed.
    let mut interrupted = pin!(interrupted());
    let mut output = Output::new(out)?;
    let names = read_names(&args.names)?;
    let api = Api::new(&account, token)?;

    let mut uploaded = Upload::NotMade;
    let prepared = async {
        let found = look(&api, worker, class, given).await?;
        confirm(args, &found).await?;
        let run = token::hex(&token::random::<16>()?);
        let secret = token::random::<32>()?;
        let hexed = token::hex(&secret);
        let ours = upload(&api, args, &found, &run, &hexed, &mut uploaded).await?;
        // The prompt and the upload took a while, and what was recorded is what gets restored.
        let live = (Deployments { api: &api, worker }).live().await?;
        if !swap::same(&live, &found.recorded) {
            bail!("Worker {worker} was deployed meanwhile, so nothing was changed; run this again");
        }
        let copier = Copier::new(found.origin.clone(), run, &secret)?;
        let by_hand = (Deployments { api: &api, worker }).by_hand(&found.recorded);
        let lead = format!("If this command is killed, restore Worker {worker} with either of:");
        say_by_hand(&lead, &by_hand)
            .context("the restore commands can't be shown, so nothing was deployed")?;
        anyhow::Ok((found, copier, ours, by_hand))
    };
    let prepared = tokio::select! {
        biased;
        () = &mut interrupted => Err(anyhow!("interrupted; nothing was deployed")),
        prepared = prepared => prepared,
    };
    let (found, copier, ours, by_hand) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            match &uploaded {
                Upload::NotMade => {}
                Upload::Unknown => say!(
                    "warning: a version of Worker {worker} may have been uploaded; it is never \
                     deployed, but holds a one-time secret, which is of no use"
                ),
                Upload::Made(version) => {
                    if let Err(error) = delete(&api, worker, version).await {
                        warn_kept(version, true, &error);
                    }
                }
            }
            return Err(error);
        }
    };

    let deployments = Deployments { api: &api, worker };
    let header = Header {
        format: FORMAT,
        class: class.clone(),
        unique_key: format!("cloudflare:v1:{worker}:{class}"),
        sqlite: true,
        compatibility_date: text(&found.version["compatibility_date"]),
        compatibility_flags: flags(&found.version),
        workerd: "cloudflare".into(),
        objects: 0,
    };
    let work = async {
        copier.reached().await?;
        let ids = copier.ids(&names).await?;
        let stored = found.stored.len();
        let exported = export::write(&copier, &names, &ids, header, &mut output, stored).await?;
        anyhow::Ok((exported, ids))
    };
    say!("Worker {worker} is down while its {class} objects are copied.");
    let mut meanwhile = Meanwhile::default();
    let (result, mut restored) = deployments
        .swapped(
            &found.recorded,
            &ours,
            &mut interrupted,
            work,
            &mut meanwhile,
        )
        .await;
    let mut copying = None;
    // The deployment of the copier can take effect after a restore, so all that is live is looked
    // at again, before and after its version is deleted.
    let mut settled = matches!(restored, Restored::Failed(_));
    for _ in 0..3 {
        if settled {
            break;
        }
        copying = copier.still_answers().await;
        let live = match deployments.look().await {
            Ok(live) => live,
            Err(error) => {
                restored = Restored::Failed(format!("can't tell what is live: {error:#}"));
                settled = true;
                break;
            }
        };
        let ours_live = swap::among(&live, &ours);
        restored = if swap::same(&live, &found.recorded) {
            Restored::Back
        } else {
            // It leaves alone what somebody else deployed.
            deployments
                .restore(&found.recorded, &ours, &mut meanwhile)
                .await
        };
        // The URL has to be asked again after a deployment.
        if ours_live && !matches!(restored, Restored::Failed(_)) {
            continue;
        }
        // A second sign, for a copier that the bindings didn't show.
        if matches!(restored, Restored::Others) && copying == Some(true) {
            let reason = format!("{} still answers as the copier", found.origin);
            restored = Restored::Failed(reason);
        }
        if matches!(restored, Restored::Failed(_)) {
            settled = true;
            break;
        }
        let Err(error) = delete(&api, worker, &ours).await else {
            settled = true;
            break;
        };
        // A refusal may be because it is live after all.
        let live = deployments.look().await;
        if let Ok(live) = &live
            && !swap::among(live, &ours)
        {
            warn_kept(&ours, true, &error);
            settled = true;
        } else {
            say!("warning: the copier's version {ours} can't be deleted yet: {error}");
        }
    }
    if !settled {
        let reason = "can't tell whether the copier's version is gone";
        restored = Restored::Failed(reason.into());
    }
    // What was left alone is gone too, if the recorded versions are live after all.
    if matches!(restored, Restored::Back) {
        meanwhile.replaced.append(&mut meanwhile.left);
    }
    if !meanwhile.replaced.is_empty() && !matches!(restored, Restored::Failed(_)) {
        let others: Vec<&str> = meanwhile.replaced.iter().map(String::as_str).collect();
        say!(
            "warning: a deployment made meanwhile, with {}, was replaced",
            others.join(", ")
        );
    }
    match &restored {
        Restored::Back => say!("Worker {worker} runs its own versions again."),
        Restored::Others => {
            say!(
                "warning: somebody else deployed Worker {worker} meanwhile, so that was left as \
                 it is"
            );
            let lead = "What was live before can be deployed again with either of:";
            let _ = say_by_hand(lead, &by_hand);
        }
        Restored::Failed(reason) => {
            say!("Worker {worker} is NOT restored: {reason}");
            let _ = say_by_hand("Restore it now, with either of:", &by_hand);
        }
    }
    match copying {
        _ if matches!(restored, Restored::Failed(_)) => {}
        Some(true) => say!("warning: {} still answers as the copier", found.origin),
        None => say!(
            "warning: can't tell whether {} still answers as the copier",
            found.origin
        ),
        Some(false) => {}
    }
    let (exported, ids) = result.context("no file was written")?;
    // The Worker is restored, so this may take its time.
    keep(output).await?;
    report(args, &found, &exported, &ids);
    match restored {
        Restored::Back => Ok(()),
        Restored::Others => bail!(
            "somebody else deployed Worker {worker} during the export; {} was written",
            out.display()
        ),
        Restored::Failed(_) => bail!(
            "Worker {worker} is not restored; {} was written",
            out.display()
        ),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn flags(version: &Value) -> Vec<String> {
    let flags = version["compatibility_flags"].as_array();
    flags.into_iter().flatten().map(text).collect()
}

/// The origin of `url`, which has to be https but for this machine, and have nothing after it:
/// the copier is asked at the origin, so a Worker that answers under a path would go down for
/// nothing.
fn origin(url: &str) -> anyhow::Result<String> {
    let url = Url::parse(url)
        .ok()
        .filter(|url| url.has_host())
        .context("--url must be an https URL")?;
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost"
        || address
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback) {
        bail!("--url must be an https URL");
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        bail!("--url must be where the Worker answers, with no path, query or fragment");
    }
    Ok(url.origin().ascii_serialization())
}

/// Reads all that the export needs, and refuses what can't be exported.
async fn look(api: &Api, worker: &str, class: &str, url: Option<String>) -> anyhow::Result<Found> {
    let deployments = Deployments { api, worker };
    let recorded = deployments.live().await?;
    let main = (recorded.iter())
        .max_by(|one, other| one.percentage.total_cmp(&other.percentage))
        .expect("a deployment has a version")
        .version_id
        .clone();
    let mut version = Value::Null;
    for share in &recorded {
        let id = &share.version_id;
        let read = deployments.version(id).await?;
        if is_copier(&read) {
            bail!(
                "version {id}, which is live, has the bindings of an earlier copier; deploy the \
                 Worker's own version first, and let any other export of it end"
            );
        }
        if *id == main {
            version = read;
        }
    }

    let mut namespaces = Vec::new();
    for page in 1.. {
        let path = format!("workers/durable_objects/namespaces?page={page}&per_page=1000");
        let listed = api.get(&path).await?;
        let listed = listed.as_array().cloned().unwrap_or_default();
        let last = listed.len() < 1000;
        namespaces.extend(
            listed
                .into_iter()
                .filter(|namespace| namespace["script"] == worker),
        );
        if last {
            break;
        }
    }
    let namespace = (namespaces.iter())
        .find(|namespace| namespace["class"] == class)
        .with_context(|| format!("Worker {worker} has no Durable Object class {class}"))?;
    if namespace["use_sqlite"] != true {
        bail!("class {class} is key-value-backed, and only SQLite-backed classes can be exported");
    }
    let namespace = text(&namespace["id"]);
    if !plain(&namespace) {
        bail!("{namespace:?} is no namespace ID");
    }
    let classes: BTreeSet<String> = (namespaces.iter())
        .map(|namespace| text(&namespace["class"]))
        .collect();
    if let Some(other) = classes.iter().find(|class| !modules::exportable(class)) {
        bail!("Worker {worker} has the class {other:?}, whose name the copier can't export");
    }
    let exports = version["exports"].as_object();
    for (name, export) in exports.into_iter().flatten() {
        if export["state"] == "expecting-transfer" {
            bail!("class {name} is expecting-transfer; finish or undo the transfer first");
        }
        // What leaving out any other would do isn't known.
        let kind = export["type"].as_str().unwrap_or_default();
        if !["durable-object", "worker"].contains(&kind) {
            bail!("the export {name:?} has the type {kind:?}, which the copier can't carry over");
        }
    }

    let mut stored = Vec::new();
    let mut cursor = String::new();
    loop {
        let mut path = format!("workers/durable_objects/namespaces/{namespace}/objects?limit=1000");
        if !cursor.is_empty() {
            let cursor =
                percent_encoding::utf8_percent_encode(&cursor, percent_encoding::NON_ALPHANUMERIC);
            path.push_str(&format!("&cursor={cursor}"));
        }
        let answer = api.send(Method::GET, &path, None, api::TIMEOUT).await?;
        let objects = answer.result.as_array().into_iter().flatten();
        let with_data = objects.filter(|object| object["hasStoredData"] != false);
        stored.extend(with_data.map(|object| text(&object["id"])));
        let next = text(&answer.result_info["cursor"]);
        if next.is_empty() || next == cursor {
            break;
        }
        cursor = next;
    }

    let origin = match url {
        Some(origin) => origin,
        None => workers_dev(api, worker).await?,
    };
    Ok(Found {
        recorded,
        main,
        version,
        classes,
        stored,
        origin,
    })
}

async fn workers_dev(api: &Api, worker: &str) -> anyhow::Result<String> {
    let path = format!("workers/scripts/{worker}/subdomain");
    if api.get(&path).await?["enabled"] != true {
        bail!("Worker {worker} isn't on workers.dev; name a URL that reaches it with --url");
    }
    let subdomain = text(&api.get("workers/subdomain").await?["subdomain"]);
    if !plain(&subdomain) {
        bail!("{subdomain:?} is no workers.dev subdomain; pass --url");
    }
    origin(&format!("https://{worker}.{subdomain}.workers.dev"))
}

/// Says what being down means, and asks for the Worker's name.
async fn confirm(args: &Args, found: &Found) -> anyhow::Result<()> {
    let worker = &args.worker;
    say!(
        "Worker {worker} at {} will be down while its {} objects are copied:",
        found.origin,
        args.class
    );
    say!("- every route and class of it answers 503;");
    say!("- its crons are missed;");
    say!("- its queues' messages are retried and may use up their retries, so pause the queues;");
    say!("- mail to an Email Worker fails;");
    let bindings = found.version["bindings"].as_array();
    let workflows = bindings.into_iter().flatten().any(|binding| {
        let own = binding["script_name"].is_null() || binding["script_name"] == worker.as_str();
        binding["type"] == "workflow" && own
    });
    if workflows {
        say!("- its running Workflows may fail.");
    }
    say!(
        "Data in facets (ctx.facets) isn't copied, and the export can't tell whether there is any."
    );
    if args.yes {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        bail!("not confirmed: run this on a terminal, or pass --yes");
    }
    say!("Type the Worker's name to go on:");
    let (sender, line) = tokio::sync::oneshot::channel();
    // Not a thread of the runtime's, which would wait for the line before an interrupted
    // command ends.
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = sender.send(
            BufReader::new(io::stdin())
                .read_line(&mut line)
                .map(|_| line),
        );
    });
    let line = line.await.context("read the confirmation")??;
    if line.trim() != worker {
        bail!("not confirmed");
    }
    Ok(())
}

/// Uploads the copier as a new version of the Worker, and answers its ID.
async fn upload(
    api: &Api,
    args: &Args,
    found: &Found,
    run: &str,
    secret: &str,
    uploaded: &mut Upload,
) -> anyhow::Result<String> {
    let classes: Vec<&str> = found.classes.iter().map(String::as_str).collect();
    let modules = modules::modules(&classes)?;
    let main_module = modules.first().context("the copier has no module")?.name;
    let modules: Vec<Value> = (modules.iter())
        .map(|module| {
            json!({
                "name": module.name,
                "content_type": "application/javascript+module",
                "content_base64": STANDARD.encode(module.source.as_bytes()),
            })
        })
        .collect();
    let mut bindings = vec![
        json!({
            "type": "durable_object_namespace",
            "name": OBJECTS,
            "class_name": args.class,
        }),
        json!({ "type": "plain_text", "name": RUN, "text": run }),
        json!({ "type": "secret_text", "name": SECRET, "text": secret }),
    ];
    // A later `wrangler deploy` keeps the secrets of the latest uploaded version, which this is.
    let recorded = found.version["bindings"].as_array();
    for binding in recorded.into_iter().flatten() {
        let kind = binding["type"].as_str().unwrap_or_default();
        let kept = ["secret_text", "secret_key", "plain_text", "json"].contains(&kind);
        if kept && binding["name"] != SECRET {
            let version = &found.main;
            bindings
                .push(json!({ "type": "inherit", "name": binding["name"], "version_id": version }));
        }
    }
    let mut flags = flags(&found.version);
    let date = text(&found.version["compatibility_date"]);
    if date.as_str() < RPC_DATE && !flags.iter().any(|flag| flag == "rpc") {
        flags.push("rpc".into());
    }
    let mut body = json!({
        "main_module": main_module,
        "modules": modules,
        "compatibility_date": date,
        "compatibility_flags": flags,
        "limits": { "cpu_ms": CPU_MS },
        "bindings": bindings,
    });
    // A `worker` export only has cache settings: it may name an entrypoint that the copier hasn't,
    // or let the copier's answers be cached.
    let exports = found.version["exports"].as_object();
    let objects: serde_json::Map<String, Value> = (exports.into_iter().flatten())
        .filter(|(_, export)| export["type"] == "durable-object")
        .map(|(name, export)| (name.clone(), export.clone()))
        .collect();
    if !objects.is_empty() {
        body["exports"] = objects.into();
    }
    let path = format!("workers/workers/{}/versions", args.worker);
    *uploaded = Upload::Unknown;
    let answer = api
        .send(Method::POST, &path, Some(&body), Duration::from_secs(120))
        .await;
    if let Err(api::Error::NotSent(_) | api::Error::Refused(_)) = &answer {
        *uploaded = Upload::NotMade;
    }
    let answer = answer
        // Cloudflare's words may repeat what was sent.
        .map_err(|error| anyhow!(error.to_string().replace(secret, "…")))
        .context("upload the copier")?;
    let id = text(&answer.result["id"]);
    if !plain(&id) {
        bail!("Cloudflare answered the upload without a version ID");
    }
    *uploaded = Upload::Made(id.clone());
    Ok(id)
}

async fn delete(api: &Api, worker: &str, version: &str) -> Result<(), api::Error> {
    let path = format!("workers/workers/{worker}/versions/{version}");
    api.send(Method::DELETE, &path, None, api::TIMEOUT).await?;
    Ok(())
}

/// `unused` says that the version is known not to be live.
fn warn_kept(version: &str, unused: bool, error: &api::Error) {
    let of_no_use = if unused { ", which is of no use" } else { "" };
    say!(
        "warning: the copier's version {version} stays, with its one-time secret{of_no_use}: {error}"
    );
}

/// Checks the whole file, and only then gives it its name.
async fn keep(mut output: Output) -> anyhow::Result<()> {
    let file = output.reader()?;
    let (sender, checked) = tokio::sync::oneshot::channel();
    // As `do import` checks: on a thread that an interrupted command doesn't wait for.
    std::thread::spawn(move || {
        let checked = objects::check::check(BufReader::new(file)).map(|_| ());
        let _ = sender.send(checked);
    });
    tokio::select! {
        checked = checked => {
            let checked = checked.context("the check of the file ended early")?;
            checked.map_err(|failed| anyhow!("the export is damaged: {failed}"))?;
        }
        // The signals of the export were taken, so these are new ones.
        () = interrupted() => bail!("interrupted, so no file was written"),
    }
    output.keep()?;
    Ok(())
}

fn report(args: &Args, found: &Found, exported: &Exported, ids: &[String]) {
    let (class, worker) = (&args.class, &args.worker);
    let line = format!(
        "Exported {} {class} objects of Worker {worker} to {}",
        exported.objects,
        args.out.display()
    );
    let _ = writeln!(io::stdout(), "{}", printable(&line));
    let empty = &exported.empty;
    if !empty.is_empty() {
        say!(
            "{} of the names hold no data, and an import refuses a names file with them:",
            empty.len()
        );
        for name in empty.iter().take(LISTED) {
            say!("  {name:?}");
        }
        if empty.len() > LISTED {
            say!("  and {} more", empty.len() - LISTED);
        }
    }
    let named: HashSet<&String> = ids.iter().collect();
    let unnamed = found.stored.iter().filter(|id| !named.contains(id)).count();
    match unnamed {
        0 => {}
        1 => say!("1 object with data has no name in --names, and is not in the file"),
        count => {
            say!("{count} objects with data have no name in --names, and are not in the file")
        }
    }
}
