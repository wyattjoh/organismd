//! Minting, listing and revoking the TCP API's tokens (ADR 0016) over
//! organismd's Unix socket, which is an admin's.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::{ArgGroup, Args, Subcommand};
use hyper::Method;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};

use super::apps::request;

#[derive(Subcommand)]
pub enum Command {
    /// Mint an API token and print its value, which is never shown again.
    Create {
        #[command(flatten)]
        token: NewToken,
        /// Print organismd's answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the API tokens, never their values.
    List {
        /// Print the list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Revoke an API token; it authenticates nothing from then on.
    Revoke { id: String },
}

#[derive(Args)]
#[command(group(ArgGroup::new("role").required(true).args(["admin", "observer", "stack"])))]
pub struct NewToken {
    /// What the token is for, such as the repository whose CI holds it.
    #[arg(long)]
    name: String,
    /// A token that reaches every route, as the Unix socket does.
    #[arg(long)]
    admin: bool,
    /// A read-only token for the Organism's status, events and Apps' views
    /// and Workers, such as the console's.
    #[arg(long)]
    observer: bool,
    /// The Alchemy stack a deploy token reaches.
    #[arg(long, requires = "stage")]
    stack: Option<String>,
    /// A stage of that stack, exact or a prefix ending in `*`; repeat for
    /// more.
    #[arg(long, requires = "stack")]
    stage: Vec<String>,
    /// A name a create may take, exact or a prefix ending in `*`; repeat
    /// for more. Unset, any free name.
    #[arg(long = "app", requires = "stack")]
    apps: Vec<String>,
    /// Extra capabilities of a deploy token: create, delete, operator.
    #[arg(long, value_delimiter = ',', requires = "stack")]
    allow: Vec<String>,
    /// The day (YYYY-MM-DD, UTC) from which the token no longer
    /// authenticates.
    #[arg(long, value_parser = parse_day)]
    expires: Option<u64>,
}

impl NewToken {
    fn body(&self) -> Value {
        let role = match (self.admin, self.observer) {
            (true, _) => "admin",
            (_, true) => "observer",
            _ => "deploy",
        };
        let mut body = json!({ "name": self.name, "role": role });
        if let Some(stack) = &self.stack {
            let mut scope = json!({ "stack": stack, "stages": self.stage });
            if !self.apps.is_empty() {
                scope["apps"] = json!(self.apps);
            }
            if !self.allow.is_empty() {
                scope["allow"] = json!(self.allow);
            }
            body["scope"] = scope;
        }
        if let Some(expires) = self.expires {
            body["expiresAt"] = json!(expires);
        }
        body
    }
}

pub async fn run(socket: &Path, timeout: Duration, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Create { token, json } => {
            let body = request(
                socket,
                timeout,
                Method::POST,
                "/api-tokens",
                Some(token.body()),
            )
            .await?;
            let minted: Value = serde_json::from_slice(&body).context("read the minted token")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&minted)?);
            } else {
                // The value alone on stdout, so it can be piped into a
                // secret store; everything else on stderr.
                println!("{}", minted["token"].as_str().unwrap_or_default());
                eprintln!(
                    "Minted API token {} ({}); its value is never shown again.",
                    minted["id"].as_str().unwrap_or_default(),
                    describe(&minted)
                );
            }
            if minted["role"] == "deploy" {
                let status = request(socket, timeout, Method::GET, "/status", None).await?;
                let status: Value = serde_json::from_slice(&status).context("read the status")?;
                eprint!("{}", reach(&minted["scope"], &status));
            }
            Ok(())
        }
        Command::List { json } => {
            let body = request(socket, timeout, Method::GET, "/api-tokens", None).await?;
            let tokens: Value = serde_json::from_slice(&body).context("read the API tokens")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tokens)?);
                return Ok(());
            }
            print!(
                "{}",
                render(tokens.as_array().map_or(&[][..], Vec::as_slice))
            );
            Ok(())
        }
        Command::Revoke { id } => {
            let path = format!("/api-tokens/{}", utf8_percent_encode(&id, NON_ALPHANUMERIC));
            request(socket, timeout, Method::DELETE, &path, None).await?;
            eprintln!("Revoked API token {id}.");
            Ok(())
        }
    }
}

/// The token's role, and a deploy token's Scope.
fn describe(token: &Value) -> String {
    let role = token["role"].as_str().unwrap_or_default();
    let scope = &token["scope"];
    if scope.is_null() {
        return role.to_string();
    }
    let list = |field: &str| {
        (scope[field].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut described = format!(
        "{role} stack {} stages {}",
        scope["stack"].as_str().unwrap_or_default(),
        list("stages")
    );
    if scope["apps"].is_array() {
        described.push_str(&format!(" apps {}", list("apps")));
    }
    if scope["allow"].is_array() {
        described.push_str(&format!(" allow {}", list("allow")));
    }
    described
}

/// Which Apps a deploy token's Scope reaches now, with their public
/// hostnames, and a warning for what it can't reach.
fn reach(scope: &Value, status: &Value) -> String {
    let patterns = |field: &str| -> Vec<String> {
        (scope[field].as_array().into_iter().flatten())
            .filter_map(|pattern| pattern.as_str().map(str::to_string))
            .collect()
    };
    let stack = scope["stack"].as_str().unwrap_or_default();
    let stages = patterns("stages");
    let matches = |stage: &str| {
        stages
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => stage.starts_with(prefix),
                None => pattern == stage,
            })
    };
    let apps: &[Value] = status["apps"].as_array().map_or(&[], Vec::as_slice);
    let mut out = String::new();
    let mut reached = 0;
    for app in apps {
        let managed_by = &app["managedBy"];
        if managed_by["stack"] != stack || !managed_by["stage"].as_str().is_some_and(matches) {
            continue;
        }
        reached += 1;
        let hostnames: Vec<&str> = (app["workers"].as_array().into_iter().flatten())
            .flat_map(|worker| {
                worker["public"]["hostnames"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .filter_map(Value::as_str)
            .collect();
        out.push_str(&format!(
            "  reaches App {} (stage {}){}\n",
            app["name"].as_str().unwrap_or_default(),
            managed_by["stage"].as_str().unwrap_or_default(),
            match hostnames.is_empty() {
                true => String::new(),
                false => format!(", public hostnames {}", hostnames.join(", ")),
            }
        ));
    }
    if reached == 0 {
        out.push_str(&format!(
            "warning: the Scope reaches no App yet; a deploy of stack {stack} creates its Apps only with --allow create\n"
        ));
    }
    let unmanaged: Vec<&str> = apps
        .iter()
        .filter(|app| app["managedBy"].is_null())
        .filter_map(|app| app["name"].as_str())
        .collect();
    if !unmanaged.is_empty() {
        out.push_str(&format!(
            "warning: no stack manages App(s) {}, which only an admin token reaches; an admin's `alchemy deploy --adopt` binds each to its stack\n",
            unmanaged.join(", ")
        ));
    }
    out
}

fn render(tokens: &[Value]) -> String {
    if tokens.is_empty() {
        return "No API tokens.\n".to_string();
    }
    let header = ["ID", "NAME", "ROLE", "EXPIRES", "LAST USED"].map(str::to_string);
    let rows = tokens.iter().map(|token| {
        let when = |field: &str| token[field].as_u64().map_or("-".to_string(), day);
        [
            token["id"].as_str().unwrap_or_default().to_string(),
            token["name"].as_str().unwrap_or_default().to_string(),
            describe(token),
            when("expiresAt"),
            when("lastUsedAt"),
        ]
    });
    super::table(&std::iter::once(header).chain(rows).collect::<Vec<_>>())
}

/// The Unix milliseconds of midnight UTC on `day`, `YYYY-MM-DD`.
fn parse_day(day: &str) -> anyhow::Result<u64> {
    let parts: Vec<&str> = day.split('-').collect();
    let [year, month, date] = parts[..] else {
        bail!("{day:?} is not a YYYY-MM-DD day");
    };
    let (year, month, date): (i64, i64, i64) = (year.parse()?, month.parse()?, date.parse()?);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&date) {
        bail!("{day:?} is not a YYYY-MM-DD day");
    }
    // Howard Hinnant's days_from_civil.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + date - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Ok(days as u64 * 86_400_000)
}

/// `milliseconds` as its UTC day, `YYYY-MM-DD`.
fn day(milliseconds: u64) -> String {
    // Howard Hinnant's civil_from_days.
    let days = (milliseconds / 86_400_000) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let date = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{date:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_round_trip_through_unix_milliseconds() {
        assert_eq!(parse_day("1970-01-01").unwrap(), 0);
        assert_eq!(parse_day("2027-10-13").unwrap(), 1_823_385_600_000);
        assert_eq!(day(1_823_385_600_000), "2027-10-13");
        assert_eq!(day(parse_day("2028-02-29").unwrap()), "2028-02-29");
        assert!(parse_day("2027-13-01").is_err());
        assert!(parse_day("tomorrow").is_err());
    }

    #[test]
    fn a_deploy_token_names_what_its_scope_reaches() {
        let scope = json!({ "stack": "Shop", "stages": ["prod", "pr-*"] });
        let status = json!({ "apps": [
            { "name": "shop", "managedBy": { "stack": "Shop", "stage": "prod" },
              "workers": [{ "public": { "hostnames": ["shop.example.com"] } }] },
            { "name": "shop-pr-1", "managedBy": { "stack": "Shop", "stage": "pr-1" }, "workers": [] },
            { "name": "blog", "managedBy": { "stack": "Blog", "stage": "prod" }, "workers": [] },
            { "name": "legacy", "workers": [] },
        ]});
        let reached = reach(&scope, &status);
        assert!(
            reached.contains("App shop (stage prod), public hostnames shop.example.com"),
            "{reached}"
        );
        assert!(reached.contains("App shop-pr-1 (stage pr-1)"), "{reached}");
        assert!(!reached.contains("blog"), "{reached}");
        assert!(
            reached.contains("no stack manages App(s) legacy"),
            "{reached}"
        );
        let none = reach(&json!({ "stack": "Other", "stages": ["prod"] }), &status);
        assert!(none.contains("reaches no App yet"), "{none}");
    }
}
