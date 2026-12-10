use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::{sync::oneshot, task::spawn_blocking};
use utoipa::{IntoParams, ToSchema};

use crate::{application::Application, infrastructure::discovery};

use super::{ApiError, ErrorBody, internal};

const DEFAULT_LIMIT: u16 = 100;
const MAX_LIMIT: u16 = 200;

pub(super) fn routes() -> Router<Application> {
    Router::new().route("/library/files", get(files))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct FilesQuery {
    /// Directory relative to the music root. Empty selects the root.
    #[serde(default)]
    directory: String,
    /// Case-insensitive substring of the root-relative path.
    #[serde(default)]
    q: String,
    /// Exclusive cursor returned by the previous page for this directory and query.
    after: Option<String>,
    /// Page size from 1 through 200. Defaults to 100.
    limit: Option<u16>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct LibraryFilesPage {
    /// Audio file paths relative to the music root in component-wise filename order.
    files: Vec<String>,
    has_more: bool,
    #[schema(required = true)]
    next_cursor: Option<String>,
}

/// Browse audio paths recursively without reading tags or creating a job.
#[utoipa::path(get, path="/api/library/files", params(FilesQuery), responses(
    (status=200, body=LibraryFilesPage), (status=400, body=ErrorBody)))]
pub(super) async fn files(
    State(app): State<Application>,
    query: Result<Query<FilesQuery>, QueryRejection>,
) -> Result<Json<LibraryFilesPage>, ApiError> {
    let Query(query) = query.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_query"))?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_page_size"));
    }
    if query
        .after
        .as_deref()
        .is_some_and(|after| !discovery::valid_file_cursor(&query.directory, after))
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_query"));
    }

    let root = app.root.clone();
    let limit = usize::from(limit);
    // Dropping the request future closes the channel and stops the blocking walk.
    let (request, _request_lifetime) = oneshot::channel::<()>();
    let mut files = spawn_blocking(move || {
        discovery::music_page(
            &root,
            &query.directory,
            query.after.as_deref(),
            &query.q,
            limit + 1,
            || !request.is_closed(),
        )
    })
    .await
    .map_err(internal)?
    .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))?;
    let has_more = files.len() > limit;
    files.truncate(limit);
    let next_cursor = if has_more {
        files.last().cloned()
    } else {
        None
    };

    Ok(Json(LibraryFilesPage {
        files,
        has_more,
        next_cursor,
    }))
}
