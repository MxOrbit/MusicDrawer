use std::collections::HashMap;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::IntoResponse,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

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
