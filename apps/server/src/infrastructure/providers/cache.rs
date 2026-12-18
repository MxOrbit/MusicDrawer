//! An application-scoped store, with a read policy and counters for each
//! individual lookup. No database transaction spans a provider request.
use std::{
    cell::Cell,
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use anyhow::Result;
use serde::{Serialize, de::DeserializeOwned};
use tokio::task::spawn_blocking;

use super::Providers;
use crate::{
    application::{root_key, telemetry},
    domain::{
        diagnostics::SourceUsage,
        refinement::Catalog,
        stats::Provider,
        tagging::{Artwork, TagField},
    },
    infrastructure::{
        audio::source_assets::{self, Asset, AssetProof, EmbeddedReference},
        filesystem::FileIdentity,
        storage::{SourceCacheKind, Store},
    },
};

#[derive(Clone)]
pub(super) struct Cache(Arc<Resources>);

struct Resources {
    store: Store,
    ttl_days: u64,
    root: PathBuf,
    root_key: Option<String>,
    metadata_reads: Mutex<HashMap<String, Weak<MetadataRead>>>,
}

// A database read started before a cache commit can still return a miss after
// the HTTP request is complete. Retain the validated response for those readers.
struct MetadataRead {
    cache: Arc<Resources>,
    key: String,
    response: OnceLock<serde_json::Value>,
}

impl MetadataRead {
    fn start(cache: &Arc<Resources>, key: &str) -> Arc<Self> {
        let mut reads = cache.metadata_reads.lock().unwrap();
        if let Some(read) = reads.get(key).and_then(Weak::upgrade) {
            return read;
        }
        let read = Arc::new(Self {
            cache: cache.clone(),
            key: key.to_owned(),
            response: OnceLock::new(),
        });
        reads.insert(key.to_owned(), Arc::downgrade(&read));
        read
    }
}

impl Drop for MetadataRead {
    fn drop(&mut self) {
        let mut reads = self.cache.metadata_reads.lock().unwrap();
        if reads
            .get(&self.key)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
        {
            reads.remove(&self.key);
        }
    }
}

struct Lookup {
    cache: Option<Cache>,
    prefer_cache: bool,
    retries: LookupRetries,
    usage: Cell<SourceUsage>,
    association: Cell<Option<Provider>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupRetries {
    Provider,
    Tag,
    Archive { defer_cooldown: bool },
}

tokio::task_local! { static LOOKUP: Lookup; }

impl Providers {
    pub fn with_cache_ttl_days(mut self, days: u64) -> Self {
        self.cache_ttl_days = days;
        self
    }

    pub(crate) fn use_cache(&mut self, store: Store, root: PathBuf) {
        let cache = Arc::new(Resources {
            store,
            ttl_days: self.cache_ttl_days,
            root_key: root_key(&root).ok(),
            metadata_reads: Mutex::default(),
            root,
        });
        let weak = Arc::downgrade(&cache);
        tokio::spawn(async move {
            loop {
                let Some(cache) = weak.upgrade() else { break };
                let delay = match cache.store.source_cache_prune(now(), 256).await {
                    Ok(256) => Duration::from_secs(1),
                    Ok(_) => Duration::from_secs(3600),
                    Err(error) => {
                        tracing::warn!(%error, "could not prune expired source cache entries");
                        Duration::from_secs(300)
                    }
                };
                drop(cache);
                tokio::time::sleep(delay).await;
            }
        });
        self.cache = Some(Cache(cache));
    }

    pub(crate) async fn lookup_scope<F: Future>(
        &self,
        prefer_cache: bool,
        lookup: F,
    ) -> (F::Output, SourceUsage) {
        self.scoped_lookup(prefer_cache, LookupRetries::Provider, lookup)
            .await
    }

    pub(crate) async fn tag_lookup_scope<F: Future>(
        &self,
        prefer_cache: bool,
        lookup: F,
    ) -> (F::Output, SourceUsage) {
        self.scoped_lookup(prefer_cache, LookupRetries::Tag, lookup)
            .await
    }

    pub(crate) async fn archive_lookup_scope<F: Future>(
        &self,
        prefer_cache: bool,
        defer_cooldown: bool,
        lookup: F,
    ) -> (F::Output, SourceUsage) {
        self.scoped_lookup(
            prefer_cache,
            LookupRetries::Archive { defer_cooldown },
            lookup,
        )
        .await
    }

    async fn scoped_lookup<F: Future>(
        &self,
        prefer_cache: bool,
        retries: LookupRetries,
        lookup: F,
    ) -> (F::Output, SourceUsage) {
        let context = Lookup {
            cache: self.cache.clone(),
            prefer_cache,
            retries,
            usage: Cell::default(),
            association: Cell::default(),
        };
        LOOKUP
            .scope(context, async {
                let result = lookup.await;
                confirm_association();
                (result, LOOKUP.with(|scope| scope.usage.get()))
            })
            .await
    }
}

pub(super) fn file_retries(joined_short_retry: bool) -> bool {
    LOOKUP
        .try_with(|lookup| match lookup.retries {
            LookupRetries::Provider => false,
            LookupRetries::Tag => !joined_short_retry,
            LookupRetries::Archive { .. } => true,
        })
        .unwrap_or(false)
}

pub(super) fn defer_cooldown() -> bool {
    LOOKUP
        .try_with(|lookup| {
            matches!(
                lookup.retries,
                LookupRetries::Archive {
                    defer_cooldown: true
                }
            )
        })
        .unwrap_or(false)
}

pub(super) fn defer_unavailable() -> bool {
    defer_cooldown()
        || LOOKUP
            .try_with(|lookup| lookup.retries == LookupRetries::Tag)
            .unwrap_or(false)
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn record(usage: SourceUsage) {
    let _ = LOOKUP.try_with(|lookup| {
        let mut counts = lookup.usage.get();
        counts.network_requests += usage.network_requests;
        counts.cache_hits += usage.cache_hits;
        counts.shared_requests += usage.shared_requests;
        counts.associations += usage.associations;
        lookup.usage.set(counts);
    });
}

pub(super) fn network_request() {
    record(SourceUsage {
        network_requests: 1,
        ..Default::default()
    });
}

fn source_usage(provider: Provider, usage: SourceUsage) {
    record(usage);
    telemetry::source_usage(provider, usage);
}

pub(super) fn shared_request(provider: Provider) {
    source_usage(
        provider,
        SourceUsage {
            shared_requests: 1,
            ..Default::default()
        },
    );
}

pub(crate) fn association_used(catalog: Catalog) {
    // Candidate IDs are tried serially. An album parked before its first
    // request will repeat this step, so charge it only once the lookup proceeds.
    confirm_association();
    let _ = LOOKUP.try_with(|lookup| lookup.association.set(Some(catalog_provider(catalog))));
}

pub(super) fn confirm_association() {
    if let Ok(Some(provider)) = LOOKUP.try_with(|lookup| lookup.association.take()) {
        source_usage(
            provider,
            SourceUsage {
                associations: 1,
                ..Default::default()
            },
        );
    }
}

fn cache_hit(provider: Provider) {
    confirm_association();
    source_usage(
        provider,
        SourceUsage {
            cache_hits: 1,
            ..Default::default()
        },
    );
}

pub(super) fn catalog_provider(catalog: Catalog) -> Provider {
    match catalog {
        Catalog::Musicbrainz => Provider::Musicbrainz,
        Catalog::Discogs => Provider::Discogs,
        Catalog::Qqmusic => Provider::Qqmusic,
        Catalog::Netease => Provider::Netease,
        Catalog::Kugou => Provider::Kugou,
        Catalog::Migu => Provider::Migu,
        Catalog::Kuwo => Provider::Kuwo,
    }
}

/// Hash structured keys, including the provider origin, request variant and
/// any authorization partition. Never retain URLs or credentials as key text.
pub(super) fn key(parts: &impl Serialize) -> String {
    let bytes = serde_json::to_vec(parts).expect("source cache key contains only scalar values");
    blake3::hash(&bytes).to_hex().to_string()
}

fn current() -> Option<(Cache, bool)> {
    LOOKUP
        .try_with(|lookup| {
            lookup
                .cache
                .clone()
                .map(|cache| (cache, lookup.prefer_cache))
        })
        .ok()
        .flatten()
}

pub(super) async fn metadata<T: Serialize + DeserializeOwned>(
    provider: Provider,
    key: &str,
    query: impl Future<Output = Result<Option<T>>>,
    valid: impl Fn(&T) -> bool,
) -> Result<Option<T>> {
    let Some((cache, prefer_cache)) = current() else {
        return query.await;
    };
    let cache = cache.0;
    let kind = SourceCacheKind::Metadata;
    let read = (prefer_cache && cache.ttl_days > 0).then(|| MetadataRead::start(&cache, key));
    if prefer_cache {
        match cache.store.source_cache_get(kind, key, now()).await {
            Ok(Some(entry)) => {
                if let Ok(data) = serde_json::from_value::<T>(entry.payload)
                    && valid(&data)
                {
                    cache_hit(provider);
                    return Ok(Some(data));
                }
                let _ = cache
                    .store
                    .source_cache_invalidate(kind, key, &entry.revision)
                    .await;
            }
            Ok(None) => {}
            Err(error) => tracing::debug!(%error, "source metadata cache unavailable"),
        }
        if let Some(payload) = read.as_ref().and_then(|read| read.response.get())
            && let Ok(data) = T::deserialize(payload)
            && valid(&data)
        {
            shared_request(provider);
            return Ok(Some(data));
        }
    }
    let result = query.await?;
    if cache.ttl_days > 0
        && let Some(data) = result.as_ref().filter(|item| valid(item))
    {
        let save = async {
            let payload = serde_json::to_value(data)?;
            let payload = match &read {
                Some(read) => read.response.get_or_init(|| payload),
                None => &payload,
            };
            cache
                .store
                .source_cache_put(kind, key, payload, now(), cache.ttl_days)
                .await
        };
        if let Err(error) = save.await {
            tracing::debug!(%error, "could not store source metadata");
        }
    }
    Ok(result)
}

async fn read_asset(cache: &Resources, key: &str) -> Result<Option<Asset>> {
    let Some(root_id) = &cache.root_key else {
        return Ok(None);
    };
    let key = self::key(&(root_id, key));
    let kind = SourceCacheKind::Asset;
    let Some(entry) = cache.store.source_cache_get(kind, &key, now()).await? else {
        return Ok(None);
    };
    let root = cache.root.clone();
    let reference: EmbeddedReference = serde_json::from_value(entry.payload)?;
    let mut current = cache
        .store
        .inventory_input(root_id, &reference.file_id)
        .await?;
    // A simultaneous verified rename can commit between resolving the
    // ID and opening the old path. Retry once at the new location.
    for attempt in 0..2 {
        let Some(input) = current else { break };
        let read = {
            let root = root.clone();
            let reference = reference.clone();
            let input = input.clone();
            spawn_blocking(move || {
                source_assets::read_embedded(&root, &input.path, &input.file, &reference)
            })
            .await?
        };
        if read.as_ref().is_ok_and(Option::is_some) {
            return read;
        }
        current = cache
            .store
            .inventory_input(root_id, &reference.file_id)
            .await?;
        if current.as_ref() == Some(&input) {
            if cache
                .store
                .inventory_path_pending(root_id, &input.path)
                .await?
            {
                return Ok(None);
            }
            read?;
            break;
        }
        if attempt == 1 {
            return Ok(None);
        }
    }
    cache
        .store
        .source_cache_invalidate(kind, &key, &entry.revision)
        .await?;
    Ok(None)
}

async fn cached_asset(key: &str) -> Option<Asset> {
    let (cache, true) = current()? else {
        return None;
    };
    match read_asset(&cache.0, key).await {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(%error, "could not verify cached provider asset");
            None
        }
    }
}

pub(super) async fn artwork(
    provider: Provider,
    key: &str,
    query: impl Future<Output = Result<Option<Artwork>>>,
) -> Result<Option<Artwork>> {
    if let Some(Asset::Artwork(artwork)) = cached_asset(key).await {
        cache_hit(provider);
        return Ok(Some(artwork));
    }
    query.await
}

pub(super) async fn lyrics(
    provider: Provider,
    key: Option<&str>,
    query: impl Future<Output = Result<Option<String>>>,
) -> Result<Option<String>> {
    if let Some(key) = key
        && let Some(Asset::Lyrics(lyrics)) = cached_asset(key).await
    {
        cache_hit(provider);
        return Ok(Some(lyrics));
    }
    query.await
}

impl Providers {
    /// Called after a verified audio replacement. A failed read-back or a cache
    /// error cannot change the outcome of the user's completed write.
    pub(crate) async fn record_assets(
        &self,
        file_id: String,
        path: String,
        published: FileIdentity,
        proofs: Vec<AssetProof>,
        fields: Vec<TagField>,
    ) {
        let Some(Cache(cache)) = &self.cache else {
            return;
        };
        let Some(root_id) = &cache.root_key else {
            return;
        };
        if proofs.is_empty() || cache.ttl_days == 0 {
            return;
        }
        let root = cache.root.clone();
        let receipts = spawn_blocking(move || {
            let mut entries = Vec::new();
            for proof in proofs {
                if !fields.contains(&proof.field()) {
                    continue;
                }
                match proof.capture(&root, &path, &file_id, &published) {
                    Ok(Some(reference)) => entries.push((proof.key, reference)),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(%error, "could not verify written provider asset")
                    }
                }
            }
            entries
        })
        .await;
        let Ok(receipts) = receipts else { return };
        for (id, reference) in receipts {
            let save = async {
                let payload = serde_json::to_value(reference)?;
                let key = key(&(root_id, id));
                cache
                    .store
                    .source_cache_put(
                        SourceCacheKind::Asset,
                        &key,
                        &payload,
                        now(),
                        cache.ttl_days,
                    )
                    .await
            };
            if let Err(error) = save.await {
                tracing::debug!(%error, "could not cache written provider asset");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection, SqliteConnection};

    #[tokio::test]
    async fn a_late_reader_shares_validated_metadata_until_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("cache.db").display()
        );
        let store = Store::connect(&url).await?;
        let mut db = SqliteConnection::connect(&url).await?;
        let lock = db.begin_with("BEGIN IMMEDIATE").await?;
        let mut providers = Providers::new()?.with_cache_ttl_days(1);
        providers.use_cache(store, temp.path().to_owned());
        let (received, ready) = tokio::sync::oneshot::channel();
        let fetch = async {
            received.send(()).unwrap();
            Ok(Some(42_u32))
        };
        let provider = Provider::Musicbrainz;
        let first = providers.lookup_scope(true, metadata(provider, "release", fetch, |_| true));
        tokio::pin!(first);
        tokio::select! {
            result = &mut first => panic!("write finished while locked: {result:?}"),
            signal = ready => signal?,
        }
        let read = || {
            providers.lookup_scope(
                true,
                metadata(
                    provider,
                    "release",
                    async { anyhow::bail!("unexpected second request") },
                    |value: &u32| *value == 42,
                ),
            )
        };
        let (late, usage) = read().await;
        assert_eq!(late?, Some(42));
        assert_eq!((usage.shared_requests, usage.cache_hits), (1, 0));
        lock.rollback().await?;
        assert_eq!(first.await.0?, Some(42));
        let (cached, usage) = read().await;
        assert_eq!(cached?, Some(42));
        assert_eq!((usage.shared_requests, usage.cache_hits), (0, 1));
        Ok(())
    }
}
