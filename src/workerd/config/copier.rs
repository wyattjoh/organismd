//! The Config of the Instance that stands in for an App while one Durable
//! Object class is copied. It holds no code, binding or route of the App.

use std::path::{Path, PathBuf};

use capnp::message::{Builder, HeapAllocator};

use super::{
    ClusterSettings, DO_STORAGE_SERVICE, add_bundled_disk_service, address_socket, hex_digest,
    write_cluster,
};
use crate::workerd_capnp::service;

const SERVICE: &str = "__organism-copier";
/// The namespace in which an import tries what it will write. No App's class has such a key.
pub(crate) const REHEARSAL_KEY: &str = "organism-rehearsal";
/// Answers 503 to everyone who calls the App, and is the only way out of the copier.
const UNAVAILABLE_SERVICE: &str = "__organism-unavailable";

/// What the copier takes from the App's recorded Commit.
pub(crate) struct CopierInput<'a> {
    /// The class's recorded key, never a derived one: a renamed or moved class keeps its first.
    pub(crate) unique_key: &'a str,
    pub(crate) sqlite: bool,
    /// Of the class's own Worker: how a stored value reads back depends on them.
    pub(crate) compatibility_date: &'a str,
    pub(crate) compatibility_flags: &'a [&'a str],
    /// The Workers whose addresses each have a listener, in address order.
    pub(crate) addresses: &'a [&'a str],
    /// Whether it may write objects, for an import. An export's Config doesn't hold the code for it.
    pub(crate) writes: bool,
}

/// The encoded Config, which holds the cluster key, and its content hash without that.
pub(crate) struct CopierConfig {
    pub(crate) bytes: Vec<u8>,
    pub(crate) version: String,
}

/// Encodes the copier's Config. Of `cluster` it takes the bucket, the key, the storage root and
/// the V8 flags. The sockets are named `public`, `operator` and as [`address_socket`] says.
pub(crate) fn encode_copier_config(
    input: &CopierInput<'_>,
    cluster: &ClusterSettings,
) -> Result<CopierConfig, String> {
    if input.unique_key.is_empty() {
        return Err("the copied class needs its unique key".into());
    }
    if cluster.bucket.is_empty() || cluster.key.len() < 32 {
        return Err(
            "Cluster bucket must be nonempty and key must contain at least 32 bytes".into(),
        );
    }
    Ok(CopierConfig {
        bytes: encode(input, cluster, false)?,
        version: hex_digest(&encode(input, cluster, true)?),
    })
}

fn encode(
    input: &CopierInput<'_>,
    cluster: &ClusterSettings,
    redact_secrets: bool,
) -> Result<Vec<u8>, String> {
    let mut message = Builder::new(HeapAllocator::new());
    let mut config = message.init_root::<crate::workerd_capnp::config::Builder<'_>>();
    if !redact_secrets {
        let mut v8_flags = config
            .reborrow()
            .init_v8_flags(cluster.v8_flags.len() as u32);
        for (index, flag) in cluster.v8_flags.iter().enumerate() {
            v8_flags.set(index as u32, flag.as_str());
        }
    }
    let mut services = config.reborrow().init_services(3);
    write_copier(services.reborrow().get(0), input);
    write_unavailable(services.reborrow().get(1));
    let root = if redact_secrets {
        PathBuf::from("<storage-root>")
    } else {
        cluster.storage_root.clone()
    };
    add_bundled_disk_service(
        &mut services,
        2,
        DO_STORAGE_SERVICE.into(),
        &root.join(Path::new("durable-objects")),
    );

    let names = [
        ("public".into(), UNAVAILABLE_SERVICE),
        ("operator".into(), SERVICE),
    ]
    .into_iter()
    .chain(
        input
            .addresses
            .iter()
            .map(|script| (address_socket(script), UNAVAILABLE_SERVICE)),
    );
    let mut sockets = config
        .reborrow()
        .init_sockets(2 + input.addresses.len() as u32);
    for (index, (name, target)) in names.enumerate() {
        let mut socket = sockets.reborrow().get(index as u32);
        socket.set_name(&name);
        socket.reborrow().init_http();
        socket.init_service().set_name(target);
    }
    write_cluster(&mut config, cluster, redact_secrets);

    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).map_err(|error| error.to_string())?;
    Ok(bytes)
}

fn write_copier(mut service: service::Builder<'_>, input: &CopierInput<'_>) {
    service.set_name(SERVICE);
    let mut worker = service.init_worker();
    worker.set_compatibility_date(input.compatibility_date);
    let mut flags = worker
        .reborrow()
        .init_compatibility_flags(input.compatibility_flags.len() as u32);
    for (index, flag) in input.compatibility_flags.iter().enumerate() {
        flags.set(index as u32, flag);
    }
    // The first is the Worker itself.
    let sources = [
        ("write.js", include_str!("copier/write.js")),
        ("copier.js", include_str!("copier/copier.js")),
        ("codec.js", include_str!("copier/codec.js")),
    ];
    let sources = &sources[usize::from(!input.writes)..];
    let mut modules = worker.reborrow().init_modules(sources.len() as u32);
    for (index, (name, source)) in sources.iter().enumerate() {
        let mut module = modules.reborrow().get(index as u32);
        module.set_name(name);
        module.set_es_module(source);
    }
    worker
        .reborrow()
        .init_global_outbound()
        .set_name(UNAVAILABLE_SERVICE);
    worker
        .reborrow()
        .init_durable_object_storage()
        .set_local_disk(DO_STORAGE_SERVICE);
    let classes = [
        ("OBJECTS", "Copier", input.unique_key),
        ("REHEARSALS", "Rehearsal", REHEARSAL_KEY),
    ];
    let classes = &classes[..1 + usize::from(input.writes)];
    let mut namespaces = worker
        .reborrow()
        .init_durable_object_namespaces(classes.len() as u32);
    for (index, (_, class, key)) in classes.iter().enumerate() {
        let mut namespace = namespaces.reborrow().get(index as u32);
        namespace.set_class_name(class);
        namespace.set_unique_key(key);
        namespace.set_enable_sql(input.sqlite);
    }
    let mut bindings = worker.init_bindings(1 + classes.len() as u32);
    let mut sqlite = bindings.reborrow().get(0);
    sqlite.set_name("SQLITE");
    sqlite.set_json(if input.sqlite { "true" } else { "false" });
    for (index, (name, class, _)) in classes.iter().enumerate() {
        let mut objects = bindings.reborrow().get(1 + index as u32);
        objects.set_name(name);
        objects
            .init_durable_object_namespace()
            .set_class_name(class);
    }
}

fn write_unavailable(mut service: service::Builder<'_>) {
    service.set_name(UNAVAILABLE_SERVICE);
    let mut worker = service.init_worker();
    worker.set_compatibility_date("2026-01-01");
    let mut module = worker.reborrow().init_modules(1).get(0);
    module.set_name("unavailable.js");
    module.set_es_module(include_str!("copier/unavailable.js"));
    worker.init_global_outbound().set_name(UNAVAILABLE_SERVICE);
}

#[cfg(test)]
mod tests {
    use capnp::message::ReaderOptions;

    use super::*;
    use crate::workerd_capnp::{service::Which, socket, worker};

    fn input() -> CopierInput<'static> {
        CopierInput {
            unique_key: "cells:v1:4:shop:Room",
            sqlite: true,
            compatibility_date: "2026-03-01",
            compatibility_flags: &["nodejs_compat"],
            addresses: &["shop", "mail"],
            writes: false,
        }
    }

    #[test]
    fn the_config_holds_only_the_copier_the_503_and_the_storage() {
        let encoded = encode_copier_config(&input(), &ClusterSettings::default()).unwrap();
        let message =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = message
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        let names: Vec<_> = services
            .iter()
            .map(|service| service.get_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, [SERVICE, UNAVAILABLE_SERVICE, DO_STORAGE_SERVICE]);

        let workers: Vec<_> = services
            .iter()
            .filter_map(|service| match service.which().unwrap() {
                Which::Worker(worker) => Some(worker.unwrap()),
                Which::Disk(_) => None,
                _ => panic!("expected a Worker or a disk"),
            })
            .collect();
        for worker in &workers {
            let outbound = worker.get_global_outbound().unwrap();
            assert_eq!(outbound.get_name().unwrap(), UNAVAILABLE_SERVICE);
        }
        let modules = |worker: &worker::Reader<'_>| match worker.which().unwrap() {
            worker::Which::Modules(modules) => modules
                .unwrap()
                .iter()
                .map(|module| module.get_name().unwrap().to_string().unwrap())
                .collect::<Vec<_>>(),
            _ => panic!("expected modules"),
        };
        assert_eq!(modules(&workers[0]), ["copier.js", "codec.js"]);
        assert_eq!(modules(&workers[1]), ["unavailable.js"]);
        assert_eq!(workers[1].get_bindings().unwrap().len(), 0);

        let copier = &workers[0];
        let bindings: Vec<_> = copier
            .get_bindings()
            .unwrap()
            .iter()
            .map(|binding| binding.get_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(bindings, ["SQLITE", "OBJECTS"]);
        assert_eq!(copier.get_compatibility_date().unwrap(), "2026-03-01");
        let flags = copier.get_compatibility_flags().unwrap();
        assert_eq!(flags.len(), 1);
        assert_eq!(flags.get(0).unwrap(), "nodejs_compat");
        let namespaces = copier.get_durable_object_namespaces().unwrap();
        assert_eq!(namespaces.len(), 1);
        assert!(namespaces.get(0).get_enable_sql());
        match namespaces.get(0).which().unwrap() {
            worker::durable_object_namespace::Which::UniqueKey(key) => {
                assert_eq!(key.unwrap(), "cells:v1:4:shop:Room");
            }
            _ => panic!("expected a unique key"),
        }

        let target = |socket: socket::Reader<'_>| {
            let name = socket.get_name().unwrap().to_string().unwrap();
            let service = socket.get_service().unwrap();
            (name, service.get_name().unwrap().to_string().unwrap())
        };
        let sockets: Vec<_> = config.get_sockets().unwrap().iter().map(target).collect();
        let expected = [
            ("public", UNAVAILABLE_SERVICE),
            ("operator", SERVICE),
            ("address-shop", UNAVAILABLE_SERVICE),
            ("address-mail", UNAVAILABLE_SERVICE),
        ];
        assert_eq!(
            sockets,
            expected.map(|(name, service)| (name.to_owned(), service.to_owned()))
        );
        assert!(config.has_cluster());
        assert!(!config.has_tracing());
    }

    #[test]
    fn only_an_import_gets_the_code_that_writes() {
        let source = include_str!("copier/write.js").lines().next().unwrap();
        let holds_it = |writes| {
            let input = CopierInput { writes, ..input() };
            let encoded = encode_copier_config(&input, &ClusterSettings::default()).unwrap();
            let holds = |text: &str| {
                let mut windows = encoded.bytes.windows(text.len());
                windows.any(|bytes| bytes == text.as_bytes())
            };
            [source, "REHEARSALS", REHEARSAL_KEY].map(holds)
        };
        assert_eq!(holds_it(false), [false; 3]);
        assert_eq!(holds_it(true), [true; 3]);
    }

    #[test]
    fn the_version_leaves_out_the_cluster_key_and_where_the_instance_runs() {
        let version = |input: &CopierInput<'_>, cluster: ClusterSettings| {
            encode_copier_config(input, &cluster).unwrap().version
        };
        let first = version(&input(), ClusterSettings::default());
        let elsewhere = ClusterSettings {
            key: "another-cluster-key-that-is-at-least-32-bytes".into(),
            storage_root: "/elsewhere".into(),
            v8_flags: super::super::heap_flags(256),
            ..ClusterSettings::default()
        };
        assert_eq!(first, version(&input(), elsewhere));
        let other_class = CopierInput {
            unique_key: "cells:v1:4:shop:Lobby",
            ..input()
        };
        assert_ne!(first, version(&other_class, ClusterSettings::default()));
    }

    #[test]
    fn a_class_without_a_key_or_a_short_cluster_key_is_refused() {
        let keyless = CopierInput {
            unique_key: "",
            ..input()
        };
        assert!(encode_copier_config(&keyless, &ClusterSettings::default()).is_err());
        let short = ClusterSettings {
            key: "short".into(),
            ..ClusterSettings::default()
        };
        assert!(encode_copier_config(&input(), &short).is_err());
    }
}
