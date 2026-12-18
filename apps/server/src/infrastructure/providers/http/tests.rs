use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Router,
    response::{IntoResponse, Response as AxumResponse},
    routing::get,
};
use tokio::{net::TcpListener, task::JoinHandle, time::sleep};

use super::*;
use crate::{
    application::{queued, telemetry::Telemetry},
    domain::{jobs::JobKind, stats::JobStatistics},
    infrastructure::storage::Store,
};

mod singleflight;

struct Fixture {
    url: Url,
    attempts: Arc<AtomicUsize>,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn start(
        limited: impl Fn(usize) -> AxumResponse + Clone + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let app = Router::new()
            .route(
                "/limited",
                get(move || async move {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    limited(attempt)
                }),
            )
            .route("/done", get(|| async { "done" }))
            .route("/missing", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/redirect",
                get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/done")]) }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            attempts,
            server,
        }
    }

    fn at(&self, path: &str) -> Url {
        self.url.join(path).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn repeated_upstream_failures_gate_only_the_failed_provider_and_probe_once() {
    let fixture = Fixture::start(|attempt| {
        if attempt < usize::from(OUTAGE_FAILURES) {
            StatusCode::BAD_GATEWAY.into_response()
        } else {
            "recovered".into_response()
        }
    })
    .await;
    let providers = crate::infrastructure::providers::Providers::new().unwrap();
    let http = &providers.http;
    for _ in 0..OUTAGE_FAILURES {
        let result = http
            .request(fixture.at("/limited"), 512, Service::CoverArt, None)
            .await;
        assert!(result.is_err());
    }
    let gated = http
        .request(fixture.at("/limited"), 512, Service::CoverArt, None)
        .await;
    assert!(gated.unwrap_err().to_string().contains("backing off"));
    let (paused, usage) = providers
        .tag_lookup_scope(
            false,
            http.request(fixture.at("/limited"), 512, Service::CoverArt, None),
        )
        .await;
    assert!(paused.unwrap_err().is::<ProviderCooldown>());
    assert_eq!(usage.network_requests, 0);
    assert_eq!(
        fixture.attempts.load(Ordering::SeqCst),
        usize::from(OUTAGE_FAILURES)
    );
    let other = http
        .request(fixture.at("/done"), 512, Service::CoverArt, None)
        .await;
    assert_eq!(other.unwrap().as_deref(), Some(b"done".as_slice()));

    let gate = &http.gates[Provider::CoverArt as usize];
    let endpoint = Endpoint::of(&fixture.at("/limited"));
    gate.state
        .lock()
        .unwrap()
        .health
        .get_mut(&endpoint)
        .unwrap()
        .unavailable = Some(Deadline::from_utc(0));
    let mut admission = HttpAdmission::start().await;
    let Admission::Ready(probe) = gate
        .admit(&endpoint, Duration::ZERO, &mut admission, true)
        .await
        .unwrap()
    else {
        panic!("the first probe is admitted");
    };
    assert!(matches!(
        gate.admit(&endpoint, Duration::ZERO, &mut admission, true)
            .await
            .unwrap(),
        Admission::Unavailable(_)
    ));
    gate.observe(
        WireAttempt {
            endpoint: Endpoint::of(&fixture.at("/limited")),
            started: probe,
        },
        None,
    );
    assert!(matches!(
        gate.admit(&endpoint, Duration::ZERO, &mut admission, true)
            .await
            .unwrap(),
        Admission::Ready(_)
    ));
}

async fn telemetry() -> Telemetry {
    let store = Store::connect("sqlite::memory:").await.unwrap();
    for id in ["one", "two"] {
        let mut job = queued(JobKind::Tag, String::new()).unwrap();
        job.id = id.into();
        store.create_scoped(&job, "http-root").await.unwrap();
    }
    Telemetry::new(store)
}

async fn until(
    metrics: &Telemetry,
    job: &str,
    predicate: impl Fn(&JobStatistics) -> bool,
) -> JobStatistics {
    timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = metrics.snapshot(job).await.unwrap().unwrap();
            if predicate(&snapshot) {
                break snapshot;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("metrics did not reach expected state")
}

#[tokio::test]
async fn seconds_cooldown_is_shared_and_scoped_requests_resume_in_place() {
    let fixture = Fixture::start(|attempt| {
        if attempt == 0 {
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "2")]).into_response()
        } else {
            "done".into_response()
        }
    })
    .await;
    let http = Http::new().unwrap();
    let metrics = telemetry().await;
    let track = metrics.track("one", "new/a.flac");
    let url = fixture.at("limited");
    let began = Instant::now();
    let first = tokio::spawn({
        let http = http.clone();
        let url = url.clone();
        async move { track.scope(http.get(url, 16, Service::QqMusic)).await }
    });
    let first_stats = until(&metrics, "one", |stats| !stats.provider_waiting.is_empty()).await;
    assert_eq!(first_stats.providers[0].rate_limited, 1);
    assert_eq!(first_stats.providers[0].requests, 1);
    assert_eq!(first_stats.providers[0].failures, 0);
    assert_eq!(first_stats.provider_waiting[0].paths, ["new/a.flac"]);

    let track = metrics.track("two", "new/b.flac");
    let second = tokio::spawn({
        let http = http.clone();
        let url = url.clone();
        async move { track.scope(http.get(url, 16, Service::QqMusic)).await }
    });
    let second_stats = until(&metrics, "two", |stats| {
        stats.shared_requests == 1 && !stats.provider_waiting.is_empty()
    })
    .await;
    assert_eq!(
        first_stats.provider_waiting[0].resume_at,
        second_stats.provider_waiting[0].resume_at
    );
    assert_eq!(second_stats.provider_waiting[0].paths, ["new/b.flac"]);
    let [source] = second_stats.providers.as_slice() else {
        panic!("expected exactly one provider while sharing a cooldown");
    };
    assert_eq!(source.provider, Provider::Qqmusic);
    assert_eq!(source.shared_requests, 1);
    assert_eq!(source.requests, 0);
    assert_eq!(source.cache_hits, 0);

    let outside = http.get(url, 16, Service::QqMusic).await.unwrap_err();
    assert!(outside.downcast_ref::<CatalogAccessError>().is_some());
    // An unrelated service advances while both jobs wait on QQ Music.
    let free = metrics.track("two", "ready.flac");
    assert_eq!(
        free.scope(http.get(fixture.at("done"), 16, Service::Lrclib))
            .await
            .unwrap(),
        Some(b"done".to_vec())
    );
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);

    for task in [first, second] {
        assert_eq!(
            timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Some(b"done".to_vec())
        );
    }
    let mut requests = 0;
    for job in ["one", "two"] {
        let snapshot = metrics.snapshot(job).await.unwrap().unwrap();
        assert!(snapshot.provider_waiting.is_empty());
        let qqmusic = snapshot
            .providers
            .iter()
            .find(|row| row.provider == Provider::Qqmusic)
            .unwrap();
        requests += qqmusic.requests;
        assert!(qqmusic.rate_wait_ms >= 1_500);
        assert_eq!(qqmusic.average_request_ms.is_some(), qqmusic.requests > 0);
    }
    assert_eq!(requests, 2);
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 2);
    assert!(began.elapsed() >= Duration::from_secs(2));
}

#[tokio::test]
async fn date_cooldown_outlives_wire_timeout_and_survives_track_cancellation() {
    let fixture = Fixture::start(|_| {
        let until = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(600));
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, until)],
        )
            .into_response()
    })
    .await;
    let http = Http::new().unwrap();
    let metrics = telemetry().await;
    let track = metrics.track("one", "slow.flac");
    let task = tokio::spawn({
        let http = http.clone();
        let url = fixture.at("limited");
        async move { track.scope(http.get(url, 16, Service::Migu)).await }
    });
    let waiting = until(&metrics, "one", |stats| !stats.provider_waiting.is_empty()).await;
    assert!(waiting.provider_waiting[0].resume_at - telemetry::now_ms() > 580_000);
    let other = metrics.track("one", "another.flac");
    let other_task = tokio::spawn({
        let http = http.clone();
        let url = fixture.at("limited");
        async move { other.scope(http.get(url, 16, Service::Migu)).await }
    });
    let together = until(&metrics, "one", |stats| {
        stats
            .provider_waiting
            .first()
            .is_some_and(|wait| wait.count == 2)
    })
    .await;
    assert_eq!(
        together.provider_waiting[0].paths,
        ["another.flac", "slow.flac"]
    );

    sleep(REQUEST_TIMEOUT + Duration::from_millis(50)).await;
    assert!(!task.is_finished());
    assert!(!other_task.is_finished());
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);

    task.abort();
    other_task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(other_task.await.unwrap_err().is_cancelled());
    let snapshot = until(&metrics, "one", |stats| {
        stats.provider_waiting.is_empty()
            && stats.providers[0].rate_wait_ms >= telemetry::millis(REQUEST_TIMEOUT * 2)
    })
    .await;
    assert_eq!(snapshot.providers[0].requests, 1);
    let err = http
        .get(fixture.at("limited"), 16, Service::Migu)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<CatalogAccessError>().is_some());
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn counts_ordinary_errors_and_redirect_hops_without_counting_logical_lookups() {
    let fixture = Fixture::start(|_| StatusCode::SERVICE_UNAVAILABLE.into_response()).await;
    let http = Http::new().unwrap();
    let metrics = telemetry().await;
    let a = metrics.track("one", "a.flac");
    let b = metrics.track("one", "b.flac");

    for track in [&a, &a, &b] {
        assert!(
            track
                .scope(http.get(fixture.at("limited"), 16, Service::CoverArt))
                .await
                .is_err()
        );
    }
    let failures = metrics.snapshot("one").await.unwrap().unwrap();
    let cover = &failures.providers[0];
    assert_eq!(cover.requests, 3);
    assert_eq!(cover.failures, 3);
    assert_eq!(cover.consecutive_failures, 3);
    assert_eq!(cover.failure_path_count, 2);
    assert_eq!(cover.failure_paths, ["a.flac", "b.flac"]);
    let latest = cover.last_failure.as_ref().unwrap();
    assert_eq!(latest.path, "b.flac");
    assert_eq!(latest.reason, "http_503");

    assert!(
        a.scope(http.get(fixture.at("redirect"), 2, Service::CoverArt))
            .await
            .is_err()
    );
    assert_eq!(
        b.scope(http.get(fixture.at("missing"), 16, Service::CoverArt))
            .await
            .unwrap(),
        None
    );
    let after = metrics.snapshot("one").await.unwrap().unwrap();
    let cover = &after.providers[0];
    assert_eq!(cover.requests, 6);
    assert_eq!(cover.failures, 4);
    assert_eq!(cover.consecutive_failures, 0);
    assert_eq!(cover.rate_limited, 0);
    assert_eq!(
        cover.last_failure.as_ref().unwrap().reason,
        "response_too_large"
    );
    assert!(after.provider_waiting.is_empty());
}

#[tokio::test]
async fn same_provider_admits_the_next_track_before_slow_response_headers() {
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let app = Router::new()
        .route(
            "/slow",
            get({
                let first_started = first_started.clone();
                let release_first = release_first.clone();
                move || async move {
                    first_started.notify_one();
                    release_first.notified().await;
                    "slow"
                }
            }),
        )
        .route("/ready", get(|| async { "ready" }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = Http::new().unwrap();
    let metrics = telemetry().await;
    let first = metrics.track("one", "slow.flac");
    let started = Instant::now();
    let slow = tokio::spawn({
        let http = http.clone();
        let url = Url::parse(&format!("{base}/slow")).unwrap();
        async move { first.scope(http.get(url, 16, Service::QqMusic)).await }
    });
    timeout(Duration::from_secs(2), first_started.notified())
        .await
        .unwrap();
    let url = Url::parse(&format!("{base}/ready")).unwrap();
    let unrelated = metrics.track("two", "other-provider.flac");
    assert_eq!(
        timeout(
            Duration::from_secs(2),
            unrelated.scope(http.get(url.clone(), 16, Service::Lrclib))
        )
        .await
        .unwrap()
        .unwrap(),
        Some(b"ready".to_vec())
    );
    let second = metrics.track("two", "same-provider.flac");
    assert_eq!(
        timeout(
            Duration::from_secs(4),
            second.scope(http.get(url, 16, Service::QqMusic))
        )
        .await
        .unwrap()
        .unwrap(),
        Some(b"ready".to_vec())
    );
    assert!(started.elapsed() >= Service::QqMusic.interval());
    assert!(!slow.is_finished());
    release_first.notify_one();
    assert_eq!(slow.await.unwrap().unwrap(), Some(b"slow".to_vec()));
    server.abort();
}

#[tokio::test]
async fn overlapping_429_responses_keep_the_latest_shared_cooldown() {
    for (first_delay, second_delay) in [("60", "600"), ("600", "60")] {
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let app = Router::new()
            .route(
                "/slow",
                get({
                    let first_started = first_started.clone();
                    let release_first = release_first.clone();
                    move || async move {
                        first_started.notify_one();
                        release_first.notified().await;
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [(header::RETRY_AFTER, first_delay)],
                        )
                    }
                }),
            )
            .route(
                "/fast",
                get(move || async move {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, second_delay)],
                    )
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = Http::new().unwrap();
        let metrics = telemetry().await;
        let a = metrics.track("one", "slow.flac");
        let b = metrics.track("two", "fast.flac");
        let spawn = |track: crate::application::telemetry::Track, path| {
            let http = http.clone();
            let url = Url::parse(&format!("{base}/{path}")).unwrap();
            tokio::spawn(async move { track.scope(http.get(url, 16, Service::QqMusic)).await })
        };
        let slow = spawn(a, "slow");
        timeout(Duration::from_secs(2), first_started.notified())
            .await
            .unwrap();
        let fast = spawn(b, "fast");
        let first_deadline = until(&metrics, "two", |stats| !stats.provider_waiting.is_empty())
            .await
            .provider_waiting[0]
            .resume_at;
        release_first.notify_one();
        let later = until(&metrics, "one", |stats| !stats.provider_waiting.is_empty()).await;
        let merged = later.provider_waiting[0].resume_at;
        assert!(merged - telemetry::now_ms() > 590_000);
        if second_delay == "600" {
            assert_eq!(merged, first_deadline);
        } else {
            assert!(merged > first_deadline);
        }
        let other = until(&metrics, "two", |stats| {
            stats
                .provider_waiting
                .first()
                .is_some_and(|waiting| waiting.resume_at == merged)
        })
        .await;
        assert_eq!(other.providers[0].requests, 1);
        assert_eq!(later.providers[0].requests, 1);

        slow.abort();
        fast.abort();
        assert!(slow.await.unwrap_err().is_cancelled());
        assert!(fast.await.unwrap_err().is_cancelled());
        server.abort();
    }
}
