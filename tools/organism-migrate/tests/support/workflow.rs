use serde_json::{Value, json};

use super::{Duration, curl, sleep, timeout};

pub const CLASS: &str = r#"
import { WorkflowEntrypoint } from 'cloudflare:workers';
import { NonRetryableError } from 'cloudflare:workflows';
export class Flow extends WorkflowEntrypoint {
  async run(event, step) {
    if (event.instanceId === 'failed') {
      return step.do('failure', () => { throw new NonRetryableError('exact failure 🌍'); });
    }
    const first = await step.do('repeat', () => {
      if (typeof targetFlow === 'function') throw new NonRetryableError('previous step reran');
      const bytes = new Uint8Array([0, 128, 255]);
      const value = {bytes, alias: bytes, payload: event.payload};
      value.self = value;
      return value;
    });
    await step.sleep('repeat', 1);
    if (event.instanceId !== 'complete') await step.sleep('long', '1 hour');
    const received = await step.waitForEvent('receive', { type: 'reply', timeout: '1 hour' });
    return step.do('repeat', () => ({first, received, payload: event.payload, created: +event.timestamp}));
  }
}
"#;

pub const SOURCE: &str = r#"
async function sourceFlow(path, env) {
  const [, , action, id] = path.split('/');
  if (action === 'create') {
    const instance = await env.FLOW.create({id, params: new Map([['key', 42n]])});
    if (id === 'complete') await instance.sendEvent({type: 'reply', payload: new Uint8Array([3, 9])});
    return Response.json(instance.id);
  }
  const instance = await env.FLOW.get(id);
  if (action === 'terminate') await instance.terminate();
  if (action === 'delete') { await instance.delete(); return Response.json('deleted'); }
  const status = await instance.status();
  return Response.json({status: status.status, error: status.error,
    output: status.output && summarize(status.output)});
}
function summarize({first, received, payload, created}) {
  return {bytes: [...first.bytes], bytesType: first.bytes.constructor.name,
    cyclic: first.self === first, alias: first.bytes === first.alias,
    map: first.payload instanceof Map && first.payload.get('key') === 42n,
    params: payload instanceof Map && payload.get('key') === 42n, created,
    event: [...received.payload], eventBytesType: received.payload.constructor.name,
    date: received.timestamp instanceof Date, eventTime: +received.timestamp, type: received.type};
}
"#;

pub const TARGET: &str = r#"
async function targetFlow(path, env) {
  const [, , action, id] = path.split('/');
  try {
    const instance = await env.FLOW.get(id);
    if (action === 'restart') {
      await instance.restart({from: {name: 'repeat', count: 2}});
      return Response.json('restarted');
    }
    const status = await instance.status();
    if (!['complete', 'errored', 'terminated'].includes(status.status)) {
      return Response.json({status: status.status});
    }
    const sub = await instance.subscribe();
    const events = [];
    for (;;) {
      const {done, value} = await sub.next();
      if (done) break;
      const {type, stepName, eventId, instanceId} = value;
      const first = type === 'step_completed' && stepName === 'repeat-1' && value.output;
      events.push({type, stepName, eventId, instanceId,
        bytes: first ? [...first.bytes] : undefined,
        cyclic: first ? first.self === first && first.bytes === first.alias : undefined});
    }
    return Response.json({id: instance.id, status: status.status, error: status.error,
      output: status.output && summarize(status.output), events});
  } catch (error) {
    return new Response(String(error), {status: 500});
  }
}
"#;

async fn source(action: &str, id: &str) -> Value {
    let response = curl(&format!("http://127.0.0.1:30560/flow/{action}/{id}")).await;
    assert!(
        response.status.success(),
        "celld Workflow {action} {id}: {response:?}"
    );
    serde_json::from_slice(&response.stdout).unwrap()
}

async fn wait(id: &str, expected: &str) -> Value {
    timeout(Duration::from_secs(12), async {
        loop {
            let state = source("status", id).await;
            if state["status"] == expected {
                break state;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("celld Workflow {id} did not reach {expected}"))
}

pub async fn create_pending() {
    assert_eq!(source("create", "pending").await, "pending");
    wait("pending", "waiting").await;
}

pub async fn create_terminal() -> Value {
    for id in ["complete", "failed", "stopped", "deleted"] {
        assert_eq!(source("create", id).await, id);
    }
    let completed = wait("complete", "complete").await;
    let failed = wait("failed", "errored").await;
    wait("stopped", "waiting").await;
    assert_eq!(source("terminate", "stopped").await["status"], "terminated");
    wait("deleted", "waiting").await;
    assert_eq!(source("delete", "deleted").await, "deleted");
    assert_eq!(completed["output"]["bytesType"], "Uint8Array");
    assert_eq!(failed["error"]["message"], "exact failure 🌍");
    json!({"completed": completed["output"], "failed": failed["error"]})
}

pub async fn check_target(root: &std::path::Path) {
    let original: Value =
        serde_json::from_slice(&std::fs::read(root.join("legacy-workflows.json")).unwrap())
            .unwrap();
    for (id, expected) in [
        ("complete", "complete"),
        ("failed", "errored"),
        ("stopped", "terminated"),
    ] {
        let response = curl(&format!("http://127.0.0.1:30564/flow/status/{id}")).await;
        assert!(
            response.status.success(),
            "workerd Workflow {id}: {response:?}: {}",
            std::fs::read_to_string(root.join("workerd.log")).unwrap()
        );
        let state: Value = serde_json::from_slice(&response.stdout).unwrap();
        assert_eq!(state["id"], id);
        assert_eq!(state["status"], expected);
        let events = state["events"].as_array().unwrap();
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event["eventId"], index + 1);
            assert_eq!(event["instanceId"], id);
        }
        let events_of = |kind| -> Vec<_> {
            events
                .iter()
                .filter(|event| event["type"] == kind)
                .collect()
        };
        match id {
            "complete" => {
                assert_eq!(state["output"], original["completed"]);
                let steps = events_of("step_completed");
                assert_eq!(
                    steps
                        .iter()
                        .map(|step| step["stepName"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    ["repeat-1", "repeat-2"]
                );
                assert_eq!(steps[0]["bytes"], json!([0, 128, 255]));
                assert_eq!(steps[0]["cyclic"], true);
                assert_eq!(events_of("sleep_completed")[0]["stepName"], "repeat-1");
                assert_eq!(events_of("wait_completed")[0]["stepName"], "receive-1");
                assert_eq!(events.last().unwrap()["type"], "workflow_completed");
            }
            "failed" => {
                assert_eq!(state["error"], original["failed"]);
                assert_eq!(events_of("step_errored")[0]["stepName"], "failure-1");
                assert_eq!(events.last().unwrap()["type"], "workflow_errored");
            }
            _ => {
                assert_eq!(
                    events_of("sleep_started").last().unwrap()["stepName"],
                    "long-1"
                );
                assert_eq!(events.last().unwrap()["type"], "workflow_terminated");
            }
        }
    }
    let missing = curl("http://127.0.0.1:30564/flow/status/deleted").await;
    assert!(!missing.status.success());
    let restart = curl("http://127.0.0.1:30564/flow/restart/complete").await;
    assert!(restart.status.success(), "selected restart: {restart:?}");
    timeout(Duration::from_secs(10), async {
        loop {
            let response = curl("http://127.0.0.1:30564/flow/status/complete").await;
            assert!(
                response.status.success(),
                "restarted Workflow: {response:?}"
            );
            let state: Value = serde_json::from_slice(&response.stdout).unwrap();
            assert_ne!(state["status"], "errored", "{state}");
            if state["status"] == "complete" {
                assert_eq!(state["output"], original["completed"]);
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("selected restart did not finish with cached steps and event");
}
