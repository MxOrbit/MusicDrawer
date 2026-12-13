use std::collections::BTreeMap;

use crate::domain::media::Media;

use super::*;

fn local_track(title: &str, disc: u32) -> Media {
    Media {
        title: Some(title.into()),
        artist: Some("Various Artists".into()),
        disc: Some(disc),
        track: Some(1),
        ..Default::default()
    }
}

fn mb_track(title: &str, position: u32) -> Value {
    json!({"position": position, "title": title, "recording": {
        "id": RECORDING, "title": title, "first-release-date": "1984-01-01",
        "artist-credit": [{"name": "Various Artists"}]
    }})
}

#[tokio::test]
async fn verified_musicbrainz_id_reads_only_the_release_date() {
    for (date, name, expected) in [
        (" 2004-06 ", "catalog collection", Some("2004-06")),
        ("2004", "Catalog Collection", Some("2004")),
        ("2003-02-29", "Catalog Collection", None),
        ("2004-02-29/extra", "Catalog Collection", None),
        ("0000-01-01", "Catalog Collection", None),
        ("2004-02-29", "Wrong edition", None),
    ] {
        let fixture = Fixture::serve(move |request| {
            assert_eq!(request.uri().path(), format!("/ws/2/release/{RELEASE}"));
            Json(
                json!({"id": RELEASE, "title": "Catalog Collection", "date": date,
                    "release-group": {"first-release-date": "1984-01-01"}
                }),
            )
            .into_response()
        })
        .await;
        let actual = fixture
            .providers()
            .album_release_date(
                Catalog::Musicbrainz,
                name,
                None,
                &[],
                Some(RELEASE),
                &BTreeMap::from([(RELEASE.into(), false)]),
            )
            .await
            .unwrap();
        assert_eq!(
            actual.and_then(|matched| matched.date).as_deref(),
            expected,
            "{date:?} / {name}"
        );
    }
}

#[tokio::test]
async fn musicbrainz_checks_all_editions_and_the_complete_numbered_tracklist() {
    for (first_position, first_artist, second_count, expected) in [
        (2, "Various Artists", 1, Some("2004-02-29")),
        (1, "Different Artist", 1, Some("2004-02-29")),
        (1, "Various Artists", 1, None),
        (2, "Various Artists", 2, None),
    ] {
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let fixture = Fixture::serve(move |request| {
            count.fetch_add(1, Ordering::Relaxed);
            let url = url(&request);
            let path = url.path();
            if path == "/ws/2/release" {
                let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(query["query"], r#"release:"Catalog Collection""#);
                assert_eq!(query["offset"], "0");
                return Json(json!({"count": 2, "offset": 0,
                    "releases": [mb_edition(RELEASE), mb_edition(OTHER_RELEASE)]
                }))
                .into_response();
            }
            let id = path.strip_prefix("/ws/2/release/").unwrap();
            assert!([RELEASE, OTHER_RELEASE].contains(&id));
            let other = id == OTHER_RELEASE;
            let mut release = mb_edition(id);
            release["date"] = if other {
                json!("2004-02-29")
            } else {
                Value::Null
            };
            if !other {
                release["artist-credit"] = json!([{"name": first_artist}]);
            }
            release["media"] = json!([
                {"position": 1, "track-count": 1, "tracks": [mb_track("First", 1)]},
                {"position": 2, "track-count": if other { second_count } else { 1 },
                 "tracks": [mb_track("Last", if other { 1 } else { first_position })]}
            ]);
            Json(release).into_response()
        })
        .await;
        let actual = fixture
            .providers()
            .album_release_date(
                Catalog::Musicbrainz,
                "Catalog Collection",
                Some("Various Artists"),
                &[local_track("Last", 2), local_track("First", 1)],
                None,
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(actual.and_then(|matched| matched.date).as_deref(), expected);
        assert_eq!(requests.load(Ordering::Relaxed), 3);
    }
}

#[tokio::test]
async fn musicbrainz_skips_truncated_duplicate_and_over_budget_searches() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let fixture = Fixture::serve(move |request| {
        let first = mb_edition(RELEASE);
        let (total, releases) = match count.fetch_add(1, Ordering::Relaxed) {
            0 => (101, vec![first]),
            1 => (2, vec![first.clone(), first]),
            _ => (
                9,
                (1..=9)
                    .map(|id| mb_edition(&Uuid::from_u128(id).to_string()))
                    .collect(),
            ),
        };
        assert_eq!(request.uri().path(), "/ws/2/release");
        Json(json!({"count": total, "offset": 0, "releases": releases})).into_response()
    })
    .await;
    let providers = fixture.providers();
    for _ in 0..3 {
        assert!(
            providers
                .album_release_date(
                    Catalog::Musicbrainz,
                    "Catalog Collection",
                    Some("Various Artists"),
                    &[local_track("First", 1)],
                    None,
                    &BTreeMap::new(),
                )
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(requests.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn discogs_single_uses_its_own_id_and_only_the_edition_detail() {
    let fixture = Fixture::serve(|request| {
        let url = url(&request);
        match url.path() {
            "/database/search" => {
                assert_eq!(
                    url.query_pairs()
                        .find(|(name, _)| name == "release_title")
                        .unwrap()
                        .1,
                    "A Single"
                );
                Json(json!({"pagination": {"page": 1, "pages": 1, "items": 1},
                    "results": [{"id": 42, "type": "release", "title": "Various Artists - A Single",
                        "year": "1984"}]
                }))
                .into_response()
            }
            "/releases/42" => Json(json!({"id": 42, "title": "A Single",
                "released": "2002-06-00", "artists": [{"name": "Various Artists"}],
                "tracklist": [{"type_": "track", "title": "First", "position": "1",
                    "artists": [{"name": "Various Artists"}]}]
            }))
            .into_response(),
            path => panic!("unexpected path {path}"),
        }
    })
    .await;
    let result = fixture
        .authenticated()
        .album_release_date(
            Catalog::Discogs,
            "A Single",
            None,
            &[local_track("First", 1)],
            None,
            &BTreeMap::new(),
        )
        .await
        .unwrap();
    let matched = result.unwrap();
    assert_eq!(matched.album_id, "42");
    assert_eq!(matched.date.as_deref(), Some("2002-06"));
}
