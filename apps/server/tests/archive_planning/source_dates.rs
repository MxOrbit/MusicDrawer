use std::sync::atomic::{AtomicBool, Ordering};

use musicdrawer::domain::{
    diagnostics::SourceUsage,
    refinement::Catalog,
    source_cache::{Confidence, MatchedSource, SourceLink},
    stats::{JobStatistics, Provider},
    tagging::TagField,
};

use super::*;

const FIRST: &str = "Inbox/Searching/first.wav";
const LAST: &str = "Inbox/Searching/last.wav";
const DATED_FIRST: &str = "Library/Record (2004-03-15)/first.wav";
const DATED_LAST: &str = "Library/Record (2004-03-15)/last.wav";

pub(super) fn musicbrainz_tracks(titles: &[&str]) -> Vec<Value> {
    titles
        .iter()
        .enumerate()
        .map(|(index, title)| {
            json!({
                "position": index + 1,
                "track-count": 1,
                "tracks": [{
                    "position": 1,
                    "title": title,
                    "recording": {
                        "id": format!("ffffffff-ffff-4fff-8fff-{:012x}", index + 1),
                        "title": title,
                        "artist-credit": [{"name": "Track Artist"}]
                    }
                }]
            })
        })
        .collect()
}

struct DateProvider {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    outage: Arc<AtomicBool>,
}

impl DateProvider {
    async fn start(candidate_titles: [&'static str; 2]) -> Result<Self> {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let outage = Arc::new(AtomicBool::new(false));
        let service = Router::new().fallback({
            let requests = requests.clone();
            let outage = outage.clone();
            move |request: Request<Body>| {
                let requests = requests.clone();
                let outage = outage.clone();
                async move {
                    let path = request.uri().path();
                    requests.lock().unwrap().push(path.to_owned());
                    if outage.load(Ordering::Relaxed) {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    if path == "/ws/2/release" {
                        return Json(json!({
                            "count": 1, "offset": 0, "releases": [{"id": RELEASE, "title":"Record"}]
                        }))
                        .into_response();
                    }
                    let Some(id) = path.strip_prefix("/ws/2/release/") else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    let (date, first) = match id {
                        RELEASE => ("2004-03-15", candidate_titles[0]),
                        OTHER_RELEASE => ("2012-01-01", candidate_titles[1]),
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    };
                    Json(json!({
                        "id": id,
                        "title": "Record",
                        "artist-credit": [{"name": "Album Artist"}],
                        "date": date,
                        "media": musicbrainz_tracks(&[first, "Song 2"])
                    }))
                    .into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, service).await });
        Ok(Self {
            base,
            requests,
            outage,
        })
    }

    async fn fixture(&self) -> Result<Fixture> {
        Fixture::with_providers(local_providers(&self.base)?.with_cache_ttl_days(30)).await
    }

    fn paths(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn lookup(directory: &str) -> Value {
    let mut request = archive(directory);
    request["archive_albums"]["directory_template"] = json!("{album} ({date})");
    request["archive_albums"]["lookup_release_date"] = json!(true);
    request
}

async fn stats(fixture: &Fixture, job: &Job) -> Result<JobStatistics> {
    let (status, body) = fixture
        .request("GET", &format!("/api/jobs/{}/stats", job.id), Value::Null)
        .await?;
    ensure!(status == StatusCode::OK, "get job stats: {status} {body}");
    Ok(serde_json::from_value(body)?)
}

async fn assert_album_lookup_stats(
    fixture: &Fixture,
    job: &Job,
    tracks: [&str; 2],
    outcome: LookupOutcome,
    expected: SourceUsage,
    wire_requests: usize,
) -> Result<JobStatistics> {
    for track in tracks {
        let details = fixture.details(job, track).await?;
        let [source] = details.sources.as_slice() else {
            anyhow::bail!("expected exactly one source diagnostic for {track}: {details:?}");
        };
        assert_eq!(source.catalog, Catalog::Musicbrainz);
        assert_eq!(source.outcome, outcome, "{track}: {source:?}");
        assert_eq!(source.usage, expected, "{track}");
    }
    let stats = stats(fixture, job).await?;
    assert_eq!(
        (stats.processed_files, stats.processed_albums),
        (2, Some(1))
    );
    let usage = (
        wire_requests as i64,
        i64::from(expected.cache_hits),
        i64::from(expected.shared_requests),
        i64::from(expected.associations),
    );
    assert_eq!(i64::from(expected.network_requests), usage.0);
    assert_eq!(
        (
            stats.network_requests,
            stats.cache_hits,
            stats.shared_requests,
            stats.associations
        ),
        usage
    );
    let [provider] = stats.providers.as_slice() else {
        anyhow::bail!("expected exactly one provider row: {:?}", stats.providers);
    };
    assert_eq!(provider.provider, Provider::Musicbrainz);
    assert_eq!(
        (
            provider.requests,
            provider.cache_hits,
            provider.shared_requests,
            provider.associations
        ),
        usage
    );
    let failures = i64::from(outcome == LookupOutcome::Failed);
    assert_eq!((provider.failures, provider.rate_limited), (failures, 0));
    assert_eq!(provider.last_failure.is_some(), failures != 0);
    assert_eq!(provider.average_request_ms.is_some(), wire_requests != 0);
    Ok(stats)
}

async fn album(fixture: &Fixture, native: Option<&str>) -> Result<(String, Vec<String>)> {
    write_track(
        &fixture.root.join(FIRST),
        "Record",
        1,
        native,
        None,
        Some("Album Artist"),
    )?;
    write_track(
        &fixture.root.join(LAST),
        "Record",
        2,
        native,
        None,
        Some("Album Artist"),
    )?;
    let selection = fixture.select_files(&[FIRST, LAST]).await?;
    let ids = serde_json::from_value(selection["ids"].clone())?;
    let jobs = fixture.store.list_job_page(0, 1).await?;
    let scan = jobs.first().context("library scan")?;
    let root = fixture
        .store
        .root_key(&scan.id)
        .await?
        .context("library root")?;
    Ok((root, ids))
}

async fn seed_link(
    fixture: &Fixture,
    root: &str,
    file_id: &str,
    album_id: &str,
    confidence: Confidence,
    slot: u32,
) -> Result<()> {
    let (record, version) = fixture
        .store
        .inventory_target(root, file_id)
        .await?
        .context("inventory target")?;
    let media = record.media.context("inventoried media")?;
    let mut link = SourceLink::new(
        MatchedSource {
            catalog: Catalog::Musicbrainz,
            album_id: album_id.into(),
            track_id: Some(format!("position:{}:1", media.disc.context("disc")?)),
            confidence,
        },
        &media,
    );
    link.slot = slot;
    assert!(
        fixture
            .store
            .save_source_link(root, &version, &link)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn member_association_reuses_one_detail_and_binds_only_verified_album_members() -> Result<()>
{
    for seeded in [0, 1, 2] {
        let provider = DateProvider::start(["Song 1", "Song 1"]).await?;
        let fixture = provider.fixture().await?;
        let (root, ids) = album(&fixture, None).await?;
        for id in ids.iter().take(seeded) {
            seed_link(&fixture, &root, id, RELEASE, Confidence::Strict, 0).await?;
        }

        let (job, rows) = fixture.submit(lookup("Inbox")).await?;
        assert_eq!(row(&rows, FIRST).actual_path, DATED_FIRST);
        assert_eq!(row(&rows, LAST).actual_path, DATED_LAST);
        let mut expected = Vec::new();
        if seeded == 0 {
            expected.push("/ws/2/release".to_owned());
        }
        expected.push(format!("/ws/2/release/{RELEASE}"));
        let requests = provider.paths();
        assert_eq!(requests, expected);
        assert_album_lookup_stats(
            &fixture,
            &job,
            [FIRST, LAST],
            LookupOutcome::Found,
            SourceUsage {
                network_requests: expected.len() as u32,
                associations: u32::from(seeded > 0),
                ..Default::default()
            },
            requests.len(),
        )
        .await?;
        for (index, (id, path)) in ids.iter().zip([DATED_FIRST, DATED_LAST]).enumerate() {
            assert_eq!(
                fixture
                    .store
                    .inventory_input(&root, id)
                    .await?
                    .context("moved ID")?
                    .path,
                path
            );
            let links = fixture
                .store
                .source_links(&root, id, Catalog::Musicbrainz)
                .await?;
            let [link] = links.as_slice() else {
                anyhow::bail!("expected one album link: {links:?}")
            };
            assert_eq!(link.matched.album_id, RELEASE);
            assert_eq!(
                link.matched.track_id,
                (index < seeded).then(|| format!("position:{}:1", index + 1))
            );
        }
    }
    Ok(())
}

#[test]
fn archive_reads_persistent_cache_after_restart_and_keeps_its_name_after_failed_refresh()
-> Result<()> {
    let providers_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let provider = providers_runtime.block_on(DateProvider::start(["Song 1", "Song 1"]))?;
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let (temp, cold_job, cold_stats) = runtime()?.block_on(async {
        let fixture = provider.fixture().await?;
        album(&fixture, Some(RELEASE)).await?;
        let (job, rows) = fixture.submit(lookup("Inbox")).await?;
        assert_eq!(row(&rows, FIRST).actual_path, DATED_FIRST);
        let stats = assert_album_lookup_stats(
            &fixture,
            &job,
            [FIRST, LAST],
            LookupOutcome::Found,
            SourceUsage {
                network_requests: 1,
                ..Default::default()
            },
            provider.paths().len(),
        )
        .await?;
        anyhow::Ok((fixture._temp.clone(), job, stats))
    })?;
    let detail = format!("/ws/2/release/{RELEASE}");
    assert_eq!(provider.paths(), std::slice::from_ref(&detail));

    runtime()?.block_on(async {
        let fixture = Fixture::open(temp, local_providers(&provider.base)?).await?;
        assert_eq!(stats(&fixture, &cold_job).await?, cold_stats);
        let before = provider.paths().len();
        let (job, _) = fixture.submit(lookup("Library")).await?;
        assert_eq!(job.unchanged, 2);
        assert_album_lookup_stats(
            &fixture,
            &job,
            [DATED_FIRST, DATED_LAST],
            LookupOutcome::Found,
            SourceUsage {
                cache_hits: 1,
                associations: 1,
                ..Default::default()
            },
            provider.paths().len() - before,
        )
        .await?;
        assert_eq!(provider.paths(), std::slice::from_ref(&detail));

        provider.outage.store(true, Ordering::Relaxed);
        let mut bypass = lookup("Library");
        bypass["archive_albums"]["prefer_cache"] = json!(false);
        let (job, rows) = fixture.submit(bypass).await?;
        assert_eq!(job.unchanged, 2);
        assert_eq!(row(&rows, DATED_FIRST).actual_path, DATED_FIRST);
        assert_album_lookup_stats(
            &fixture,
            &job,
            [DATED_FIRST, DATED_LAST],
            LookupOutcome::Failed,
            SourceUsage {
                network_requests: 1,
                associations: 1,
                ..Default::default()
            },
            provider.paths().len() - before,
        )
        .await?;
        assert_eq!(provider.paths(), [detail.clone(), detail]);
        Ok(())
    })
}

#[tokio::test]
async fn archive_primary_ignores_an_association_for_a_secondary_release() -> Result<()> {
    let provider = DateProvider::start(["Song 1", "Song 1"]).await?;
    let fixture = provider.fixture().await?;
    let (root, ids) = album(&fixture, None).await?;
    seed_link(
        &fixture,
        &root,
        &ids[0],
        OTHER_RELEASE,
        Confidence::Strict,
        1,
    )
    .await?;
    let (job, rows) = fixture.submit(lookup("Inbox")).await?;
    assert_eq!(row(&rows, FIRST).actual_path, DATED_FIRST);
    assert_eq!(
        fixture.details(&job, FIRST).await?.sources[0]
            .usage
            .associations,
        0
    );
    assert_eq!(
        provider.paths(),
        [
            "/ws/2/release".to_owned(),
            format!("/ws/2/release/{RELEASE}")
        ],
    );
    Ok(())
}

#[tokio::test]
async fn competing_album_associations_need_a_unique_verified_edition() -> Result<()> {
    let provider = DateProvider::start(["Song 1", "Song 1"]).await?;
    let fixture = provider.fixture().await?;
    let (root, ids) = album(&fixture, None).await?;
    seed_link(&fixture, &root, &ids[0], RELEASE, Confidence::Strict, 0).await?;
    seed_link(
        &fixture,
        &root,
        &ids[1],
        OTHER_RELEASE,
        Confidence::Strict,
        0,
    )
    .await?;
    let mut request = lookup("Inbox");
    request["archive_albums"]["catalogs"] = json!(["musicbrainz", "qqmusic"]);
    let (job, rows) = fixture.submit(request).await?;
    assert_eq!(row(&rows, FIRST).actual_path, "Library/Record/first.wav");
    assert_eq!(
        provider.paths(),
        [
            format!("/ws/2/release/{RELEASE}"),
            format!("/ws/2/release/{OTHER_RELEASE}"),
            "/soso/fcgi-bin/client_search_cp".to_owned(),
        ],
    );
    let details = fixture.details(&job, FIRST).await?;
    assert_eq!(details.sources[0].outcome, LookupOutcome::NoMatch);
    assert_eq!(
        details.sources[0].reason.as_deref(),
        Some("ambiguous_match")
    );
    assert_eq!(details.sources[0].usage.associations, 2);
    assert_eq!(details.sources[1].catalog, Catalog::Qqmusic);
    for (id, expected) in ids.iter().zip([RELEASE, OTHER_RELEASE]) {
        let links = fixture
            .store
            .source_links(&root, id, Catalog::Musicbrainz)
            .await?;
        assert_eq!(links.len(), 1, "{links:?}");
        assert_eq!(links[0].matched.album_id, expected);
    }
    Ok(())
}

#[tokio::test]
async fn artist_disagreement_needs_independent_edition_evidence_before_lookup() -> Result<()> {
    for release in [None, Some(RELEASE)] {
        let provider = DateProvider::start(["Song 1", "Song 2"]).await?;
        let fixture = provider.fixture().await?;
        for (path, disc, credit) in [(FIRST, 1, "Credit A"), (LAST, 2, "Credit B")] {
            write_track(
                &fixture.root.join(path),
                "Record",
                disc,
                release,
                None,
                Some(credit),
            )?;
        }
        let before = fs::read(fixture.root.join(FIRST))?;
        let mut request = archive("Inbox");
        request["archive_albums"]["directory_template"] = json!("Custom/{album_artist}/{album}");
        let (job, rows) = fixture.submit(request).await?;
        if release.is_some() {
            assert_eq!((job.updated, job.skipped), (2, 0), "{rows:?}");
            assert_eq!(provider.paths(), [format!("/ws/2/release/{RELEASE}")]);
            let target = "Library/Custom/Album Artist/Record/first.wav";
            assert_eq!(row(&rows, FIRST).actual_path, target);
            assert_eq!(fs::read(fixture.root.join(target))?, before);
            let details = fixture.details(&job, FIRST).await?;
            assert_eq!(details.sources[0].fields, [TagField::AlbumArtist]);
            assert_eq!(details.sources[0].confidence, Some(Confidence::Strict));

            provider.outage.store(true, Ordering::Relaxed);
            let mut retry = archive("Library");
            retry["archive_albums"]["directory_template"] = json!("Custom/{album_artist}/{album}");
            retry["archive_albums"]["prefer_cache"] = json!(false);
            let (job, rows) = fixture.submit(retry).await?;
            assert_eq!(job.unchanged, 2, "{rows:?}");
            assert_eq!(row(&rows, target).actual_path, target);
            let details = fixture.details(&job, target).await?;
            assert_eq!(details.sources[0].outcome, LookupOutcome::Failed);
        } else {
            assert_eq!(job.skipped, 2);
            assert_reason(row(&rows, FIRST), "album_mixed_releases");
            assert!(provider.paths().is_empty());
            let stats = stats(&fixture, &job).await?;
            assert_eq!(
                (stats.processed_files, stats.processed_albums),
                (2, Some(1))
            );
            assert_eq!(stats.network_requests, 0);
            assert!(stats.providers.is_empty());
            assert_eq!(fs::read(fixture.root.join(FIRST))?, before);
        }
    }
    Ok(())
}

#[tokio::test]
async fn known_local_date_does_not_trigger_a_search_for_an_unused_artist() -> Result<()> {
    let provider = DateProvider::start(["Song 1", "Song 2"]).await?;
    let fixture = provider.fixture().await?;
    write_track(
        &fixture.root.join(FIRST),
        "Record",
        1,
        Some(RELEASE),
        Some((ItemKey::ReleaseDate, "2004-03")),
        None,
    )?;
    let (job, rows) = fixture.submit(lookup("Inbox")).await?;
    assert_eq!(job.updated, 1);
    assert_eq!(
        row(&rows, FIRST).actual_path,
        "Library/Record (2004-03)/first.wav"
    );
    assert!(provider.paths().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_relaxed_link_cannot_use_its_embedded_mbid_as_strict_proof() -> Result<()> {
    for (first_track, outcome) in [
        ("Other Song", Confidence::Relaxed),
        ("Song 1", Confidence::Strict),
    ] {
        let provider = DateProvider::start([first_track, "Song 1"]).await?;
        let fixture = provider.fixture().await?;
        let (root, ids) = album(&fixture, Some(RELEASE)).await?;
        seed_link(&fixture, &root, &ids[0], RELEASE, Confidence::Relaxed, 0).await?;
        let (_, rows) = fixture.submit(lookup("Inbox")).await?;
        let first = row(&rows, FIRST);
        let links = fixture
            .store
            .source_links(&root, &ids[0], Catalog::Musicbrainz)
            .await?;
        assert_eq!(links.len(), 1, "{links:?}");
        assert_eq!(links[0].matched.confidence, outcome);
        let detail = format!("/ws/2/release/{RELEASE}");
        if outcome == Confidence::Strict {
            assert_eq!(first.actual_path, DATED_FIRST);
            assert_eq!(provider.paths(), [detail]);
        } else {
            assert_eq!(first.actual_path, "Library/Record/first.wav");
            assert_eq!(provider.paths(), [detail, "/ws/2/release".to_owned()]);
            assert!(
                fixture
                    .store
                    .source_links(&root, &ids[1], Catalog::Musicbrainz)
                    .await?
                    .is_empty()
            );
        }
    }
    Ok(())
}
