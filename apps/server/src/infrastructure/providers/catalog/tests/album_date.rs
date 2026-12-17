use std::collections::BTreeMap;

use crate::domain::{
    media::Media,
    source_cache::Confidence,
    tagging::{AMBIGUOUS_MATCH, INSUFFICIENT_EVIDENCE, MatchMode, NO_MATCH},
};

use super::*;

fn query<'a>(tracks: &'a [Media], hints: &'a BTreeMap<String, bool>) -> AlbumQuery<'a> {
    AlbumQuery {
        title: "Catalog Collection",
        artist: Some("Various Artists"),
        date: None,
        tracks,
        verified: None,
        native_release: false,
        hints,
        mode: MatchMode::Strict,
    }
}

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
async fn verified_musicbrainz_id_can_supply_a_release_date_without_a_track_table() {
    for (date, name, expected) in [
        (" 2004-06 ", "catalog collection", Some("2004-06")),
        ("2004", "Catalog Collection", Some("2004")),
        ("2003-02-29", "Catalog Collection", None),
        ("2004-02-29/extra", "Catalog Collection", None),
        ("0000-01-01", "Catalog Collection", None),
        ("2004-02-29", "Wrong edition", None),
    ] {
        let fixture = Fixture::serve(move |request| {
            if name == "Wrong edition" && request.uri().path() == "/ws/2/release" {
                return Json(json!({"count": 0, "offset": 0, "releases": []})).into_response();
            }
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
            .album_info(
                Catalog::Musicbrainz,
                AlbumQuery {
                    title: name,
                    artist: Some("A wrong local artist"),
                    date: Some("1984"),
                    tracks: &[local_track("First", 1)],
                    verified: Some((RELEASE, Confidence::Strict)),
                    native_release: true,
                    hints: &BTreeMap::from([(RELEASE.into(), false)]),
                    mode: MatchMode::Strict,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            actual
                .as_ref()
                .ok()
                .and_then(|matched| matched.date.as_deref()),
            expected,
            "{date:?} / {name}"
        );
        if name != "Wrong edition" {
            let actual = actual.unwrap();
            assert_eq!(actual.album_id, RELEASE);
            assert_eq!(actual.confidence, Confidence::Strict);
            assert_eq!(actual.matched_tracks, [0]);
            assert!(actual.table().is_none());
        }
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
            .album_info(
                Catalog::Musicbrainz,
                AlbumQuery {
                    tracks: &[local_track("Last", 2), local_track("First", 1)],
                    ..query(&[], &BTreeMap::new())
                },
            )
            .await
            .unwrap();
        assert_eq!(
            actual.ok().and_then(|matched| matched.date).as_deref(),
            expected
        );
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
                .album_info(
                    Catalog::Musicbrainz,
                    query(&[local_track("First", 1)], &BTreeMap::new()),
                )
                .await
                .unwrap()
                .is_err()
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
        .album_info(
            Catalog::Discogs,
            AlbumQuery {
                title: "A Single",
                artist: None,
                ..query(&[local_track("First", 1)], &BTreeMap::new())
            },
        )
        .await
        .unwrap();
    let matched = result.unwrap();
    assert_eq!(matched.album_id, "42");
    assert_eq!(matched.date.as_deref(), Some("2002-06"));
}

fn edition(id: &str, title: &str, date: &str, tracks: &[&str]) -> Value {
    let mut release = mb_edition(id);
    release["title"] = json!(title);
    release["date"] = json!(date);
    release["media"] = json!(
        tracks
            .iter()
            .enumerate()
            .map(|(index, title)| {
                json!({"position": index + 1, "track-count": 1, "tracks": [mb_track(title, 1)]})
            })
            .collect::<Vec<_>>()
    );
    release
}

async fn editions(releases: [Value; 2], reversed: bool) -> Fixture {
    Fixture::serve(move |request| match request.uri().path() {
        "/ws/2/release" => {
            let mut summaries = releases
                .each_ref()
                .map(|release| json!({"id": release["id"], "title": release["title"]}));
            if reversed {
                summaries.reverse();
            }
            Json(json!({"count": summaries.len(), "offset": 0, "releases": summaries}))
                .into_response()
        }
        path => {
            let id = path
                .strip_prefix("/ws/2/release/")
                .expect("release detail path");
            let detail = releases
                .iter()
                .find(|release| release["id"] == id)
                .expect("fixture release ID");
            Json(detail.clone()).into_response()
        }
    })
    .await
}

#[tokio::test]
async fn normalized_strict_title_artists_date_and_positions_discriminate_editions() {
    let tracks = [local_track("Last", 2), local_track("First", 1)];
    let hints = BTreeMap::new();
    let mut correct = edition(
        RELEASE,
        "Catalog Collection",
        "2004-02-29",
        &["First", "Last"],
    );
    correct["artist-credit"] = json!([{"name":"Band & Guest"}]);
    let mut reissue = correct.clone();
    reissue["id"] = json!(OTHER_RELEASE);
    reissue["date"] = json!("2004-03");
    let fixture = editions([correct, reissue], true).await;
    let providers = fixture.providers();
    let query = AlbumQuery {
        title: "Ｃａｔａｌｏｇ  Ｃｏｌｌｅｃｔｉｏｎ",
        artist: Some("ＢＡＮＤ × Guest"),
        mode: MatchMode::Relaxed,
        ..query(&tracks, &hints)
    };
    assert_eq!(
        providers
            .album_info(Catalog::Musicbrainz, query)
            .await
            .unwrap(),
        Err(AMBIGUOUS_MATCH)
    );
    let matched = providers
        .album_info(
            Catalog::Musicbrainz,
            AlbumQuery {
                date: Some("2004/02"),
                ..query
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(matched.album_id, RELEASE);
    assert_eq!(matched.confidence, Confidence::Strict);
    assert_eq!(matched.title, "Catalog Collection");
    assert_eq!(matched.artist.as_deref(), Some("Band & Guest"));
    assert_eq!(matched.date.as_deref(), Some("2004-02-29"));
    assert_eq!(matched.matched_tracks, [0, 1]);
    assert!(matched.table().is_some());
}

#[tokio::test]
async fn relaxed_requires_a_clear_winner_and_confirms_only_matching_tracks() {
    let tracks = [
        local_track("Last", 3),
        local_track("Middle", 2),
        local_track("First", 1),
    ];
    let hints = BTreeMap::new();
    let query = AlbumQuery {
        mode: MatchMode::Relaxed,
        ..query(&tracks, &hints)
    };
    for reversed in [false, true] {
        let fixture = editions(
            [
                edition(
                    RELEASE,
                    "Catalog Collecton",
                    "2004",
                    &["First", "Alternate", "Last"],
                ),
                edition(
                    OTHER_RELEASE,
                    "Catalog Collection",
                    "2012",
                    &["First", "Alternate", "Ending"],
                ),
            ],
            reversed,
        )
        .await;
        let matched = fixture
            .providers()
            .album_info(Catalog::Musicbrainz, query)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.album_id, RELEASE);
        assert_eq!(matched.confidence, Confidence::Relaxed);
        assert_eq!(matched.matched_tracks, [0, 2]);
        assert!(matched.table().is_some());
    }
    let fixture = editions(
        [
            edition(
                RELEASE,
                "Catalog Collecton",
                "2004",
                &["First", "Alternate", "Last"],
            ),
            edition(
                OTHER_RELEASE,
                "Catalog Collection",
                "2012",
                &["First", "Bonus", "Last"],
            ),
        ],
        false,
    )
    .await;
    assert_eq!(
        fixture
            .providers()
            .album_info(Catalog::Musicbrainz, query)
            .await
            .unwrap(),
        Err(AMBIGUOUS_MATCH)
    );
}

#[tokio::test]
async fn strict_wins_before_a_plausible_relaxed_edition() {
    let tracks = [local_track("First", 1), local_track("Last", 2)];
    let fixture = editions(
        [
            edition(
                OTHER_RELEASE,
                "Catalog Collection",
                "2012",
                &["First", "Last", "Bonus"],
            ),
            edition(RELEASE, "Catalog Collection", "2004", &["First", "Last"]),
        ],
        false,
    )
    .await;
    let matched = fixture
        .providers()
        .album_info(
            Catalog::Musicbrainz,
            AlbumQuery {
                mode: MatchMode::Relaxed,
                ..query(&tracks, &BTreeMap::new())
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(matched.album_id, RELEASE);
    assert_eq!(matched.confidence, Confidence::Strict);
    assert_eq!(matched.matched_tracks, [0, 1]);
}

#[tokio::test]
async fn old_relaxed_evidence_can_be_reused_or_independently_upgraded() {
    let fixture = Fixture::serve(|request| {
        assert_eq!(request.uri().path(), format!("/ws/2/release/{RELEASE}"));
        Json(edition(RELEASE, "Catalog Collection", "2004", &["First"])).into_response()
    })
    .await;
    let tracks = [local_track("First", 1)];
    let hints = BTreeMap::from([(RELEASE.to_owned(), true)]);
    let providers = fixture.providers();
    for (confidence, mode, actual) in [
        (Confidence::Manual, MatchMode::Strict, Confidence::Manual),
        (Confidence::Strict, MatchMode::Relaxed, Confidence::Strict),
        (Confidence::Relaxed, MatchMode::Relaxed, Confidence::Relaxed),
        (Confidence::Relaxed, MatchMode::Strict, Confidence::Strict),
    ] {
        let (matched, usage) = providers
            .lookup_scope(
                true,
                providers.album_info(
                    Catalog::Musicbrainz,
                    AlbumQuery {
                        verified: Some((RELEASE, confidence)),
                        mode,
                        ..query(&tracks, &hints)
                    },
                ),
            )
            .await;
        let matched = matched.unwrap().unwrap();
        assert_eq!(matched.confidence, actual);
        assert_eq!(matched.matched_tracks, [0]);
        assert!(matched.table().is_some());
        assert_eq!(usage.associations, 1);
        assert_eq!(usage.network_requests, 1);
    }
}

#[tokio::test]
async fn stale_id_is_checked_once_then_search_can_find_another_edition() {
    let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = paths.clone();
    let fixture = Fixture::serve(move |request| {
        let path = request.uri().path();
        calls.lock().unwrap().push(path.to_owned());
        if path == "/ws/2/release" {
            return Json(json!({"count": 2, "offset": 0,
                "releases": [mb_edition(RELEASE), mb_edition(OTHER_RELEASE)]
            }))
            .into_response();
        }
        let id = path.strip_prefix("/ws/2/release/").unwrap();
        let track = if id == RELEASE {
            "Different Song"
        } else {
            "First"
        };
        Json(edition(id, "Catalog Collection", "2004", &[track])).into_response()
    })
    .await;
    let providers = fixture.providers();
    let tracks = [local_track("First", 1)];
    let hints = BTreeMap::from([(RELEASE.to_owned(), true)]);
    let query = AlbumQuery {
        verified: Some((RELEASE, Confidence::Relaxed)),
        ..query(&tracks, &hints)
    };
    let matched = providers
        .album_info(Catalog::Musicbrainz, query)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(matched.album_id, OTHER_RELEASE);
    assert_eq!(matched.confidence, Confidence::Strict);
    assert_eq!(
        *paths.lock().unwrap(),
        [
            format!("/ws/2/release/{RELEASE}"),
            "/ws/2/release".to_owned(),
            format!("/ws/2/release/{OTHER_RELEASE}")
        ]
    );

    paths.lock().unwrap().clear();
    let hints = BTreeMap::from([(RELEASE.to_owned(), true), (OTHER_RELEASE.to_owned(), true)]);
    let matched = providers
        .album_info(
            Catalog::Musicbrainz,
            AlbumQuery {
                verified: Some((RELEASE, Confidence::Manual)),
                hints: &hints,
                ..query
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(matched.album_id, OTHER_RELEASE);
    assert_eq!(matched.confidence, Confidence::Strict);
    assert_eq!(
        *paths.lock().unwrap(),
        [
            format!("/ws/2/release/{RELEASE}"),
            format!("/ws/2/release/{OTHER_RELEASE}")
        ]
    );
}

#[tokio::test]
async fn an_incomplete_competing_detail_vetoes_relaxed_results() {
    let mut incomplete = edition(
        OTHER_RELEASE,
        "Catalog Collection",
        "2012",
        &["First", "Last"],
    );
    incomplete["media"][1]["track-count"] = json!(9);
    let fixture = editions(
        [
            edition(RELEASE, "Catalog Collection", "2004", &["First", "Last"]),
            incomplete,
        ],
        false,
    )
    .await;
    assert_eq!(
        fixture
            .providers()
            .album_info(
                Catalog::Musicbrainz,
                AlbumQuery {
                    mode: MatchMode::Relaxed,
                    ..query(&[local_track("First", 1)], &BTreeMap::new())
                }
            )
            .await
            .unwrap(),
        Err(INSUFFICIENT_EVIDENCE)
    );
}

#[tokio::test]
async fn known_wrong_positions_cannot_match_in_relaxed_mode() {
    let fixture = editions(
        [
            edition(RELEASE, "Catalog Collection", "2004", &["Last", "First"]),
            edition(
                OTHER_RELEASE,
                "Catalog Collection",
                "2012",
                &["Different Song"],
            ),
        ],
        false,
    )
    .await;
    assert_eq!(
        fixture
            .providers()
            .album_info(
                Catalog::Musicbrainz,
                AlbumQuery {
                    mode: MatchMode::Relaxed,
                    ..query(
                        &[local_track("First", 1), local_track("Last", 2)],
                        &BTreeMap::new()
                    )
                }
            )
            .await
            .unwrap(),
        Err(NO_MATCH)
    );
}

#[tokio::test]
async fn a_fuzzy_title_needs_relaxed_confidence_unless_the_native_id_confirms_it() {
    let tracks = [local_track("First", 1)];
    let matching = edition(RELEASE, "Catalog Collecton", "2004", &["First"]);
    for strict_track in ["First", "Different Song"] {
        let fixture = editions(
            [
                matching.clone(),
                edition(OTHER_RELEASE, "Catalog Collection", "2012", &[strict_track]),
            ],
            false,
        )
        .await;
        let providers = fixture.providers();
        let hints = BTreeMap::from([(RELEASE.to_owned(), true)]);
        let query = AlbumQuery {
            verified: Some((RELEASE, Confidence::Strict)),
            mode: MatchMode::Relaxed,
            ..query(&tracks, &hints)
        };
        let matched = providers
            .album_info(Catalog::Musicbrainz, query)
            .await
            .unwrap()
            .unwrap();
        let (id, confidence) = if strict_track == "First" {
            (OTHER_RELEASE, Confidence::Strict)
        } else {
            (RELEASE, Confidence::Relaxed)
        };
        assert_eq!(
            (matched.album_id.as_str(), matched.confidence),
            (id, confidence)
        );
        assert_eq!(matched.matched_tracks, [0]);
    }

    let fixture = Fixture::serve(move |request| {
        assert_eq!(request.uri().path(), format!("/ws/2/release/{RELEASE}"));
        Json(matching.clone()).into_response()
    })
    .await;
    let hints = BTreeMap::from([(RELEASE.to_owned(), false)]);
    let matched = fixture
        .providers()
        .album_info(
            Catalog::Musicbrainz,
            AlbumQuery {
                verified: Some((RELEASE, Confidence::Strict)),
                native_release: true,
                mode: MatchMode::Relaxed,
                ..query(&tracks, &hints)
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(matched.confidence, Confidence::Strict);
    assert_eq!(matched.album_id, RELEASE);
}

#[tokio::test]
async fn an_edition_with_missing_songs_beats_one_with_contradictory_positions() {
    let tracks = [
        local_track("First", 1),
        local_track("Middle", 2),
        local_track("Last", 3),
        local_track("Fourth", 4),
    ];
    let wrong = edition(
        RELEASE,
        "Catalog Collection",
        "2004",
        &["First", "Middle", "Fourth", "Last"],
    );
    let omitted = edition(
        OTHER_RELEASE,
        "Catalog Collection",
        "2012",
        &["First", "Middle", "Unrelated"],
    );
    let fixture = editions([wrong, omitted], false).await;
    let matched = fixture
        .providers()
        .album_info(
            Catalog::Musicbrainz,
            AlbumQuery {
                mode: MatchMode::Relaxed,
                ..query(&tracks, &BTreeMap::new())
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(matched.album_id, OTHER_RELEASE);
    assert_eq!(matched.confidence, Confidence::Relaxed);
    assert_eq!(matched.matched_tracks, [0, 1]);
}

#[tokio::test]
async fn native_musicbrainz_subset_reuses_id_with_or_without_a_saved_strict_link() {
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = requests.clone();
    let fixture = Fixture::serve(move |request| {
        calls.fetch_add(1, Ordering::Relaxed);
        if request.uri().path() == "/ws/2/release" {
            return Json(json!({"count": 1, "offset": 0, "releases": [mb_edition(RELEASE)]}))
                .into_response();
        }
        assert_eq!(request.uri().path(), format!("/ws/2/release/{RELEASE}"));
        Json(edition(
            RELEASE,
            "Catalog Collection",
            "2004",
            &["First", "Last"],
        ))
        .into_response()
    })
    .await;
    let providers = fixture.providers();
    let tracks = [local_track("First", 1)];
    for saved in [false, true] {
        let hints = BTreeMap::from([(RELEASE.to_owned(), saved)]);
        let matched = providers
            .album_info(
                Catalog::Musicbrainz,
                AlbumQuery {
                    verified: Some((RELEASE, Confidence::Strict)),
                    native_release: true,
                    ..query(&tracks, &hints)
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.confidence, Confidence::Strict);
        assert_eq!(matched.date.as_deref(), Some("2004"));
        assert_eq!(matched.matched_tracks, [0]);
        assert_eq!(
            matched.table(),
            crate::domain::matching::TrackTable::from_rows(
                [
                    (
                        Some(1),
                        Some(1),
                        Some("First"),
                        Some("various artists".to_owned())
                    ),
                    (
                        Some(2),
                        Some(1),
                        Some("Last"),
                        Some("various artists".to_owned())
                    )
                ]
                .into_iter()
            )
        );
    }
    assert_eq!(requests.load(Ordering::Relaxed), 2);

    let hints = BTreeMap::from([(RELEASE.to_owned(), true)]);
    let saved = AlbumQuery {
        verified: Some((RELEASE, Confidence::Strict)),
        ..query(&tracks, &hints)
    };
    assert_eq!(
        providers
            .album_info(Catalog::Musicbrainz, saved)
            .await
            .unwrap(),
        Err(NO_MATCH)
    );

    for conflict in [local_track("First", 2), local_track("First", 3)] {
        assert_eq!(
            providers
                .album_info(
                    Catalog::Musicbrainz,
                    AlbumQuery {
                        tracks: &[conflict],
                        native_release: true,
                        ..saved
                    }
                )
                .await
                .unwrap(),
            Err(NO_MATCH)
        );
    }
}
