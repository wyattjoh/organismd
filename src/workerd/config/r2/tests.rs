use std::collections::BTreeSet;
use std::path::Path;

use capnp::message::ReaderOptions;
use serde_json::json;

use super::super::{
    AppConfigInput, ClusterSettings, SocketBindings, WorkerInput, encode_app_config_with_runtime,
};
use super::{Credentials, PROXY, R2Store, STORE, service, worker};

fn artifact(config: serde_json::Value) -> crate::artifact::Artifact {
    serde_json::from_value(json!({
        "module": {"name":"worker.js", "content":"export default {};"},
        "config": config,
    }))
    .unwrap()
}

fn cluster(seed: &str) -> ClusterSettings {
    ClusterSettings {
        r2_store: Some(R2Store {
            endpoint: Some("https://store.example:8443".into()),
            region: "auto".into(),
            bucket: "physical".into(),
            prefix: "shop".into(),
            credentials: Credentials {
                access_key_id: format!("{seed}-access"),
                secret_access_key: format!("{seed}-secret"),
                session_token: Some(format!("{seed}-session")),
            },
        }),
        ..ClusterSettings::default()
    }
}

#[test]
fn r2_config_has_one_private_proxy_and_a_secret_free_version() {
    let shop = artifact(json!({"compatibility_date":"2026-11-17", "r2_buckets": [
        {"binding":"PHOTOS", "bucket_name":"photos"}, {"binding":"VIDEOS", "bucket_name":"videos"},
    ]}));
    let other = artifact(json!({"compatibility_date":"2026-11-17", "r2_buckets": [
        {"binding":"MEDIA", "bucket_name":"photos"},
    ]}));
    let input = AppConfigInput {
        workers: &[
            WorkerInput {
                script: "shop",
                artifact: &shop,
            },
            WorkerInput {
                script: "other",
                artifact: &other,
            },
        ],
        assets_root: Path::new("/assets"),
        secret_vars: &BTreeSet::new(),
    };
    let encode = |seed| {
        encode_app_config_with_runtime(&input, &SocketBindings::default(), &cluster(seed)).unwrap()
    };
    let first = encode("initial");
    let second = encode("rotated");
    assert_eq!(first.version, second.version);
    assert_ne!(first.bytes, second.bytes);
    let reader =
        capnp::serialize::read_message(first.bytes.as_slice(), ReaderOptions::new()).unwrap();
    let config = reader
        .get_root::<crate::workerd_capnp::config::Reader<'_>>()
        .unwrap();
    let services = config.get_services().unwrap();
    assert_eq!(services.len(), 5);
    for (index, expected_buckets) in [(0, &["photos", "videos"][..]), (1, &["photos"][..])] {
        let service::Which::Worker(app_worker) = services.get(index).which().unwrap() else {
            panic!("expected App Worker")
        };
        let bindings = app_worker.unwrap().get_bindings().unwrap();
        assert_eq!(bindings.len() as usize, expected_buckets.len());
        for (binding, expected_bucket) in bindings.iter().zip(expected_buckets) {
            let worker::binding::Which::R2Bucket(target) = binding.which().unwrap() else {
                panic!("expected R2 capability only")
            };
            let target = target.unwrap();
            assert_eq!(target.get_name().unwrap(), PROXY);
            let crate::workerd_capnp::service_designator::props::Which::Json(props) =
                target.get_props().which().unwrap()
            else {
                panic!("expected binding props")
            };
            assert_eq!(
                props.unwrap(),
                json!({"bucket_name":expected_bucket}).to_string().as_str()
            );
        }
    }
    let proxy = services.get(2);
    assert_eq!(proxy.get_name().unwrap(), PROXY);
    let service::Which::Worker(proxy) = proxy.which().unwrap() else {
        panic!("expected R2 Worker")
    };
    let proxy = proxy.unwrap();
    assert_eq!(
        proxy.get_global_outbound().unwrap().get_name().unwrap(),
        STORE
    );
    let bindings = proxy.get_bindings().unwrap();
    for (index, name, value) in [
        (4, "ACCESS_KEY", "initial-access"),
        (5, "SECRET_KEY", "initial-secret"),
        (6, "SESSION_TOKEN", "initial-session"),
    ] {
        let binding = bindings.get(index);
        assert_eq!(binding.get_name().unwrap(), name);
        let worker::binding::Which::Text(text) = binding.which().unwrap() else {
            panic!("expected secret text binding")
        };
        assert_eq!(text.unwrap(), value);
    }
    let outbound = services.get(3);
    assert_eq!(outbound.get_name().unwrap(), STORE);
    let service::Which::External(outbound) = outbound.which().unwrap() else {
        panic!("expected private ExternalServer")
    };
    assert_eq!(
        outbound.unwrap().get_address().unwrap(),
        "store.example:8443"
    );
}

#[test]
fn r2_private_worker_and_store_cannot_be_reached_through_app_service_bindings() {
    let settings = cluster("test");
    for target in [PROXY, STORE] {
        let artifact = artifact(json!({
            "compatibility_date":"2026-11-17",
            "r2_buckets":[{"binding":"R2", "bucket_name":"test"}],
            "services":[{"binding":"PRIVATE", "service":target, "props":{"bucket_name":"unbound"}}],
        }));
        let input = AppConfigInput {
            workers: &[WorkerInput {
                script: "shop",
                artifact: &artifact,
            }],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        assert_eq!(
            encode_app_config_with_runtime(&input, &SocketBindings::default(), &settings)
                .unwrap_err(),
            "R2 infrastructure cannot be an App service binding target"
        );
    }
}
