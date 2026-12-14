use anyhow::{Result, anyhow, bail, ensure};
use reqwest::Url;
use serde::Deserialize;
use url::{Host, form_urlencoded};
use uuid::Uuid;

use crate::domain::stats::Provider;

use super::{
    cache,
    http::{Http, endpoint},
};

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
    credential_scope: blake3::Hash,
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

        let mut credentials =
            blake3::Hasher::new_derive_key("MusicDrawer AcoustID cache credentials v1");
        for key in [&client_key, &user_key] {
            credentials.update(&(key.len() as u64).to_le_bytes());
            credentials.update(key.as_bytes());
        }
        let mut lookup_url = base;
        lookup_url.set_path("/v2/lookup");
        Ok(Self {
            http: Http::new()?,
            lookup_url,
            client_key,
            user_key,
            credential_scope: credentials.finalize(),
        })
    }

    pub async fn lookup(&self, fingerprint: &str, duration_secs: u32) -> Result<Option<Uuid>> {
        ensure!(
            duration_secs != 0
                && !fingerprint.is_empty()
                && fingerprint.len() <= MAX_FINGERPRINT_BYTES,
            "invalid AcoustID lookup input"
        );
        let origin = self.lookup_url.origin().ascii_serialization();
        let fingerprint_hash = blake3::hash(fingerprint.as_bytes()).to_hex();
        let credentials = self.credential_scope.to_hex();
        let key = cache::key(&(
            "acoustid-fingerprint-recording-v1",
            origin.as_str(),
            credentials.as_str(),
            fingerprint_hash.as_str(),
            duration_secs,
        ));
        let result = cache::metadata(
            Provider::Acoustid,
            &key,
            async {
                Ok(self
                    .fetch_recording(fingerprint, duration_secs)
                    .await?
                    .map(|id| id.to_string()))
            },
            |id: &String| recording_id(id).is_some(),
        )
        .await?;
        Ok(result.as_deref().and_then(recording_id))
    }

    async fn fetch_recording(&self, fingerprint: &str, duration_secs: u32) -> Result<Option<Uuid>> {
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
            let Some(id) = recording_id(&candidate.id) else {
                return Ok(None);
            };
            if recording.replace(id).is_some_and(|previous| previous != id) {
                return Ok(None);
            }
        }
    }
    Ok(recording)
}

fn recording_id(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value).ok().filter(|id| !id.is_nil())
}

#[cfg(test)]
mod tests;
