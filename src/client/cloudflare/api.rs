//! The parts of Cloudflare's API that an export uses, for one account.

use std::fmt;
use std::time::Duration;

use anyhow::Context as _;
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::client::connection::client_builder;

const BASE: &str = "https://api.cloudflare.com/client/v4";

/// How long a request has to be answered.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// It has no `Debug`, as it holds the token.
pub struct Api {
    base: String,
    token: String,
    client: reqwest::Client,
}

/// Why a request has no result.
#[derive(Debug)]
pub enum Error {
    /// No connection was opened, so nothing happened.
    NotSent(String),
    /// It may or may not have been done.
    Unanswered(String),
    /// Cloudflare refused it.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (Self::NotSent(reason) | Self::Unanswered(reason) | Self::Refused(reason)) = self;
        f.write_str(reason)
    }
}

impl std::error::Error for Error {}

#[derive(Deserialize)]
pub struct Answer {
    // Cloudflare's lists have `"errors": null`.
    #[serde(default, deserialize_with = "or_default")]
    success: bool,
    #[serde(default, deserialize_with = "or_default")]
    errors: Vec<Message>,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub result_info: Value,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default, deserialize_with = "or_default")]
    code: i64,
    #[serde(default, deserialize_with = "or_default")]
    message: String,
}

/// `null` as if it weren't there.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    from: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(from)?.unwrap_or_default())
}

impl Api {
    pub fn new(account: &str, token: String) -> anyhow::Result<Self> {
        // A debug build alone can be pointed at a fake.
        let test = cfg!(debug_assertions)
            .then(|| std::env::var("ORGANISM_TEST_CLOUDFLARE_API").ok())
            .flatten();
        let base = test.as_deref().unwrap_or(BASE);
        let client = client_builder()
            .connect_timeout(TIMEOUT)
            .build()
            .context("set up the HTTP client")?;
        Ok(Self {
            base: format!("{base}/accounts/{account}"),
            token,
            client,
        })
    }

    /// The URL of `path`, which follows the account's.
    pub fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base)
    }

    pub async fn get(&self, path: &str) -> Result<Value, Error> {
        let answer = self.send(Method::GET, path, None, TIMEOUT).await?;
        Ok(answer.result)
    }

    /// Sends one request, once.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Answer, Error> {
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|_| {
                Error::NotSent("CLOUDFLARE_API_TOKEN can't go into an HTTP header".into())
            })?;
        authorization.set_sensitive(true);
        let mut request = (self.client.request(method.clone(), self.url(path)))
            .header(header::AUTHORIZATION, authorization)
            .timeout(timeout);
        if let Some(body) = body {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        let what = format!("{method} {path}");
        let failed = |error: reqwest::Error| {
            let not_sent = error.is_connect() || error.is_builder();
            let reason = format!("{what}: {:#}", anyhow::Error::new(error.without_url()));
            if not_sent {
                Error::NotSent(reason)
            } else {
                Error::Unanswered(reason)
            }
        };
        let response = request.send().await.map_err(failed)?;
        let status = response.status();
        let body = response.bytes().await.map_err(failed)?;
        let answer: Option<Answer> = serde_json::from_slice(&body).ok();
        match answer {
            Some(answer) if status.is_success() && answer.success => Ok(answer),
            answer => Err(self.refusal(&what, status, answer)),
        }
    }

    fn refusal(&self, what: &str, status: StatusCode, answer: Option<Answer>) -> Error {
        let errors = answer.map(|answer| answer.errors).unwrap_or_default();
        let errors: Vec<String> = (errors.iter())
            .map(|error| format!("{} ({})", error.message, error.code))
            .collect();
        // Should Cloudflare repeat the token, it isn't shown.
        let said = errors.join(", ").replace(&self.token, "…");
        let reason = format!("the Cloudflare API answered {what} with {status}: {said}");
        if status.is_client_error() {
            Error::Refused(reason)
        } else {
            Error::Unanswered(reason)
        }
    }
}
