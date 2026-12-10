use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, StatusCode, Url, header, redirect};
use tokio::sync::{Notify, OnceCell};
use tokio::time::{Instant, sleep_until, timeout};
use url::Host;

use crate::{
    application::telemetry::{
        self, Deadline, HttpAdmission, RateWait, RequestOutcome, RequestTimer,
    },
    domain::{refinement::CatalogAccessError, stats::Provider},
    infrastructure::storage::Store,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_SHORT_RETRY: Duration = Duration::from_secs(3);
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
    AcoustId,
}

impl Service<'_> {
    fn provider(self) -> Provider {
        match self {
            Self::MusicBrainz => Provider::Musicbrainz,
            Self::CoverArt => Provider::CoverArt,
            Self::Lrclib => Provider::Lrclib,
            Self::Discogs(_) => Provider::Discogs,
            Self::QqMusic => Provider::Qqmusic,
            Self::Netease => Provider::Netease,
            Self::Kugou => Provider::Kugou,
            Self::Migu => Provider::Migu,
            Self::Kuwo => Provider::Kuwo,
            Self::AcoustId => Provider::Acoustid,
        }
    }

    fn interval(self) -> Duration {
        match self {
            Self::CoverArt | Self::Lrclib => Duration::ZERO,
            Self::AcoustId => Duration::from_millis(350),
            _ => Duration::from_secs(1),
        }
    }

    fn uses_fixed_endpoint(self) -> bool {
        !matches!(self, Self::MusicBrainz | Self::CoverArt | Self::Lrclib)
    }
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Notify,
}

struct GateState {
    next_request: Instant,
    cooldown: Option<Deadline>,
}

impl Default for GateState {
    fn default() -> Self {
        Self {
            next_request: Instant::now(),
            cooldown: None,
        }
    }
}

impl Gate {
    async fn admit(
        &self,
        interval: Duration,
        allow_short_cooldown: bool,
        waiting: &mut RateWait,
        admission: &mut HttpAdmission,
    ) -> Result<()> {
        loop {
            let changed = self.changed.notified();
            let next = {
                let mut state = self.state.lock().unwrap();
                let now = Instant::now();
                if state.cooldown.is_some_and(|deadline| deadline.is_live(now)) {
                    None
                } else if state.next_request <= now {
                    // Pace admission from the request's start. The response can
                    // overlap independent requests admitted at later slots.
                    state.next_request = now + interval;
                    return Ok(());
                } else {
                    Some(state.next_request)
                }
            };
            let Some(next) = next else {
                admission
                    .wait(self.wait_for_cooldown(allow_short_cooldown, waiting))
                    .await?;
                waiting.hide();
                continue;
            };
            ensure!(
                next <= Instant::now() + REQUEST_TIMEOUT,
                anyhow::Error::new(CatalogAccessError::RateLimited)
                    .context("provider Retry-After exceeds the request timeout")
            );
            tokio::select! {
                _ = sleep_until(next) => {}
                _ = changed => {}
            }
        }
    }

    async fn wait_for_cooldown(
        &self,
        allow_short_cooldown: bool,
        waiting: &mut RateWait,
    ) -> Result<()> {
        loop {
            let changed = self.changed.notified();
            let now = Instant::now();
            let Some(deadline) = self
                .state
                .lock()
                .unwrap()
                .cooldown
                .filter(|deadline| deadline.is_live(now))
            else {
                return Ok(());
            };
            if !telemetry::tracked()
                && !(allow_short_cooldown
                    && deadline
                        .instant
                        .is_some_and(|time| time - now <= MAX_SHORT_RETRY))
            {
                return Err(CatalogAccessError::RateLimited)
                    .context("provider is waiting for Retry-After");
            }
            waiting.show(deadline);
            tokio::select! {
                _ = async {
                    match deadline.instant {
                        Some(time) => sleep_until(time).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = changed => {}
            }
        }
    }

    fn extend_cooldown(&self, cooldown: Deadline) -> i64 {
        let mut state = self.state.lock().unwrap();
        let previous = state.cooldown;
        let mut merged = cooldown;
        if let Some(previous) = previous {
            if !cooldown.ends_after(previous) {
                merged = previous;
            }
            merged.unix_ms = previous.unix_ms.max(cooldown.unix_ms);
        }
        if previous.is_none_or(|old| old.instant != merged.instant || old.unix_ms != merged.unix_ms)
        {
            state.cooldown = Some(merged);
            self.changed.notify_waiters();
        }
        merged.unix_ms
    }

    fn postpone_admission(&self, next: Instant) {
        let mut state = self.state.lock().unwrap();
        if next > state.next_request {
            state.next_request = next;
            self.changed.notify_waiters();
        }
    }
}

impl Deadline {
    fn from_retry(now: Instant, received: SystemTime, delay: Duration) -> Self {
        let utc = received
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_add(delay);
        // Round up so reconstructing the deadline cannot resume before the
        // original wall-clock deadline at sub-millisecond precision.
        let round_up = i64::from(!utc.subsec_nanos().is_multiple_of(1_000_000));
        Self {
            instant: now.checked_add(delay),
            unix_ms: telemetry::millis(utc).saturating_add(round_up),
        }
    }

    fn from_utc(unix_ms: i64) -> Self {
        let remaining = unix_ms.saturating_sub(telemetry::now_ms()).max(0) as u64;
        Self {
            instant: Instant::now().checked_add(Duration::from_millis(remaining)),
            unix_ms,
        }
    }

    fn is_live(self, now: Instant) -> bool {
        self.instant.is_none_or(|time| time > now)
    }

    fn ends_after(self, previous: Self) -> bool {
        match (self.instant, previous.instant) {
            (Some(new), Some(old)) => new > old,
            (None, Some(_)) => true,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub(super) struct Http {
    client: Client,
    gates: Arc<[Gate; Provider::COUNT]>,
    cooldowns: Option<Arc<PersistedCooldowns>>,
}

struct PersistedCooldowns {
    store: Store,
    hydrated: OnceCell<()>,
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
            gates: Arc::default(),
            cooldowns: None,
        })
    }

    pub(super) fn use_cooldown_store(&mut self, store: Store) {
        self.cooldowns = Some(Arc::new(PersistedCooldowns {
            store,
            hydrated: OnceCell::new(),
        }));
    }

    async fn hydrate_cooldowns(&self) -> Result<()> {
        if let Some(cooldowns) = &self.cooldowns {
            cooldowns
                .hydrated
                .get_or_try_init(|| async {
                    let deadlines = cooldowns
                        .store
                        .active_provider_cooldowns(telemetry::now_ms())
                        .await?;
                    for (provider, resume_at) in deadlines {
                        self.gates[provider as usize]
                            .extend_cooldown(Deadline::from_utc(resume_at));
                    }
                    anyhow::Ok(())
                })
                .await
                .context("loading provider cooldowns")?;
        }
        Ok(())
    }

    fn record_cooldown(
        &self,
        provider: Provider,
        deadline: Deadline,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let resume_at = self.gates[provider as usize].extend_cooldown(deadline);
        let store = self.cooldowns.as_ref()?.store.clone();
        let gates = self.gates.clone();
        // Finish saving a received 429 even if its caller cancels while
        // the write is waiting for a pooled connection.
        Some(tokio::spawn(async move {
            match store.extend_provider_cooldown(provider, resume_at).await {
                Ok(saved) if saved > resume_at => {
                    gates[provider as usize].extend_cooldown(Deadline::from_utc(saved));
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::error!(?provider, %error, "could not persist provider cooldown")
                }
            }
        }))
    }

    pub async fn get(
        &self,
        url: Url,
        limit: usize,
        service: Service<'_>,
    ) -> Result<Option<Vec<u8>>> {
        self.request(url, limit, service, None).await
    }

    pub(super) async fn post_acoustid(
        &self,
        url: Url,
        limit: usize,
        form: &str,
    ) -> Result<Vec<u8>> {
        self.request(url, limit, Service::AcoustId, Some(form))
            .await?
            .context("AcoustID lookup endpoint not found")
    }

    async fn request(
        &self,
        url: Url,
        limit: usize,
        service: Service<'_>,
        form: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        self.hydrate_cooldowns().await?;
        let mut admission = HttpAdmission::start().await;
        let fetch = self.fetch(url, limit, service, form, &mut admission);
        if telemetry::tracked() {
            // Reqwest bounds each wire attempt, including the response body.
            // The shared limiter may suspend a track for much longer.
            fetch.await
        } else {
            timeout(REQUEST_TIMEOUT, fetch)
                .await
                .context("provider request timed out")?
        }
    }

    async fn fetch(
        &self,
        mut url: Url,
        limit: usize,
        service: Service<'_>,
        form: Option<&str>,
        admission: &mut HttpAdmission,
    ) -> Result<Option<Vec<u8>>> {
        let origin = url.origin();
        let public_cover_art = service == Service::CoverArt
            && url.as_str().starts_with("https://coverartarchive.org/");
        let mut retry_available = service == Service::MusicBrainz;
        let mut allow_short_cooldown = false;
        let mut hops = 0;
        loop {
            let client = self.client(&url, service).await?;
            let mut request = match form {
                Some(body) => client
                    .post(url.clone())
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body.to_owned()),
                None => client.get(url.clone()),
            };
            if let Service::Discogs(authorization) = service {
                request = request.header(header::AUTHORIZATION, authorization.clone());
            }
            let attempt = self
                .send(request, service, allow_short_cooldown, admission)
                .await?;
            allow_short_cooldown = false;
            let status = attempt.response.status();
            if status == StatusCode::TOO_MANY_REQUESTS
                && attempt.retry.is_some()
                && telemetry::tracked()
            {
                // Repeat the exact operation, preserving the caller's selected
                // catalog and the field precedence at the suspended await.
                attempt.complete(RequestOutcome::RateLimited).await;
                continue;
            }
            if retry_available && attempt.short_retry() {
                retry_available = false;
                allow_short_cooldown = true;
                let outcome = if attempt.retry.is_some() && status == StatusCode::TOO_MANY_REQUESTS
                {
                    RequestOutcome::RateLimited
                } else {
                    RequestOutcome::HttpFailure(status.as_u16())
                };
                attempt.complete(outcome).await;
                continue;
            }
            match status {
                StatusCode::NOT_FOUND if form.is_none() => {
                    attempt.complete(RequestOutcome::Success).await;
                    return Ok(None);
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    let outcome = if attempt.retry.is_some() {
                        RequestOutcome::RateLimited
                    } else {
                        RequestOutcome::HttpFailure(status.as_u16())
                    };
                    attempt.complete(outcome).await;
                    return Err(CatalogAccessError::RateLimited)
                        .context("provider returned HTTP 429 Too Many Requests");
                }
                StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT => {
                    let next = redirect_target(
                        &attempt.response,
                        &url,
                        &origin,
                        public_cover_art,
                        service,
                        hops,
                    );
                    attempt
                        .complete(if next.is_ok() {
                            RequestOutcome::Success
                        } else {
                            RequestOutcome::Failed("redirect")
                        })
                        .await;
                    url = next?;
                    hops += 1;
                }
                status if status.is_success() => {
                    return attempt.body(limit).await.map(Some);
                }
                status => {
                    attempt
                        .complete(RequestOutcome::HttpFailure(status.as_u16()))
                        .await;
                    bail!("provider returned HTTP {status}");
                }
            }
        }
    }

    async fn client(&self, url: &Url, service: Service<'_>) -> Result<&Client> {
        let loopback = match url.host() {
            Some(Host::Ipv4(address)) => address.is_loopback(),
            Some(Host::Ipv6(address)) => address.is_loopback(),
            _ => false,
        };
        if service.uses_fixed_endpoint() && url.scheme() == "http" && loopback {
            // Keep loopback fixtures local even if the process inherits an HTTP proxy.
            return LOOPBACK_CLIENT
                .get_or_try_init(|| async { client_builder().no_proxy().build() })
                .await
                .context("creating loopback provider HTTP client");
        }
        Ok(&self.client)
    }

    async fn send(
        &self,
        request: RequestBuilder,
        service: Service<'_>,
        allow_short_cooldown: bool,
        admission: &mut HttpAdmission,
    ) -> Result<Attempt> {
        let provider = service.provider();
        let interval = service.interval();
        let gate = &self.gates[provider as usize];
        let mut waiting = RateWait::start(provider);
        gate.admit(interval, allow_short_cooldown, &mut waiting, admission)
            .await?;
        let wait_record = waiting.finish();
        let timer = RequestTimer::start(provider);
        let result = request.send().await;
        let now = Instant::now();
        let received = SystemTime::now();
        let mut retry = None;
        let mut cooldown_write = None;
        let mut ordinary_short_retry = false;
        if let Ok(response) = &result {
            match response.status() {
                StatusCode::TOO_MANY_REQUESTS => {
                    retry = retry_delay(response, received);
                    ordinary_short_retry = service == Service::MusicBrainz
                        && !response.headers().contains_key(header::RETRY_AFTER);
                    if let Some(delay) = retry {
                        cooldown_write = self
                            .record_cooldown(provider, Deadline::from_retry(now, received, delay));
                    }
                }
                StatusCode::SERVICE_UNAVAILABLE
                    if !interval.is_zero() && service != Service::AcoustId =>
                {
                    // Preserve ordinary error handling and the legacy short
                    // retry. Only a 429 can park a scoped lookup indefinitely.
                    let delay = if response.headers().contains_key(header::RETRY_AFTER) {
                        retry_delay(response, received)
                    } else {
                        Some(interval)
                    };
                    if let Some(delay) = delay {
                        ordinary_short_retry =
                            service == Service::MusicBrainz && delay <= MAX_SHORT_RETRY;
                        let next = now
                            .checked_add(delay)
                            .unwrap_or_else(|| now + Duration::from_secs(86_400));
                        gate.postpone_admission(next);
                    }
                }
                _ => {}
            }
        }
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                complete(timer, wait_record, transport_outcome(&error, "transport")).await;
                return Err(error.without_url()).context("requesting provider");
            }
        };
        Ok(Attempt {
            response,
            timer,
            wait_record,
            cooldown_write,
            retry,
            ordinary_short_retry,
        })
    }
}

struct Attempt {
    response: Response,
    timer: RequestTimer,
    wait_record: Option<tokio::task::JoinHandle<()>>,
    cooldown_write: Option<tokio::task::JoinHandle<()>>,
    retry: Option<Duration>,
    ordinary_short_retry: bool,
}

impl Attempt {
    fn short_retry(&self) -> bool {
        self.ordinary_short_retry || self.retry.is_some_and(|delay| delay <= MAX_SHORT_RETRY)
    }

    async fn complete(self, outcome: RequestOutcome) {
        drop(self.response);
        complete(self.timer, self.wait_record, outcome).await;
        if let Some(write) = self.cooldown_write
            && let Err(error) = write.await
        {
            tracing::error!(%error, "provider cooldown write stopped");
        }
    }

    async fn body(mut self, limit: usize) -> Result<Vec<u8>> {
        let result = read_body(&mut self.response, limit).await;
        let outcome = match &result {
            Ok(_) => RequestOutcome::Success,
            Err((_, outcome)) => *outcome,
        };
        self.complete(outcome).await;
        result.map_err(|(error, _)| error)
    }
}

async fn complete(
    timer: RequestTimer,
    wait_record: Option<tokio::task::JoinHandle<()>>,
    outcome: RequestOutcome,
) {
    timer.finish(outcome).await;
    if let Some(record) = wait_record {
        let _ = record.await;
    }
}

fn transport_outcome(error: &reqwest::Error, reason: &'static str) -> RequestOutcome {
    RequestOutcome::Failed(if error.is_timeout() {
        "timeout"
    } else {
        reason
    })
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

fn retry_delay(response: &Response, received: SystemTime) -> Option<Duration> {
    let header = response.headers().get(header::RETRY_AFTER)?;
    let value = header.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(
            value.parse::<u64>().unwrap_or(u64::MAX),
        ));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(when.duration_since(received).unwrap_or_default())
}

fn redirect_target(
    response: &Response,
    url: &Url,
    origin: &url::Origin,
    public_cover_art: bool,
    service: Service<'_>,
    hop: usize,
) -> Result<Url> {
    ensure!(
        !service.uses_fixed_endpoint(),
        "provider redirected its request with HTTP {}",
        response.status()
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
    if &next.origin() != origin {
        ensure!(
            public_cover_art && archive_host(&next),
            "provider redirected outside its permitted origins"
        );
        // The archive may return legacy HTTP links for public images.
        next.set_scheme("https")
            .map_err(|()| anyhow::anyhow!("invalid archive redirect"))?;
    }
    Ok(next)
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

async fn read_body(
    response: &mut Response,
    limit: usize,
) -> std::result::Result<Vec<u8>, (anyhow::Error, RequestOutcome)> {
    let too_large = || {
        (
            anyhow::anyhow!("provider response exceeds size limit of {limit} bytes"),
            RequestOutcome::Failed("response_too_large"),
        )
    };
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        let outcome = transport_outcome(&error, "response_body");
        (error.without_url().into(), outcome)
    })? {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests;
