//! Copies of a Worker's Durable Objects on Cloudflare, without organismd.
//!
//! The Worker is deployed as a copier for as long as the copy takes, and its own versions are
//! deployed again afterwards ([`swap`]).

mod api;
mod export;
mod modules;
mod standin;
mod swap;
mod voice;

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
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde_json::{Value, json};

use self::api::Api;
use self::export::{Copier, Exported};
use self::standin::StandIn;
use self::swap::{Deployment, Deployments, Restored, Swap};
use super::objects::{Output, interrupted, printable, read_names};
use crate::objects::{self, FORMAT, Header};
use crate::token;

/// Never waits for stderr: see [`voice`]. `eprintln!` would, and panics on a closed one.
macro_rules! say {
    ($($arg:tt)*) => {{
        let line = crate::client::objects::printable(&format!($($arg)*));
        crate::client::cloudflare::voice::say(format!("{line}\n"));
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

/// The copier's public key, which verifies the run's requests.
const KEY: &str = "ORGANISM_KEY";

/// How long a version's modules have to be sent or received.
const UPLOAD: Duration = Duration::from_secs(120);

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
    /// Export even if the copier has to stay the Worker's latest version, though
    /// not live, until the Worker is deployed again from its own source.
    #[arg(long)]
    leave_copier_latest: bool,
}

/// Answers the exit code. Errors are shown here, as stderr may be closed.
pub async fn run(command: Command) -> i32 {
    let Command::Export(args) = command;
    let code = match export_class(&args).await {
        Ok(()) => 0,
        Err(error) => {
            say!("error: {error:#}");
            1
        }
    };
    voice::flush().await;
    code
}

/// What is known of the Worker before anything is changed.
struct Found {
    /// What is live.
    live: Deployment,
    /// The one of its versions with the most traffic, and its settings.
    main: String,
    version: Value,
    /// Every Durable Object class of the Worker.
    classes: BTreeSet<String>,
    /// The Cloudflare IDs of the class's objects that hold data.
    stored: Vec<String>,
    origin: String,
    /// The ID of the latest version, and what can be uploaded to stay the latest.
    latest: String,
    standin: Result<StandIn, String>,
}

/// What this run has uploaded, besides what was there.
#[derive(Default)]
struct Uploaded {
    copier: Upload,
    /// What was live before, and the latest version.
    before: Deployment,
    latest: String,
    /// None where the copier is left the latest version.
    plan: Option<StandIn>,
    /// The stand-in that showed that one can be uploaded.
    trial: Upload,
    /// The stand-in made after the copier, which is the latest version.
    standin: Upload,
}

/// What became of an upload.
#[derive(Default)]
enum Upload {
    #[default]
    NotMade,
    /// The upload was sent, and no answer says whether it made a version.
    Unknown,
    Made(String),
}

impl Upload {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Made(id) => Some(id),
            Self::NotMade | Self::Unknown => None,
        }
    }

    /// Waits for `sent`, and is `Unknown` if that is dropped.
    async fn note(
        &mut self,
        sent: impl Future<Output = Result<String, api::Error>>,
    ) -> Result<String, api::Error> {
        *self = Self::Unknown;
        let answer = sent.await;
        match &answer {
            Ok(id) => *self = Self::Made(id.clone()),
            Err(api::Error::NotSent(_) | api::Error::Refused(_)) => *self = Self::NotMade,
            Err(api::Error::Unanswered(_)) => {}
        }
        answer
    }
}

/// A name that is safe in a URL's path.
fn plain(text: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    !text.is_empty() && !text.starts_with('-') && text.chars().all(plain)
}

fn is_copier(version: &Value) -> bool {
    let bindings = version["bindings"].as_array();
    let mut bindings = bindings.into_iter().flatten();
    // Not the copier's variables, which a `wrangler deploy` with `keep_vars` can carry along.
    bindings.any(|binding| binding["name"] == OBJECTS)
}

/// What to do before the command that restores by hand, which replaces whatever is live.
fn look_first(worker: &str) -> String {
    format!(
        "Look at what is live before you restore: npx wrangler deployments status --name {worker}. \
         The next command replaces all of it. If anything but the copier's version alone is live, \
         or somebody else deployed it, they have to decide first. To restore:"
    )
}

/// `lead` and the command that restores by hand.
fn by_hand_text(lead: &str, command: &str) -> String {
    format!("{}\n  {}\n", printable(lead), printable(command))
}

fn say_by_hand(lead: &str, command: &str) {
    voice::say(by_hand_text(lead, command));
}

/// As [`say_by_hand`], but waits until it is written, and fails if it can't be.
async fn show_by_hand(lead: &str, command: &str) -> io::Result<()> {
    voice::shown(by_hand_text(lead, command)).await
}

/// Where the copier stays the latest version, the next deploy takes its secrets, which are those
/// of what is live.
fn warn_dropped_secrets(found: &Found) {
    let latest = &found.latest;
    if !swap::among(&found.live.versions, latest) {
        say!(
            "warning: version {latest}, the latest one, isn't live; secrets that only it has aren't \
             in the copier, so the next deploy drops them"
        );
    }
}

/// Why an export is refused where the copier would stay the latest version.
fn cannot_stand_in(why: &str) -> anyhow::Error {
    anyhow!(
        "the Worker's own code can't be kept as its latest version, as {why}. The copier's \
         version would stay the latest one, and until the Worker is deployed again from its own \
         source, `wrangler versions secret put` or deploying the latest version would put the \
         copier live. To export all the same, pass --leave-copier-latest; nothing was deployed"
    )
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

    let mut uploaded = Uploaded::default();
    let prepared = async {
        let mut found = look(&api, worker, class, given).await?;
        if let Err(why) = &found.standin
            && !args.leave_copier_latest
        {
            return Err(cannot_stand_in(why));
        }
        confirm(args, &found).await?;
        let deployments = Deployments { api: &api, worker };
        uploaded.before = found.live.clone();
        uploaded.latest = found.latest.clone();
        // A stand-in of what was latest before would hide a newer version.
        standin::expect_latest(&api, worker, &found.latest).await?;
        let standin = std::mem::replace(&mut found.standin, Err(String::new()));
        if let Ok(plan) = standin {
            let sent = plan.upload(&api, worker, UPLOAD);
            match uploaded.trial.note(sent).await {
                Ok(_) => uploaded.plan = Some(plan),
                Err(api::Error::Refused(refusal)) => {
                    let why = format!(
                        "Cloudflare refused an upload of version {} again: {refusal}",
                        plan.source
                    );
                    if !args.leave_copier_latest {
                        return Err(cannot_stand_in(&why));
                    }
                    say!("warning: the copier's version will stay the latest one, as {why}");
                    warn_dropped_secrets(&found);
                }
                Err(error) => {
                    return Err(anyhow!(error).context("upload the Worker's own code again"));
                }
            }
        }
        // From here on the copier may be the latest version.
        show_by_hand(
            &format!(
                "If this command is killed before it says how it ended, look at Worker {worker}'s \
                 latest version. If that is a copier (it has the binding {OBJECTS}):"
            ),
            "if a command that restores the Worker follows here, go by that first, as `npx wrangler \
             deploy` can fail (code 10074) while a copier is live; then deploy the Worker from its \
             own source, for example with: npx wrangler deploy; and don't run `wrangler versions \
             secret put` or deploy the latest version before",
        )
        .await
        .context("what to do after a kill can't be shown, so the copier wasn't uploaded")?;
        // Showing that may have taken any time.
        let before = uploaded.trial.id().unwrap_or(&found.latest);
        standin::expect_latest(&api, worker, before).await?;
        let run = token::hex(&token::random::<16>()?);
        let key = Ed25519KeyPair::from_seed_unchecked(&token::random::<32>()?)
            .map_err(|_| anyhow!("can't make a key pair"))?;
        let public = token::hex(key.public_key().as_ref());
        let ours = upload(&api, args, &found, &run, &public, &mut uploaded.copier).await?;
        if let Some(plan) = &uploaded.plan {
            let made = plan.make_latest(&api, worker, &ours, &mut uploaded.standin);
            made.await.context(
                "the Worker's own code can't be made its latest version again, so nothing was \
                 deployed",
            )?;
        }
        // The prompt and the uploads took a while, and what was recorded is what gets restored.
        let unchanged = async || {
            let live = deployments.live().await?;
            if live.id != found.live.id {
                bail!(
                    "Worker {worker} was deployed meanwhile, so nothing was deployed; run this \
                     again"
                );
            }
            anyhow::Ok(())
        };
        unchanged().await?;
        let copier = Copier::new(found.origin.clone(), run, key)?;
        let by_hand = deployments.by_hand(&found.live.versions);
        let lead = format!(
            "If this command is killed: the copier is version {ours}. {}",
            look_first(worker)
        );
        show_by_hand(&lead, &by_hand)
            .await
            .context("the restore command can't be shown, so nothing was deployed")?;
        // Showing it may have taken any time too, and the swap comes right after this.
        let latest = uploaded.standin.id().unwrap_or(&ours);
        standin::expect_latest(&api, worker, latest).await?;
        unchanged().await?;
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
            say!("error: {error:#}");
            give_up(&api, worker, uploaded).await;
            return Err(anyhow!("no file was written"));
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
    let mut swap = Swap::new(found.live.clone(), ours.clone());
    let (result, mut restored) = deployments.swapped(&mut swap, &mut interrupted, work).await;
    let mut copying = None;
    let mut gone = false;
    // The deployment of the copier can take effect after a restore, so what is live is looked at
    // again, before and after its version is deleted.
    let mut settled = matches!(restored, Restored::Failed(_));
    for _ in 0..3 {
        if settled {
            break;
        }
        copying = copier.still_answers().await;
        let restores = swap.restores;
        restored = deployments.restore(&mut swap).await;
        // The URL has to be asked again after a deployment.
        if swap.restores != restores && !matches!(restored, Restored::Failed(_)) {
            continue;
        }
        // A second sign, for a copier that the bindings didn't show.
        if let Restored::Others(live) = &restored
            && copying == Some(true)
        {
            let reason = format!(
                "{} still answers as the copier, though somebody else deployed {}",
                found.origin,
                swap::shown(&live.versions)
            );
            restored = Restored::Failed(reason);
        }
        if !matches!(restored, Restored::Back(_)) || !covered(&api, worker, &uploaded).await {
            settled = true;
            break;
        }
        let Err(error) = delete(&api, worker, &ours).await else {
            (settled, gone) = (true, true);
            break;
        };
        // A refusal may be because it is live after all.
        let live = deployments.look().await;
        if let Ok(live) = &live
            && !swap::among(&live.versions, &ours)
        {
            say!("warning: the copier's version {ours} stays: {error}");
            if !swap.unanswered() {
                say!("It is neither live nor the latest, so it does no harm.");
            }
            settled = true;
        } else {
            say!("warning: the copier's version {ours} can't be deleted yet: {error}");
        }
    }
    if !settled {
        let reason = "can't tell whether the copier's version is gone";
        restored = Restored::Failed(reason.into());
    }
    // Cloudflare can list the recorded versions before every request reaches them.
    if matches!(restored, Restored::Back(_)) && copying == Some(true) {
        copying = copier.still_answers().await;
        if copying == Some(true) {
            let reason = format!(
                "Cloudflare lists its own versions as live, but {} still answers as the copier",
                found.origin
            );
            restored = Restored::Failed(reason);
        }
    }
    match &restored {
        Restored::Back(others) => {
            say!("Worker {worker} runs its own versions again.");
            if others.is_none() {
                say!(
                    "warning: Cloudflare's list of deployments doesn't show whether somebody else \
                     deployed it meanwhile"
                );
            }
            for other in others.iter().flatten() {
                say!(
                    "warning: somebody else deployed {} meanwhile, which isn't live: this command \
                     may have deployed over it in the same moment",
                    swap::shown(&other.versions)
                );
                let by_hand = deployments.by_hand(&other.versions);
                say_by_hand("If it should be live, deploy it again with:", &by_hand);
            }
        }
        Restored::Others(live) => {
            say!(
                "warning: somebody else deployed Worker {worker} meanwhile: {} is live, and this \
                 command changes nothing more",
                swap::shown(&live.versions)
            );
            let lead = "What was live before can be deployed again with:";
            say_by_hand(lead, &by_hand);
        }
        Restored::Failed(reason) => {
            say!("Worker {worker} is NOT restored: {reason}");
            say_by_hand(&look_first(worker), &by_hand);
        }
    }
    if swap.unanswered() && !gone && !matches!(restored, Restored::Failed(_)) {
        say!(
            "warning: Cloudflare never confirmed the copier's deployment, and it may still take \
             effect: the Worker then answers 503."
        );
        say_by_hand(&format!("If it does: {}", look_first(worker)), &by_hand);
    }
    match copying {
        None if !matches!(restored, Restored::Failed(_)) => say!(
            "warning: can't tell whether {} still answers as the copier, as it can't be reached",
            found.origin
        ),
        _ => {}
    }
    if matches!(restored, Restored::Back(_)) {
        delete_trial(&api, worker, &mut uploaded).await;
    }
    let down = matches!(restored, Restored::Failed(_));
    last_word(&api, worker, &uploaded, (!gone).then_some(&*ours), down).await;
    let (exported, ids) = result.context("no file was written")?;
    // The Worker is restored, so this may take its time.
    keep(output).await?;
    report(args, &found, &exported, &ids);
    match restored {
        Restored::Back(Some(others)) if others.is_empty() => Ok(()),
        Restored::Back(None) => bail!(
            "can't tell whether somebody else deployed Worker {worker} during the export; {} was \
             written",
            out.display()
        ),
        Restored::Back(_) | Restored::Others(_) => bail!(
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
    let live = deployments.live().await?;
    let recorded = &live.versions;
    let main = (recorded.iter())
        .max_by(|one, other| one.percentage.total_cmp(&other.percentage))
        .expect("a deployment has a version")
        .version_id
        .clone();
    let mut version = Value::Null;
    for share in recorded {
        let id = &share.version_id;
        let read = deployments.version(id).await?;
        if is_copier(&read) {
            bail!(
                "version {id}, which is live, has the bindings of an earlier copier; let any other \
                 export of the Worker end, or restore it as the earlier one said (`npx wrangler \
                 deploy` can fail while a copier is live, with code 10074)"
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

    let (standin, latest) = standin::look(api, worker, recorded, &main).await?;

    let origin = match url {
        Some(origin) => origin,
        None => workers_dev(api, worker).await?,
    };
    Ok(Found {
        live,
        main,
        version,
        classes,
        stored,
        origin,
        latest,
        standin,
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
    if args.leave_copier_latest {
        if found.standin.is_err() {
            warn_dropped_secrets(found);
        }
        let stays = "the copier's version stays the latest one, though not live: until the Worker \
                     is deployed again from its own source, `wrangler versions secret put` or \
                     deploying the latest version would put it live";
        match &found.standin {
            Err(why) => say!("As {why}, {stays}."),
            Ok(_) => say!("Should Cloudflare refuse an upload of the Worker's own code, {stays}."),
        }
    }
    if let Ok(plan) = &found.standin
        && let Some(names) = plan.lacks()
    {
        say!(
            "warning: version {} has fields that this command doesn't know: {names}. The copy of \
             it that becomes the latest version may lack them, so deploy the Worker from its own \
             source before building on it.",
            plan.source
        );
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
    public: &str,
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
        json!({ "type": "plain_text", "name": KEY, "text": public }),
    ];
    // A later `wrangler deploy` keeps the secrets of the latest uploaded version, which this is.
    let recorded = found.version["bindings"].as_array();
    for binding in recorded.into_iter().flatten() {
        let kind = binding["type"].as_str().unwrap_or_default();
        let kept = ["secret_text", "secret_key", "plain_text", "json"].contains(&kind);
        // A `wrangler deploy` with `keep_vars` may have carried an earlier copier's along.
        let own = [OBJECTS, RUN, KEY]
            .iter()
            .any(|own| binding["name"] == *own);
        if kept && !own {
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
    let sent = upload_version(api, &args.worker, &body, UPLOAD);
    uploaded.note(sent).await.context("upload the copier")
}

/// Uploads one version of the Worker, once, and answers its ID.
async fn upload_version(
    api: &Api,
    worker: &str,
    body: &Value,
    timeout: Duration,
) -> Result<String, api::Error> {
    let path = format!("workers/workers/{worker}/versions");
    let answer = api.send(Method::POST, &path, Some(body), timeout).await?;
    let id = text(&answer.result["id"]);
    if !plain(&id) {
        let reason = "Cloudflare answered the upload without a version ID";
        return Err(api::Error::Unanswered(reason.into()));
    }
    Ok(id)
}

async fn delete(api: &Api, worker: &str, version: &str) -> Result<(), api::Error> {
    let path = format!("workers/workers/{worker}/versions/{version}");
    api.send(Method::DELETE, &path, None, api::TIMEOUT).await?;
    Ok(())
}

/// Whether the latest version is the stand-in over the copier. Nothing is deleted otherwise.
async fn covered(api: &Api, worker: &str, uploaded: &Uploaded) -> bool {
    match uploaded.standin.id() {
        Some(standin) => standin::expect_latest(api, worker, standin).await.is_ok(),
        None => false,
    }
}

/// Deletes the first stand-in, if the second one is the latest version.
async fn delete_trial(api: &Api, worker: &str, uploaded: &mut Uploaded) {
    let Some(trial) = uploaded.trial.id() else {
        return;
    };
    if !covered(api, worker, uploaded).await {
        return;
    }
    if let Err(error) = delete(api, worker, trial).await {
        say!(
            "warning: version {trial}, an unused copy of the Worker's own code, stays, which does \
             no harm: {error}"
        );
    }
    uploaded.trial = Upload::NotMade;
}

/// Cleans up where nothing was deployed, but only if all is as this command left it, and says what
/// is live and what is left.
async fn give_up(api: &Api, worker: &str, mut uploaded: Uploaded) {
    let sent = [&uploaded.trial, &uploaded.copier];
    if sent.iter().all(|upload| matches!(upload, Upload::NotMade)) {
        return;
    }
    let deployments = Deployments { api, worker };
    let covered = covered(api, worker, &uploaded).await;
    let live = deployments.look().await;
    let before = &uploaded.before;
    let unchanged = matches!(&live, Ok(live) if live.id == before.id);
    // Nothing was deployed here, but somebody else may have deployed the copier.
    let by_hand = deployments.by_hand(&before.versions);
    let copier = match &live {
        Ok(live) if unchanged => Ok((live, None)),
        Ok(live) => (deployments
            .copier_among(&live.versions, &before.versions)
            .await)
            .map(|copier| (live, copier)),
        Err(error) => Err(anyhow!("{error:#}")),
    };
    let mut down = true;
    match copier {
        Ok((live, None)) => {
            down = false;
            if !unchanged {
                let live = swap::shown(&live.versions);
                say!("Somebody else deployed Worker {worker} meanwhile: {live} is live.");
            }
        }
        Ok((_, Some(id))) => {
            say!(
                "Worker {worker} is NOT restored: version {id}, which is live, is a copier, and \
                 somebody else deployed it"
            );
            say_by_hand(&look_first(worker), &by_hand);
        }
        // So that nothing says it isn't.
        Err(error) => {
            say!("warning: can't tell whether a copier is live: {error:#}");
            say_by_hand(&format!("If one is: {}", look_first(worker)), &by_hand);
        }
    }
    let mut kept = uploaded.copier.id().map(str::to_owned);
    if unchanged && covered {
        if let Some(version) = &kept {
            match delete(api, worker, version).await {
                Ok(()) => kept = None,
                Err(error) => {
                    // A refusal may be because somebody else has just deployed it.
                    say!("warning: the copier's version {version} stays: {error}");
                    let lead = format!("If the Worker answers 503: {}", look_first(worker));
                    say_by_hand(&lead, &by_hand);
                }
            }
        }
        if kept.is_none() {
            delete_trial(api, worker, &mut uploaded).await;
        }
    }
    last_word(api, worker, &uploaded, kept.as_deref(), down).await;
}

/// Looks at the latest version, whatever happened before, and says what to do about it. `kept`
/// is the copier's version if it wasn't deleted, and `down` that it may be live.
async fn last_word(api: &Api, worker: &str, uploaded: &Uploaded, kept: Option<&str>, down: bool) {
    let next_step = |version: Option<&str>| {
        let version = match version {
            Some(id) => format!("The copier's version {id}"),
            None => "A version with the copier".into(),
        };
        let live = if down { "" } else { ", though not live" };
        let first = if down {
            "Once it is restored (`npx wrangler deploy` can fail while a copier is live, with code \
             10074), and before anything else,"
        } else {
            "Before anything else"
        };
        say!(
            "NEXT STEP: {version} is the latest version of Worker {worker}{live}. {first} deploy \
             the Worker from its own source, for example with: npx wrangler deploy. Until then \
             don't run `wrangler versions secret put` or deploy the latest version: either would \
             put the copier live."
        );
    };
    let deployments = Deployments { api, worker };
    // Without a stand-in, a copier that stays is the latest, whatever a look says.
    let left = kept.filter(|_| uploaded.plan.is_none());
    let latest = deployments.version("latest").await;
    let shown = (latest.as_ref()).map_or_else(|_| String::new(), |latest| text(&latest["id"]));
    match latest {
        Ok(latest) if is_copier(&latest) => next_step(latest["id"].as_str()),
        Ok(latest) => {
            let id = text(&latest["id"]);
            let ours = [&uploaded.standin, &uploaded.trial];
            if let Some(left) = left
                && id == uploaded.latest
            {
                next_step(Some(left));
            } else if let Some(plan) = &uploaded.plan
                && ours.iter().any(|ours| ours.id() == Some(&id))
            {
                let live = deployments.look().await;
                if live.is_ok_and(|live| !swap::among(&live.versions, &id)) {
                    say!(
                        "Version {id}, this command's copy of version {}, is now the latest \
                         version of Worker {worker} and isn't live. `wrangler secret put` \
                         works again after the next deploy: it refuses while the latest version \
                         isn't the live one.",
                        plan.source
                    );
                }
                if let Some(names) = plan.lacks() {
                    say!(
                        "warning: it may lack {names} of version {}, so deploy from source before \
                         building on it.",
                        plan.source
                    );
                }
            } else if id != uploaded.latest {
                let id = if plain(&id) { &id } else { "without an ID" };
                say!(
                    "warning: version {id} is now the latest version of Worker {worker}. This \
                     command can't tell that it is one of its own, so it leaves it as it is."
                );
            }
        }
        Err(error) => {
            say!("warning: can't read the latest version of Worker {worker}: {error:#}");
            if matches!(uploaded.copier, Upload::Made(_)) {
                say!("If it is a copier:");
                next_step(kept);
            }
        }
    }
    say_left(worker, uploaded, kept, &shown);
    // It may land after all that was looked at.
    if matches!(uploaded.copier, Upload::Unknown) {
        say!(
            "warning: a version of Worker {worker} with the copier may have been uploaded, or may \
             still be; it is never deployed. If it turns up:"
        );
        next_step(None);
    }
}

/// Names the versions that were uploaded and not deleted, but for the `latest` one.
fn say_left(worker: &str, uploaded: &Uploaded, kept: Option<&str>, latest: &str) {
    if let Some(copier) = kept {
        say!("This command left version {copier} of Worker {worker}, which has the copier.");
    }
    let copies = [&uploaded.trial, &uploaded.standin];
    for copy in copies.iter().filter_map(|copy| copy.id()) {
        if copy != latest {
            say!("This command left version {copy}, a copy of the Worker's own code.");
        }
    }
    if copies.iter().any(|copy| matches!(copy, Upload::Unknown)) {
        say!(
            "warning: a copy of the Worker's own code may have been uploaded, or may still be, and \
             be its latest version; it is never deployed."
        );
    }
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
    let found = match unnamed {
        0 => "no object with data that --names doesn't name".to_owned(),
        1 => "at least 1 object with data that --names doesn't name, and that is not in the file"
            .to_owned(),
        count => format!(
            "at least {count} objects with data that --names doesn't name, and that are not in \
             the file"
        ),
    };
    say!(
        "Cloudflare's list, read before the Worker went down, shows {found}. It can lag by \
         several minutes, and objects written after it was read aren't counted."
    );
}
