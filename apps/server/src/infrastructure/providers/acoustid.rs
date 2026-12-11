use anyhow::{Result, anyhow, bail, ensure};
use reqwest::Url;
use serde::Deserialize;
use url::{Host, form_urlencoded};
use uuid::Uuid;

use super::http::{Http, endpoint};

pub const DEFAULT_ACOUSTID: &str = "https://api.acoustid.org";

const MAX_KEY_BYTES: usize = 512;
const MAX_FINGERPRINT_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MIN_SCORE: f64 = 0.90;
const SCORE_MARGIN: f64 = 0.05;

#[derive(Clone)]
pub struct AcoustId {
    http: Http,
    lookup_url: Url,
    client_key: String,
    user_key: String,
}

impl AcoustId {
    pub(super) fn use_http(&mut self, http: Http) {
        self.http = http;
    }

    pub fn new(base: &str, client_key: String, user_key: String) -> Result<Self> {
        ensure!(
            [&client_key, &user_key]
                .into_iter()
                .all(|key| !key.trim().is_empty() && key.len() <= MAX_KEY_BYTES),
            "invalid AcoustID credentials"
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

        let mut lookup_url = base;
        lookup_url.set_path("/v2/lookup");
        Ok(Self {
            http: Http::new()?,
            lookup_url,
            client_key,
            user_key,
        })
    }

    pub async fn lookup(&self, fingerprint: &str, duration_secs: u32) -> Result<Option<Uuid>> {
        ensure!(
            duration_secs != 0
                && !fingerprint.is_empty()
                && fingerprint.len() <= MAX_FINGERPRINT_BYTES,
            "invalid AcoustID lookup input"
        );
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("client", &self.client_key)
            .append_pair("user", &self.user_key)
            .append_pair("format", "json")
            .append_pair("meta", "recordings")
            .append_pair("duration", &duration_secs.to_string())
            .append_pair("fingerprint", fingerprint)
            .finish();
        let body = self
            .http
            .post_acoustid(self.lookup_url.clone(), MAX_RESPONSE_BYTES, &body)
            .await?;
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
