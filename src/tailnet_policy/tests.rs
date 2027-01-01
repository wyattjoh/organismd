use super::*;

fn tags(tags: &[&str]) -> Vec<String> {
    tags.iter().map(|tag| tag.to_string()).collect()
}

fn worker(name: &str) -> Destination {
    Destination {
        worker: Some(name.to_string()),
        machine: None,
        ports: None,
    }
}

fn machine(name: &str, ports: &[u16]) -> Destination {
    Destination {
        worker: None,
        machine: Some(name.to_string()),
        ports: Some(ports.to_vec()),
    }
}

fn app(name: &str, tag: &str, services: &[&str], outbound: Vec<Destination>) -> App {
    let scripts = [name].into_iter().chain(services.iter().copied());
    App {
        machine: Some(Machine {
            name: name.to_string(),
            tags: tags(&[tag]),
            primary: Some(name.to_string()),
        }),
        services: (services.iter())
            .map(|label| (label.to_string(), tags(&["tag:svc"])))
            .collect(),
        scripts: scripts.map(|script| script.to_string()).collect(),
        outbound,
        gates: BTreeMap::new(),
    }
}

fn organism(apps: Vec<(&str, App)>) -> Organism {
    Organism {
        node_name: "organism".to_string(),
        node_tags: tags(&["tag:organism"]),
        api: None,
        apps: (apps.into_iter())
            .map(|(name, app)| (name.to_string(), app))
            .collect(),
    }
}

/// The policy without its comments and trailing commas, parsed.
fn parsed(policy: &str) -> Value {
    let json: String = (policy.lines())
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .replace(",\n}", "\n}")
        .replace(",\n  }", "\n  }")
        .replace(",\n    }", "\n    }")
        .replace(",\n  ]", "\n  ]");
    serde_json::from_str(&json).unwrap_or_else(|error| panic!("{error}\n{json}"))
}

#[test]
fn declared_destinations_become_grants_and_tests() {
    let mut shop = app(
        "shop",
        "tag:shop",
        &["cart"],
        vec![worker("reports"), machine("db", &[5432])],
    );
    shop.gates.insert(
        "cart".to_string(),
        Gate {
            groups: ["finance".to_string()].into(),
            services: ["ci".to_string()].into(),
        },
    );
    let reports = app("reports", "tag:reports", &[], vec![worker("cart")]);
    let policy = render(organism(vec![("shop", shop), ("reports", reports)]));
    let expected = r#"// The tailnet policy this Organism's committed Apps need. Review it, then
// merge it into your policy. organismd sends nothing to Tailscale.
// A line that says FILL-IN is commented out and grants nothing.
// A wider rule, such as an allow-all, makes the tests fail.
{
  "tagOwners": {
    "tag:organism": ["tag:organism"],
    "tag:reports": ["tag:organism"],
    "tag:shop": ["tag:organism"],
    "tag:svc": ["tag:organism"],
  },
  "autoApprovers": {
    "services": {
      "tag:svc": ["tag:organism"],
    },
  },
  "grants": [
    // App reports calls Worker cart of App shop.
    { "src": ["tag:reports"], "dst": ["svc:cart"], "ip": ["tcp:443"] },
    // App shop calls Worker reports of App reports.
    { "src": ["tag:shop"], "dst": ["tag:reports"], "ip": ["tcp:443"] },
    // App shop calls machine db, whose tags organismd can't see. FILL-IN its tag:
    // { "src": ["tag:shop"], "dst": ["FILL-IN"], "ip": ["tcp:5432"] },
    // Who else may call each address is your choice. FILL-IN a source and
    // uncomment:
    // Worker reports of App reports:
    // { "src": ["FILL-IN"], "dst": ["tag:reports"], "ip": ["tcp:443"] },
    // Worker cart of App shop:
    // { "src": ["FILL-IN"], "dst": ["svc:cart"], "ip": ["tcp:443"] },
    // Worker shop of App shop:
    // { "src": ["FILL-IN"], "dst": ["tag:shop"], "ip": ["tcp:443"] },
    // Worker Access: a tagged caller passes only with a service claim, and a
    // group claim adds membership. Each also needs the grant to connect.
    // FILL-IN who gets it and uncomment:
    // Apps that declare Worker cart call it from tag:reports.
    // { "src": ["FILL-IN"], "dst": ["tag:organism"], "app": { "organism.dev/cap/access": [{ "v": 1, "app": "shop", "worker": "cart", "service": "ci" }] } },
    // { "src": ["FILL-IN"], "dst": ["tag:organism"], "app": { "organism.dev/cap/access": [{ "v": 1, "app": "shop", "worker": "cart", "group": "finance" }] } },
  ],
  "tests": [
    { "src": "tag:reports", "accept": ["svc:cart:443"], "deny": ["tag:organism:22", "tag:organism:443", "tag:reports:22", "tag:reports:443", "tag:shop:22", "tag:shop:443"] },
    { "src": "tag:shop", "accept": ["tag:reports:443"], "deny": ["svc:cart:443", "tag:organism:22", "tag:organism:443", "tag:reports:22", "tag:shop:22", "tag:shop:443"] },
  ],
}
"#;
    assert_eq!(policy, expected);
    parsed(&policy);
}

#[test]
fn a_primary_worker_is_claimed_on_its_machine() {
    let mut shop = app("shop", "tag:shop", &[], vec![]);
    shop.gates.insert("shop".to_string(), Gate::default());
    let policy = render(organism(vec![("shop", shop)]));
    assert!(
        policy.contains(r#"// { "src": ["FILL-IN"], "dst": ["tag:shop"], "app": { "organism.dev/cap/access": [{ "v": 1, "app": "shop", "worker": "shop", "service": "FILL-IN" }] } },"#),
        "{policy}"
    );
    assert_eq!(parsed(&policy)["grants"], serde_json::json!([]));
}

#[test]
fn what_organismd_cannot_know_grants_nothing() {
    let shop = app(
        "shop",
        "tag:shop",
        &[],
        vec![
            worker("later"),
            machine("db", &[22]),
            machine("organism", &[443]),
        ],
    );
    let mut legacy = app("legacy", "tag:legacy", &[], vec![machine("shop", &[5432])]);
    legacy.machine = None;
    let policy = render(organism(vec![("shop", shop), ("legacy", legacy)]));
    assert_eq!(parsed(&policy)["grants"], serde_json::json!([]));
    for part in [
        "Worker later, which no committed App has",
        "has no machine, so nothing is granted",
        "the Organism's node organism",
        "\"ip\": [\"tcp:22\"]",
    ] {
        assert!(policy.contains(part), "{part}\n{policy}");
    }
}

#[test]
fn shared_tags_are_said_and_only_443_of_a_hosted_machine_is_granted() {
    let shop = app("shop", "tag:app", &[], vec![machine("blog", &[443, 8080])]);
    let blog = app("blog", "tag:app", &[], vec![]);
    let policy = render(organism(vec![("shop", shop), ("blog", blog)]));
    assert_eq!(
        parsed(&policy)["grants"],
        serde_json::json!([{ "src": ["tag:app"], "dst": ["tag:app"], "ip": ["tcp:443"] }])
    );
    assert!(policy.contains("Apps blog, shop share tag:app"), "{policy}");
    assert_eq!(
        parsed(&policy)["tests"],
        serde_json::json!([{
            "src": "tag:app",
            "accept": ["tag:app:443"],
            "deny": ["tag:app:22", "tag:organism:22", "tag:organism:443"],
        }])
    );
}

#[test]
fn claims_come_from_includes_and_requires_alone() {
    let claim = |kind: &str, value: &str| format!(r#"{{"kind":"{kind}","value":"{value}"}}"#);
    let raw = format!(
        r#"{{"version":1,"policies":[{{"include":[{},{{"kind":"group","clause":{{"include":[{}],"require":[],"exclude":[]}}}}],"require":[{}],"exclude":[{}]}}]}}"#,
        claim("email", "sam@example.com"),
        claim("capService", "ci"),
        claim("capGroup", "finance"),
        claim("capService", "banned"),
    );
    let gate = Gate::of(&raw);
    assert_eq!(gate.services, ["ci".to_string()].into());
    assert_eq!(gate.groups, ["finance".to_string()].into());
}

/// Every commented fill-in, uncommented and filled, still parses.
#[test]
fn a_filled_in_policy_parses() {
    let mut shop = app(
        "shop",
        "tag:shop",
        &["cart"],
        vec![worker("later"), machine("db", &[5432]), worker("api")],
    );
    shop.gates.insert("cart".to_string(), Gate::default());
    let mut organism = organism(vec![("shop", shop)]);
    organism.api = Some(("api".to_string(), tags(&["tag:api"])));
    let policy = render(organism);
    let filled: Vec<String> = (policy.lines())
        .map(|line| match line.trim_start().strip_prefix("// {") {
            Some(rest) => format!("    {{{}", rest.replace("FILL-IN", "tag:mine")),
            None => line.to_string(),
        })
        .collect();
    let grants = parsed(&filled.join("\n"))["grants"].clone();
    assert_eq!(grants.as_array().map(Vec::len), Some(7), "{policy}");
}

#[test]
fn a_machine_is_granted_by_its_own_tag_and_no_test_denies_what_a_grant_reaches() {
    let shop = app("shop", "tag:shop", &[], vec![worker("reports")]);
    let mut reports = app("reports", "tag:common", &[], vec![]);
    let mut blog = app("blog", "tag:common", &[], vec![]);
    for (app, own) in [(&mut reports, "tag:Reports"), (&mut blog, "tag:blog")] {
        app.machine.as_mut().unwrap().tags.push(own.to_string());
    }
    let policy = render(organism(vec![
        ("shop", shop),
        ("reports", reports),
        ("blog", blog),
    ]));
    assert_eq!(
        parsed(&policy)["grants"],
        serde_json::json!([{ "src": ["tag:shop"], "dst": ["tag:reports"], "ip": ["tcp:443"] }])
    );
    let tests = parsed(&policy)["tests"].clone();
    let shop = (tests.as_array().unwrap().iter())
        .find(|test| test["src"] == "tag:shop")
        .unwrap();
    let denied: Vec<&str> = (shop["deny"].as_array().unwrap().iter())
        .filter_map(Value::as_str)
        .collect();
    // tag:common stands for the reports machine too, which is reached.
    assert!(!denied.contains(&"tag:common:443"), "{policy}");
    assert!(denied.contains(&"tag:blog:443"), "{policy}");
}

#[test]
fn an_unavoidably_shared_tag_names_all_it_opens() {
    let shop = app("shop", "tag:shop", &[], vec![worker("blog")]);
    let mut blog = app("blog", "tag:blog", &["admin"], vec![]);
    blog.services
        .insert("admin".to_string(), tags(&["tag:blog"]));
    let policy = render(organism(vec![("shop", shop), ("blog", blog)]));
    assert!(
        policy.contains("tag:blog is also on Service svc:admin of App blog"),
        "{policy}"
    );
}

#[test]
fn an_apps_own_machine_is_never_granted() {
    let shop = app(
        "shop",
        "tag:app",
        &["cart"],
        vec![worker("shop"), machine("shop", &[443]), worker("cart")],
    );
    let policy = render(organism(vec![("shop", shop)]));
    assert_eq!(
        parsed(&policy)["grants"],
        serde_json::json!([{ "src": ["tag:app"], "dst": ["svc:cart"], "ip": ["tcp:443"] }])
    );
}
