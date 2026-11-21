//! `celld diagnose` against organismd's own store, once at startup: celld's
//! storage test (four conditional writes) on a Prefix no App can name, so
//! it walks no Node lease and probes no peer. A failure is reported, never
//! fatal: celld qualifies neither MinIO nor SeaweedFS, which may still
//! serve a home lab.

use std::process::Output;

use serde::Serialize;

/// Where in organismd's bucket the storage test writes and deletes its
/// `probe/` objects: under `_organism/`, which no App's Prefix can be.
pub const PREFIX: &str = "_organism/store-diagnose";

/// The bound on the whole run, well inside a test daemon's 30 s readiness
/// wait, so a store that hangs delays startup by at most this much.
pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The longest `error` status reports.
const MAX_ERROR_CHARS: usize = 1024;

/// `GET /status`'s `storeDiagnose`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoreDiagnosis {
    pub ok: bool,
    /// What failed: an allowlisted summary (failing check names, celld's
    /// error category, HTTP status and S3 error code), never celld's detail
    /// or the store's response body, which can name an access key id.
    pub error: Option<String>,
    /// When it finished, in Unix milliseconds.
    pub at: u64,
}

impl StoreDiagnosis {
    pub fn failed(error: impl Into<String>, at: u64) -> Self {
        Self {
            ok: false,
            error: Some(cut(&error.into())),
            at,
        }
    }

    /// Reads `celld diagnose --json`'s exit status and output, scrubbing
    /// every one of `secrets` (organismd's access key id, secret and
    /// session token) from the summary.
    pub fn from_output(output: &Output, at: u64, secrets: &[&str]) -> Self {
        if output.status.success() {
            return Self {
                ok: true,
                error: None,
                at,
            };
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let summary = failure(&stdout, &stderr, &output.status.to_string());
        Self::failed(scrub(&summary, secrets), at)
    }
}

/// An allowlisted summary of a failed run, never celld's own detail or the
/// store's response: the names of the failing `--json` checks (skipping
/// the allocator warning and log lines interleaved with them), the category
/// of celld's top-level `Error:` line (its text before the first `: `),
/// and the first HTTP status code and S3 error code the output names; else
/// the exit status.
fn failure(stdout: &str, stderr: &str, status: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Row {
        check: String,
        verdict: String,
    }
    let mut reasons: Vec<String> = (stdout.lines())
        .filter_map(|line| serde_json::from_str::<Row>(line.trim()).ok())
        .filter(|row| row.verdict == "fail")
        .map(|row| format!("{} failed", row.check.trim()))
        .collect();
    reasons.extend(
        (stdout.lines().chain(stderr.lines()))
            .find_map(|line| line.strip_prefix("Error: "))
            .map(|line| {
                line.split(": ")
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            })
            .filter(|category| !category.is_empty()),
    );
    let output = format!("{stdout}\n{stderr}");
    let codes: Vec<String> = [
        http_status(&output).map(|code| format!("HTTP {code}")),
        s3_code(&output),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut summary = match reasons.is_empty() {
        true => format!("celld diagnose failed ({status})"),
        false => reasons.join("; "),
    };
    if !codes.is_empty() {
        summary.push_str(&format!(" ({})", codes.join(", ")));
    }
    summary
}

/// The first `status code: NNN` object_store reports.
fn http_status(output: &str) -> Option<&str> {
    let (_, rest) = output.split_once("status code: ")?;
    let code = rest.get(..3)?;
    code.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then_some(code)
}

/// The first S3 `<Code>`, only when it is a plain identifier such as
/// `AccessDenied`.
fn s3_code(output: &str) -> Option<String> {
    let (_, rest) = output.split_once("<Code>")?;
    let (code, _) = rest.split_once("</Code>")?;
    let plain = !code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|byte| byte.is_ascii_alphanumeric());
    plain.then(|| code.to_string())
}

/// `summary` with every non-empty one of `secrets` replaced.
fn scrub(summary: &str, secrets: &[&str]) -> String {
    (secrets.iter())
        .filter(|secret| !secret.is_empty())
        .fold(summary.to_string(), |summary, secret| {
            summary.replace(secret, "[redacted]")
        })
}

fn cut(error: &str) -> String {
    match error.char_indices().nth(MAX_ERROR_CHARS) {
        Some((end, _)) => format!("{}…", &error[..end]),
        None => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOCATOR: &str = "<jemalloc>: option background_thread currently supports pthread only\n2026-11-21T07:37:26.570050Z  WARN celld::memory: the allocator will not run a background thread\n";

    const REFUSED: &str = "Error: bucket unavailable or inaccessible: s3://b\n\nCaused by:\n    0: validate s3://b\n    1: Error performing GET http://127.0.0.1:9000/b?list-type=2&prefix=_organism%2Fstore-diagnose%2F in 109ms - Server returned non-2xx status code: 403 Forbidden: <?xml version=\"1.0\"?><Error><Code>SignatureDoesNotMatch</Code><AWSAccessKeyId>AKIAEXAMPLE</AWSAccessKeyId><RequestId>18E9FF50B692C198</RequestId></Error>\n";

    #[test]
    fn a_failing_check_is_named_without_its_detail() {
        let stdout = format!(
            "{ALLOCATOR}{}\n{}\n",
            r#"{"check":"bucket s3://b","detail":"","verdict":"ok"}"#,
            r#"{"check":"bucket conditional write","detail":"create: _organism/store-diagnose/probe/x AKIAEXAMPLE","verdict":"fail"}"#,
        );
        assert_eq!(
            failure(&stdout, "", "exit status: 1"),
            "bucket conditional write failed"
        );
    }

    #[test]
    fn celld_s_error_is_its_category_and_codes_only() {
        let error = failure(ALLOCATOR, REFUSED, "exit status: 1");
        assert_eq!(
            error,
            "bucket unavailable or inaccessible (HTTP 403, SignatureDoesNotMatch)"
        );
        for leak in ["AKIA", "RequestId", "18E9FF", "list-type", "<"] {
            assert!(!error.contains(leak), "{leak} in {error}");
        }
    }

    #[test]
    fn organismd_s_credentials_are_scrubbed() {
        let stdout = r#"{"check":"bucket AKIAEXAMPLE","detail":"","verdict":"fail"}"#;
        let output = Output {
            status: failed_status(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        let diagnosis = StoreDiagnosis::from_output(&output, 7, &["AKIAEXAMPLE", "", "s3cret"]);
        assert_eq!(
            diagnosis,
            StoreDiagnosis {
                ok: false,
                error: Some("bucket [redacted] failed".to_string()),
                at: 7,
            }
        );
    }

    #[test]
    fn an_odd_code_is_left_out() {
        let stderr = "Error: bucket unavailable: x\nstatus code: 4x3 <Code>Access Denied<Owner>AKIA</Owner></Code>\n";
        assert_eq!(failure("", stderr, "exit status: 1"), "bucket unavailable");
    }

    #[test]
    fn a_store_that_breaks_the_conditional_write_contract_says_so() {
        // celld 0.6.3's `probe_storage`: a fail row, then its bail.
        let stdout = format!(
            "{ALLOCATOR}{}\n",
            r#"{"check":"bucket conditional write","detail":"conditional create of probe/x was accepted twice","verdict":"fail"}"#,
        );
        let stderr = "Error: bucket failed the storage conformance probe\n";
        assert_eq!(
            failure(&stdout, stderr, "exit status: 1"),
            "bucket conditional write failed; bucket failed the storage conformance probe"
        );
    }

    #[test]
    fn without_output_the_exit_status_is_the_error() {
        assert_eq!(
            failure(ALLOCATOR, "", "signal: 9 (SIGKILL)"),
            "celld diagnose failed (signal: 9 (SIGKILL))"
        );
    }

    #[test]
    fn a_long_error_is_cut() {
        let diagnosis = StoreDiagnosis::failed("x".repeat(5000), 1);
        assert_eq!(
            diagnosis.error.unwrap().chars().count(),
            MAX_ERROR_CHARS + 1
        );
    }

    fn failed_status() -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt as _;
        std::process::ExitStatus::from_raw(1 << 8)
    }
}
