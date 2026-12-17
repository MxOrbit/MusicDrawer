use axum::{Json, extract::Request, response::Response, routing::post};
use futures_util::{FutureExt, future::join_all};
use serde_json::json;
use tokio::io::AsyncReadExt;

use super::*;
use crate::{
    domain::{
        jobs::JobStatus,
        refinement::{Catalog, SearchKind},
    },
    infrastructure::providers::Providers,
};

async fn serve(app: Router) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let app = app.layer(axum::middleware::from_fn(
        move |request: Request, next: axum::middleware::Next| {
            count.fetch_add(1, Ordering::SeqCst);
            next.run(request)
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fixture {
        url,
        attempts,
        server,
    }
}

fn assert_usage(stats: &JobStatistics, provider: Provider, requests: i64, shared: i64) {
    assert_eq!(stats.network_requests, requests);
    assert_eq!(stats.shared_requests, shared);
    assert_eq!(stats.cache_hits, 0);
    assert_eq!(stats.associations, 0);
    let [source] = stats.providers.as_slice() else {
        panic!("expected one provider, got {:?}", stats.providers);
    };
    assert_eq!(source.provider, provider);
    assert_eq!(source.requests, requests);
    assert_eq!(source.shared_requests, shared);
    assert_eq!(source.cache_hits, 0);
    assert_eq!(source.associations, 0);
    assert_eq!(source.failures, 0);
}

#[tokio::test]
async fn twelve_uncached_searches_share_one_request_and_the_next_search_is_fresh() {
    let fixture = serve(Router::new().fallback(get(|| async {
        Json(json!({"code": 0, "subcode": 0, "data": {"album": {
            "curpage": 1, "curnum": 1, "totalnum": 1,
            "list": [{"albumMID": "004cPHRr3nkmJe", "albumName": "Concert"}]
        }}}))
    })))
    .await;
    let mut providers = Providers::new()
        .unwrap()
        .with_qqmusic(fixture.url.as_str())
        .unwrap()
        .with_cache_ttl_days(0);
    let temp = tempfile::tempdir().unwrap();
    providers.use_cache(
        Store::connect("sqlite::memory:").await.unwrap(),
        temp.path().to_owned(),
    );
    let metrics = telemetry().await;
    let search = || providers.search_releases(Catalog::Qqmusic, SearchKind::Album, "演唱会 & live");
    let responses = join_all((0..12).map(|index| {
        let job = if index % 2 == 0 { "one" } else { "two" };
        let track = metrics.track(job, &format!("{index}.flac"));
        let lookup = providers.lookup_scope(index % 3 == 0, search());
        async move { track.scope(lookup).await }
    }))
    .await;
    let mut network = 0;
    let mut shared = 0;
    for (response, usage) in responses {
        assert_eq!(response.unwrap()[0].title, "Concert");
        assert_eq!(usage.cache_hits, 0);
        network += usage.network_requests;
        shared += usage.shared_requests;
    }
    assert_eq!((network, shared), (1, 11));
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);
    let first = until(&metrics, "one", |stats| stats.shared_requests == 5).await;
    let second = until(&metrics, "two", |stats| stats.shared_requests == 6).await;
    assert_usage(&first, Provider::Qqmusic, 1, 5);
    assert_usage(&second, Provider::Qqmusic, 0, 6);
    let (response, usage) = providers.lookup_scope(true, search()).await;
    assert_eq!(response.unwrap()[0].title, "Concert");
    assert_eq!((usage.network_requests, usage.shared_requests), (1, 0));
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cancelling_the_sender_and_a_follower_leaves_the_same_wire_request_for_the_survivor() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fixture = serve(Router::new().fallback(get({
        let started = started.clone();
        let release = release.clone();
        move || async move {
            started.notify_one();
            release.notified().await;
            "complete"
        }
    })))
    .await;
    let providers = Providers::new().unwrap();
    let http = &providers.http;
    let store = Store::connect("sqlite::memory:").await.unwrap();
    for id in ["one", "two"] {
        let mut job = queued(JobKind::Tag, String::new()).unwrap();
        job.id = id.into();
        store.create_scoped(&job, "http-root").await.unwrap();
        store
            .set_status(id, JobStatus::Running, None)
            .await
            .unwrap();
    }
    let metrics = Telemetry::new(store.clone());
    let sender = metrics.track("one", "first.wav");
    let other = metrics.track("one", "cancelled.wav");
    let follower = metrics.track("two", "second.wav");
    let request = || http.get(fixture.url.clone(), 16, Service::Lrclib);
    let mut leader = Box::pin(sender.scope(request()));
    tokio::select! {
        _ = started.notified() => {}
        result = &mut leader => panic!("response before release: {result:?}"),
    }
    let live = until(&metrics, "one", |stats| stats.network_requests == 1).await;
    assert_usage(&live, Provider::Lrclib, 1, 0);
    assert_eq!(live.providers[0].average_request_ms, None);
    let mut cancelled = Box::pin(other.scope(request()));
    let mut survivor = Box::pin(follower.scope(providers.lookup_scope(false, request())));
    assert!(cancelled.as_mut().now_or_never().is_none());
    assert!(survivor.as_mut().now_or_never().is_none());
    drop(cancelled);
    drop(leader);
    store
        .set_status("one", JobStatus::Cancelled, None)
        .await
        .unwrap();
    assert!(
        metrics
            .snapshot("one")
            .await
            .unwrap()
            .unwrap()
            .stats_pending
    );
    release.notify_one();
    let (result, usage) = timeout(Duration::from_secs(3), survivor).await.unwrap();
    assert_eq!(result.unwrap().unwrap(), b"complete");
    assert_eq!((usage.network_requests, usage.shared_requests), (0, 1));
    store
        .set_status("two", JobStatus::Completed, None)
        .await
        .unwrap();
    assert!(
        !metrics
            .snapshot("one")
            .await
            .unwrap()
            .unwrap()
            .stats_pending
    );
    assert!(metrics.snapshot("two").await.unwrap().is_some());
    let history = Telemetry::new(store);
    let first = history.snapshot("one").await.unwrap().unwrap();
    let second = history.snapshot("two").await.unwrap().unwrap();
    assert!(first.finished_at.is_some());
    assert!(second.finished_at.is_some());
    assert_usage(&first, Provider::Lrclib, 1, 1);
    assert_usage(&second, Provider::Lrclib, 0, 1);
    assert!(first.providers[0].average_request_ms.is_some());
    assert_eq!(second.providers[0].average_request_ms, None);
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn last_cancellation_closes_the_blocked_connection_and_allows_immediate_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/search", listener.local_addr().unwrap())).unwrap();
    let http = Http::new().unwrap();
    let request = || http.get(url.clone(), 16, Service::Lrclib);
    let mut first = Box::pin(request());
    let mut second = Box::pin(request());
    let mut socket = tokio::select! {
        socket = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 11];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"GET /search");
            socket
        } => socket,
        result = &mut first => panic!("unexpected response: {result:?}"),
    };
    assert!(second.as_mut().now_or_never().is_none());
    drop(first);
    drop(second);
    timeout(Duration::from_secs(2), socket.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();
    let app = Router::new().fallback(get(|| async { "new" }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert_eq!(request().await.unwrap().unwrap(), b"new");
    server.abort();
}

#[tokio::test]
async fn manual_and_job_consumers_handle_the_same_429_independently() {
    for manual_first in [false, true] {
        let fixture = Fixture::start(|index| {
            if index == 0 {
                (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")]).into_response()
            } else {
                "done".into_response()
            }
        })
        .await;
        let http = Http::new().unwrap();
        let metrics = telemetry().await;
        let track = metrics.track("one", "song.wav");
        let get = || http.get(fixture.at("limited"), 16, Service::CoverArt);
        let mut manual = Box::pin(get());
        let mut job = Box::pin(track.scope(get()));
        if manual_first {
            assert!(manual.as_mut().now_or_never().is_none());
        } else {
            assert!(job.as_mut().now_or_never().is_none());
        }
        tokio::select! {
            error = &mut manual => assert!(matches!(
                error.unwrap_err().downcast_ref::<CatalogAccessError>(),
                Some(CatalogAccessError::RateLimited)
            )),
            result = &mut job => panic!("job completed before the manual response: {result:?}"),
        }
        tokio::select! {
            stats = until(&metrics, "one", |stats| !stats.provider_waiting.is_empty()) => {
                assert_eq!(stats.provider_waiting[0].paths, ["song.wav"]);
            }
            result = &mut job => panic!("job did not park: {result:?}"),
        }
        assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(job.await.unwrap().unwrap(), b"done");
        assert_eq!(fixture.attempts.load(Ordering::SeqCst), 2);
        let stats = metrics.snapshot("one").await.unwrap().unwrap();
        assert!(stats.provider_waiting.is_empty());
        assert_eq!(
            stats.providers[0].requests,
            if manual_first { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn a_mandated_cooldown_does_not_spend_the_jobs_musicbrainz_retry() {
    let fixture = Fixture::start(|index| match index {
        0 => (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "0")]).into_response(),
        1 => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
        )
            .into_response(),
        _ => "done".into_response(),
    })
    .await;
    let http = Http::new().unwrap();
    let metrics = telemetry().await;
    let track = metrics.track("one", "song.wav");
    let get = || http.get(fixture.at("limited"), 16, Service::MusicBrainz);
    let (manual, job) = tokio::join!(biased; get(), track.scope(get()));
    assert!(manual.unwrap_err().to_string().contains("503"));
    assert_eq!(job.unwrap().unwrap(), b"done");
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn tag_shares_the_first_503_with_an_archive_caller_that_retries() {
    for tag_first in [false, true] {
        let fixture = Fixture::start(|index| {
            if index == 0 {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                )
                    .into_response()
            } else {
                "done".into_response()
            }
        })
        .await;
        let providers = Providers::new().unwrap();
        let metrics = telemetry().await;
        let track = metrics.track("one", "song.wav");
        let get = || {
            providers
                .http
                .get(fixture.at("limited"), 16, Service::MusicBrainz)
        };
        let mut tag = Box::pin(track.scope(providers.tag_lookup_scope(false, get())));
        let mut archive = Box::pin(track.scope(providers.lookup_scope(false, get())));
        if tag_first {
            assert!(tag.as_mut().now_or_never().is_none());
        } else {
            assert!(archive.as_mut().now_or_never().is_none());
        }
        let (result, tag_usage) = timeout(Duration::from_secs(5), async {
            tokio::select! {
                output = &mut tag => output,
                output = &mut archive => panic!("archive completed before Tag returned: {output:?}"),
            }
        })
        .await
        .unwrap();
        assert_eq!(
            result.unwrap_err().downcast_ref::<ProviderRequestError>(),
            Some(&ProviderRequestError::Upstream(
                StatusCode::SERVICE_UNAVAILABLE
            )),
        );
        let (result, archive_usage) = timeout(Duration::from_secs(5), archive).await.unwrap();
        assert_eq!(result.unwrap().unwrap(), b"done");
        assert_eq!(tag_usage.network_requests, u32::from(tag_first));
        assert_eq!(archive_usage.network_requests, 2 - u32::from(tag_first));
        assert_eq!(tag_usage.shared_requests + archive_usage.shared_requests, 1);
        assert_eq!(fixture.attempts.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn tag_joining_a_pending_musicbrainz_retry_shares_its_success() {
    let retry_started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fixture = serve(Router::new().fallback(get({
        let attempts = Arc::new(AtomicUsize::new(0));
        let retry_started = retry_started.clone();
        let release = release.clone();
        move || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let retry_started = retry_started.clone();
            let release = release.clone();
            async move {
                if attempt == 0 {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::RETRY_AFTER, "1")],
                    )
                        .into_response()
                } else {
                    retry_started.notify_one();
                    release.notified().await;
                    "done".into_response()
                }
            }
        }
    })))
    .await;
    let providers = Providers::new().unwrap();
    let metrics = telemetry().await;
    let track = metrics.track("one", "song.wav");
    let get = || {
        providers
            .http
            .get(fixture.url.clone(), 16, Service::MusicBrainz)
    };
    let mut manual = Box::pin(providers.lookup_scope(false, get()));
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = retry_started.notified() => {}
            output = &mut manual => panic!("manual lookup completed before the retry: {output:?}"),
        }
    })
    .await
    .unwrap();
    let mut tag = Box::pin(track.scope(providers.tag_lookup_scope(false, get())));
    assert!(tag.as_mut().now_or_never().is_none());
    release.notify_one();
    let ((manual, manual_usage), (tag, tag_usage)) =
        timeout(Duration::from_secs(5), async { tokio::join!(manual, tag) })
            .await
            .unwrap();
    assert_eq!(manual.unwrap().unwrap(), b"done");
    assert_eq!(tag.unwrap().unwrap(), b"done");
    assert_eq!(manual_usage.network_requests, 2);
    assert_eq!(
        (tag_usage.network_requests, tag_usage.shared_requests),
        (0, 1)
    );
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_shared_body_timeout_keeps_the_typed_network_failure() {
    let fixture = serve(Router::new().fallback(get(|| async {
        Response::new(axum::body::Body::from_stream(
            futures_util::stream::pending::<std::io::Result<axum::body::Bytes>>(),
        ))
    })))
    .await;
    let providers = Providers::new().unwrap();
    let metrics = telemetry().await;
    let a = metrics.track("one", "a.wav");
    let b = metrics.track("one", "b.wav");
    let get = || {
        providers
            .http
            .get(fixture.at("slow?token=private"), 16, Service::Lrclib)
    };
    let (first, second) = timeout(REQUEST_TIMEOUT + Duration::from_secs(5), async {
        tokio::join!(
            a.scope(providers.tag_lookup_scope(false, get())),
            b.scope(providers.tag_lookup_scope(false, get())),
        )
    })
    .await
    .unwrap();
    for (result, _) in [first, second] {
        let error = result.unwrap_err().context("getting the selected lyrics");
        assert_eq!(
            error.downcast_ref::<ProviderRequestError>(),
            Some(&ProviderRequestError::Network),
        );
        assert!(!format!("{error:?}").contains("private"));
    }
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn simultaneous_errors_and_misses_share_only_one_attempt_and_never_persist() {
    let fixture = Fixture::start(|index| match index {
        0 => StatusCode::BAD_GATEWAY.into_response(),
        1 => StatusCode::TOO_MANY_REQUESTS.into_response(),
        2 => StatusCode::NOT_FOUND.into_response(),
        3 => "much too long".into_response(),
        _ => "ok".into_response(),
    })
    .await;
    let http = Http::new().unwrap();
    let metrics = telemetry().await;
    let track = metrics.track("one", "song.wav");
    for index in 0..5 {
        let requests = (0..12).map(|_| {
            track.scope(http.get(
                fixture.at("limited?signature=private"),
                8,
                Service::CoverArt,
            ))
        });
        for result in join_all(requests).await {
            match index {
                0 => {
                    let error = result.unwrap_err();
                    assert!(error.to_string().contains("502"));
                    assert_eq!(
                        error.downcast_ref::<ProviderRequestError>(),
                        Some(&ProviderRequestError::Upstream(StatusCode::BAD_GATEWAY)),
                    );
                    assert!(!format!("{error:?}").contains("private"));
                }
                1 => assert!(matches!(
                    result.unwrap_err().downcast_ref::<CatalogAccessError>(),
                    Some(CatalogAccessError::RateLimited)
                )),
                2 => assert_eq!(result.unwrap(), None),
                3 => assert!(result.unwrap_err().to_string().contains("size limit")),
                _ => assert_eq!(result.unwrap().unwrap(), b"ok"),
            }
        }
        assert_eq!(fixture.attempts.load(Ordering::SeqCst), index + 1);
    }
    let stats = metrics.snapshot("one").await.unwrap().unwrap();
    assert_eq!(stats.providers[0].requests, 5);
    assert_eq!(stats.providers[0].failures, 3);
}

#[tokio::test]
async fn exact_parameters_provider_authorization_and_body_limits_partition_requests() {
    let fixture = serve(Router::new().fallback(get(|request: Request| async move {
        let auth = request
            .headers()
            .get(header::AUTHORIZATION)
            .map(|value| value.to_str().unwrap())
            .unwrap_or("");
        format!("{}{auth}", request.uri())
    })))
    .await;
    let http = Http::new().unwrap();
    let first = header::HeaderValue::from_static("one");
    let second = header::HeaderValue::from_static("two");
    let url = fixture.at("q?title=Song");
    let responses = join_all([
        http.get(url.clone(), 32, Service::CoverArt),
        http.get(url.clone(), 32, Service::Lrclib),
        http.get(url.clone(), 2, Service::Lrclib),
        http.get(fixture.at("q?title=song"), 32, Service::Lrclib),
        http.get(url.clone(), 32, Service::Discogs(&first)),
        http.get(url.clone(), 32, Service::Discogs(&second)),
        http.get(url, 32, Service::Discogs(&first)),
    ])
    .await;
    let values = responses
        .into_iter()
        .map(|result| result.ok().flatten())
        .collect::<Vec<_>>();
    assert_eq!(values[0].as_deref().unwrap(), b"/q?title=Song");
    assert_eq!(values[1], values[0]);
    assert!(values[2].is_none());
    assert_eq!(values[3].as_deref().unwrap(), b"/q?title=song");
    assert_eq!(values[4].as_deref().unwrap(), b"/q?title=Songone");
    assert_eq!(values[5].as_deref().unwrap(), b"/q?title=Songtwo");
    assert_eq!(values[6], values[4]);
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn acoustid_shares_only_an_identical_post_including_credentials_and_fingerprint() {
    let fixture = serve(Router::new().fallback(post(|form: String| async move { form }))).await;
    let http = Http::new().unwrap();
    let forms = [
        "client=one&user=test&duration=5&fingerprint=aaaa",
        "client=one&user=test&duration=5&fingerprint=aaaa",
        "client=one&user=test&duration=5&fingerprint=bbbb",
        "client=two&user=test&duration=5&fingerprint=aaaa",
        "client=one&user=other&duration=5&fingerprint=aaaa",
        "client=one&user=test&duration=6&fingerprint=aaaa",
    ];
    let responses =
        join_all(forms.map(|form| http.post_acoustid(fixture.url.clone(), 64, form))).await;
    for (response, expected) in responses.into_iter().zip(forms) {
        assert_eq!(response.unwrap(), expected.as_bytes());
    }
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 5);
}
