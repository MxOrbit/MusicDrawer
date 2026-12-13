use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Json, Router, http::HeaderMap, routing::get};
use serde_json::json;
use tokio::net::TcpListener;

use super::*;
use crate::infrastructure::{
    providers::Providers,
    storage::{SourceCacheKind, Store},
};

#[tokio::test]
async fn only_complete_releases_are_cached_within_one_authorization_partition() -> Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = Router::new().route(
        "/releases/17",
        get({
            let requests = requests.clone();
            move |headers: HeaderMap| async move {
                let request = requests.fetch_add(1, Ordering::SeqCst);
                let title = match headers["authorization"].to_str().unwrap() {
                    "Discogs token=first-access" => "First",
                    "Discogs token=second-access" => "Second",
                    _ => panic!("unexpected authorization"),
                };
                let tracks = if request == 0 {
                    json!([])
                } else {
                    json!([{"type_": "track", "title": "Intro", "position": "A1"}])
                };
                Json(json!({
                    "id": 17, "title": title, "tracklist": tracks,
                    "images": [{"uri": "https://example.invalid/image?sig=private"}]
                }))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let first = Discogs::new(&base, "first-access".into())?;
    let second = Discogs::new(&base, "second-access".into())?;
    let mut providers = Providers::new()?;
    let store = Store::connect("sqlite::memory:").await?;
    providers.use_cache(store.clone(), std::env::temp_dir());
    let (result, usage) = providers
        .lookup_scope(true, async {
            assert!(
                first
                    .detail(&providers.http, 17)
                    .await?
                    .unwrap()
                    .tracks
                    .is_empty()
            );
            for (provider, expected) in [(&first, "First"), (&second, "Second"), (&first, "First")]
            {
                let detail = provider.detail(&providers.http, 17).await?.unwrap();
                assert_eq!(detail.release.title, expected);
                assert_eq!(detail.tracks[0].title.as_deref(), Some("Intro"));
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
    server.abort();
    result?;
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(usage.cache_hits, 1);
    let key = first.detail_key(17);
    let entry = store
        .source_cache_get(SourceCacheKind::Metadata, &key, 0)
        .await?
        .unwrap();
    assert!(!key.contains("first-access"));
    let stored = entry.payload.to_string();
    assert!(!stored.contains("first-access"));
    assert!(!stored.contains("sig=private"));
    Ok(())
}
