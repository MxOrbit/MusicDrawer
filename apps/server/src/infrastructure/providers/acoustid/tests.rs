use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::IntoResponse,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::{
    application::{queued, telemetry::Telemetry},
    domain::jobs::JobKind,
    infrastructure::{providers::Providers, storage::Store},
};

use super::*;

const FIRST: &str = "12345678-1234-4abc-8abc-123456789012";
const SECOND: &str = "12345678-1234-4abc-8abc-123456789013";

fn recording(score: f64, id: &str) -> Value {
    json!({ "score": score, "recordings": [{"id": id}] })
}

#[test]
fn requires_unique_high_confidence_recording() -> Result<()> {
    let select = |results| unique_recording(&serde_json::from_value::<Vec<Match>>(results)?);
    let yes = Some(Uuid::parse_str(FIRST)?);
    assert_eq!(select(json!([recording(0.95, FIRST)]))?, yes);
    assert_eq!(
        select(json!([recording(0.95, FIRST), recording(0.94, FIRST)]))?,
        yes
    );
    assert_eq!(
        select(json!([recording(0.95, FIRST), recording(0.70, SECOND)]))?,
        yes
    );
    for results in [
        json!([]),
        json!([recording(0.89, FIRST)]),
        json!([recording(0.98, FIRST), recording(0.90, SECOND)]),
        json!([recording(0.91, FIRST), recording(0.89, SECOND)]),
        json!([{ "score": 1.0, "recordings": [{"id": FIRST}, {"id": SECOND}] }]),
        json!([recording(0.99, FIRST), {"score": 1.0}]),
        json!([recording(1.0, "not-an-mbid")]),
    ] {
        assert_eq!(select(results)?, None);
    }
    assert!(select(json!([recording(1.1, FIRST)])).is_err());
    Ok(())
}

#[tokio::test]
async fn sends_form_only_to_lookup_and_drops_redirects_and_oversized_responses() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let client_key = "sample+&client=with spaces";
    let user_key = "sample+&user=with spaces";
    let app = Router::new().fallback(move |request: Request| async move {
        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.uri(), "/v2/lookup");
        assert_eq!(
            request.headers()[header::CONTENT_TYPE],
            "application/x-www-form-urlencoded"
        );
        let body = to_bytes(request.into_body(), 2048).await.unwrap();
        let form: HashMap<_, _> = form_urlencoded::parse(&body).into_owned().collect();
        assert_eq!(form["client"], client_key);
        assert_eq!(form["user"], user_key);
        assert_eq!(form["duration"], "150");
        assert_eq!(form["meta"], "recordings");
        assert_eq!(form["format"], "json");
        match form["fingerprint"].as_str() {
            "sample-fingerprint_" => {
                Json(json!({ "status": "ok", "results": [recording(0.99, FIRST)] })).into_response()
            }
            "redirect" => (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, "/outside?client=secret")],
            )
                .into_response(),
            "huge" => Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(vec![b'x'; MAX_RESPONSE_BYTES]);
                yield Ok::<_, std::io::Error>(vec![b'x']);
            })
            .into_response(),
            "rejected" => Json(json!({
                "status": "error", "error": {"message": format!("{client_key} {user_key}")}
            }))
            .into_response(),
            "unauthorized" => {
                (StatusCode::UNAUTHORIZED, format!("{client_key} {user_key}")).into_response()
            }
            _ => panic!("unexpected fixture fingerprint"),
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let service = AcoustId::new(&origin, client_key.into(), user_key.into())?;
    assert_eq!(
        service.lookup("sample-fingerprint_", 150).await?,
        Some(Uuid::parse_str(FIRST)?)
    );
    for (fingerprint, message) in [
        ("redirect", "307"),
        ("huge", "size limit"),
        ("rejected", "rejected lookup"),
        ("unauthorized", "401"),
    ] {
        let error = format!("{:#}", service.lookup(fingerprint, 150).await.unwrap_err());
        assert!(error.contains(message), "{error}");
        for secret in [client_key, user_key, "secret", &origin] {
            assert!(!error.contains(secret));
        }
    }
    server.abort();
    Ok(())
}

#[test]
fn rejects_missing_blank_or_oversized_credentials_without_echoing_values() {
    let oversized = "x".repeat(MAX_KEY_BYTES + 1);
    for invalid in ["", " \t\n", &oversized] {
        for (client_key, user_key) in [
            (invalid, "client-or-user-key"),
            ("client-or-user-key", invalid),
        ] {
            let error = AcoustId::new(DEFAULT_ACOUSTID, client_key.into(), user_key.into())
                .err()
                .expect("invalid credentials should fail");
            assert_eq!(format!("{error:#}"), "invalid AcoustID credentials");
        }
    }
}

#[tokio::test]
async fn caches_only_positive_lookups_and_partitions_fingerprint_duration_origin_and_credentials()
-> Result<()> {
    let first_listener = TcpListener::bind("127.0.0.1:0").await?;
    let first_origin = format!("http://{}", first_listener.local_addr()?);
    let second_listener = TcpListener::bind("127.0.0.1:0").await?;
    let second_origin = format!("http://{}", second_listener.local_addr()?);
    let calls = Arc::new(AtomicUsize::new(0));
    let first_calls = calls.clone();
    let exact = Arc::new(AtomicUsize::new(0));
    let app = Router::new().fallback(move |request: Request| {
        let calls = first_calls.clone();
        let exact = exact.clone();
        async move {
            calls.fetch_add(1, Ordering::Relaxed);
            let body = to_bytes(request.into_body(), 2048).await.unwrap();
            let form: HashMap<_, _> = form_urlencoded::parse(&body).into_owned().collect();
            let results = match (
                form["fingerprint"].as_str(),
                form["duration"].as_str(),
                form["client"].as_str(),
                form["user"].as_str(),
            ) {
                ("fingerprint-A", "150", "client", "user") => {
                    let id = if exact.fetch_add(1, Ordering::Relaxed) == 0 {
                        FIRST
                    } else {
                        SECOND
                    };
                    vec![recording(0.99, id)]
                }
                ("fingerprint-A", "151", "client", "user")
                | ("fingerprint-B", "150", "client", "user")
                | ("fingerprint-A", "150", "other-client", "user")
                | ("fingerprint-A", "150", "client", "other-user") => {
                    vec![recording(0.99, SECOND)]
                }
                ("low", _, _, _) => vec![recording(0.80, FIRST)],
                ("ambiguous", _, _, _) => vec![recording(0.99, FIRST), recording(0.95, SECOND)],
                ("malformed", _, _, _) => vec![recording(1.10, FIRST)],
                _ => panic!("unexpected lookup"),
            };
            Json(json!({"status": "ok", "results": results}))
        }
    });
    let first = tokio::spawn(async move { axum::serve(first_listener, app).await });
    let app = Router::new()
        .fallback(|| async { Json(json!({"status": "ok", "results": [recording(0.99, SECOND)]})) });
    let second = tokio::spawn(async move { axum::serve(second_listener, app).await });
    let root = tempfile::tempdir()?;
    let mut providers = Providers::with_endpoints(&first_origin, &first_origin, &first_origin)?;
    let store = Store::connect("sqlite::memory:").await?;
    providers.use_cache(store.clone(), root.path().to_owned());
    let job = queued(JobKind::Tag, String::new())?;
    store
        .create_scoped(&job, &crate::application::root_key(root.path())?)
        .await?;
    let telemetry = Telemetry::new(store);
    let track = telemetry.track(&job.id, "song.wav");
    let service = AcoustId::new(&first_origin, "client".into(), "user".into())?;
    let first_id = Some(Uuid::parse_str(FIRST)?);
    let second_id = Some(Uuid::parse_str(SECOND)?);

    for (prefer_cache, expected, hits) in [
        (true, first_id, 0),
        (true, first_id, 1),
        (false, second_id, 0),
        (true, second_id, 1),
    ] {
        let (result, usage) = track
            .scope(providers.lookup_scope(prefer_cache, service.lookup("fingerprint-A", 150)))
            .await;
        assert_eq!(result?, expected);
        assert_eq!(usage.cache_hits, hits);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let stats = telemetry.snapshot(&job.id).await?.expect("job stats");
    assert_eq!((stats.network_requests, stats.cache_hits), (2, 2));
    let [provider] = stats.providers.as_slice() else {
        panic!("expected only AcoustID statistics");
    };
    assert_eq!(provider.provider, Provider::Acoustid);
    assert_eq!((provider.requests, provider.cache_hits), (2, 2));

    for (origin, client, user, fingerprint, duration) in [
        (&first_origin, "client", "user", "fingerprint-A", 151),
        (&first_origin, "client", "user", "fingerprint-B", 150),
        (&first_origin, "other-client", "user", "fingerprint-A", 150),
        (&first_origin, "client", "other-user", "fingerprint-A", 150),
        (&second_origin, "client", "user", "fingerprint-A", 150),
    ] {
        let service = AcoustId::new(origin, client.into(), user.into())?;
        let (result, usage) = providers
            .lookup_scope(true, service.lookup(fingerprint, duration))
            .await;
        assert_eq!(result?, second_id);
        assert_eq!(usage.cache_hits, 0);
    }

    for name in ["low", "ambiguous", "malformed"] {
        for _ in 0..2 {
            let (result, usage) = providers
                .lookup_scope(true, service.lookup(name, 150))
                .await;
            if name == "malformed" {
                assert!(result.is_err());
            } else {
                assert_eq!(result?, None);
            }
            assert_eq!(usage.cache_hits, 0);
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 12);
    first.abort();
    second.abort();
    Ok(())
}
