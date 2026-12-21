mod flight;

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, Once},
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::future::BoxFuture;
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, StatusCode, Url, header, redirect};
use tokio::sync::{Notify, OnceCell};
use tokio::time::{Instant, sleep_until, timeout};
use url::Host;

use super::cache;
use flight::{Driver, Exchange, Flights, Retry};

use crate::{
    application::telemetry::{
        self, Deadline, HttpAdmission, RateWait, RequestOutcome, RequestTimer,
    },
    domain::{refinement::CatalogAccessError, stats::Provider},
    infrastructure::storage::Store,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_SHORT_RETRY: Duration = Duration::from_secs(3);
const OUTAGE_DELAY: Duration = Duration::from_secs(30);
const OUTAGE_FAILURES: u8 = 3;
const MAX_HEALTH_ENDPOINTS: usize = 64;
const MAX_REDIRECTS: usize = 4;
static INSTALL_TLS: Once = Once::new();
static LOOPBACK_CLIENT: OnceCell<Client> = OnceCell::const_new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderRequestError {
    Network,
    Upstream(StatusCode),
}

impl std::fmt::Display for ProviderRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network => f.write_str("provider network request failed"),
            Self::Upstream(status) => write!(f, "provider returned HTTP {status}"),
        }
    }
}

impl std::error::Error for ProviderRequestError {}

#[derive(Debug)]
pub(crate) struct ProviderBackoff(pub i64);

impl fmt::Display for ProviderBackoff {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "provider is backing off after repeated upstream failures until {}",
            self.0
        )
    }
}

pub(crate) struct ProviderCooldown {
    pub at: i64,
    pub wait: RateWait,
}

impl fmt::Debug for ProviderCooldown {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_tuple("ProviderCooldown").field(&self.at).finish()
    }
}

impl fmt::Display for ProviderCooldown {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "Provider cooldown until {}", self.at)
    }
}

impl std::error::Error for ProviderCooldown {}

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
    legacy_admission: Instant,
    cooldown: Option<Deadline>,
    health: HashMap<Endpoint, ProviderHealth>,
}

#[derive(Eq, Hash, PartialEq)]
struct Endpoint {
    origin: url::Origin,
    operation: String,
}

impl Endpoint {
    fn of(url: &Url) -> Self {
        let mut parts = url
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty());
        let first = parts.next().unwrap_or("");
        let mut operation = first.to_owned();
        // Keep separate API routes apart without keying by query parameters
        // or numeric and UUID resource identifiers.
        for part in parts.take(3) {
            if part.bytes().all(|byte| byte.is_ascii_digit()) && first != "ws"
                || uuid::Uuid::parse_str(part).is_ok()
            {
                break;
            }
            operation.push('/');
            operation.push_str(part);
        }
        Self {
            origin: url.origin(),
            operation,
        }
    }
}

struct WireAttempt {
    endpoint: Endpoint,
    started: Instant,
}

#[derive(Default)]
struct ProviderHealth {
    failures: u8,
    unavailable: Option<Deadline>,
    probe: Option<Instant>,
}

impl ProviderHealth {
    fn observe(&mut self, started: Instant, failure: Option<Duration>) {
        // A response to an older request cannot reopen the gate or count
        // against the single probe admitted after an outage.
        if self.unavailable.is_some() && self.probe != Some(started) {
            return;
        }
        if let Some(delay) = failure {
            self.failures = self.failures.saturating_add(1);
            if self.failures >= OUTAGE_FAILURES {
                self.unavailable = Some(Deadline::from_retry(
                    Instant::now(),
                    SystemTime::now(),
                    delay.max(OUTAGE_DELAY),
                ));
                self.probe = None;
            }
        } else {
            *self = Self::default();
        }
    }
}

enum Admission {
    Ready(Instant),
    RateLimited(Deadline),
    Unavailable(Deadline),
}

impl Default for GateState {
    fn default() -> Self {
        Self {
            next_request: Instant::now(),
            legacy_admission: Instant::now(),
            cooldown: None,
            health: HashMap::new(),
        }
    }
}

impl Gate {
    async fn admit(
        &self,
        endpoint: &Endpoint,
        interval: Duration,
        admission: &mut HttpAdmission,
        file_retries: bool,
    ) -> Result<Admission> {
        loop {
            let changed = self.changed.notified();
            let next = {
                let mut state = self.state.lock().unwrap();
                let now = Instant::now();
                if let Some(deadline) = state.cooldown.filter(|deadline| deadline.is_live(now)) {
                    return Ok(Admission::RateLimited(deadline));
                }
                if let Some(deadline) = state
                    .health
                    .get(endpoint)
                    .and_then(|health| health.unavailable)
                    .filter(|deadline| deadline.is_live(now))
                {
                    return Ok(Admission::Unavailable(deadline));
                }
                let next = if file_retries {
                    state.next_request
                } else {
                    state.next_request.max(state.legacy_admission)
                };
                if next <= now {
                    // Pace admission from the request's start. The response can
                    // overlap independent requests admitted at later slots.
                    state.next_request = now + interval;
                    if let Some(health) = state.health.get_mut(endpoint)
                        && health.unavailable.is_some()
                    {
                        health.probe = Some(now);
                        // A dropped or timed out probe must eventually release the gate.
                        health.unavailable = Some(Deadline::from_retry(
                            now,
                            SystemTime::now(),
                            REQUEST_TIMEOUT,
                        ));
                    }
                    return Ok(Admission::Ready(now));
                }
                next
            };
            ensure!(
                next <= Instant::now() + REQUEST_TIMEOUT,
                anyhow::Error::new(CatalogAccessError::RateLimited)
                    .context("provider Retry-After exceeds the request timeout")
            );
            admission
                .wait_interval(async {
                    tokio::select! {
                        _ = sleep_until(next) => {}
                        _ = changed => {}
                    }
                })
                .await;
        }
    }

    fn observe(&self, attempt: WireAttempt, failure: Option<Duration>) {
        let mut state = self.state.lock().unwrap();
        if let Some(health) = state.health.get_mut(&attempt.endpoint) {
            let finished_probe = health.probe == Some(attempt.started);
            health.observe(attempt.started, failure);
            if health.failures == 0 {
                state.health.remove(&attempt.endpoint);
            }
            if finished_probe {
                self.changed.notify_waiters();
            }
        } else if failure.is_some() && state.health.len() < MAX_HEALTH_ENDPOINTS {
            let mut health = ProviderHealth::default();
            health.observe(attempt.started, failure);
            state.health.insert(attempt.endpoint, health);
        }
    }

    async fn wait_for_cooldown(
        &self,
        deadline: impl Fn(&GateState) -> Option<Deadline>,
        allow_short_cooldown: bool,
        waiting: &mut RateWait,
    ) -> Result<()> {
        loop {
            let changed = self.changed.notified();
            let now = Instant::now();
            let Some(deadline) =
                deadline(&self.state.lock().unwrap()).filter(|deadline| deadline.is_live(now))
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

    fn postpone_legacy_admission(&self, next: Instant) {
        let mut state = self.state.lock().unwrap();
        if next > state.legacy_admission {
            state.legacy_admission = next;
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
    flights: Arc<Flights>,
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
            flights: Arc::default(),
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
        cache::confirm_association();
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
                .context(ProviderRequestError::Network)?
        }
    }

    async fn fetch(
        &self,
        url: Url,
        limit: usize,
        service: Service<'_>,
        form: Option<&str>,
        admission: &mut HttpAdmission,
    ) -> Result<Option<Vec<u8>>> {
        let provider = service.provider();
        let gate = &self.gates[provider as usize];
        let (flight, joined_503_retry) = self.flights.join(&url, limit, service, form);
        let joined = flight.retries();
        // A caller joining the short retry shares its response and admission.
        let file_retries = cache::file_retries(joined_503_retry);
        loop {
            let mut driver = flight
                .lock(admission, file_retries && service == Service::MusicBrainz)
                .await?;
            let short = !telemetry::tracked() && flight.manual_retry(&driver, joined, service)?;
            if let Some(result) = &driver.result {
                return result.read();
            }
            if driver.pending.is_none() {
                let client = self.client(&driver.url, service).await?;
                let mut waiting = RateWait::start(provider);
                let endpoint = Endpoint::of(&driver.url);
                let admitted = gate
                    .admit(&endpoint, service.interval(), admission, file_retries)
                    .await?;
                let started = match admitted {
                    Admission::Ready(started) => started,
                    Admission::Unavailable(deadline) | Admission::RateLimited(deadline) => {
                        drop(driver);
                        let unavailable = matches!(admitted, Admission::Unavailable(_));
                        let defer = if unavailable {
                            cache::defer_unavailable()
                        } else {
                            cache::defer_cooldown()
                        };
                        if defer {
                            waiting.show(deadline);
                            return Err(ProviderCooldown {
                                at: deadline.unix_ms,
                                wait: waiting,
                            }
                            .into());
                        }
                        if unavailable && !file_retries {
                            return Err(ProviderRequestError::Upstream(
                                StatusCode::SERVICE_UNAVAILABLE,
                            ))
                            .context(ProviderBackoff(deadline.unix_ms));
                        }
                        // An archive lookup can park its live request instead
                        // of spending a file retry on an open endpoint gate.
                        let active_deadline = |state: &GateState| {
                            if unavailable {
                                state.health.get(&endpoint)?.unavailable
                            } else {
                                state.cooldown
                            }
                        };
                        let outcome = admission
                            .wait(gate.wait_for_cooldown(active_deadline, short, &mut waiting))
                            .await;
                        if let Some(record) = waiting.finish() {
                            let _ = record.await;
                        }
                        outcome?;
                        continue;
                    }
                };
                let mut request = match form {
                    Some(body) => client
                        .post(driver.url.clone())
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(body.to_owned()),
                    None => client.get(driver.url.clone()),
                };
                if let Service::Discogs(authorization) = service {
                    request = request.header(header::AUTHORIZATION, authorization.clone());
                }
                driver.pending = Some(self.exchange(
                    request,
                    service,
                    &driver,
                    limit,
                    waiting,
                    WireAttempt { endpoint, started },
                ));
            }
            let result = driver.pending.as_mut().unwrap().await;
            driver.pending = None;
            match result {
                Ok(Exchange::Redirect(next)) => {
                    driver.url = next;
                    driver.hops += 1;
                }
                Ok(Exchange::Retry(retry)) => flight.retry(&mut driver, retry),
                Ok(Exchange::Done(data)) => return flight.finish(&mut driver, Ok(data)),
                Err(error) => return flight.finish(&mut driver, Err(error)),
            }
        }
    }

    fn exchange(
        &self,
        request: RequestBuilder,
        service: Service<'_>,
        driver: &Driver,
        limit: usize,
        waiting: RateWait,
        wire: WireAttempt,
    ) -> BoxFuture<'static, Result<Exchange>> {
        let http = self.clone();
        let url = driver.url.clone();
        let origin = driver.origin.clone();
        let public_cover_art = driver.public_cover_art;
        let hops = driver.hops;
        let retry_available = driver.retry_available;
        let provider = service.provider();
        let interval = service.interval();
        let fixed = service.uses_fixed_endpoint();
        Box::pin(async move {
            let attempt = http
                .send(request, provider, interval, waiting, wire)
                .await?;
            let status = attempt.response.status();
            if status == StatusCode::TOO_MANY_REQUESTS
                && let Some(delay) = attempt.retry
            {
                attempt.complete(RequestOutcome::RateLimited).await;
                return Ok(Exchange::Retry(Retry::Cooldown(delay)));
            }
            if retry_available && attempt.ordinary_short_retry {
                attempt
                    .complete(RequestOutcome::HttpFailure(status.as_u16()))
                    .await;
                return Ok(Exchange::Retry(Retry::Temporary(status)));
            }
            match status {
                StatusCode::NOT_FOUND if provider != Provider::Acoustid => {
                    attempt.complete(RequestOutcome::Success).await;
                    Ok(Exchange::Done(None))
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    attempt
                        .complete(RequestOutcome::HttpFailure(status.as_u16()))
                        .await;
                    Err(CatalogAccessError::RateLimited)
                        .context("provider returned HTTP 429 Too Many Requests")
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
                        fixed,
                        hops,
                    );
                    attempt
                        .complete(if next.is_ok() {
                            RequestOutcome::Success
                        } else {
                            RequestOutcome::Failed("redirect")
                        })
                        .await;
                    next.map(Exchange::Redirect)
                }
                status if status.is_success() => {
                    Ok(Exchange::Done(Some(attempt.body(limit).await?)))
                }
                status => {
                    attempt
                        .complete(RequestOutcome::HttpFailure(status.as_u16()))
                        .await;
                    if status.is_server_error() {
                        return Err(ProviderRequestError::Upstream(status).into());
                    }
                    if status == StatusCode::REQUEST_TIMEOUT {
                        return Err(ProviderRequestError::Network)
                            .context(format!("provider returned HTTP {status}"));
                    }
                    bail!("provider returned HTTP {status}");
                }
            }
        })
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
        provider: Provider,
        interval: Duration,
        waiting: RateWait,
        wire: WireAttempt,
    ) -> Result<Attempt> {
        let gate = &self.gates[provider as usize];
        let wait_record = waiting.finish();
        cache::network_request();
        let timer = RequestTimer::start(provider);
        let result = request.send().await;
        let now = Instant::now();
        let received = SystemTime::now();
        let failure = match &result {
            Ok(response) if response.status().is_server_error() => {
                Some(retry_delay(response, received).unwrap_or_default())
            }
            Err(error) if error.is_connect() || error.is_timeout() || error.is_request() => {
                Some(Duration::ZERO)
            }
            _ => None,
        };
        gate.observe(wire, failure);
        let mut retry = None;
        let mut cooldown_write = None;
        let mut ordinary_short_retry = false;
        if let Ok(response) = &result {
            match response.status() {
                StatusCode::TOO_MANY_REQUESTS => {
                    retry = retry_delay(response, received);
                    ordinary_short_retry = provider == Provider::Musicbrainz
                        && !response.headers().contains_key(header::RETRY_AFTER);
                    if let Some(delay) = retry {
                        cooldown_write = self
                            .record_cooldown(provider, Deadline::from_retry(now, received, delay));
                    }
                }
                StatusCode::SERVICE_UNAVAILABLE
                    if !interval.is_zero() && provider != Provider::Acoustid =>
                {
                    // Consumers with file retries pace 503s through their own
                    // retry deadline. The source-wide cooldown is for 429s.
                    let delay = if response.headers().contains_key(header::RETRY_AFTER) {
                        retry_delay(response, received)
                    } else {
                        Some(interval)
                    };
                    if let Some(delay) = delay {
                        ordinary_short_retry =
                            provider == Provider::Musicbrainz && delay <= MAX_SHORT_RETRY;
                        let next = now
                            .checked_add(delay)
                            .unwrap_or_else(|| now + Duration::from_secs(86_400));
                        gate.postpone_legacy_admission(next);
                    }
                }
                _ => {}
            }
        }
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                complete(timer, wait_record, transport_outcome(&error, "transport")).await;
                return Err(transport_error(error));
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

fn transport_error(error: reqwest::Error) -> anyhow::Error {
    let network = error.is_timeout() || error.is_request() || error.is_body();
    let error = anyhow::Error::new(error.without_url());
    if network {
        error.context(ProviderRequestError::Network)
    } else {
        error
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
    fixed: bool,
    hop: usize,
) -> Result<Url> {
    ensure!(
        !fixed,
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
        (transport_error(error), outcome)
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
