use anyhow::{Context, Result};
use musicdrawer::{
    application::Application,
    http,
    infrastructure::{
        providers::{DEFAULT_COVER_ART, DEFAULT_LRCLIB, DEFAULT_MUSICBRAINZ, Providers},
        storage::Store,
    },
};
use std::{env, path::PathBuf};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "musicdrawer=info".into()),
        )
        .init();
    let root = PathBuf::from(
        env::var_os("MUSIC_ROOT").context("Set MUSIC_ROOT to the mounted music directory")?,
    )
    .canonicalize()
    .context("opening MUSIC_ROOT")?;
    anyhow::ensure!(root.is_dir(), "MUSIC_ROOT must be a directory");
    let address = env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let listener = TcpListener::bind(&address).await?;
    let url = env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://musicdrawer.db".into());
    let store = Store::connect(&url).await?;
    let providers = Providers::with_endpoints(
        &env::var("MUSICBRAINZ_BASE_URL").unwrap_or_else(|_| DEFAULT_MUSICBRAINZ.into()),
        &env::var("COVER_ART_BASE_URL").unwrap_or_else(|_| DEFAULT_COVER_ART.into()),
        &env::var("LRCLIB_BASE_URL").unwrap_or_else(|_| DEFAULT_LRCLIB.into()),
    )?;
    let app = Application::start(root, store, providers);
    let assets = env::var_os("STATIC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "apps/web/dist".into());
    tracing::info!(address = %listener.local_addr()?, "serving MusicDrawer");
    axum::serve(listener, http::router(app, assets)).await?;
    Ok(())
}
