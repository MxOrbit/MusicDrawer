use std::io::Cursor;

use anyhow::Context;
use axum::{Json, routing::get};
use lofty::{
    config::{ParseOptions, ParsingMode},
    file::AudioFile,
    id3::v2::{FrameId, Id3v2Tag},
    mpeg::MpegFile,
    tag::ItemKey,
};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::domain::{
    inventory::{FileAvailability, InventoryChange},
    tagging::TagField,
};
use tokio::net::TcpListener;

use super::*;

const PATH: &str = "Song.mp3";
const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
const DATE: &str = "2024-05-17";

fn write_mp3(path: &Path) -> Result<()> {
    // A LAME-encoded 44.1 kHz mono silence frame, without a bit reservoir.
    // Repeating it gives a real MP3 stream without requiring FFmpeg at test time.
    let mut frame = [0; 104];
    frame[..28].copy_from_slice(&[
        0xff, 0xfb, 0x10, 0xc4, 0, 3, 0xc0, 0, 1, 0xa4, 0, 0, 0, 0x20, 0, 0, 0x34, 0x80, 0, 0, 4,
        b'L', b'A', b'M', b'E', b'4', b'.', b'1',
    ]);
    let mut fields = Tag::new(TagType::Id3v2);
    fields.set_title("Song".into());
    fields.set_artist("Artist".into());
    fields.set_album("Record".into());
    fields.set_track(1);
    fields.set_comment("Keep the local comment".into());
    let mut native = Id3v2Tag::from(fields);
    native.insert_user_text("fixture-private".into(), "Keep the custom frame".into());
    let mut bytes = Vec::new();
    native.dump_to(&mut bytes, WriteOptions::default())?;
    bytes.extend_from_slice(&frame.repeat(24));

    let mut footer = [0; 128];
    footer[..3].copy_from_slice(b"TAG");
    footer[3..15].copy_from_slice(b"Legacy title");
    footer[93..97].copy_from_slice(b"20x1");
    footer[97..111].copy_from_slice(b"Legacy comment");
    footer[126] = 7;
    footer[127] = 13;
    bytes.extend_from_slice(&footer);
    fs::write(path, bytes)?;
    Ok(())
}

fn read_native(v2_and_audio: &[u8]) -> Result<Id3v2Tag> {
    // Read the rest of the MP3 in Strict mode, independently of the invalid footer.
    let options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    MpegFile::read_from(&mut Cursor::new(v2_and_audio), options)?
        .remove_id3v2()
        .context("missing native ID3v2 tag")
}

fn encoded_frames(native: Id3v2Tag) -> Result<Vec<Vec<u8>>> {
    // Frame equality in Lofty can compare identities alone. Encode each
    // frame to compare its contents while allowing the writer to reorder frames.
    let mut frames = Vec::new();
    for frame in native {
        let mut single = Id3v2Tag::new();
        single.insert(frame);
        let mut bytes = Vec::new();
        single.dump_to(&mut bytes, WriteOptions::default())?;
        frames.push(bytes);
    }
    frames.sort_unstable();
    Ok(frames)
}

fn audio_payload(v2_and_audio: &[u8]) -> Result<&[u8]> {
    ensure!(v2_and_audio.starts_with(b"ID3"), "missing ID3v2 header");
    let size = v2_and_audio.get(6..10).context("short ID3v2 header")?;
    ensure!(size.iter().all(|byte| *byte < 128), "invalid ID3v2 size");
    let size = size
        .iter()
        .fold(0usize, |size, &byte| (size << 7) | usize::from(byte));
    v2_and_audio
        .get(10 + size..)
        .context("ID3v2 tag extends past the MP3")
}

async fn job_row(app: &Router, job: &Job) -> Result<JobFile> {
    let (status, value) = request(
        app,
        "GET",
        &format!("/api/jobs/{}/items?include_unchanged=true", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{value}");
    let [row] = serde_json::from_value(value)?;
    Ok(row)
}

#[tokio::test]
async fn tag_after_scan_preserves_mp3_with_invalid_id3v1_year() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    let path = root.join(PATH);
    write_mp3(&path)?;
    let original = fs::read(&path)?;
    let (original_body, original_footer) = original
        .split_last_chunk::<128>()
        .context("missing original ID3v1 footer")?;
    let original_native = read_native(original_body)?;

    let recording = json!({
        "id":RECORDING,"title":"Song","length":627,"artist-credit":[{"name":"Artist"}]
    });
    let fixture = Router::new()
        .route(
            "/ws/2/recording",
            get({
                let recording = recording.clone();
                move || async move { Json(json!({"count":1,"recordings":[recording]})) }
            }),
        )
        .route(
            "/ws/2/release",
            get(|| async {
                Json(json!({
                    "release-count":1,"release-offset":0,"releases":[{"id":RELEASE,"title":"Record"}]
                }))
            }),
        )
        .route(
            &format!("/ws/2/release/{RELEASE}"),
            get(move || async move {
                Json(json!({
                    "id":RELEASE,"title":"Record","date":DATE,"media":[{"position":1,"tracks":[
                        {"title":"Song","position":1,"length":627,"recording":recording}
                    ]}]
                }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, fixture).await });
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(&base, &base, &base)?,
        ),
        root.join("web"),
    );

    let scan = submit_job(&app, json!({"kind":"scan"})).await?;
    assert_eq!(scan.run_status.result, Some(RunResult::Succeeded));
    let scan_row = job_row(&app, &scan).await?;
    assert_eq!(
        scan_row.result.observation,
        Some(InventoryChange::Discovered)
    );
    let file_id = scan_row.file_id.context("Scan did not assign a file ID")?;
    let current = scan_row.current.context("Scan did not publish the file")?;
    assert_eq!(current.path, PATH);
    assert_eq!(current.availability, FileAvailability::Available);
    let media = current.media.context("Scan did not read the tags")?;
    assert_eq!(media.title.as_deref(), Some("Song"));
    assert_eq!(media.date, None);
    assert_eq!(fs::read(&path)?, original);

    let tag = submit_job(
        &app,
        json!({
            "kind":"tag","selection":{"mode":"files","ids":[file_id]},
            "tagging":{"catalogs":["musicbrainz"],"fields":["date"]}
        }),
    )
    .await?;
    server.abort();
    assert_eq!(tag.run_status.result, Some(RunResult::Succeeded));
    let tag_row = job_row(&app, &tag).await?;
    assert_eq!(
        tag_row.result.status,
        ItemStatus::Updated,
        "{:?}",
        tag_row.result
    );
    assert_eq!(tag_row.result.updated_fields, [TagField::Date]);
    assert_eq!(tag_row.file_id.as_deref(), Some(file_id.as_str()));
    let current = tag_row
        .current
        .context("Tag output lost its inventory record")?;
    assert_eq!(current.id, file_id);
    assert_eq!(current.path, PATH);
    assert_eq!(current.availability, FileAvailability::Available);
    assert_eq!(
        current.media.and_then(|media| media.date).as_deref(),
        Some(DATE)
    );

    let written = fs::read(&path)?;
    let (body, footer) = written
        .split_last_chunk::<128>()
        .context("missing written ID3v1 footer")?;
    assert_eq!(footer, original_footer, "ID3v1 bytes changed");
    assert_eq!(
        audio_payload(body)?,
        audio_payload(original_body)?,
        "MPEG audio bytes changed"
    );
    let mut written_native = read_native(body)?;
    assert_eq!(
        Tag::from(written_native.clone()).get_string(ItemKey::RecordingDate),
        Some(DATE)
    );
    assert_eq!(written_native.remove(&FrameId::new("TDRC")?).count(), 1);
    assert_eq!(
        encoded_frames(written_native)?,
        encoded_frames(original_native)?,
        "unselected ID3v2 frames changed"
    );
    Ok(())
}
