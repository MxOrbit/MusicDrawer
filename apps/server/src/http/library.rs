use std::{convert::Infallible, time::Duration};

use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    response::Sse,
    response::sse::{Event, KeepAlive},
    routing::{get, post},
};
use futures_util::{FutureExt, StreamExt};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::{
    application::{Application, FileScanError, library_album::LibraryAlbum},
    domain::{
        inventory::{
            FileFilter, FileRecord, FileScanResult, InventoryChange, JobOutcome, MissingTag,
            MissingTagCounts, SelectionReview, TagFilter,
        },
        jobs::ItemStatus,
    },
};

use super::{ApiError, ErrorBody, SELECTION_BODY_LIMIT, internal};

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/library/files", get(files))
        .route("/library/missing-counts", get(missing_counts))
        .route("/library/albums/{track_id}", get(album))
        .route(
            "/library/records",
            post(records).layer(SELECTION_BODY_LIMIT),
        )
        .route(
            "/library/selection",
            post(selection).layer(SELECTION_BODY_LIMIT),
        )
        .route("/library/scan-file", post(scan_file))
        .route("/library/events", get(events))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ScanFileRequest {
    /// Path of the music file relative to the configured music root.
    path: String,
}

/// Scan a single file synchronously and return its current inventory state.
#[utoipa::path(post, path="/api/library/scan-file", request_body=ScanFileRequest, responses(
    (status=200, body=FileScanResult), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn scan_file(
    State(app): State<Application>,
    request: Result<Json<ScanFileRequest>, JsonRejection>,
) -> Result<Json<FileScanResult>, ApiError> {
    let Json(request) = request.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_query"))?;
    app.scan_file(request.path)
        .boxed()
        .await
        .map(Json)
        .map_err(|error| match error.downcast_ref::<FileScanError>() {
            Some(FileScanError::Invalid) => ApiError(StatusCode::BAD_REQUEST, "invalid_query"),
            Some(FileScanError::Unavailable) => {
                ApiError(StatusCode::NOT_FOUND, "viewer_file_unavailable")
            }
            Some(FileScanError::Busy) => ApiError(StatusCode::CONFLICT, "file_busy"),
            Some(FileScanError::Changed) => ApiError(StatusCode::CONFLICT, "source_file_changed"),
            None => internal(error),
        })
}

#[derive(Default, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub(super) struct BrowseQuery {
    /// Directory relative to the music root. Empty selects the root.
    pub(super) directory: Option<String>,
    /// Case-insensitive substring of the path, title, artist, album or album artist. Jobs also search paths recorded during the run.
    pub(super) q: Option<String>,
    /// Only available files missing this current tag. Unknown lyrics are excluded.
    pub(super) missing: Option<MissingTag>,
    pub(super) title: Option<String>,
    pub(super) artist: Option<String>,
    pub(super) album: Option<String>,
    pub(super) album_artist: Option<String>,
    pub(super) date: Option<String>,
    pub(super) disc: Option<u32>,
    pub(super) track: Option<u32>,
    /// Restrict job results by the reason recorded during the run.
    pub(super) reason: Option<String>,
    /// Restrict job results by their status during the run.
    pub(super) status: Option<ItemStatus>,
    /// Restrict library-scan results by their observed change.
    pub(super) observation: Option<InventoryChange>,
    /// Comma-separated job outcomes. A row can match any selected outcome. An empty value matches none.
    outcomes: Option<String>,
    /// Include normally hidden no-op job results.
    pub(super) include_unchanged: Option<bool>,
    pub(super) offset: Option<u32>,
    pub(super) limit: Option<u32>,
}

impl BrowseQuery {
    pub(super) fn page(self) -> Result<(FileFilter, u32, u32), ApiError> {
        let offset = self.offset.unwrap_or_default();
        let limit = page_size(self.limit)?;
        Ok((self.filter()?, offset, limit))
    }

    fn filter(self) -> Result<FileFilter, ApiError> {
        let valid_directory = self.directory.as_deref().is_none_or(|directory| {
            directory.is_empty()
                || directory
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', '\0']))
        });
        let text = [
            &self.q,
            &self.reason,
            &self.title,
            &self.artist,
            &self.album,
            &self.album_artist,
            &self.date,
        ];
        if !valid_directory || text.into_iter().flatten().any(|value| value.contains('\0')) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_query"));
        }
        let outcomes = self.outcomes.as_deref().map(parse_outcomes).transpose()?;
        Ok(FileFilter {
            directory: self.directory,
            q: self.q.filter(|value| !value.is_empty()),
            tags: TagFilter {
                title: self.title,
                artist: self.artist,
                album: self.album,
                album_artist: self.album_artist,
                date: self.date,
                disc: self.disc,
                track: self.track,
            },
            missing: self.missing,
            reason: self.reason,
            status: self.status,
            observation: self.observation,
            outcomes,
            include_normal: self.include_unchanged.unwrap_or_default(),
        })
    }
}

fn parse_outcomes(value: &str) -> Result<Vec<JobOutcome>, ApiError> {
    let mut outcomes = Vec::new();
    if !value.trim().is_empty() {
        for name in value.split(',').map(str::trim) {
            let outcome = JobOutcome::ALL
                .into_iter()
                .find(|outcome| outcome.as_str() == name)
                .ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_query"))?;
            if !outcomes.contains(&outcome) {
                outcomes.push(outcome);
            }
        }
    }
    Ok(outcomes)
}

pub(super) fn page_size(limit: Option<u32>) -> Result<u32, ApiError> {
    let limit = limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_page_size"));
    }
    Ok(limit)
}

#[derive(Deserialize, ToSchema)]
pub(super) struct SelectionRequest {
    #[serde(flatten)]
    pub(super) query: BrowseQuery,
    /// With explicit IDs, return their selection counts instead of a new selection.
    pub(super) selected_ids: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SelectionSnapshot {
    ids: Vec<String>,
    review: Option<SelectionReview>,
}

#[derive(Deserialize, ToSchema)]
pub(super) struct RecordsRequest {
    pub(super) ids: Vec<String>,
}

#[derive(Serialize, ToSchema)]
struct LibraryRevision {
    revision: i64,
}

pub(super) fn query_error(_: QueryRejection) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_query")
}

pub(super) fn selection_error(_: JsonRejection) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_selection")
}

pub(super) async fn select(
    app: &Application,
    job_id: Option<&str>,
    request: SelectionRequest,
) -> Result<Json<SelectionSnapshot>, ApiError> {
    let key = app.inventory_root_key().map_err(internal)?;
    let filter = request.query.filter()?;
    let (ids, review) = if let Some(ids) = request.selected_ids {
        let review = app
            .store
            .selection_review(key, job_id, &filter, &ids)
            .await
            .map_err(internal)?;
        (Vec::new(), Some(review))
    } else {
        (
            app.store
                .matching_file_ids(key, job_id, &filter)
                .await
                .map_err(internal)?,
            None,
        )
    };
    Ok(Json(SelectionSnapshot { ids, review }))
}

/// Count missing tags in the current directory, search and exact tag filters.
/// Ignores missing, limit and offset. Total includes unreadable files. Only available
/// files contribute to tag counts, and unverified lyrics do not count as missing.
#[utoipa::path(get, path="/api/library/missing-counts", params(BrowseQuery), responses(
    (status=200, body=MissingTagCounts), (status=400, body=ErrorBody)))]
pub(super) async fn missing_counts(
    State(app): State<Application>,
    query: Result<Query<BrowseQuery>, QueryRejection>,
) -> Result<Json<MissingTagCounts>, ApiError> {
    let Query(query) = query.map_err(query_error)?;
    let filter = query.filter()?;
    let key = app.inventory_root_key().map_err(internal)?;
    app.store
        .missing_tag_counts(key, &filter)
        .await
        .map(Json)
        .map_err(internal)
}

/// Browse the current inventory, including files verified by direct folder jobs.
#[utoipa::path(get, path="/api/library/files", params(BrowseQuery), responses(
    (status=200, body=Vec<FileRecord>), (status=400, body=ErrorBody)))]
pub(super) async fn files(
    State(app): State<Application>,
    query: Result<Query<BrowseQuery>, QueryRejection>,
) -> Result<Json<Vec<FileRecord>>, ApiError> {
    let Query(query) = query.map_err(query_error)?;
    let (filter, offset, limit) = query.page()?;
    let key = app.inventory_root_key().map_err(internal)?;
    let files = app
        .store
        .inventory_files(key, &filter, offset, limit)
        .await
        .map_err(internal)?;
    Ok(Json(files))
}

/// Resolve an indexed track to its physical album copy.
#[utoipa::path(get, path="/api/library/albums/{track_id}", params(("track_id"=String, Path)),
    responses((status=200, body=LibraryAlbum), (status=404, body=ErrorBody)))]
pub(super) async fn album(
    State(app): State<Application>,
    Path(track_id): Path<String>,
) -> Result<Json<LibraryAlbum>, ApiError> {
    app.library_album(&track_id)
        .await
        .map_err(internal)?
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "library_album_not_found"))
}

/// Capture all matching file IDs in one read, or review a current selection.
#[utoipa::path(post, path="/api/library/selection", request_body=SelectionRequest, responses(
    (status=200, body=SelectionSnapshot), (status=400, body=ErrorBody)))]
pub(super) async fn selection(
    State(app): State<Application>,
    request: Result<Json<SelectionRequest>, JsonRejection>,
) -> Result<Json<SelectionSnapshot>, ApiError> {
    let Json(request) = request.map_err(selection_error)?;
    select(&app, None, request).await
}

/// Resolve explicit IDs against the inventory in one read, including retained tombstones.
#[utoipa::path(post, path="/api/library/records", request_body=RecordsRequest, responses(
    (status=200, body=Vec<FileRecord>), (status=400, body=ErrorBody)))]
pub(super) async fn records(
    State(app): State<Application>,
    request: Result<Json<RecordsRequest>, JsonRejection>,
) -> Result<Json<Vec<FileRecord>>, ApiError> {
    let Json(request) = request.map_err(selection_error)?;
    let key = app.inventory_root_key().map_err(internal)?;
    let records = app
        .store
        .inventory_records(key, &request.ids)
        .await
        .map_err(internal)?;
    Ok(Json(records))
}

#[utoipa::path(get, path="/api/library/events", responses(
    (status=200, description="Named library events carry the persistent inventory revision.",
        content_type="text/event-stream", body=String)))]
pub(super) async fn events(
    State(app): State<Application>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let key = app.inventory_root_key().map_err(internal)?.to_owned();
    let mut revision = app.store.inventory_revision(&key).await.map_err(internal)?;
    let stop = app.clone();
    let stream = async_stream::stream! {
        loop {
            let Ok(event) = Event::default().event("library").json_data(LibraryRevision { revision }) else { break };
            yield Ok::<_, Infallible>(event);
            loop {
                tokio::time::sleep(Duration::from_millis(750)).await;
                let Ok(next) = app.store.inventory_revision(&key).await else { return };
                if next != revision {
                    revision = next;
                    break;
                }
            }
        }
    }
    .take_until(async move { stop.stopping().await });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}
