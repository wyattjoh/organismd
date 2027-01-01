//! The tailnet policy the committed Apps need, as HuJSON to review and paste
//! (ADR 0035). A pure function of what organismd holds: it sends nothing to
//! Tailscale, and what organismd can't know stays a comment that grants
//! nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde_json::Value;

use crate::outbound::policy::Destination;

const CAPABILITY: &str = "organism.dev/cap/access";
/// What organismd's own addresses answer on, and what the policy grants them.
const HTTPS: u16 = 443;
/// A port nothing declares unless a test says it does, to check it stays shut.
const SHELL: u16 = 22;

/// What the policy is made of.
#[derive(Default)]
pub struct Organism {
    /// The Tailnet node's configured hostname.
    pub node_name: String,
    /// The Tailnet node's tags, which own every other tag.
    pub node_tags: Vec<String>,
    /// The API Service's label and tags.
    pub api: Option<(String, Vec<String>)>,
    /// The committed Apps by name.
    pub apps: BTreeMap<String, App>,
}

#[derive(Default)]
pub struct App {
    pub machine: Option<Machine>,
    /// Each Tailscale Service by label, with the tags it carries.
    pub services: BTreeMap<String, Vec<String>>,
    /// Every Worker's script, whether or not it has an address.
    pub scripts: BTreeSet<String>,
    pub outbound: Vec<Destination>,
    /// The Workers whose Access policy asks for a capability claim.
    pub gates: BTreeMap<String, Gate>,
}

pub struct Machine {
    pub name: String,
    pub tags: Vec<String>,
    /// The Worker it serves, if it serves one.
    pub primary: Option<String>,
}

/// The claims a Worker's Access policy names.
#[derive(Clone, Default)]
pub struct Gate {
    pub groups: BTreeSet<String>,
    pub services: BTreeSet<String>,
}

impl Gate {
    /// The claims the compiled policy `raw` includes or requires. Exclusions
    /// are left out, as a grant never asserts one.
    pub fn of(raw: &str) -> Self {
        fn clause(gate: &mut Gate, value: &Value) {
            let predicates = ["include", "require"].iter();
            for predicate in predicates
                .filter_map(|key| value[*key].as_array())
                .flatten()
            {
                let claim = predicate["value"].as_str().map(str::to_string);
                match predicate["kind"].as_str() {
                    Some("capGroup") => gate.groups.extend(claim),
                    Some("capService") => gate.services.extend(claim),
                    Some("group") => clause(gate, &predicate["clause"]),
                    _ => {}
                }
            }
        }
        let mut gate = Self::default();
        let policy: Value = serde_json::from_str(raw).unwrap_or_default();
        for each in policy["policies"].as_array().into_iter().flatten() {
            clause(&mut gate, each);
        }
        gate
    }
}

/// A grant's destination: a tag, or a Service by `svc:<label>`.
type Dst = String;

/// One live grant with the comments above it.
struct Grant {
    about: Vec<String>,
    src: Vec<String>,
    dst: Dst,
    ports: Vec<u16>,
}

/// An address organismd gives a Worker.
struct Address<'a> {
    app: &'a str,
    worker: &'a str,
    dst: Dst,
    /// Who a capability claim for it names as the receiving node.
    receiver: Vec<String>,
}

/// What carries each tag: machines, Services and the node.
type Holders<'a> = BTreeMap<&'a str, Vec<String>>;

pub fn render(mut organism: Organism) -> String {
    normalize(&mut organism);
    let organism = &organism;
    let holders = holders(organism);
    let addresses = addresses(organism, &holders);
    let shared = shared_tags(organism);
    let mut grants = Vec::new();
    let mut notes = Vec::new();
    for (name, app) in &organism.apps {
        declared(
            organism,
            &addresses,
            &holders,
            name,
            app,
            &mut grants,
            &mut notes,
        );
    }
    for grant in &mut grants {
        for tag in &grant.src {
            if let Some(apps) = shared.get(tag.as_str()) {
                grant.about.push(shared_note(tag, apps));
            }
        }
    }

    let mut out = String::from(
        "// The tailnet policy this Organism's committed Apps need. Review it, then\n\
         // merge it into your policy. organismd sends nothing to Tailscale.\n\
         // A line that says FILL-IN is commented out and grants nothing.\n\
         // A wider rule, such as an allow-all, makes the tests fail.\n",
    );
    for (tag, apps) in &shared {
        comment(&mut out, "", &shared_note(tag, apps));
    }
    out.push_str("{\n");
    tag_owners(&mut out, organism);
    approvers(&mut out, organism);
    out.push_str("  \"grants\": [\n");
    for grant in &grants {
        for line in &grant.about {
            comment(&mut out, "    ", line);
        }
        let ip: Vec<String> = grant
            .ports
            .iter()
            .map(|port| format!("tcp:{port}"))
            .collect();
        let _ = writeln!(
            out,
            "    {{ \"src\": {}, \"dst\": {}, \"ip\": {} }},",
            list(&grant.src),
            list(std::slice::from_ref(&grant.dst)),
            list(&ip),
        );
    }
    for note in &notes {
        for line in note.lines() {
            let _ = writeln!(out, "    // {line}");
        }
    }
    outside(&mut out, organism, &addresses);
    claims(&mut out, organism, &addresses);
    out.push_str("  ],\n");
    tests(&mut out, organism, &grants);
    out.push_str("}\n");
    out
}

/// Tailscale and organismd ignore a tag's case, so the policy writes one.
fn normalize(organism: &mut Organism) {
    let lower = |tags: &mut Vec<String>| {
        tags.iter_mut().for_each(|tag| tag.make_ascii_lowercase());
        *tags = sorted(tags);
    };
    lower(&mut organism.node_tags);
    organism.api.iter_mut().for_each(|(_, tags)| lower(tags));
    for app in organism.apps.values_mut() {
        app.services.values_mut().for_each(lower);
        (app.machine.iter_mut()).for_each(|machine| lower(&mut machine.tags));
    }
}

fn machine_of(app: &str) -> String {
    format!("the machine of App {app}")
}

fn holders(organism: &Organism) -> Holders<'_> {
    let node = "the Organism's node".to_string();
    let mut held: Vec<(&Vec<String>, String)> = vec![(&organism.node_tags, node)];
    if let Some((label, tags)) = &organism.api {
        held.push((tags, format!("the API Service svc:{label}")));
    }
    for (name, app) in &organism.apps {
        if let Some(machine) = &app.machine {
            held.push((&machine.tags, machine_of(name)));
        }
        for (label, tags) in &app.services {
            held.push((tags, format!("Service svc:{label} of App {name}")));
        }
    }
    let mut holders = Holders::new();
    for (tags, holder) in held {
        for tag in tags {
            holders.entry(tag).or_default().push(holder.clone());
        }
    }
    holders
}

/// The one tag of a machine to grant: the one the fewest others carry, since
/// a grant to a tag reaches all that carry it.
fn narrowest(tags: &[String], holders: &Holders<'_>) -> Dst {
    let carried = |tag: &&String| holders.get(tag.as_str()).map_or(0, Vec::len);
    // A machine always has a tag.
    (tags.iter().min_by_key(carried).cloned()).unwrap_or_default()
}

fn comment(out: &mut String, indent: &str, text: &str) {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    let _ = writeln!(out, "{indent}// {text}");
}

/// A HuJSON array of strings on one line.
fn list(values: &[String]) -> String {
    let quoted: Vec<String> = values.iter().map(|value| quote(value)).collect();
    format!("[{}]", quoted.join(", "))
}

fn quote(value: &str) -> String {
    Value::from(value).to_string()
}

fn sorted(tags: &[String]) -> Vec<String> {
    let set: BTreeSet<&String> = tags.iter().collect();
    set.into_iter().cloned().collect()
}

/// The machine tags more than one App carries, with those Apps.
fn shared_tags(organism: &Organism) -> BTreeMap<&str, Vec<&str>> {
    let mut tags: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, app) in &organism.apps {
        for tag in app.machine.iter().flat_map(|machine| &machine.tags) {
            let apps = tags.entry(tag).or_default();
            if apps.last() != Some(&name.as_str()) {
                apps.push(name);
            }
        }
    }
    tags.retain(|_, apps| apps.len() > 1);
    tags
}

fn shared_note(tag: &str, apps: &[&str]) -> String {
    format!(
        "Apps {} share {tag}, so a grant from or to it covers each of them.",
        apps.join(", ")
    )
}

/// Every Worker's address, by App, then Worker.
fn addresses<'a>(organism: &'a Organism, holders: &Holders<'_>) -> Vec<Address<'a>> {
    let mut addresses = Vec::new();
    for (name, app) in &organism.apps {
        let mut own = BTreeMap::new();
        for label in app.services.keys() {
            own.insert(
                label.as_str(),
                (format!("svc:{label}"), organism.node_tags.clone()),
            );
        }
        if let Some(machine) = &app.machine
            && let Some(primary) = &machine.primary
        {
            let tag = narrowest(&machine.tags, holders);
            own.insert(primary, (tag.clone(), vec![tag]));
        }
        addresses.extend(own.into_iter().map(|(worker, (dst, receiver))| Address {
            app: name,
            worker,
            dst,
            receiver,
        }));
    }
    addresses
}

/// The grants App `name`'s declarations need, and a note for each that
/// organismd can't finish.
fn declared(
    organism: &Organism,
    addresses: &[Address<'_>],
    holders: &Holders<'_>,
    name: &str,
    app: &App,
    grants: &mut Vec<Grant>,
    notes: &mut Vec<String>,
) {
    if app.outbound.is_empty() {
        return;
    }
    let Some(machine) = &app.machine else {
        notes.push(format!(
            "App {name} declares destinations but has no machine, so nothing is granted for it. Commit it with tailscale.appMachines on."
        ));
        return;
    };
    let src = machine.tags.clone();
    let mut declared: Vec<&Destination> = app.outbound.iter().collect();
    declared.sort_by_key(|each| (&each.worker, &each.machine, &each.ports));
    declared.dedup();
    for destination in declared {
        // `target` is the App the destination belongs to.
        let mut grant = |about: String, target: &str, dst: &Dst, ports: Vec<u16>| {
            let mut about = vec![about];
            let own = machine_of(target);
            let others: Vec<&str> = (holders.get(dst.as_str()).into_iter().flatten())
                .map(String::as_str)
                .filter(|holder| *holder != own)
                .collect();
            if !others.is_empty() {
                about.push(format!(
                    "{dst} is also on {}, so this grant reaches them too.",
                    others.join(", ")
                ));
            }
            grants.push(Grant {
                about,
                src: src.clone(),
                dst: dst.clone(),
                ports,
            });
        };
        // The filter never dials the machine it calls from.
        let own_address = destination.machine.as_deref() == Some(machine.name.as_str())
            || (destination.worker.is_some() && destination.worker == machine.primary);
        if own_address {
            notes.push(format!(
                "App {name} declares its own machine, which it can't call, so nothing is granted."
            ));
            continue;
        }
        if let Some(worker) = &destination.worker {
            if let Some(address) = addresses.iter().find(|each| each.worker == worker) {
                let about = format!("App {name} calls Worker {worker} of App {}.", address.app);
                grant(about, address.app, &address.dst, vec![HTTPS]);
                continue;
            }
            if let Some((label, _)) = &organism.api
                && label == worker
            {
                notes.push(format!(
                    "App {name} declares the Organism API, which only sandbox.apiApps lets it call. If it does, uncomment:\n{{ \"src\": {}, \"dst\": [\"svc:{label}\"], \"ip\": [\"tcp:443\"] }},",
                    list(&src)
                ));
                continue;
            }
            let why = match organism
                .apps
                .values()
                .any(|app| app.scripts.contains(worker))
            {
                true => "which has no tailnet address",
                false => "which no committed App has",
            };
            notes.push(format!(
                "App {name} calls Worker {worker}, {why}. FILL-IN once it has one, then print this again:\n{{ \"src\": {}, \"dst\": [\"FILL-IN\"], \"ip\": [\"tcp:443\"] }},",
                list(&src)
            ));
            continue;
        }
        let Some(target) = &destination.machine else {
            continue;
        };
        let ports = destination.ports.clone().unwrap_or_default();
        let ip: Vec<String> = ports.iter().map(|port| format!("tcp:{port}")).collect();
        let own = (organism.apps.iter()).find_map(|(app, each)| {
            let machine = each.machine.as_ref()?;
            (machine.name == *target).then_some((app, machine))
        });
        if let Some((other, hosted)) = own {
            if ports.contains(&HTTPS) {
                let about = format!("App {name} calls the machine of App {other}.");
                let dst = narrowest(&hosted.tags, holders);
                grant(about, other, &dst, vec![HTTPS]);
            }
            if ports.iter().any(|port| *port != HTTPS) {
                notes.push(format!(
                    "App {name} declares other ports than 443 on the machine of App {other}; organismd serves only 443 there, so they are not granted."
                ));
            }
        } else if *target == organism.node_name {
            notes.push(format!(
                "App {name} declares the Organism's node {target}, which serves no port of its own, so nothing is granted."
            ));
        } else {
            notes.push(format!(
                "App {name} calls machine {target}, whose tags organismd can't see. FILL-IN its tag:\n{{ \"src\": {}, \"dst\": [\"FILL-IN\"], \"ip\": {} }},",
                list(&src),
                list(&ip)
            ));
        }
    }
}

fn tag_owners(out: &mut String, organism: &Organism) {
    let mut tags: BTreeSet<&String> = organism.node_tags.iter().collect();
    tags.extend(organism.api.iter().flat_map(|(_, tags)| tags));
    for app in organism.apps.values() {
        tags.extend(app.services.values().flatten());
        tags.extend(app.machine.iter().flat_map(|machine| &machine.tags));
    }
    let owners = list(&organism.node_tags);
    out.push_str("  \"tagOwners\": {\n");
    for tag in tags {
        let _ = writeln!(out, "    {}: {owners},", quote(tag));
    }
    out.push_str("  },\n");
}

fn approvers(out: &mut String, organism: &Organism) {
    let mut tags: BTreeSet<&String> = organism.api.iter().flat_map(|(_, tags)| tags).collect();
    for app in organism.apps.values() {
        tags.extend(app.services.values().flatten());
    }
    let node = list(&organism.node_tags);
    out.push_str("  \"autoApprovers\": {\n    \"services\": {\n");
    for tag in tags {
        let _ = writeln!(out, "      {}: {node},", quote(tag));
    }
    out.push_str("    },\n  },\n");
}

/// A commented grant for each address, for the operator to say who calls it.
fn outside(out: &mut String, organism: &Organism, addresses: &[Address<'_>]) {
    let api = (organism.api.as_ref())
        .map(|(label, _)| ("the Organism API".to_string(), format!("svc:{label}")));
    let workers = addresses.iter().map(|address| {
        let what = format!("Worker {} of App {}", address.worker, address.app);
        (what, address.dst.clone())
    });
    let callers: Vec<(String, Dst)> = workers.chain(api).collect();
    if callers.is_empty() {
        return;
    }
    out.push_str("    // Who else may call each address is your choice. FILL-IN a source and\n    // uncomment:\n");
    for (what, dst) in callers {
        comment(out, "    ", &format!("{what}:"));
        comment(
            out,
            "    ",
            &format!(
                "{{ \"src\": [\"FILL-IN\"], \"dst\": {}, \"ip\": [\"tcp:443\"] }},",
                list(std::slice::from_ref(&dst))
            ),
        );
    }
}

/// A commented capability grant for each claim a gated Worker names.
fn claims(out: &mut String, organism: &Organism, addresses: &[Address<'_>]) {
    let mut first = true;
    for address in addresses {
        let Some(gate) =
            (organism.apps.get(address.app)).and_then(|app| app.gates.get(address.worker))
        else {
            continue;
        };
        if std::mem::take(&mut first) {
            out.push_str(
                "    // Worker Access: a tagged caller passes only with a service claim, and a\n    \
                 // group claim adds membership. Each also needs the grant to connect.\n    \
                 // FILL-IN who gets it and uncomment:\n",
            );
        }
        let callers: BTreeSet<String> = (organism.apps.values())
            .filter(|app| {
                (app.outbound.iter()).any(|each| each.worker.as_deref() == Some(address.worker))
            })
            .filter_map(|app| app.machine.as_ref())
            .flat_map(|machine| machine.tags.iter().cloned())
            .collect();
        if !callers.is_empty() {
            let callers: Vec<String> = callers.into_iter().collect();
            comment(
                out,
                "    ",
                &format!(
                    "Apps that declare Worker {} call it from {}.",
                    address.worker,
                    callers.join(", ")
                ),
            );
        }
        let mut services: Vec<&str> = gate.services.iter().map(String::as_str).collect();
        if services.is_empty() {
            services.push("FILL-IN");
        }
        let claims = (services.into_iter().map(|value| ("service", value)))
            .chain(gate.groups.iter().map(|value| ("group", value.as_str())));
        for (kind, value) in claims {
            comment(
                out,
                "    ",
                &format!(
                    "{{ \"src\": [\"FILL-IN\"], \"dst\": {}, \"app\": {{ {}: [{{ \"v\": 1, \"app\": {}, \"worker\": {}, {}: {} }}] }} }},",
                    list(&address.receiver),
                    quote(CAPABILITY),
                    quote(address.app),
                    quote(address.worker),
                    quote(kind),
                    quote(value),
                ),
            );
        }
    }
}

/// For each machine tag, what its grants let through, and what must be
/// refused: every other address, and SSH where it may only call HTTPS.
fn tests(out: &mut String, organism: &Organism, grants: &[Grant]) {
    let sources: BTreeSet<&String> = (organism.apps.values())
        .filter_map(|app| app.machine.as_ref())
        .flat_map(|machine| &machine.tags)
        .collect();
    // Every destination, with the tags a grant to which also reaches it.
    let mut all: BTreeMap<String, &[String]> = BTreeMap::new();
    for tag in sources.iter().copied().chain(&organism.node_tags) {
        all.insert(tag.clone(), &[]);
    }
    for app in organism.apps.values() {
        for (label, tags) in &app.services {
            all.insert(format!("svc:{label}"), tags);
        }
    }
    if let Some((label, tags)) = &organism.api {
        all.insert(format!("svc:{label}"), tags);
    }
    out.push_str("  \"tests\": [\n");
    for source in &sources {
        let accepted: BTreeSet<(&str, u16)> = (grants.iter())
            .filter(|grant| grant.src.contains(source))
            .flat_map(|grant| grant.ports.iter().map(|port| (grant.dst.as_str(), *port)))
            .collect();
        let granted = |tags: &[String], port: u16| {
            (tags.iter()).any(|tag| accepted.contains(&(tag.as_str(), port)))
        };
        // A Service is reached through its tags too, and a tag stands for the
        // machines carrying it, each reached through any of its tags.
        let reached = |dst: &str, tags: &[String], port: u16| {
            accepted.contains(&(dst, port))
                || granted(tags, port)
                || (organism.apps.values())
                    .filter_map(|app| app.machine.as_ref())
                    .map(|machine| &machine.tags)
                    .chain([&organism.node_tags])
                    .any(|carried| carried.iter().any(|tag| tag == dst) && granted(carried, port))
        };
        let accept: Vec<String> = (accepted.iter())
            .map(|(dst, port)| format!("{dst}:{port}"))
            .collect();
        let deny: Vec<String> = (all.iter())
            .flat_map(|(dst, tags)| {
                let ports = match dst.starts_with("svc:") {
                    true => &[HTTPS][..],
                    false => &[SHELL, HTTPS][..],
                };
                (ports.iter())
                    .filter(|port| !reached(dst, tags, **port))
                    .map(move |port| format!("{dst}:{port}"))
            })
            .collect();
        let _ = write!(out, "    {{ \"src\": {}", quote(source));
        if !accept.is_empty() {
            let _ = write!(out, ", \"accept\": {}", list(&accept));
        }
        if !deny.is_empty() {
            let _ = write!(out, ", \"deny\": {}", list(&deny));
        }
        out.push_str(" },\n");
    }
    out.push_str("  ],\n");
}

#[cfg(test)]
#[path = "tailnet_policy/tests.rs"]
mod unit;
