use std::{
    collections::BTreeSet,
    fs::{self, Permissions},
    io::Cursor,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use musicdrawer::{
    application::Application,
    domain::{
        cleanup::{
            CleanupCandidate, CleanupCategory, CleanupEntry, CleanupFindingKind, CleanupLink,
            CleanupPreviewKind, CleanupStatus,
        },
        jobs::{Job, JobKind, JobStatus},
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALL_CATEGORIES: [CleanupCategory; 8] = [
    CleanupCategory::EmptyDirectory,
    CleanupCategory::InvalidSymlink,
    CleanupCategory::TemporaryArtifact,
    CleanupCategory::OrphanLyrics,
    CleanupCategory::OrphanAlbumAttachments,
    CleanupCategory::SystemClutter,
    CleanupCategory::EmptySidecarLyrics,
    CleanupCategory::EmptyEmbeddedLyrics,
];
const ACTUAL_LYRIC: &str = "[00:01.00]实际歌词\n";
const EMPTY_LYRIC: &str = "[ti:Lonely]\n[00:12.00]\n";
const CUE: &[u8] =
    b"FILE \"disc.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Gone\"\n    INDEX 01 00:00:00\n";

#[derive(Deserialize)]
struct Page {
    items: Vec<CleanupCandidate>,
    total: i64,
    summary: Summary,
}

#[derive(Deserialize)]
struct Summary {
    pending: i64,
    needs_confirmation: i64,
    scan_issues: i64,
    bytes: i64,
    unknown_bytes: i64,
}

#[derive(Deserialize)]
struct MemberPage {
    items: Vec<CleanupEntry>,
    total: i64,
}

#[derive(Deserialize)]
struct Selection {
    ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Preview {
    Lyrics {
        text: String,
    },
    Cover {
        mime: String,
        data: String,
    },
    Symlink {
        link: CleanupLink,
        finding: Option<CleanupFindingKind>,
    },
    EmbeddedLyrics,
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        fs::create_dir_all(root.join("Inbox"))?;
        let url = format!("sqlite://{}", base.join("jobs.db").display());
        let store = Store::connect(&url).await?;
        let loopback = "http://127.0.0.1:0";
        let providers = Providers::with_endpoints(loopback, loopback, loopback)?
            .with_qqmusic(loopback)?
            .with_netease(loopback)?
            .with_kugou(loopback)?
            .with_migu(loopback)?
            .with_kuwo(loopback)?;
        let app = router(
            Application::start_with_file_busy_timeout(
                root.clone(),
                store,
                providers,
                Duration::from_secs(2),
            ),
            base.join("web"),
        );
        Ok(Self {
            _temp: temp,
            root,
            app,
        })
    }

    fn dir(&self, path: &str) -> Result<()> {
        fs::create_dir_all(self.root.join(path))?;
        Ok(())
    }

    fn write(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().context("missing fixture parent")?)?;
        fs::write(path, bytes)?;
        Ok(())
    }

    fn wav(&self, path: &str) -> Result<()> {
        let audio = [0_u8; 160];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36_u32 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(8_000_u32.to_le_bytes());
        wave.extend(16_000_u32.to_le_bytes());
        wave.extend(2_u16.to_le_bytes());
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        self.write(path, &wave)
    }

    fn symlink(&self, target: &str, link: &str) -> Result<()> {
        let link = self.root.join(link);
        fs::create_dir_all(link.parent().context("missing link parent")?)?;
        symlink(target, link)?;
        Ok(())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut request = Request::builder().method(method).uri(path);
        let body = if let Some(body) = body {
            request = request.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&body)?)
        } else {
            Body::empty()
        };
        let response = self.app.clone().oneshot(request.body(body)?).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await?;
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((status, value))
    }

    async fn get(&self, path: &str) -> Result<(StatusCode, Value)> {
        self.request(Method::GET, path, None).await
    }

    async fn submit(&self, body: Value) -> Result<Job> {
        let (status, value) = self.request(Method::POST, "/api/jobs", Some(body)).await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {value}");
        let queued: Job = serde_json::from_value(value)?;
        self.finish(&queued.id).await
    }

    async fn finish(&self, id: &str) -> Result<Job> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let (status, value) = self.get(&format!("/api/jobs/{id}")).await?;
                ensure!(status == StatusCode::OK, "get job: {status} {value}");
                let job: Job = serde_json::from_value(value)?;
                if job.status.is_terminal() {
                    ensure!(job.status == JobStatus::Completed, "job failed: {job:?}");
                    return Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .context("timed out waiting for cleanup job")?
    }

    async fn cleanup(&self, directory: &str, options: Option<Value>) -> Result<Job> {
        let mut body = json!({"kind":"cleanup_scan", "directory":directory});
        if let Some(options) = options {
            body["cleanup_scan"] = options;
        }
        self.submit(body).await
    }

    async fn page(&self, job: &str, query: &str) -> Result<Page> {
        let path = if query.is_empty() {
            format!("/api/jobs/{job}/cleanup/candidates")
        } else {
            format!("/api/jobs/{job}/cleanup/candidates?{query}")
        };
        let (status, value) = self.get(&path).await?;
        ensure!(status == StatusCode::OK, "cleanup candidates: {value}");
        Ok(serde_json::from_value(value)?)
    }

    async fn selection(&self, job: &str, query: &str) -> Result<Selection> {
        let path = if query.is_empty() {
            format!("/api/jobs/{job}/cleanup/selection")
        } else {
            format!("/api/jobs/{job}/cleanup/selection?{query}")
        };
        let (status, value) = self.get(&path).await?;
        ensure!(status == StatusCode::OK, "cleanup selection: {value}");
        Ok(serde_json::from_value(value)?)
    }

    async fn members(&self, job: &str, candidate: &str, query: &str) -> Result<MemberPage> {
        let path = if query.is_empty() {
            format!("/api/jobs/{job}/cleanup/candidates/{candidate}/members")
        } else {
            format!("/api/jobs/{job}/cleanup/candidates/{candidate}/members?{query}")
        };
        let (status, value) = self.get(&path).await?;
        ensure!(status == StatusCode::OK, "cleanup members: {value}");
        Ok(serde_json::from_value(value)?)
    }

    async fn preview(
        &self,
        job: &str,
        candidate: &str,
        member: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let path = match member {
            Some(member) => {
                format!("/api/jobs/{job}/cleanup/candidates/{candidate}/preview?member_id={member}")
            }
            None => format!("/api/jobs/{job}/cleanup/candidates/{candidate}/preview"),
        };
        self.get(&path).await
    }
}

struct RestoreMode {
    path: PathBuf,
    mode: u32,
}

impl RestoreMode {
    fn lock(path: PathBuf) -> Result<Self> {
        let mode = fs::symlink_metadata(&path)?.permissions().mode();
        fs::set_permissions(&path, Permissions::from_mode(0o000))?;
        Ok(Self { path, mode })
    }
}

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, Permissions::from_mode(self.mode));
    }
}

fn png_bytes() -> Result<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(2, 2, image::Rgb([12, 34, 56]))
        .write_to(&mut output, image::ImageFormat::Png)?;
    Ok(output.into_inner())
}

fn candidate<'a>(page: &'a Page, path: &str) -> &'a CleanupCandidate {
    page.items
        .iter()
        .find(|candidate| candidate.entry.path == path)
        .unwrap_or_else(|| {
            panic!(
                "missing candidate {path:?} in {:?}",
                page.items
                    .iter()
                    .map(|candidate| candidate.entry.path.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

fn member<'a>(page: &'a MemberPage, path: &str) -> &'a CleanupEntry {
    page.items
        .iter()
        .find(|member| member.path == path)
        .unwrap_or_else(|| panic!("missing member {path:?}"))
}

fn has_finding(candidate: &CleanupCandidate, kind: CleanupFindingKind) -> bool {
    candidate
        .findings
        .iter()
        .any(|finding| finding.kind == kind)
}

#[derive(Debug, Eq, PartialEq)]
struct TreeEntry {
    path: String,
    kind: &'static str,
    dev: u64,
    inode: u64,
    mode: u32,
    links: u64,
    owner: (u32, u32),
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    target: Option<String>,
    content: Option<Vec<u8>>,
}

fn tree_snapshot(root: &Path) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut pending = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((path, relative)) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        let kind = if metadata.is_dir() {
            "dir"
        } else if metadata.is_file() {
            "file"
        } else if metadata.is_symlink() {
            "symlink"
        } else {
            "other"
        };
        let target = if metadata.is_symlink() {
            Some(fs::read_link(&path)?.to_string_lossy().into_owned())
        } else {
            None
        };
        let content = if metadata.is_file() {
            Some(fs::read(&path)?)
        } else {
            None
        };
        entries.push(TreeEntry {
            path: relative.to_string_lossy().into_owned(),
            kind,
            dev: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode(),
            links: metadata.nlink(),
            owner: (metadata.uid(), metadata.gid()),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            target,
            content,
        });
        if metadata.is_dir() {
            let mut children = fs::read_dir(&path)?.collect::<std::io::Result<Vec<_>>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children.into_iter().rev() {
                pending.push((child.path(), relative.join(child.file_name())));
            }
        }
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

#[tokio::test]
async fn cleanup_scan_is_read_only_and_reports_albums_lyrics_and_links() -> Result<()> {
    let f = Fixture::new().await?;
    f.dir("Outside")?;
    f.wav("Outside/Target.wav")?;
    let cover = png_bytes()?;
    let front = png_bytes()?;
    let booklet = b"%PDF-1.4\nbooklet\n";

    f.write("Inbox/SafeAlbum/cover.png", &cover)?;
    f.write("Inbox/SafeAlbum/booklet.pdf", booklet)?;
    f.write("Inbox/SafeAlbum/disc.cue", CUE)?;
    f.write("Inbox/SafeAlbum/Scans/front.png", &front)?;

    f.write("Inbox/LinkedAlbum/cover.png", &cover)?;
    f.symlink("../../Outside/Target.wav", "Inbox/LinkedAlbum/track.wav")?;

    f.write("Inbox/WeakAlbum/cover.png", &cover)?;
    f.write("Inbox/WeakAlbum/.DS_Store", b"weak clutter")?;
    f.dir("Inbox/WeakAlbum/Empty")?;
    f.write("Inbox/WeakAlbum/ghost.lrc", b"[00:12.00]\n")?;

    f.write("Inbox/UnknownAlbum/cover.png", &cover)?;
    f.write("Inbox/UnknownAlbum/booklet.pdf", booklet)?;
    f.write("Inbox/UnknownAlbum/disc.cue", CUE)?;
    f.write("Inbox/UnknownAlbum/说明.txt", "购买凭证\n".as_bytes())?;

    f.wav("Inbox/Shared/简单爱.wav")?;
    for (suffix, body) in [
        ("", "[00:01.00]主歌词\n"),
        (".zh", "[00:01.00]中文歌词\n"),
        (".en", "[00:01.00]English words\n"),
        (".繁体", "[00:01.00]繁體歌詞\n"),
    ] {
        f.write(&format!("Inbox/Shared/简单爱{suffix}.lrc"), body.as_bytes())?;
    }
    f.write(
        "Inbox/Shared/简单爱 (Live).lrc",
        "[00:01.00]只有现场版\n".as_bytes(),
    )?;

    f.write("Inbox/MultiHit/Lonely.lrc", EMPTY_LYRIC.as_bytes())?;
    f.write("Inbox/Orphans/Actual.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.symlink("../Orphans/NoSuch.lrc", "Inbox/Links/Missing.lrc")?;
    f.symlink("../../Gone/song.wav", "Inbox/Links/ParentGone.wav")?;
    f.symlink("Loop.lrc", "Inbox/Links/Loop.lrc")?;
    f.symlink("../Orphans/Actual.lrc", "Inbox/Links/Valid.lrc")?;
    f.dir("Inbox/Empty")?;
    f.write("Inbox/Clutter/Thumbs.db", b"fixture clutter")?;

    let before = tree_snapshot(&f.root)?;
    let job = f.cleanup("Inbox", None).await?;
    assert_eq!(job.kind, JobKind::CleanupScan);
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(
        job.cleanup_scan
            .as_ref()
            .context("missing cleanup options")?
            .categories,
        ALL_CATEGORIES
    );

    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 11);
    assert_eq!(page.items.len() as i64, page.total);
    assert_eq!(
        (
            page.summary.pending,
            page.summary.needs_confirmation,
            page.summary.scan_issues,
        ),
        (8, 3, 0)
    );

    let safe = candidate(&page, "Inbox/SafeAlbum");
    assert_eq!(safe.status, CleanupStatus::Pending);
    assert_eq!(safe.categories, [CleanupCategory::OrphanAlbumAttachments]);
    assert!(safe.findings.is_empty());
    assert_eq!(safe.member_count, 5);
    assert_eq!(
        safe.entry.bytes,
        Some((cover.len() + front.len() + booklet.len() + CUE.len()) as i64)
    );
    let members = f
        .members(&job.id, &safe.entry.id, "offset=0&limit=1")
        .await?;
    assert_eq!(members.total, 5);
    assert_eq!(members.items.len(), 1);
    let next = f
        .members(&job.id, &safe.entry.id, "offset=1&limit=1")
        .await?;
    assert_eq!(next.items.len(), 1);
    assert_ne!(members.items[0].id, next.items[0].id);
    let all_members = f.members(&job.id, &safe.entry.id, "limit=500").await?;
    let member_paths: BTreeSet<_> = all_members
        .items
        .iter()
        .map(|member| member.path.as_str())
        .collect();
    assert_eq!(
        member_paths,
        BTreeSet::from([
            "Inbox/SafeAlbum/Scans",
            "Inbox/SafeAlbum/Scans/front.png",
            "Inbox/SafeAlbum/booklet.pdf",
            "Inbox/SafeAlbum/cover.png",
            "Inbox/SafeAlbum/disc.cue",
        ])
    );
    let cover_member = member(&all_members, "Inbox/SafeAlbum/cover.png");
    assert_eq!(cover_member.preview, Some(CleanupPreviewKind::Cover));
    let (status, body) = f
        .preview(&job.id, &safe.entry.id, Some(&cover_member.id))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Cover { mime, data } = serde_json::from_value(body)? else {
        bail!("expected cover preview");
    };
    assert_eq!(mime, "image/png");
    assert_eq!(STANDARD.decode(data)?, cover);

    assert!(
        !page
            .items
            .iter()
            .any(|candidate| candidate.entry.path.starts_with("Inbox/LinkedAlbum"))
    );

    let weak = candidate(&page, "Inbox/WeakAlbum");
    assert_eq!(weak.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(weak.categories, [CleanupCategory::OrphanAlbumAttachments]);
    assert!(has_finding(weak, CleanupFindingKind::WeakAlbumEvidence));
    assert_eq!(weak.member_count, 4);
    let weak_members = f.members(&job.id, &weak.entry.id, "limit=500").await?;
    let weak_paths: BTreeSet<_> = weak_members
        .items
        .iter()
        .map(|member| member.path.as_str())
        .collect();
    assert_eq!(
        weak_paths,
        BTreeSet::from([
            "Inbox/WeakAlbum/.DS_Store",
            "Inbox/WeakAlbum/Empty",
            "Inbox/WeakAlbum/cover.png",
            "Inbox/WeakAlbum/ghost.lrc",
        ])
    );

    let unknown = candidate(&page, "Inbox/UnknownAlbum");
    assert_eq!(unknown.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(
        unknown.categories,
        [CleanupCategory::OrphanAlbumAttachments]
    );
    assert!(unknown.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::UnknownAlbumContents
            && finding.path == "Inbox/UnknownAlbum/说明.txt"
    }));
    for category in [
        "system_clutter",
        "empty_directory",
        "orphan_lyrics",
        "empty_sidecar_lyrics",
    ] {
        for search in ["WeakAlbum", "UnknownAlbum"] {
            let filtered = f
                .page(&job.id, &format!("search={search}&category={category}"))
                .await?;
            assert_eq!(filtered.total, 0, "{search} {category}");
        }
    }

    let shared = candidate(&page, "Inbox/Shared/简单爱 (Live).lrc");
    assert_eq!(shared.status, CleanupStatus::Pending);
    assert_eq!(shared.categories, [CleanupCategory::OrphanLyrics]);
    assert_eq!(
        page.items
            .iter()
            .filter(|candidate| candidate.entry.path.starts_with("Inbox/Shared/"))
            .count(),
        1
    );

    let multi = candidate(&page, "Inbox/MultiHit/Lonely.lrc");
    assert_eq!(multi.status, CleanupStatus::Pending);
    assert_eq!(
        multi.categories,
        [
            CleanupCategory::OrphanLyrics,
            CleanupCategory::EmptySidecarLyrics
        ]
    );
    for category in ["orphan_lyrics", "empty_sidecar_lyrics"] {
        let filtered = f
            .page(
                &job.id,
                &format!("search=Lonely.lrc&category={category}&status=pending&offset=0&limit=10"),
            )
            .await?;
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.items.len(), 1);
        assert_eq!(filtered.items[0].entry.id, multi.entry.id);
        assert_eq!(filtered.summary.pending, page.summary.pending);
        assert_eq!(
            f.selection(&job.id, &format!("search=Lonely.lrc&category={category}"))
                .await?
                .ids,
            std::slice::from_ref(&multi.entry.id)
        );
    }
    let (status, body) = f.preview(&job.id, &multi.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, EMPTY_LYRIC);

    let actual = candidate(&page, "Inbox/Orphans/Actual.lrc");
    let (status, body) = f.preview(&job.id, &actual.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, ACTUAL_LYRIC);

    let missing = candidate(&page, "Inbox/Links/Missing.lrc");
    assert_eq!(missing.status, CleanupStatus::Pending);
    assert_eq!(missing.categories, [CleanupCategory::InvalidSymlink]);
    assert!(has_finding(missing, CleanupFindingKind::TargetMissing));
    let missing_link = missing.entry.link.as_ref().context("missing link")?;
    assert_eq!(missing_link.raw_target, "../Orphans/NoSuch.lrc");
    assert_eq!(
        missing_link.resolved_target,
        f.root.join("Inbox/Orphans/NoSuch.lrc").to_string_lossy()
    );
    assert!(!missing_link.managed);
    let (status, body) = f.preview(&job.id, &missing.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Symlink {
        link,
        finding: Some(CleanupFindingKind::TargetMissing),
    } = serde_json::from_value(body)?
    else {
        bail!("expected broken symlink preview");
    };
    assert_eq!(link.raw_target, missing_link.raw_target);
    assert_eq!(link.resolved_target, missing_link.resolved_target);
    assert!(!link.managed);

    let parent_missing = candidate(&page, "Inbox/Links/ParentGone.wav");
    assert_eq!(parent_missing.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(parent_missing.categories, [CleanupCategory::InvalidSymlink]);
    assert!(has_finding(
        parent_missing,
        CleanupFindingKind::TargetParentMissing
    ));
    assert_eq!(
        parent_missing
            .entry
            .link
            .as_ref()
            .context("missing link")?
            .resolved_target,
        f.root.join("Gone/song.wav").to_string_lossy()
    );

    let looped = candidate(&page, "Inbox/Links/Loop.lrc");
    assert_eq!(looped.status, CleanupStatus::Pending);
    assert_eq!(looped.categories, [CleanupCategory::InvalidSymlink]);
    assert!(has_finding(looped, CleanupFindingKind::LinkLoop));
    let (status, body) = f.preview(&job.id, &looped.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Symlink {
        finding: Some(CleanupFindingKind::LinkLoop),
        ..
    } = serde_json::from_value(body)?
    else {
        bail!("expected loop preview");
    };
    assert!(
        !page
            .items
            .iter()
            .any(|candidate| candidate.entry.path == "Inbox/Links/Valid.lrc")
    );

    let empty = candidate(&page, "Inbox/Empty");
    assert_eq!(empty.status, CleanupStatus::Pending);
    assert_eq!(empty.categories, [CleanupCategory::EmptyDirectory]);
    let clutter = candidate(&page, "Inbox/Clutter/Thumbs.db");
    assert_eq!(clutter.categories, [CleanupCategory::SystemClutter]);

    assert_eq!(
        tree_snapshot(&f.root)?,
        before,
        "read-only cleanup scan and previews must not mutate the tree"
    );
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_rejects_invalid_categories_and_query_ranges() -> Result<()> {
    let f = Fixture::new().await?;
    f.write("Inbox/Only/Lyric.lrc", ACTUAL_LYRIC.as_bytes())?;

    for body in [
        json!({
            "kind":"cleanup_scan", "directory":"Inbox",
            "cleanup_scan":{"categories":[]}
        }),
        json!({
            "kind":"cleanup_scan", "directory":"Inbox",
            "cleanup_scan":{"categories":["not_a_category"]}
        }),
        json!({
            "kind":"scan", "directory":"Inbox",
            "cleanup_scan":{"categories":["orphan_lyrics"]}
        }),
    ] {
        let (status, error) = f.request(Method::POST, "/api/jobs", Some(body)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["code"], "invalid_job");
    }
    let (status, jobs) = f.get("/api/jobs").await?;
    assert_eq!(status, StatusCode::OK, "{jobs}");
    assert!(jobs.as_array().context("jobs list")?.is_empty());

    let job = f
        .cleanup("Inbox", Some(json!({"categories":["orphan_lyrics"]})))
        .await?;
    assert_eq!(
        job.cleanup_scan
            .as_ref()
            .context("missing cleanup options")?
            .categories,
        [CleanupCategory::OrphanLyrics]
    );
    let page = f.page(&job.id, "").await?;
    let candidate_id = &page.items[0].entry.id;

    for query in [
        "limit=0",
        "limit=501",
        "offset=4294967296",
        "category=not_a_category",
        "status=not_a_status",
    ] {
        let (status, error) = f
            .get(&format!("/api/jobs/{}/cleanup/candidates?{query}", job.id))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {error}");
        assert_eq!(error["code"], "invalid_cleanup_query");
    }
    for query in ["limit=0", "limit=501", "offset=4294967296"] {
        let (status, error) = f
            .get(&format!(
                "/api/jobs/{}/cleanup/candidates/{}/members?{query}",
                job.id, page.items[0].entry.id
            ))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {error}");
        assert_eq!(error["code"], "invalid_cleanup_query");
    }
    let (status, error) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/not-a-candidate/members",
            job.id
        ))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["code"], "invalid_cleanup_query");
    let (status, error) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{candidate_id}/preview?member_id=not-a-member",
            job.id
        ))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["code"], "invalid_cleanup_query");
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_protects_weak_and_unknown_albums_and_reports_unreadable_scope() -> Result<()>
{
    let f = Fixture::new().await?;
    let cover = png_bytes()?;

    f.write("Inbox/WeakAlbum/cover.png", &cover)?;
    f.write("Inbox/WeakAlbum/.DS_Store", b"weak clutter")?;
    f.dir("Inbox/WeakAlbum/Empty")?;
    f.write("Inbox/WeakAlbum/ghost.lrc", b"[00:12.00]\n")?;

    f.write("Inbox/UnknownAlbum/cover.png", &cover)?;
    f.write("Inbox/UnknownAlbum/booklet.pdf", b"%PDF-1.4\n")?;
    f.write("Inbox/UnknownAlbum/disc.cue", CUE)?;
    f.write("Inbox/UnknownAlbum/说明.txt", "购买凭证\n".as_bytes())?;
    f.write("Inbox/UnknownAlbum/ordinary/.DS_Store", b"clutter")?;
    f.write(
        "Inbox/UnknownAlbum/ordinary/Lost.lrc",
        EMPTY_LYRIC.as_bytes(),
    )?;
    f.dir("Inbox/UnknownAlbum/ordinary/Empty")?;

    f.write("Inbox/Ordinary/Lone.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.dir("Inbox/Unreadable")?;
    let _restore = RestoreMode::lock(f.root.join("Inbox/Unreadable"))?;

    let job = f.cleanup("Inbox", None).await?;
    let page = f.page(&job.id, "limit=500").await?;
    assert_eq!(page.total, 4);
    assert_eq!(
        (
            page.summary.pending,
            page.summary.needs_confirmation,
            page.summary.scan_issues,
        ),
        (1, 2, 1)
    );

    let weak = candidate(&page, "Inbox/WeakAlbum");
    assert_eq!(weak.status, CleanupStatus::NeedsConfirmation);
    assert_eq!(weak.categories, [CleanupCategory::OrphanAlbumAttachments]);
    assert!(has_finding(weak, CleanupFindingKind::WeakAlbumEvidence));

    let unknown = candidate(&page, "Inbox/UnknownAlbum");
    assert_eq!(unknown.status, CleanupStatus::NeedsConfirmation);
    assert!(unknown.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::UnknownAlbumContents
            && finding.path == "Inbox/UnknownAlbum/说明.txt"
    }));

    let issue = candidate(&page, "Inbox/Unreadable");
    assert_eq!(issue.status, CleanupStatus::ScanIssue);
    assert!(issue.categories.is_empty());
    assert!(issue.findings.iter().any(|finding| {
        finding.kind == CleanupFindingKind::IncompleteCoverage && finding.path == "Inbox/Unreadable"
    }));

    let ordinary = candidate(&page, "Inbox/Ordinary/Lone.lrc");
    assert_eq!(ordinary.status, CleanupStatus::Pending);

    let selected = f.selection(&job.id, "").await?;
    assert_eq!(selected.ids, std::slice::from_ref(&ordinary.entry.id));
    let confirmation: BTreeSet<_> = f
        .selection(&job.id, "status=needs_confirmation")
        .await?
        .ids
        .into_iter()
        .collect();
    assert_eq!(
        confirmation,
        BTreeSet::from([weak.entry.id.clone(), unknown.entry.id.clone()])
    );
    assert!(
        f.selection(&job.id, "status=scan_issue")
            .await?
            .ids
            .is_empty()
    );
    let issues = f.page(&job.id, "status=scan_issue&limit=500").await?;
    assert_eq!(issues.total, 1);
    assert_eq!(issues.items[0].entry.path, "Inbox/Unreadable");

    for search in ["WeakAlbum", "UnknownAlbum"] {
        for category in [
            "system_clutter",
            "empty_directory",
            "orphan_lyrics",
            "empty_sidecar_lyrics",
        ] {
            let filtered = f
                .page(&job.id, &format!("search={search}&category={category}"))
                .await?;
            assert_eq!(filtered.total, 0, "{search} {category}");
        }
    }

    for scope in ["Inbox/UnknownAlbum", "Inbox/UnknownAlbum/ordinary"] {
        let scoped = f
            .cleanup(
                scope,
                Some(json!({"categories":["system_clutter","orphan_lyrics","empty_directory"]})),
            )
            .await?;
        let result = f.page(&scoped.id, "").await?;
        assert_eq!(result.total, 1, "{scope}");
        let group = candidate(&result, scope);
        assert_eq!(group.status, CleanupStatus::NeedsConfirmation);
        assert!(!group.entry.selectable);
        assert!(has_finding(group, CleanupFindingKind::ProtectedDirectory));
        assert!(
            f.selection(&scoped.id, "status=needs_confirmation")
                .await?
                .ids
                .is_empty()
        );
        let members = f.members(&scoped.id, &group.entry.id, "").await?;
        assert!(member(&members, "Inbox/UnknownAlbum/ordinary/Lost.lrc").selectable);
        let prefix = format!("{scope}/");
        assert!(
            members
                .items
                .iter()
                .all(|entry| entry.path.starts_with(&prefix))
        );
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_protects_unsafe_cue_sheets_and_checks_audio_link_targets() -> Result<()> {
    let f = Fixture::new().await?;
    f.write(
        "Album/Mixed/disc.cue",
        b"FILE \"song.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\nFILE \"/outside.wav\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n",
    )?;
    f.write("Album/Mixed/.DS_Store", b"protected")?;
    f.write("Album/DirectoryAlias/disc.cue", CUE)?;
    f.dir("Target/folder")?;
    f.symlink("../../Target/folder", "Album/DirectoryAlias/LooksLike.wav")?;
    f.write(
        "Album/DataDisc/disc.cue",
        b"FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
    )?;

    f.wav("Target/Real.wav")?;
    f.symlink("Absent.wav", "Lyrics/Gone.wav")?;
    f.symlink("../Target/Real.wav", "Lyrics/Owned.wav")?;
    for path in ["Lyrics/Gone.lrc", "Lyrics/Owned.lrc"] {
        f.write(path, ACTUAL_LYRIC.as_bytes())?;
    }
    let before = tree_snapshot(&f.root)?;
    let job = f.cleanup("", None).await?;
    let results = f.page(&job.id, "").await?;
    let mixed = candidate(&results, "Album/Mixed");
    assert_eq!(mixed.status, CleanupStatus::NeedsConfirmation);
    assert!(
        mixed
            .categories
            .contains(&CleanupCategory::OrphanAlbumAttachments)
    );
    assert_eq!(mixed.member_count, 2);
    candidate(&results, "Album/DirectoryAlias");
    candidate(&results, "Lyrics/Gone.lrc");
    assert!(!results.items.iter().any(|item| {
        matches!(
            item.entry.path.as_str(),
            "Album/Mixed/.DS_Store" | "Album/DataDisc" | "Lyrics/Owned.lrc"
        )
    }));
    assert_eq!(tree_snapshot(&f.root)?, before);
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_reports_the_lock_while_returning_independent_candidates() -> Result<()> {
    let f = Fixture::new().await?;
    f.write("Inbox/locked/hold.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.write("Inbox/free/lone.lrc", ACTUAL_LYRIC.as_bytes())?;
    let locked = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.root.join("Inbox/locked/hold.lrc"))?;
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )?;

    let (status, submitted) = f.request(Method::POST, "/api/jobs", Some(
        json!({"kind":"cleanup_scan","directory":"Inbox","cleanup_scan":{"categories":["orphan_lyrics"]}}),
    )).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    let job: Job = serde_json::from_value(submitted)?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, queue) = f.get("/api/queue").await?;
            let waiting = queue
                .as_array()
                .context("queue list")?
                .iter()
                .any(|item| item["job_id"] == job.id && item["file_waiting"] == 1);
            if waiting && f.page(&job.id, "search=lone.lrc").await?.total == 1 {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("expected an active lock wait and a separate candidate")??;
    rustix::fs::flock(&locked, rustix::fs::FlockOperation::Unlock)?;
    f.finish(&job.id).await?;
    assert_eq!(f.page(&job.id, "").await?.summary.pending, 2);
    Ok(())
}

#[tokio::test]
async fn cleanup_preview_rejects_changed_data_and_symlinked_parent() -> Result<()> {
    let f = Fixture::new().await?;
    f.write("Inbox/Data/Change.lrc", b"[00:01.00]before\n")?;
    f.write("Inbox/Parent/Keep.lrc", b"[00:01.00]visible\n")?;

    let job = f.cleanup("Inbox", None).await?;
    let page = f.page(&job.id, "limit=500").await?;
    let data = candidate(&page, "Inbox/Data/Change.lrc");
    let parent = candidate(&page, "Inbox/Parent/Keep.lrc");

    let (status, body) = f.preview(&job.id, &data.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, "[00:01.00]before\n");

    fs::write(
        f.root.join("Inbox/Data/Change.lrc"),
        b"[00:01.00]changed and longer\n",
    )?;
    let (status, body) = f.preview(&job.id, &data.entry.id, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, json!({"code":"cleanup_candidate_changed"}));

    let (status, body) = f.preview(&job.id, &parent.entry.id, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let Preview::Lyrics { text } = serde_json::from_value(body)? else {
        bail!("expected lyric preview");
    };
    assert_eq!(text, "[00:01.00]visible\n");

    fs::rename(f.root.join("Inbox/Parent"), f.root.join("Inbox/RealParent"))?;
    f.symlink("RealParent", "Inbox/Parent")?;
    let (status, body) = f.preview(&job.id, &parent.entry.id, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, json!({"code":"cleanup_candidate_changed"}));
    assert!(!body.to_string().contains("visible"));
    Ok(())
}

#[tokio::test]
async fn cleanup_selection_spans_over_500_and_enforces_member_and_job_scope() -> Result<()> {
    let f = Fixture::new().await?;
    let cover = png_bytes()?;
    let mut expected_bytes = cover.len() as i64;
    for index in 0..505 {
        let body = format!("[00:01.00]Lyric {index:03}\n");
        expected_bytes += body.len() as i64;
        f.write(
            &format!("Inbox/Bulk/Orphan-{index:03}.lrc"),
            body.as_bytes(),
        )?;
    }
    f.write("Inbox/Protected/cover.png", &cover)?;
    f.write("Outside/Leak.lrc", ACTUAL_LYRIC.as_bytes())?;
    f.write("Second/Clutter/.DS_Store", b"second")?;

    let job = f.cleanup("Inbox", None).await?;
    let first = f.page(&job.id, "limit=500&offset=0").await?;
    assert_eq!(first.items.len(), 500);
    assert_eq!(first.total, 506);
    assert_eq!(
        (
            first.summary.pending,
            first.summary.needs_confirmation,
            first.summary.scan_issues,
        ),
        (505, 1, 0)
    );
    assert_eq!(first.summary.bytes, expected_bytes);
    assert_eq!(first.summary.unknown_bytes, 0);

    let tail = f.page(&job.id, "limit=500&offset=500").await?;
    assert_eq!(tail.items.len(), 6);
    assert_eq!(tail.total, 506);
    let all_ids: BTreeSet<_> = first
        .items
        .iter()
        .chain(&tail.items)
        .map(|candidate| candidate.entry.id.clone())
        .collect();
    assert_eq!(all_ids.len(), 506);
    assert!(all_ids.iter().all(|id| !id.is_empty()));
    assert!(
        !first
            .items
            .iter()
            .chain(&tail.items)
            .any(|candidate| candidate.entry.path == "Outside/Leak.lrc")
    );

    let pending = f.page(&job.id, "status=pending&limit=500&offset=0").await?;
    assert_eq!(pending.items.len(), 500);
    assert_eq!(pending.total, 505);
    let pending_tail = f
        .page(&job.id, "status=pending&limit=500&offset=500")
        .await?;
    assert_eq!(pending_tail.items.len(), 5);
    assert_eq!(pending_tail.total, 505);

    let protected_page = f
        .page(&job.id, "status=needs_confirmation&limit=500")
        .await?;
    assert_eq!(protected_page.total, 1);
    let protected = candidate(&protected_page, "Inbox/Protected");
    assert_eq!(protected.status, CleanupStatus::NeedsConfirmation);

    let searched = f
        .page(
            &job.id,
            "search=Orphan-504&category=orphan_lyrics&status=pending&offset=0&limit=1",
        )
        .await?;
    assert_eq!(searched.total, 1);
    assert_eq!(searched.items.len(), 1);
    assert_eq!(searched.items[0].entry.path, "Inbox/Bulk/Orphan-504.lrc");
    assert_eq!(searched.summary.pending, first.summary.pending);
    let orphan_id = &searched.items[0].entry.id;

    let selected = f.selection(&job.id, "").await?;
    assert_eq!(selected.ids.len(), 505);
    assert_eq!(selected.ids.iter().collect::<BTreeSet<_>>().len(), 505);
    assert!(!selected.ids.contains(&protected.entry.id));
    assert!(selected.ids.iter().all(|id| all_ids.contains(id)));
    assert_eq!(
        f.selection(&job.id, "status=needs_confirmation").await?.ids,
        std::slice::from_ref(&protected.entry.id)
    );

    let members = f
        .members(&job.id, &protected.entry.id, "offset=0&limit=10")
        .await?;
    assert_eq!(members.total, 1);
    assert_eq!(members.items[0].path, "Inbox/Protected/cover.png");
    let member_id = members.items[0].id.clone();

    let second_job = f
        .cleanup("Second", Some(json!({"categories":["system_clutter"]})))
        .await?;
    let second_page = f.page(&second_job.id, "limit=10").await?;
    assert_eq!(second_page.total, 1);
    let second_candidate = &second_page.items[0];
    assert_eq!(second_candidate.entry.path, "Second/Clutter/.DS_Store");
    assert_eq!(
        f.selection(&second_job.id, "").await?.ids,
        std::slice::from_ref(&second_candidate.entry.id)
    );

    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/members",
            second_job.id, protected.entry.id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_candidate_not_found");
    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/preview",
            second_job.id, protected.entry.id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_preview_unavailable");
    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/preview?member_id={member_id}",
            job.id, orphan_id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_preview_unavailable");
    let (status, body) = f
        .get(&format!(
            "/api/jobs/{}/cleanup/candidates/{}/members",
            job.id, second_candidate.entry.id
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "cleanup_candidate_not_found");

    let ordinary = f
        .submit(json!({"kind":"scan", "directory":"Second"}))
        .await?;
    let (status, body) = f
        .get(&format!("/api/jobs/{}/cleanup/candidates", ordinary.id))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "job_not_found");
    Ok(())
}
