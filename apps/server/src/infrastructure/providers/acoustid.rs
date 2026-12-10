use std::{sync::Arc, time::Duration};

use anyhow::{Result, anyhow, bail, ensure};
use reqwest::{Client, Url, header, redirect};
use serde::Deserialize;
use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until, timeout},
};
use url::{Host, form_urlencoded};
use uuid::Uuid;

use super::http::endpoint;

pub const DEFAULT_ACOUSTID: &str = "https://api.acoustid.org";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
// AcoustID permits at most three requests per second.
const REQUEST_INTERVAL: Duration = Duration::from_millis(350);
const MAX_KEY_BYTES: usize = 512;
const MAX_FINGERPRINT_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MIN_SCORE: f64 = 0.90;
const SCORE_MARGIN: f64 = 0.05;

#[derive(Clone)]
pub struct AcoustId {
    client: Client,
    lookup_url: Url,
    key: String,
    next_request: Arc<Mutex<Instant>>,
}

impl AcoustId {
    pub fn new(base: &str, key: String) -> Result<Self> {
        ensure!(
            !key.trim().is_empty() && key.len() <= MAX_KEY_BYTES,
            "invalid AcoustID client key"
        );
        let base = endpoint(base).map_err(|_| anyhow!("invalid AcoustID origin"))?;
        // Allow plaintext only for literal loopback fixture servers.
        let loopback = match base.host() {
            Some(Host::Ipv4(addr)) => addr.is_loopback(),
            Some(Host::Ipv6(addr)) => addr.is_loopback(),
            _ => false,
        };
        ensure!(
            base.scheme() == "https" || loopback,
            "AcoustID requires HTTPS"
        );

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .user_agent(concat!("MusicDrawer/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(4))
            .timeout(REQUEST_TIMEOUT)
            .redirect(redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| anyhow!("creating AcoustID HTTP client"))?;
        let mut lookup_url = base;
        lookup_url.set_path("/v2/lookup");
        Ok(Self {
            client,
            lookup_url,
            key,
            next_request: Arc::new(Mutex::new(Instant::now())),
        })
    }

    pub async fn lookup(&self, fingerprint: &str, duration_secs: u32) -> Result<Option<Uuid>> {
        ensure!(
            duration_secs != 0
                && !fingerprint.is_empty()
                && fingerprint.len() <= MAX_FINGERPRINT_BYTES,
            "invalid AcoustID lookup input"
        );
        timeout(REQUEST_TIMEOUT, self.fetch(fingerprint, duration_secs))
            .await
            .map_err(|_| anyhow!("AcoustID lookup timed out"))?
    }

    async fn fetch(&self, fingerprint: &str, duration_secs: u32) -> Result<Option<Uuid>> {
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("client", &self.key)
            .append_pair("format", "json")
            .append_pair("meta", "recordings")
            .append_pair("duration", &duration_secs.to_string())
            .append_pair("fingerprint", fingerprint)
            .finish();
        {
            let mut next = self.next_request.lock().await;
            sleep_until(*next).await;
            *next = Instant::now() + REQUEST_INTERVAL;
        }
        let mut response = self
            .client
            .post(self.lookup_url.clone())
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|_| anyhow!("requesting AcoustID failed"))?;
        let status = response.status();
        ensure!(status.is_success(), "AcoustID returned HTTP {status}");
        ensure!(
            response
                .content_length()
                .is_none_or(|length| length <= MAX_RESPONSE_BYTES as u64),
            "AcoustID response exceeds size limit"
        );
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("reading AcoustID response failed"))?
        {
            ensure!(
                chunk.len() <= MAX_RESPONSE_BYTES - body.len(),
                "AcoustID response exceeds size limit"
            );
            body.extend_from_slice(&chunk);
        }
        let response =
            serde_json::from_slice(&body).map_err(|_| anyhow!("invalid AcoustID response"))?;
        match response {
            LookupResponse::Ok { results } => unique_recording(&results),
            LookupResponse::Error => bail!("AcoustID rejected lookup"),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum LookupResponse {
    Ok { results: Vec<Match> },
    Error,
}

#[derive(Deserialize)]
struct Match {
    score: f64,
    #[serde(default)]
    recordings: Vec<Recording>,
}

#[derive(Deserialize)]
struct Recording {
    id: String,
}

fn unique_recording(results: &[Match]) -> Result<Option<Uuid>> {
    let mut best: f64 = 0.0;
    for result in results {
        ensure!(
            (0.0..=1.0).contains(&result.score),
            "invalid AcoustID score"
        );
        best = best.max(result.score);
    }
    if best < MIN_SCORE {
        return Ok(None);
    }

    let mut recording = None;
    for result in results
        .iter()
        .filter(|result| result.score >= MIN_SCORE.min(best - SCORE_MARGIN))
    {
        if result.recordings.is_empty() {
            return Ok(None);
        }
        for candidate in &result.recordings {
            let Some(id) = Uuid::parse_str(&candidate.id)
                .ok()
                .filter(|id| !id.is_nil())
            else {
                return Ok(None);
            };
            if recording.replace(id).is_some_and(|previous| previous != id) {
                return Ok(None);
            }
        }
    }
    Ok(recording)
}

#[cfg(test)]
mod tests;
