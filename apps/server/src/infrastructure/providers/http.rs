use std::sync::{Arc, Once};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, ClientBuilder, Response, StatusCode, Url, header, redirect};
use tokio::sync::{Mutex, OnceCell};
use tokio::time::{Instant, sleep_until, timeout};
use url::Host;

use crate::domain::refinement::CatalogAccessError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MUSICBRAINZ_INTERVAL: Duration = Duration::from_secs(1);
const DISCOGS_INTERVAL: Duration = Duration::from_secs(1);
const QQ_MUSIC_INTERVAL: Duration = Duration::from_secs(1);
const NETEASE_INTERVAL: Duration = Duration::from_secs(1);
const KUGOU_INTERVAL: Duration = Duration::from_secs(1);
const MIGU_INTERVAL: Duration = Duration::from_secs(1);
const KUWO_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(3);
const MAX_REDIRECTS: usize = 4;
static INSTALL_TLS: Once = Once::new();
static LOOPBACK_CLIENT: OnceCell<Client> = OnceCell::const_new();

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Service<'a> {
    MusicBrainz,
    CoverArt,
    Lrclib,
    Discogs(&'a header::HeaderValue),
    QqMusic,
    Netease,
    Kugou,
    Migu,
    Kuwo,
}

impl Service<'_> {
    fn uses_fixed_endpoint(self) -> bool {
        matches!(
            self,
            Self::Discogs(_)
                | Self::QqMusic
                | Self::Netease
                | Self::Kugou
                | Self::Migu
                | Self::Kuwo
        )
    }
}

#[derive(Clone)]
pub(super) struct Http {
    client: Client,
    musicbrainz_next_request: Arc<Mutex<Instant>>,
    discogs_next_request: Arc<Mutex<Instant>>,
    qqmusic_next_request: Arc<Mutex<Instant>>,
    netease_next_request: Arc<Mutex<Instant>>,
    kugou_next_request: Arc<Mutex<Instant>>,
    migu_next_request: Arc<Mutex<Instant>>,
    kuwo_next_request: Arc<Mutex<Instant>>,
}

impl Http {
    pub fn new() -> Result<Self> {
        INSTALL_TLS.call_once(|| {
            // Ring is the application's selected Rustls provider.
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        });
        let client = client_builder()
            .build()
            .context("creating provider HTTP client")?;
        Ok(Self {
            client,
            musicbrainz_next_request: Arc::new(Mutex::new(Instant::now())),
            discogs_next_request: Arc::new(Mutex::new(Instant::now())),
            qqmusic_next_request: Arc::new(Mutex::new(Instant::now())),
            netease_next_request: Arc::new(Mutex::new(Instant::now())),
            kugou_next_request: Arc::new(Mutex::new(Instant::now())),
            migu_next_request: Arc::new(Mutex::new(Instant::now())),
            kuwo_next_request: Arc::new(Mutex::new(Instant::now())),
        })
    }

    pub async fn get(
        &self,
        url: Url,
        limit: usize,
        service: Service<'_>,
    ) -> Result<Option<Vec<u8>>> {
        timeout(REQUEST_TIMEOUT, self.fetch(url, limit, service))
            .await
            .context("provider request timed out")?
    }

    async fn fetch(
        &self,
        mut url: Url,
        limit: usize,
        service: Service<'_>,
    ) -> Result<Option<Vec<u8>>> {
        let origin = url.origin();
        let public_cover_art = service == Service::CoverArt
            && url.as_str().starts_with("https://coverartarchive.org/");
        let mut retry_available = service == Service::MusicBrainz;
        for hop in 0..=MAX_REDIRECTS {
            let (mut response, retry) = self.send(url.clone(), service).await?;
            if retry_available && retry {
                retry_available = false;
                drop(response);
                (response, _) = self.send(url.clone(), service).await?;
            }
            match response.status() {
                StatusCode::NOT_FOUND => return Ok(None),
                StatusCode::TOO_MANY_REQUESTS => {
                    return Err(CatalogAccessError::RateLimited)
                        .context("provider returned HTTP 429 Too Many Requests");
                }
                StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT => {
                    ensure!(
                        !service.uses_fixed_endpoint(),
                        "provider redirected its request"
                    );
                    ensure!(hop < MAX_REDIRECTS, "provider redirect limit exceeded");
                    let location = response
                        .headers()
                        .get(header::LOCATION)
                        .context("provider redirect lacks Location")?
                        .to_str()
                        .context("invalid provider redirect Location")?;
                    let mut next = url
                        .join(location)
                        .context("invalid provider redirect URL")?;
                    ensure!(
                        next.username().is_empty() && next.password().is_none(),
                        "provider redirect contains credentials"
                    );
                    if next.origin() != origin {
                        ensure!(
                            public_cover_art && archive_host(&next),
                            "provider redirected outside its permitted origins"
                        );
                        // The archive may return legacy HTTP links for public images.
                        next.set_scheme("https")
                            .map_err(|()| anyhow::anyhow!("invalid archive redirect"))?;
                    }
                    url = next;
                }
                status if status.is_success() => return read_body(response, limit).await.map(Some),
                status => bail!("provider returned HTTP {status}"),
            }
        }
        unreachable!("the loop returns an error on the last redirect")
    }

    async fn send(&self, url: Url, service: Service<'_>) -> Result<(Response, bool)> {
        let loopback = match url.host() {
            Some(Host::Ipv4(address)) => address.is_loopback(),
            Some(Host::Ipv6(address)) => address.is_loopback(),
            _ => false,
        };
        let client = if service.uses_fixed_endpoint() && url.scheme() == "http" && loopback {
            // Keep loopback fixtures local even if the process inherits an HTTP proxy.
            LOOPBACK_CLIENT
                .get_or_try_init(|| async { client_builder().no_proxy().build() })
                .await
                .context("creating loopback provider HTTP client")?
        } else {
            &self.client
        };
        let mut request = client.get(url);
        let rate = match service {
            Service::MusicBrainz => Some((
                &self.musicbrainz_next_request,
                MUSICBRAINZ_INTERVAL,
                "MusicBrainz",
            )),
            Service::Discogs(authorization) => {
                request = request.header(header::AUTHORIZATION, authorization.clone());
                Some((&self.discogs_next_request, DISCOGS_INTERVAL, "Discogs"))
            }
            Service::QqMusic => Some((&self.qqmusic_next_request, QQ_MUSIC_INTERVAL, "QQ Music")),
            Service::Netease => Some((&self.netease_next_request, NETEASE_INTERVAL, "NetEase")),
            Service::Kugou => Some((&self.kugou_next_request, KUGOU_INTERVAL, "Kugou")),
            Service::Migu => Some((&self.migu_next_request, MIGU_INTERVAL, "Migu")),
            Service::Kuwo => Some((&self.kuwo_next_request, KUWO_INTERVAL, "Kuwo")),
            _ => None,
        };
        if let Some((next_request, interval, provider)) = rate {
            let mut next = next_request.lock().await;
            ensure!(
                *next < Instant::now() + REQUEST_TIMEOUT,
                anyhow::Error::new(CatalogAccessError::RateLimited).context(format!(
                    "{provider} Retry-After exceeds the request timeout"
                ))
            );
            sleep_until(*next).await;
            *next = Instant::now() + interval;
            // Keep the lock until headers arrive so concurrent requests stay ordered.
            let result = request.send().await;
            let now = Instant::now();
            *next = now + interval;
            let delay = result
                .as_ref()
                .ok()
                .and_then(|response| retry_delay(response, interval));
            if let Some(delay) = delay {
                *next = (*next).max(
                    now.checked_add(delay)
                        .unwrap_or_else(|| now + Duration::from_secs(86_400)),
                );
            }
            let response = result
                .map_err(|error| error.without_url())
                .context("requesting provider")?;
            Ok((
                response,
                delay.is_some_and(|delay| delay <= MAX_RETRY_DELAY),
            ))
        } else {
            let response = request
                .send()
                .await
                .map_err(|error| error.without_url())
                .context("requesting provider")?;
            Ok((response, false))
        }
    }
}

fn client_builder() -> ClientBuilder {
    Client::builder()
        .user_agent(concat!(
            "MusicDrawer/",
            env!("CARGO_PKG_VERSION"),
            " ( https://github.com/MxOrbit/musicdrawer )"
        ))
        .connect_timeout(Duration::from_secs(4))
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
}

fn retry_delay(response: &Response, interval: Duration) -> Option<Duration> {
    if !matches!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return None;
    }
    let Some(header) = response.headers().get(header::RETRY_AFTER) else {
        return Some(interval);
    };
    let value = header.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(when.duration_since(SystemTime::now()).unwrap_or_default())
}

pub(super) fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected an HTTP(S) service origin"
    );
    Ok(url)
}

fn archive_host(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.port().is_none()
        && url
            .host_str()
            .is_some_and(|host| host == "archive.org" || host.ends_with(".archive.org"))
}

async fn read_body(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        response
            .content_length()
            .is_none_or(|length| length <= limit as u64),
        "provider response exceeds {limit} bytes"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.without_url())?
    {
        ensure!(
            chunk.len() <= limit - body.len(),
            "provider response exceeds {limit} bytes"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
