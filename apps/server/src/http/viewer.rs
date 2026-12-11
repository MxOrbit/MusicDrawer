use std::{ops::Range, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use tokio::task::spawn_blocking;
use utoipa::{IntoParams, ToSchema};

use super::{ApiError, ErrorBody, internal};
use crate::application::{
    Application,
    viewer::{ViewerError, ViewerFile},
};

const CHUNK_BYTES: u64 = 64 * 1024;
const PRIVATE_HEADERS: [(header::HeaderName, &str); 2] = [
    (header::CACHE_CONTROL, "private, no-store"),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
];

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct FileQuery {
    /// Stable ID of a current library file.
    file_id: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct VersionQuery {
    /// Stable ID of a current library file.
    file_id: String,
    /// Opaque revision from the file endpoint.
    revision: String,
}

#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
struct BinaryBody(Vec<u8>);

impl IntoResponse for BinaryBody {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/viewer/file", get(file))
        .route("/viewer/audio", get(audio).head(audio_head))
        .route("/viewer/cover", get(cover))
}

#[utoipa::path(get, path="/api/viewer/file", operation_id="get_viewer_file",
    params(FileQuery), responses(
    (status=200, body=ViewerFile), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn file(
    State(app): State<Application>,
    query: Result<Query<FileQuery>, QueryRejection>,
) -> impl IntoResponse {
    let response = async {
        let Query(query) = query.map_err(|_| invalid())?;
        app.viewer_file(query.file_id)
            .await
            .map(Json)
            .map_err(error)
    }
    .await;
    (PRIVATE_HEADERS, response)
}

#[utoipa::path(get, path="/api/viewer/cover", operation_id="get_viewer_cover",
    params(VersionQuery), responses(
    (status=200, description="Supported embedded cover", body=inline(BinaryBody), content_type="image/*"),
    (status=400, body=ErrorBody), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn cover(
    State(app): State<Application>,
    query: Result<Query<VersionQuery>, QueryRejection>,
) -> impl IntoResponse {
    let response = async {
        let Query(query) = query.map_err(|_| invalid())?;
        let artwork = app
            .viewer_cover(query.file_id, query.revision)
            .await
            .map_err(error)?;
        Ok::<_, ApiError>((
            [(header::CONTENT_TYPE, artwork.mime)],
            BinaryBody(artwork.data),
        ))
    }
    .await;
    (PRIVATE_HEADERS, response)
}

/// Stream audio from the exact file version inspected by the viewer.
#[utoipa::path(get, path="/api/viewer/audio", operation_id="get_viewer_audio",
    params(VersionQuery, ("Range" = Option<String>, Header, description="A single byte range")),
    responses(
    (status=200, description="Audio file", body=inline(BinaryBody), content_type="audio/*",
        headers(("Accept-Ranges" = String), ("Content-Length" = u64))),
    (status=206, description="Audio byte range", body=inline(BinaryBody), content_type="audio/*",
        headers(("Accept-Ranges" = String), ("Content-Range" = String), ("Content-Length" = u64))),
    (status=400, body=ErrorBody), (status=404, body=ErrorBody), (status=409, body=ErrorBody),
    (status=416, description="Unsatisfiable or unsupported range", headers(("Content-Range" = String)))))]
pub(super) async fn audio(
    State(app): State<Application>,
    query: Result<Query<VersionQuery>, QueryRejection>,
    headers: HeaderMap,
) -> impl IntoResponse {
    (
        PRIVATE_HEADERS,
        audio_response(app, query, Some(headers)).await,
    )
}

#[utoipa::path(head, path="/api/viewer/audio", operation_id="head_viewer_audio",
    params(VersionQuery), responses(
    (status=200, description="Audio headers", headers(("Accept-Ranges" = String), ("Content-Length" = u64))),
    (status=400, description="Invalid query"), (status=404, description="File unavailable"),
    (status=409, description="Revision changed")))]
pub(super) async fn audio_head(
    State(app): State<Application>,
    query: Result<Query<VersionQuery>, QueryRejection>,
) -> impl IntoResponse {
    (PRIVATE_HEADERS, audio_response(app, query, None).await)
}

async fn audio_response(
    app: Application,
    query: Result<Query<VersionQuery>, QueryRejection>,
    headers: Option<HeaderMap>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| invalid())?;
    let (audio, mime) = app
        .viewer_audio(query.file_id, query.revision)
        .await
        .map_err(error)?;
    let size = audio.size;
    let mut response = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    let (status, range) = match byte_range(headers.as_ref(), size) {
        Ok(Some(range)) => {
            response = response.header(
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{size}", range.start, range.end - 1),
            );
            (StatusCode::PARTIAL_CONTENT, range)
        }
        Ok(None) => (StatusCode::OK, 0..size),
        Err(()) => {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .map_err(internal);
        }
    };
    let length = range.end - range.start;
    let body = if headers.is_none() {
        Body::empty()
    } else {
        let audio = Arc::new(audio);
        Body::from_stream(async_stream::stream! {
            let mut offset = range.start;
            while offset < range.end {
                let count = CHUNK_BYTES.min(range.end - offset);
                let audio = audio.clone();
                let read = spawn_blocking(move || audio.read_at(offset, count as usize)).await;
                match read {
                    Ok(Ok(bytes)) => yield Ok(bytes),
                    Ok(Err(error)) => {
                        yield Err(std::io::Error::other(error));
                        break;
                    }
                    Err(error) => {
                        yield Err(std::io::Error::other(error));
                        break;
                    }
                }
                offset += count;
            }
        })
    };

    response
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(internal)
}

fn byte_range(headers: Option<&HeaderMap>, size: u64) -> Result<Option<Range<u64>>, ()> {
    let Some(headers) = headers else {
        return Ok(None);
    };
    // This endpoint doesn't provide validators for If-Range. Fall back to a full response.
    if headers.contains_key(header::IF_RANGE) {
        return Ok(None);
    }
    let mut values = headers.get_all(header::RANGE).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let (unit, bounds) = value
        .to_str()
        .map_err(|_| ())?
        .trim()
        .split_once('=')
        .ok_or(())?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Ok(None);
    }
    if values.next().is_some() || size == 0 {
        return Err(());
    }
    let (start, end) = bounds.split_once('-').ok_or(())?;
    if start.is_empty() {
        let count = decimal(end)?;
        return (count > 0)
            .then_some(Some(size.saturating_sub(count)..size))
            .ok_or(());
    }
    let start = decimal(start)?;
    let end = if end.is_empty() {
        size
    } else {
        decimal(end)?.saturating_add(1).min(size)
    };
    (start < end).then_some(Some(start..end)).ok_or(())
}

fn decimal(value: &str) -> Result<u64, ()> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(());
    }
    Ok(value.bytes().fold(0u64, |number, byte| {
        number
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'))
    }))
}

fn invalid() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_viewer")
}

fn error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<ViewerError>() {
        Some(ViewerError::Invalid) => invalid(),
        Some(ViewerError::Unavailable) => {
            ApiError(StatusCode::NOT_FOUND, "viewer_file_unavailable")
        }
        Some(ViewerError::CoverNotFound) => ApiError(StatusCode::NOT_FOUND, "cover_not_found"),
        Some(ViewerError::Changed) => ApiError(StatusCode::CONFLICT, "viewer_file_changed"),
        None => internal(error),
    }
}
