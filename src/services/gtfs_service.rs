use crate::environment::AppConfig;
use crate::models::{
    cast_vehicle_type, clean_identifier, default_location_type, CachedDataResponse,
    ClusterRouteConnection, GTFSData, GTFSRouteData, GTFSStop, GTFSStopData, LatLong, NandiPattern,
    NandiPatternDetails, NandiRoutesRes, PlatformInfo, ProviderStopCodeRecord, RouteStopMapping,
    SeatLayoutMappingRecord, ServiceTierType, StaticFleetInfo, StaticFleetInfoRecord, StopGeojson,
    StopGeojsonRecord, StopRegionalNameRecord, SuburbanStopInfo, SuburbanStopInfoRecord,
};
use crate::models::{GTFSAlternateStopData, TripDetails, TripStopDetail};
use crate::services::chalo_vehicle_cache::chalo_gtfs_ids;
use crate::services::gtfs_db_source::{
    is_fare_stage_dict, overlays_from_patterns, parse_headsign_stage, plan_feed_actions, DbTrip,
    DbTrips, FeedAction, GtfsDbSource, TripOverlay,
};
use crate::services::off_route_line;
use crate::services::operator::{is_supported_operator_gtfs_id, OperatorService};
use crate::services::route_service_tiers;
use crate::services::trip_service::check_shard;
use crate::services::webhook;
use crate::tools::error::{AppError, AppResult};
use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use csv::ReaderBuilder;
use futures::future::join_all;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json;
use sha2::{Digest, Sha256};
use shared::call_external_api;
use shared::tools::callapi::{call_api, Protocol};
use shared::tools::prometheus::CALL_EXTERNAL_API;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};
use url::Url;

fn get_sha256_hash<T: Serialize>(val: &T) -> String {
    let json = serde_json::to_vec(val).unwrap(); // handles f64 fine
    let mut hasher = Sha256::new();
    hasher.update(json);
    format!("{:x}", hasher.finalize())
}

const SENTINEL_CLUSTER_ID: &str = "INVALID_SENTINEL";

fn parse_cluster_id_from_info_json(info_json: Option<&str>) -> Option<String> {
    let raw = info_json?.trim();
    if raw.is_empty() || raw == "{}" {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(raw).ok()?;
    let cid = parsed.get("clusterId")?.as_str()?;
    if cid == SENTINEL_CLUSTER_ID {
        return None;
    }
    Some(cid.to_string())
}

/// Per-file entry in the preprocessed-data manifest (`metadata.json`).
#[derive(Debug, Clone, serde::Deserialize)]
struct ManifestFile {
    sha256: String,
    count: i64,
}

/// `metadata.json` produced by the Nandi GTFS preprocessor. The preprocessor
/// writes this file last, so its presence means every data file is complete.
/// Unknown fields (build_commit, stats, generated_at, ...) are ignored.
#[derive(Debug, Clone, serde::Deserialize)]
struct PreprocessedManifest {
    version: String,
    #[serde(default)]
    gtfs_feeds: Vec<String>,
    #[serde(default)]
    files: HashMap<String, ManifestFile>,
}

/// What the preprocessed files hold, feed by feed.
#[derive(Default)]
struct PreprocessedFeeds {
    routes: Vec<NandiRoutesRes>,
    patterns: Vec<NandiPatternDetails>,
    stops: Vec<GTFSStop>,
    /// The feeds whose rows are above.
    loaded: HashSet<String>,
    /// The feeds left out whole, each with what is wrong with it.
    unreadable: BTreeMap<String, String>,
}

/// One preprocessed file, `{ gtfs_id -> rows }`, each feed's rows parsed apart
/// from the others' so an error says whose it is. Empty if there is no such file.
async fn read_feed_file<T: serde::de::DeserializeOwned>(
    dir: &std::path::Path,
    name: &str,
) -> AppResult<HashMap<String, Result<Vec<T>, String>>> {
    let path = dir.join(name);
    if !path.exists() {
        warn!("{} not found in {}", name, dir.display());
        return Ok(HashMap::new());
    }
    let json = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to read {}: {}", name, e)))?;
    let feeds: HashMap<String, &serde_json::value::RawValue> = serde_json::from_str(&json)
        .map_err(|e| AppError::Internal(format!("Failed to parse {}: {}", name, e)))?;
    Ok(feeds
        .into_iter()
        .map(|(gtfs_id, rows)| {
            let rows = serde_json::from_str(rows.get()).map_err(|e| format!("{}: {}", name, e));
            (gtfs_id, rows)
        })
        .collect())
}

async fn read_manifest(dir: &std::path::Path) -> AppResult<PreprocessedManifest> {
    let raw = tokio::fs::read_to_string(dir.join("metadata.json"))
        .await
        .map_err(|e| AppError::Internal(format!("Failed to read metadata.json: {}", e)))?;
    serde_json::from_str(&raw)
        .map_err(|e| AppError::Internal(format!("Failed to parse metadata.json: {}", e)))
}

/// Whether `data` can answer for a feed: it has its routes, their stops and the
/// order they come in.
fn serves_feed(data: &GTFSData, gtfs_id: &str) -> bool {
    data.routes_by_gtfs
        .get(gtfs_id)
        .is_some_and(|routes| !routes.is_empty())
        && data.stops_by_gtfs.contains_key(gtfs_id)
        && data.route_data_by_gtfs.contains_key(gtfs_id)
}

/// Trip details for `/example-trip`, keyed gtfs_id -> route code.
type TripDetailsCache = HashMap<String, HashMap<String, TripDetails>>;

/// `/version/{gtfs_id}` for a DB feed: the routes hash combined with the
/// `gtfs_feed.version` it was built at, so a committed edit to stops or stop
/// order - which the routes hash alone does not see - still moves the version.
fn db_feed_data_hash(routes_hash: &str, version: i64, off_line_revision: Option<i64>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(routes_hash.as_bytes());
    hasher.update(b"|gtfs_feed.version=");
    hasher.update(version.to_string().as_bytes());
    // The stops off their routes' lines change without the feed's version
    // (services::off_route_line): a client that caches by this hash must read
    // them again. A feed never measured hashes as it did before they existed.
    if let Some(revision) = off_line_revision.filter(|&r| r > 0) {
        hasher.update(b"|off_route_line=");
        hasher.update(revision.to_string().as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// A DB feed's unlisted stops by stop code, the way `build_stops_by_gtfs` keys
/// its listed ones: the last of several stops sharing a code wins.
fn unlisted_by_code(stops: Vec<GTFSStop>) -> HashMap<String, GTFSStop> {
    stops.into_iter().map(|s| (s.code.clone(), s)).collect()
}

/// Replace one feed's entry in a per-feed map: insert what the rebuild produced,
/// or drop the stale entry if the rebuild produced none.
fn replace_feed_entry<V>(
    target: &mut HashMap<String, V>,
    mut rebuilt: HashMap<String, V>,
    gtfs_id: &str,
) {
    match rebuilt.remove(gtfs_id) {
        Some(v) => {
            target.insert(gtfs_id.to_string(), v);
        }
        None => {
            target.remove(gtfs_id);
        }
    }
}

const SNAPSHOT_FILE: &str = "snapshot.bin";
const SNAPSHOT_FORMAT_VERSION: u32 = 1;

/// Fully-built, ready-to-serve data baked at image-build time; `gated_sha` (metadata.json hash) gates staleness.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    format_version: u32,
    manifest_version: String,
    gated_sha: String,
    data: GTFSData,
    trip_details_cache: HashMap<String, HashMap<String, TripDetails>>,
}

/// SHA-256 of a file's bytes on disk (hex). Used to verify preprocessed data
/// against the checksum the preprocessor recorded in `metadata.json`.
async fn sha256_of_file(path: &std::path::Path) -> AppResult<String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to read {}: {}", path.display(), e)))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

fn normalize_stop_name(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
pub struct GTFSService {
    config: AppConfig,
    data: Arc<ArcSwap<GTFSData>>,
    http_client: reqwest::Client,
    is_ready: Arc<RwLock<bool>>,
    last_update: Arc<RwLock<DateTime<Utc>>>,
    /// Separate cache for lazily-fetched trip details (avoids mutating main Arc<GTFSData>)
    trip_details_cache: Arc<RwLock<HashMap<String, HashMap<String, TripDetails>>>>,
    /// Pre-serialized JSON bytes for the /cached-data endpoint
    cached_data_bytes: Arc<ArcSwap<Vec<u8>>>,
    /// Set once at startup so refreshes can enrich routes with DB-only fields (e.g. encoded_polyline).
    operator_service: std::sync::OnceLock<Arc<dyn OperatorService>>,
    /// Source for DB-backed feeds; `None` only when `internal_database_url` is
    /// not set. Which feeds it actually serves from the DB is decided live -
    /// see `create_db_source`'s doc comment.
    db_source: Option<Arc<GtfsDbSource>>,
    /// Per DB feed, per route: the trips a DB feed borrows from preprocessed data.
    trip_overlays: Arc<RwLock<HashMap<String, HashMap<String, TripOverlay>>>>,
    /// Serialises everything that replaces `data`: a full refresh and a per-feed
    /// DB reload must not interleave, or one would overwrite the other's result.
    reload_lock: tokio::sync::Mutex<()>,
    /// When each `(old, new)` stop alias was last logged, so a caller still
    /// holding a merged-away id is reported without filling the log with one
    /// line per request. A plain `std::sync::Mutex` because the stop lookups
    /// that touch it are not all async; it is never held across an await.
    alias_log_seen: std::sync::Mutex<HashMap<(String, String), std::time::Instant>>,
    /// When each `(gtfs_id, station)` expansion was last logged, on the same
    /// terms as `alias_log_seen`.
    station_log_seen: std::sync::Mutex<HashMap<(String, String), std::time::Instant>>,
    /// When each `(gtfs_id, stop)` replacement was last logged, on the same
    /// terms as `alias_log_seen`.
    replacement_log_seen: std::sync::Mutex<HashMap<(String, String), std::time::Instant>>,
    /// Who this pod says it is when it reports the feed versions it has loaded
    /// (`services::webhook`), so the fleet can tell when an edit is live
    /// everywhere.
    pod: webhook::PodIdentity,
    /// Whether webhooks may fire and where they may point. The dhall values
    /// only seed it: the poll loop asks this for the policy in force on every
    /// tick, so a dashboard change lands without a restart.
    webhook_policy: webhook::LivePolicy,
    /// A persistent cache-state write failure is worth one line, not one every
    /// poll tick.
    cache_state_warned: AtomicBool,
    /// So is a persistent failure to read or write the stops off their routes'
    /// lines (most likely 0037 not applied yet).
    off_route_line_warned: AtomicBool,
}

/// How often one `(old, new)` stop alias is logged at info.
const ALIAS_LOG_EVERY: Duration = Duration::from_secs(3600);

impl GTFSService {
    pub async fn new(config: AppConfig) -> AppResult<Self> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(config.connection_limit)
            .pool_idle_timeout(Duration::from_secs(config.http_pool_idle_timeout))
            .tcp_keepalive(Some(Duration::from_secs(config.http_tcp_keepalive)))
            .tcp_nodelay(true) // Disable Nagle's algorithm for lower latency
            .local_address(None) // Allow system to choose optimal local address
            .build()
            .map_err(|e| AppError::Internal(format!("Failed to create HTTP client: {}", e)))?;

        let db_source = Self::create_db_source(&config)?;
        let pod = webhook::PodIdentity::from_env(config.gtfs_pod_id.as_deref());
        let webhook_policy = webhook::LivePolicy::new(config.webhook_policy());

        let service = Self {
            config,
            data: Arc::new(ArcSwap::from_pointee(GTFSData::new())),
            http_client,
            is_ready: Arc::new(RwLock::new(false)),
            last_update: Arc::new(RwLock::new(Utc::now())),
            trip_details_cache: Arc::new(RwLock::new(HashMap::new())),
            cached_data_bytes: Arc::new(ArcSwap::from_pointee(Vec::new())),
            operator_service: std::sync::OnceLock::new(),
            db_source,
            trip_overlays: Arc::new(RwLock::new(HashMap::new())),
            reload_lock: tokio::sync::Mutex::new(()),
            alias_log_seen: std::sync::Mutex::new(HashMap::new()),
            station_log_seen: std::sync::Mutex::new(HashMap::new()),
            replacement_log_seen: std::sync::Mutex::new(HashMap::new()),
            pod,
            webhook_policy,
            cache_state_warned: AtomicBool::new(false),
            off_route_line_warned: AtomicBool::new(false),
        };

        Ok(service)
    }

    /// A lazy pool: nothing connects until the first load, so an unreachable DB
    /// never blocks boot. A DB feed that cannot load keeps serving its
    /// preprocessed data and the version poller retries it.
    ///
    /// Built whenever `internal_database_url` is set, regardless of whether
    /// `gtfs_db_feeds` (the static fallback list) is empty: which feeds are
    /// DB-backed is now decided live, per feed, by `gtfs_feed.data_source`
    /// (docs/gtfs-editor.md "Feed data source") - a feed can be flipped to
    /// `db` from the dashboard at any time, not just ones named here at boot.
    /// `gtfs_db_feeds` still matters for a feed with no `gtfs_feed` row yet
    /// (see `GtfsDbSource::live_feeds`) and for what a full rebuild loads as a
    /// DB feed at boot, before the first poll (`overlay_db_feeds`/
    /// `overlay_db_feeds_on_snapshot`); after that, the poll loop
    /// (`start_db_version_polling`) is what actually keeps every feed's mode
    /// in sync with its row, in both directions.
    fn create_db_source(config: &AppConfig) -> AppResult<Option<Arc<GtfsDbSource>>> {
        let Some(url) = config.internal_database_url.as_deref() else {
            if !config.gtfs_db_feeds.is_empty() {
                warn!(
                    "gtfs_db_feeds={:?} but internal_database_url is not set; serving them from preprocessed data",
                    config.gtfs_db_feeds
                );
            }
            return Ok(None);
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(config.db_acquire_timeout.max(1)))
            .connect_lazy(url)
            .map_err(|e| AppError::Internal(format!("Invalid internal_database_url: {}", e)))?;
        info!(
            "GTFS DB source ready (static fallback feeds: {:?}, version poll every {}s); \
             gtfs_feed.data_source is authoritative for any feed that has a row",
            config.gtfs_db_feeds, config.gtfs_version_poll_seconds
        );
        Ok(Some(Arc::new(GtfsDbSource::new(
            pool,
            config.gtfs_db_feeds.clone(),
        ))))
    }

    pub fn has_db_feeds(&self) -> bool {
        self.db_source.is_some()
    }

    pub fn set_operator_service(&self, op: Arc<dyn OperatorService>) {
        let _ = self.operator_service.set(op);
    }

    pub async fn load_initial_data(&self) -> AppResult<()> {
        info!("Loading initial GTFS data...");
        let start_time = std::time::Instant::now();

        // Preprocessed mode: load the pre-built snapshot; fall back to JSON if absent/stale.
        let temp_data = if self.config.use_preprocessed_data {
            match self.try_load_snapshot().await {
                Ok(Some(mut data)) => {
                    info!(
                        "Loaded pre-built snapshot in {:?} (skipped JSON parse + index build)",
                        start_time.elapsed()
                    );
                    // The snapshot was baked without the DB: rebuild DB feeds on top
                    // of it so it can never mask what the editor committed.
                    self.overlay_db_feeds_on_snapshot(&mut data).await;
                    data
                }
                Ok(None) => {
                    info!("No usable snapshot found; building data from preprocessed JSON");
                    self.fetch_and_process_data().await?
                }
                Err(e) => {
                    warn!(
                        "Snapshot load failed ({}); building data from preprocessed JSON",
                        e
                    );
                    self.fetch_and_process_data().await?
                }
            }
        } else {
            self.fetch_and_process_data().await?
        };

        self.data.store(Arc::new(temp_data));

        // Pre-serialize cached data while service is still loading
        self.update_cached_data_bytes().await;

        let mut is_ready = self.is_ready.write().await;
        *is_ready = true;

        let mut last_update = self.last_update.write().await;
        *last_update = Utc::now();

        let duration = start_time.elapsed();
        info!("Initial data load complete in {:?}", duration);
        Ok(())
    }

    /// Parse+index once and serialize `GTFSData` (+ trip cache) to snapshot.bin (for `--build-snapshot`). No Nandi; DB polylines re-applied at boot.
    pub async fn build_snapshot(&self) -> AppResult<std::path::PathBuf> {
        if !self.config.use_preprocessed_data {
            return Err(AppError::Internal(
                "build_snapshot requires use_preprocessed_data=true".to_string(),
            ));
        }
        let dir = std::path::Path::new(&self.config.preprocessed_data_dir);
        let manifest = self.verify_preprocessed_manifest(dir).await?;
        let gated_sha = sha256_of_file(&dir.join("metadata.json")).await?;
        Self::check_trip_shards(dir, &manifest).await?;

        info!("Building snapshot: parsing preprocessed JSON and constructing indices...");
        let build_start = std::time::Instant::now();
        let data = self.fetch_and_process_data().await?;
        let trip_details_cache = self.trip_details_cache.read().await.clone();
        info!(
            "Snapshot data built in {:?}, serializing...",
            build_start.elapsed()
        );

        let snapshot = Snapshot {
            format_version: SNAPSHOT_FORMAT_VERSION,
            manifest_version: manifest.version,
            gated_sha,
            data,
            trip_details_cache,
        };
        // Map-encoded MessagePack: keyed fields round-trip skip/rename/default like JSON.
        let mut bytes: Vec<u8> = Vec::new();
        let mut ser = rmp_serde::Serializer::new(&mut bytes).with_struct_map();
        snapshot
            .serialize(&mut ser)
            .map_err(|e| AppError::Internal(format!("Failed to serialize snapshot: {}", e)))?;
        let out_path = dir.join(SNAPSHOT_FILE);
        tokio::fs::write(&out_path, &bytes)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to write snapshot: {}", e)))?;
        info!(
            "Snapshot written: {} ({:.1} MB)",
            out_path.display(),
            bytes.len() as f64 / 1_048_576.0
        );
        Ok(out_path)
    }

    /// `/trip` reads the shards only when it is asked for a trip, so nothing but
    /// this would notice a feed whose trips all 404.
    async fn check_trip_shards(
        dir: &std::path::Path,
        manifest: &PreprocessedManifest,
    ) -> AppResult<()> {
        let mut unreadable = Vec::new();
        for name in manifest.files.keys() {
            if !name.starts_with("trip_stoptimes/") {
                continue;
            }
            let shard = tokio::fs::read(dir.join(name))
                .await
                .map_err(|e| AppError::Internal(format!("Failed to read {}: {}", name, e)))?;
            if let Err(e) = check_shard(&shard) {
                unreadable.push(format!("{name}: {e}"));
            }
        }
        if unreadable.is_empty() {
            return Ok(());
        }
        unreadable.sort();
        Err(AppError::Internal(format!(
            "Trips of {} feeds cannot be served: {}",
            unreadable.len(),
            unreadable.join("; ")
        )))
    }

    /// Load snapshot.bin: `Some` if valid, current and whole (populates trip cache, re-applies polylines); `None` otherwise.
    async fn try_load_snapshot(&self) -> AppResult<Option<GTFSData>> {
        let dir = std::path::Path::new(&self.config.preprocessed_data_dir);
        let snap_path = dir.join(SNAPSHOT_FILE);
        if !snap_path.exists() {
            return Ok(None);
        }

        let bytes = tokio::fs::read(&snap_path)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read snapshot: {}", e)))?;
        let snapshot: Snapshot = rmp_serde::from_slice(&bytes)
            .map_err(|e| AppError::Internal(format!("Failed to decode snapshot: {}", e)))?;

        if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
            warn!(
                "Snapshot format {} != expected {}; ignoring snapshot",
                snapshot.format_version, SNAPSHOT_FORMAT_VERSION
            );
            return Ok(None);
        }

        // Staleness gate: metadata.json must be byte-identical to build time.
        let current_sha = sha256_of_file(&dir.join("metadata.json")).await?;
        if current_sha != snapshot.gated_sha {
            warn!(
                "Snapshot is stale (metadata.json changed since build: {} != {}); ignoring snapshot",
                current_sha, snapshot.gated_sha
            );
            return Ok(None);
        }

        let missing: Vec<String> = read_manifest(dir)
            .await?
            .gtfs_feeds
            .into_iter()
            .filter(|feed| !serves_feed(&snapshot.data, feed))
            .collect();
        if !missing.is_empty() {
            error!(
                "Snapshot lacks feeds the manifest lists: {:?}; ignoring snapshot",
                missing
            );
            return Ok(None);
        }

        info!(
            "Snapshot accepted (manifest version={}); populating trip-details cache",
            snapshot.manifest_version
        );
        *self.trip_details_cache.write().await = snapshot.trip_details_cache;

        let mut data = snapshot.data;
        // Re-apply DB polylines (not Nandi) so a snapshot boot matches a JSON boot.
        self.enrich_routes_from_route_internal(&mut data.routes_by_gtfs)
            .await;
        self.enrich_routes_with_db_service_tiers(&mut data.routes_by_gtfs)
            .await;
        // Recompute hash after enrich.
        data.data_hash = self.compute_all_data_hashes(&data.routes_by_gtfs);
        // Rebuild the #[serde(skip)] field.
        data.pre_computed_stops_by_gtfs = Self::pre_compute_stops(
            &data.route_data_by_gtfs,
            &data.stop_regional_names_by_gtfs,
            &data.stops_by_gtfs,
        );

        Ok(Some(data))
    }

    async fn fetch_and_process_data(&self) -> AppResult<GTFSData> {
        let (data, trip_details) = self.build_data().await?;
        if let Some(trip_details) = trip_details {
            *self.trip_details_cache.write().await = trip_details;
        }
        Ok(data)
    }

    /// Build a complete `GTFSData`. Returns the example-trip details for
    /// preprocessed feeds alongside instead of writing them into the live cache,
    /// so a caller that swaps `data` can swap the cache with it.
    ///
    /// Complete, or an error: every feed the manifest lists is in it. To serve
    /// the rest would turn one feed's bad data into 404s for its riders, and
    /// nothing would say so. An error leaves them what they had - the image is
    /// not built, the new pod does not take over from the old one, a refresh
    /// keeps the data being served.
    async fn build_data(&self) -> AppResult<(GTFSData, Option<TripDetailsCache>)> {
        let mut temp_data = GTFSData::new();
        let mut preprocessed_trip_details_out: Option<TripDetailsCache> = None;
        let mut all_pattern_details = Vec::new();
        let mut all_routes = Vec::new();
        let mut all_stops = Vec::new();
        let mut already_visited: HashSet<String> = HashSet::new();

        // Track which gtfs_ids have been loaded from preprocessed files
        let mut preprocessed_gtfs_ids: HashSet<String> = HashSet::new();
        // Feeds the preprocessed files should have given us and did not, with why
        let mut lost_feeds: BTreeMap<String, String> = BTreeMap::new();

        // ── When use_preprocessed_data is true: prefer preprocessed files; fall back to Nandi only on issue ──
        if self.config.use_preprocessed_data {
            let preprocessed_dir = &self.config.preprocessed_data_dir;
            info!(
                "Loading GTFS data from preprocessed files in {} (priority source)",
                preprocessed_dir
            );

            match self.load_preprocessed_data(preprocessed_dir).await {
                Ok(feeds) => {
                    for (gtfs_id, reason) in &feeds.unreadable {
                        error!("Preprocessed feed {} is unusable: {}", gtfs_id, reason);
                    }
                    lost_feeds = feeds.unreadable;
                    if feeds.loaded.is_empty() {
                        warn!(
                            "Preprocessed data directory had no feeds. Falling back to Nandi APIs."
                        );
                    } else {
                        preprocessed_gtfs_ids = feeds.loaded;
                        all_routes.extend(feeds.routes);
                        all_pattern_details.extend(feeds.patterns);
                        all_stops.extend(feeds.stops);
                        info!(
                            "Using preprocessed data only for {} GTFS feeds: {:?} (Nandi not called)",
                            preprocessed_gtfs_ids.len(),
                            preprocessed_gtfs_ids
                        );
                    }
                }
                Err(e) => {
                    error!(
                        "Failed to load preprocessed data: {}. Falling back to Nandi APIs for all feeds.",
                        e
                    );
                    // Nandi may not have them all
                    if let Ok(manifest) =
                        read_manifest(std::path::Path::new(preprocessed_dir)).await
                    {
                        lost_feeds = manifest
                            .gtfs_feeds
                            .into_iter()
                            .map(|feed| (feed, e.to_string()))
                            .collect();
                    }
                }
            }
        }

        // ── Fetch from Nandi/OTP APIs only when we have no preprocessed data ─────────────────
        // (i.e. use_preprocessed_data is false, or preprocessed load failed, or returned no feeds)
        if preprocessed_gtfs_ids.is_empty() {
            info!("Fetching GTFS data from Nandi/OTP APIs...");
            for otp_instance in self.config.otp_instances.get_all_instances() {
                let base_url = &otp_instance.url;
                if !already_visited.insert(base_url.to_string()) {
                    continue;
                }

                let patterns = self.fetch_patterns(base_url).await?;
                let pattern_details = self
                    .fetch_pattern_details_batch(base_url, &patterns)
                    .await?;
                all_pattern_details.extend(pattern_details);

                let routes = self.fetch_routes(base_url).await?;
                all_routes.extend(routes);

                let stops = self.fetch_stops(base_url).await?;
                all_stops.extend(stops);
            }
        }
        info!("Fetched {} patterns total", all_pattern_details.len());

        // DB feeds replace their preprocessed metadata before anything is indexed.
        let (
            db_feed_versions,
            db_polylines,
            db_stop_aliases,
            db_unlisted_stops,
            db_stop_replacements,
            db_trips,
        ) = self
            .overlay_db_feeds(
                &mut all_routes,
                &mut all_pattern_details,
                &mut all_stops,
                &preprocessed_gtfs_ids,
            )
            .await;

        // Read stop geojsons CSV file
        let stop_geojsons_by_gtfs = self.read_stop_geojsons_csv().await?;
        info!(
            "Loaded {} stop geojsons from CSV",
            stop_geojsons_by_gtfs.len()
        );

        let provider_stop_code_mapping = self.read_provider_stop_code_mapping_csv().await?;
        info!(
            "Loaded {} provider stop code mappings from CSV",
            provider_stop_code_mapping.len()
        );

        // Read stop regional names CSV file
        let stop_regional_names_by_gtfs = self.read_stop_regional_names_csv().await?;
        info!(
            "Loaded {} stop regional names from CSV",
            stop_regional_names_by_gtfs.len()
        );

        // Read suburban stop info CSV file
        let suburban_stop_info_by_gtfs = self.read_suburban_stop_info_csv().await?;
        info!(
            "Loaded suburban stop info for {} GTFS IDs from CSV",
            suburban_stop_info_by_gtfs.len()
        );

        // Read static fleet info CSV file (optional)
        let static_fleet_info_by_gtfs = self.read_static_fleet_info_csv().await?;
        if !static_fleet_info_by_gtfs.is_empty() {
            info!(
                "Loaded static fleet info for {} GTFS IDs from CSV",
                static_fleet_info_by_gtfs.len()
            );
        } else {
            info!("No static fleet info loaded from CSV");
        }

        let csv_route_service_tiers = self.read_route_service_tiers_csv().await?;
        info!(
            "Loaded route service tiers for {} GTFS IDs from CSV",
            csv_route_service_tiers.len()
        );
        let route_service_tiers_by_gtfs = self
            .build_route_service_tiers(csv_route_service_tiers, &all_routes)
            .await;
        info!(
            "Resolved route service tiers for {} GTFS IDs",
            route_service_tiers_by_gtfs.len()
        );

        let seat_layout_mapping_by_gtfs = self.read_seat_layout_mapping_csv().await?;
        info!(
            "Loaded seat layout mappings for {} GTFS IDs from CSV",
            seat_layout_mapping_by_gtfs.len()
        );

        // Calculate trip counts
        let route_trip_counts = self.calculate_trip_counts(&all_pattern_details);

        // Calculate stop counts
        let route_stop_counts = self.calculate_stop_counts(&all_pattern_details);

        // Fetch routes
        let mut routes_by_gtfs = self.build_routes_by_gtfs(
            all_routes,
            &route_trip_counts,
            &route_stop_counts,
            &route_service_tiers_by_gtfs,
        );

        // Build stops data first (needed by route data for parent_stop_code lookup)
        let stops_by_gtfs =
            self.build_stops_by_gtfs(all_stops.clone(), &stop_regional_names_by_gtfs);

        let alternate_stops_by_gtfs = self.build_alternate_stops_by_gtfs(all_stops.clone());

        // Build route data
        let mut route_data_by_gtfs = self.build_route_data(
            &all_pattern_details,
            &routes_by_gtfs,
            &stop_geojsons_by_gtfs,
            &provider_stop_code_mapping,
            &stop_regional_names_by_gtfs,
            &suburban_stop_info_by_gtfs,
            &stops_by_gtfs,
        );

        // Fetch example trip mapping per route for all GTFS feeds
        // Only fetch from Nandi for feeds NOT loaded from preprocessed files
        let route_example_trip_by_gtfs = if preprocessed_gtfs_ids.is_empty() {
            self.fetch_route_example_trip_for_all_feeds().await?
        } else {
            // For preprocessed feeds, build example trip map from patterns (no
            // GraphQL) - and for DB feeds, which may have no preprocessed data at
            // all once their trips are in the tables (section 16.6)
            let from_patterns: HashSet<String> = preprocessed_gtfs_ids
                .iter()
                .chain(db_feed_versions.keys())
                .cloned()
                .collect();
            let (preprocessed_trip_map, preprocessed_trip_details) =
                Self::build_example_trip_from_patterns(&all_pattern_details, &from_patterns);

            let mut trip_map = preprocessed_trip_map;

            // Still fetch from Nandi for non-preprocessed feeds
            if self
                .config
                .otp_instances
                .get_all_instances()
                .iter()
                .any(|inst| !from_patterns.contains(&inst.identifier))
            {
                match self.fetch_route_example_trip_for_all_feeds().await {
                    Ok(api_trips) => {
                        for (gtfs_id, trips) in api_trips {
                            if !from_patterns.contains(&gtfs_id) {
                                trip_map.insert(gtfs_id, trips);
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Failed to fetch example trips from Nandi: {}. Continuing without trip data.", e);
                    }
                }
            }

            // Cache trip details for preprocessed feeds so get_example_trip returns without GraphQL
            preprocessed_trip_details_out = Some(preprocessed_trip_details);

            trip_map
        };

        // Update start and end points
        self.update_start_end_points(&mut routes_by_gtfs, &route_data_by_gtfs);

        // Enrich with encoded_polyline from route_internal (DB-only field)
        self.enrich_routes_from_route_internal(&mut routes_by_gtfs)
            .await;
        // A DB feed's polylines are the editor's, including a cleared one.
        for (gtfs_id, polylines) in &db_polylines {
            Self::apply_db_polylines(&mut routes_by_gtfs, gtfs_id, polylines);
        }
        // A DB feed's stops off its routes' lines, as last measured and stored.
        let mut off_route_line_revisions = HashMap::new();
        for gtfs_id in db_feed_versions.keys() {
            if let Some(stored) = self.read_off_route_line(gtfs_id).await {
                if let Some(rd) = route_data_by_gtfs.get_mut(gtfs_id) {
                    off_route_line::apply(rd, &stored.off);
                }
                off_route_line_revisions.insert(gtfs_id.clone(), stored.revision);
            }
        }

        // Fetch stops and build children mapping
        let station_platforms_by_gtfs = Self::build_station_platforms(&all_stops);
        let children_by_parent = self.build_children_mapping(all_stops);

        // Compute data hashes
        let mut data_hash = self.compute_all_data_hashes(&routes_by_gtfs);
        for (gtfs_id, version) in &db_feed_versions {
            if let Some(h) = data_hash.get_mut(gtfs_id) {
                *h = db_feed_data_hash(h, *version, off_route_line_revisions.get(gtfs_id).copied());
            }
        }

        // Pre-compute unique stops list per GTFS feed (avoids recomputation on /stops requests)
        let pre_computed_stops_by_gtfs = Self::pre_compute_stops(
            &route_data_by_gtfs,
            &stop_regional_names_by_gtfs,
            &stops_by_gtfs,
        );

        temp_data.route_data_by_gtfs = route_data_by_gtfs;
        temp_data.stops_by_gtfs = stops_by_gtfs;
        temp_data.routes_by_gtfs = routes_by_gtfs;
        temp_data.children_by_parent = children_by_parent;
        temp_data.station_platforms_by_gtfs = station_platforms_by_gtfs;
        temp_data.data_hash = data_hash;
        temp_data.stop_geojsons_by_gtfs = stop_geojsons_by_gtfs;
        temp_data.provider_stop_code_mapping = provider_stop_code_mapping;
        temp_data.stop_regional_names_by_gtfs = stop_regional_names_by_gtfs;
        temp_data.suburban_stop_info_by_gtfs = suburban_stop_info_by_gtfs;
        temp_data.static_fleet_info_by_gtfs = static_fleet_info_by_gtfs;
        temp_data.route_example_trip_by_gtfs = route_example_trip_by_gtfs;
        temp_data.alternate_stop_by_gtfs = alternate_stops_by_gtfs;
        temp_data.route_service_tiers_by_gtfs = route_service_tiers_by_gtfs;
        temp_data.seat_layout_mapping_by_gtfs = seat_layout_mapping_by_gtfs;
        temp_data.pre_computed_stops_by_gtfs = pre_computed_stops_by_gtfs;
        temp_data.db_feed_versions = db_feed_versions;
        temp_data.off_route_line_revisions = off_route_line_revisions;
        temp_data.stop_aliases_by_gtfs = db_stop_aliases;
        temp_data.unlisted_stops_by_gtfs = db_unlisted_stops;
        temp_data.stop_replacements_by_gtfs = db_stop_replacements;
        temp_data.db_trips_by_gtfs = db_trips;

        // Nandi or the editor's tables may have served what the files could not
        lost_feeds.retain(|feed, _| !serves_feed(&temp_data, feed));
        if !lost_feeds.is_empty() {
            return Err(AppError::Internal(format!(
                "GTFS data would lack {} feeds: {}",
                lost_feeds.len(),
                lost_feeds
                    .iter()
                    .map(|(feed, reason)| format!("{feed} ({reason})"))
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }
        if self.config.use_preprocessed_data && temp_data.routes_by_gtfs.is_empty() {
            return Err(AppError::Internal(
                "GTFS data would have no feed at all".to_string(),
            ));
        }

        let mem_stats = temp_data.memory_usage_bytes();
        info!(
            "GTFS data memory usage: ~{:.1} MB (routes: {:.1} KB, route_data: {:.1} KB, stops: {:.1} KB, geojson: {:.1} KB)",
            mem_stats.total_bytes as f64 / 1_048_576.0,
            mem_stats.routes_bytes as f64 / 1024.0,
            mem_stats.route_data_bytes as f64 / 1024.0,
            mem_stats.stops_bytes as f64 / 1024.0,
            mem_stats.geojson_bytes as f64 / 1024.0,
        );

        Ok((temp_data, preprocessed_trip_details_out))
    }

    /// Load GTFS data from preprocessed JSON files produced by the Nandi
    /// preprocessor pipeline. A feed with anything unreadable in it, or one the
    /// manifest lists without its routes, stops or patterns, is left out whole
    /// and named in `unreadable`; the others load.
    async fn load_preprocessed_data(&self, preprocessed_dir: &str) -> AppResult<PreprocessedFeeds> {
        let dir = std::path::Path::new(preprocessed_dir);

        // Check if directory exists
        if !dir.exists() {
            return Err(AppError::Internal(format!(
                "Preprocessed data directory not found: {}",
                preprocessed_dir
            )));
        }

        let manifest = self.verify_preprocessed_manifest(dir).await?;
        info!(
            "Preprocessed manifest verified: version={}, {} feeds",
            manifest.version,
            manifest.gtfs_feeds.len()
        );

        let mut routes = read_feed_file::<NandiRoutesRes>(dir, "routes.json").await?;
        let mut stops = read_feed_file::<GTFSStop>(dir, "stops.json").await?;
        let mut patterns = read_feed_file::<NandiPatternDetails>(dir, "patterns.json").await?;

        let listed: HashSet<String> = manifest.gtfs_feeds.into_iter().collect();
        let gtfs_ids: HashSet<String> = listed
            .iter()
            .chain(routes.keys())
            .chain(stops.keys())
            .chain(patterns.keys())
            .cloned()
            .collect();

        let mut feeds = PreprocessedFeeds::default();
        for gtfs_id in gtfs_ids {
            let rows = (|| {
                let routes = routes.remove(&gtfs_id).transpose()?.unwrap_or_default();
                let stops = stops.remove(&gtfs_id).transpose()?.unwrap_or_default();
                let patterns = patterns.remove(&gtfs_id).transpose()?.unwrap_or_default();
                for (file, empty) in [
                    ("routes.json", routes.is_empty()),
                    ("stops.json", stops.is_empty()),
                    ("patterns.json", patterns.is_empty()),
                ] {
                    if empty && listed.contains(&gtfs_id) {
                        return Err(format!("{file} has nothing for it"));
                    }
                }
                Ok((routes, stops, patterns))
            })();
            match rows {
                Ok((routes, stops, patterns)) => {
                    info!(
                        "Loaded {} routes, {} stops, {} patterns for gtfs_id={} from preprocessed files",
                        routes.len(),
                        stops.len(),
                        patterns.len(),
                        gtfs_id
                    );
                    feeds.routes.extend(routes);
                    feeds.stops.extend(stops);
                    feeds.patterns.extend(patterns);
                    feeds.loaded.insert(gtfs_id);
                }
                Err(reason) => {
                    feeds.unreadable.insert(gtfs_id, reason);
                }
            }
        }

        info!(
            "Preprocessed data loaded: {} routes, {} stops, {} patterns for {} GTFS feeds (manifest version={})",
            feeds.routes.len(),
            feeds.stops.len(),
            feeds.patterns.len(),
            feeds.loaded.len(),
            manifest.version
        );

        Ok(feeds)
    }

    async fn verify_preprocessed_manifest(
        &self,
        dir: &std::path::Path,
    ) -> AppResult<PreprocessedManifest> {
        let manifest_path = dir.join("metadata.json");
        if !manifest_path.exists() {
            return Err(AppError::Internal(format!(
                "metadata.json not found in {} — preprocessed copy is incomplete",
                dir.display()
            )));
        }

        let manifest = read_manifest(dir).await?;

        if manifest.files.is_empty() {
            return Err(AppError::Internal(
                "metadata.json lists no files".to_string(),
            ));
        }

        for (name, meta) in &manifest.files {
            let file_path = dir.join(name);
            if !file_path.exists() {
                return Err(AppError::Internal(format!(
                    "metadata.json lists {} but it is missing on disk",
                    name
                )));
            }
            if meta.count <= 0 {
                return Err(AppError::Internal(format!(
                    "Preprocessed file {} has zero records per manifest",
                    name
                )));
            }
            let actual = sha256_of_file(&file_path).await?;
            if actual != meta.sha256 {
                return Err(AppError::Internal(format!(
                    "Checksum mismatch for {}: manifest={}, actual={} — corrupt or truncated copy",
                    name,
                    &meta.sha256.get(..12).unwrap_or(&meta.sha256),
                    &actual.get(..12).unwrap_or(&actual),
                )));
            }
        }

        Ok(manifest)
    }

    async fn read_stop_geojsons_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, StopGeojson>>> {
        let file_path = "./assets/stop_geojsons.csv";

        // Check if file exists, if not return empty HashMap
        let mut file = match File::open(file_path).await {
            Ok(file) => file,
            Err(_) => {
                warn!("stop_geojsons.csv file not found, proceeding without geojson data");
                return Ok(HashMap::new());
            }
        };

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read CSV file: {}", e)))?;

        let mut reader = ReaderBuilder::new()
            .has_headers(true)
            .from_reader(contents.as_bytes());

        let mut stop_geojsons_by_gtfs = HashMap::new();
        for result in reader.deserialize() {
            match result {
                Ok(record) => {
                    let geojson: StopGeojsonRecord = record;
                    let inner = stop_geojsons_by_gtfs
                        .entry(geojson.gtfs_id.clone())
                        .or_insert_with(HashMap::new);
                    inner.insert(
                        geojson.stop_code.clone(),
                        StopGeojson {
                            geo_json: geojson.geo_json.clone(),
                            gates: geojson.gates.clone(),
                        },
                    );
                }
                Err(e) => {
                    error!("Error parsing CSV row: {}", e);
                }
            }
        }
        Ok(stop_geojsons_by_gtfs)
    }

    async fn read_provider_stop_code_mapping_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, String>>> {
        let file_path = "./assets/stop_provider_mapping.csv";

        // Check if file exists, if not return empty HashMap
        let mut file = match File::open(file_path).await {
            Ok(file) => file,
            Err(_) => {
                warn!("stop_provider_mapping.csv file not found, proceeding without provider stop code mapping data");
                return Ok(HashMap::new());
            }
        };

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read CSV file: {}", e)))?;

        let mut reader = ReaderBuilder::new()
            .has_headers(true)
            .from_reader(contents.as_bytes());

        let mut mapping: HashMap<String, HashMap<String, String>> = HashMap::new();
        for result in reader.deserialize() {
            match result {
                Ok(record) => {
                    let record: ProviderStopCodeRecord = record;
                    mapping
                        .entry(record.gtfs_id)
                        .or_default()
                        .insert(record.provider_stop_code, record.stop_code);
                }
                Err(e) => {
                    error!("Error parsing CSV row: {}", e);
                }
            }
        }

        Ok(mapping)
    }

    async fn read_stop_regional_names_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, StopRegionalNameRecord>>> {
        let file_path = "./assets/stop_regional_names.csv";

        // Check if file exists, if not return empty HashMap
        let mut file = match File::open(file_path).await {
            Ok(file) => file,
            Err(_) => {
                warn!("stop_regional_names.csv file not found, proceeding without regional names data");
                return Ok(HashMap::new());
            }
        };

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read CSV file: {}", e)))?;

        let mut reader = ReaderBuilder::new()
            .has_headers(true)
            .from_reader(contents.as_bytes());

        let mut stop_regional_names_by_gtfs = HashMap::new();
        for result in reader.deserialize() {
            match result {
                Ok(record) => {
                    let regional_name_record: StopRegionalNameRecord = record;
                    let inner = stop_regional_names_by_gtfs
                        .entry(regional_name_record.gtfs_id.clone())
                        .or_insert_with(HashMap::new);
                    inner.insert(regional_name_record.stop_code.clone(), regional_name_record);
                }
                Err(e) => {
                    error!("Error parsing CSV row: {}", e);
                }
            }
        }
        Ok(stop_regional_names_by_gtfs)
    }

    async fn read_suburban_stop_info_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, SuburbanStopInfo>>> {
        let file_path = "./assets/suburban_stop_info.csv";

        // Check if file exists, if not return empty HashMap
        let mut file = match File::open(file_path).await {
            Ok(file) => file,
            Err(_) => {
                warn!("suburban_stop_info.csv file not found, proceeding without suburban stop info data");
                return Ok(HashMap::new());
            }
        };

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read CSV file: {}", e)))?;

        // Use standard CSV reader since the file is now properly formatted
        let mut reader = ReaderBuilder::new()
            .has_headers(true)
            .from_reader(contents.as_bytes());

        let mut suburban_stop_info_by_gtfs = HashMap::new();

        for result in reader.deserialize() {
            match result {
                Ok(record) => {
                    let csv_record: SuburbanStopInfoRecord = record;

                    // Parse the platforms JSON string
                    let platforms: Vec<PlatformInfo> = if csv_record.platforms == "[]" {
                        Vec::new()
                    } else {
                        match serde_json::from_str(&csv_record.platforms) {
                            Ok(platforms) => platforms,
                            Err(e) => {
                                error!(
                                    "Error parsing platforms JSON for stop {}: {}",
                                    csv_record.stop_id, e
                                );
                                Vec::new()
                            }
                        }
                    };

                    let suburban_stop_info = SuburbanStopInfo {
                        stop_id: csv_record.stop_id.clone(),
                        location_name: csv_record.location_name,
                        platforms,
                    };

                    // Use the gtfs_id from the CSV record
                    let gtfs_id = csv_record.gtfs_id.clone();

                    let inner = suburban_stop_info_by_gtfs
                        .entry(gtfs_id)
                        .or_insert_with(HashMap::new);
                    inner.insert(csv_record.stop_id, suburban_stop_info);
                }
                Err(e) => {
                    error!("Error parsing CSV row: {}", e);
                }
            }
        }
        Ok(suburban_stop_info_by_gtfs)
    }

    async fn read_static_fleet_info_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, StaticFleetInfo>>> {
        let file_path = "./assets/static_fleet_info.csv";

        // Check if file exists, if not return empty HashMap
        let mut file = match File::open(file_path).await {
            Ok(file) => file,
            Err(_) => {
                warn!("static_fleet_info.csv file not found, proceeding without fleet info data");
                return Ok(HashMap::new());
            }
        };

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read CSV file: {}", e)))?;

        let mut reader = ReaderBuilder::new()
            .has_headers(true)
            .from_reader(contents.as_bytes());

        let mut static_fleet_info_by_gtfs = HashMap::new();

        for result in reader.deserialize() {
            match result {
                Ok(record) => {
                    let csv_record: StaticFleetInfoRecord = record;
                    let fleet_info = StaticFleetInfo {
                        fleet_id: csv_record.fleet_id.clone(),
                        vehicle_type: csv_record.vehicle_type,
                        capacity: csv_record.capacity,
                        depot: csv_record.depot,
                        service_type: csv_record.service_type,
                    };
                    let inner = static_fleet_info_by_gtfs
                        .entry(csv_record.gtfs_id)
                        .or_insert_with(HashMap::new);
                    inner.insert(fleet_info.fleet_id.clone(), fleet_info);
                }
                Err(e) => {
                    error!("Error parsing static fleet info CSV row: {}", e);
                }
            }
        }
        Ok(static_fleet_info_by_gtfs)
    }

    async fn build_route_service_tiers(
        &self,
        csv_map: HashMap<String, HashMap<String, ServiceTierType>>,
        all_routes: &[NandiRoutesRes],
    ) -> HashMap<String, HashMap<String, ServiceTierType>> {
        let Some(op_svc) = self.operator_service.get() else {
            return csv_map;
        };

        let mut routes_by_gtfs: HashMap<String, HashSet<String>> = HashMap::new();
        for route in all_routes {
            let Some((gtfs_id, route_code)) = route.id.split_once(':') else {
                continue;
            };
            if !is_supported_operator_gtfs_id(gtfs_id) {
                continue;
            }
            routes_by_gtfs
                .entry(gtfs_id.to_string())
                .or_default()
                .insert(route_code.to_string());
        }

        // Prior snapshot's tiers — used to carry state forward on DB failure so a blip
        // doesn't strip serviceTierType from the published data.
        let prior = self.data.load();
        let mut merged = csv_map;
        for (gtfs_id, all_route_ids) in routes_by_gtfs {
            let uncovered: Vec<String> = match merged.get(&gtfs_id) {
                Some(csv_inner) => all_route_ids
                    .into_iter()
                    .filter(|r| !csv_inner.contains_key(r))
                    .collect(),
                None => all_route_ids.into_iter().collect(),
            };
            if uncovered.is_empty() {
                continue;
            }

            match op_svc
                .get_service_tiers_for_routes(&gtfs_id, &uncovered)
                .await
            {
                Ok(db_map) => {
                    info!(
                        "Route service tiers for {}: DB fallback resolved {}/{} uncovered routes",
                        gtfs_id,
                        db_map.len(),
                        uncovered.len()
                    );
                    if db_map.is_empty() {
                        continue;
                    }
                    let inner = merged.entry(gtfs_id).or_default();
                    for (route_id, tier) in db_map {
                        inner.entry(route_id).or_insert(tier);
                    }
                }
                Err(e) => {
                    let prior_inner = prior.route_service_tiers_by_gtfs.get(&gtfs_id);
                    let carried = prior_inner
                        .map(|m| uncovered.iter().filter(|r| m.contains_key(*r)).count())
                        .unwrap_or(0);
                    warn!(
                        "Route service tiers for {}: DB fallback failed ({}); carrying {} prior-cycle tiers forward",
                        gtfs_id, e, carried
                    );
                    if let Some(prior_inner) = prior_inner {
                        let inner = merged.entry(gtfs_id).or_default();
                        for route_id in &uncovered {
                            if let Some(tier) = prior_inner.get(route_id) {
                                inner.entry(route_id.clone()).or_insert(tier.clone());
                            }
                        }
                    }
                }
            }
        }
        merged
    }

    async fn read_route_service_tiers_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, ServiceTierType>>> {
        let mut route_service_tiers_by_gtfs: HashMap<String, HashMap<String, ServiceTierType>> =
            HashMap::new();
        for (gtfs_id, routes) in route_service_tiers::read_route_service_tiers_csv().await {
            let inner = route_service_tiers_by_gtfs
                .entry(gtfs_id.clone())
                .or_default();
            for (route_id, tiers) in routes {
                let Some(first) = tiers.first() else {
                    continue;
                };
                match route_service_tiers::parse_service_tier(first) {
                    Some(tier) => {
                        inner.insert(route_id, tier);
                    }
                    None => error!(
                        "route service tiers CSV {}:{}: unknown service tier '{}'",
                        gtfs_id, route_id, first
                    ),
                }
            }
        }
        Ok(route_service_tiers_by_gtfs)
    }

    async fn read_seat_layout_mapping_csv(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, String>>> {
        let file_path = "./assets/seat_layout_mapping.csv";

        let mut file = match File::open(file_path).await {
            Ok(file) => file,
            Err(_) => {
                warn!("seat_layout_mapping.csv file not found, proceeding without seat layout mapping data");
                return Ok(HashMap::new());
            }
        };

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read CSV file: {}", e)))?;

        let mut reader = ReaderBuilder::new()
            .has_headers(true)
            .from_reader(contents.as_bytes());

        let mut seat_layout_mapping_by_gtfs = HashMap::new();

        for result in reader.deserialize() {
            match result {
                Ok(record) => {
                    let csv_record: SeatLayoutMappingRecord = record;
                    let inner = seat_layout_mapping_by_gtfs
                        .entry(csv_record.gtfs_id)
                        .or_insert_with(HashMap::new);
                    inner.insert(csv_record.fleet_id, csv_record.seat_layout_id);
                }
                Err(e) => {
                    error!("Error parsing seat layout mapping CSV row: {}", e);
                }
            }
        }
        Ok(seat_layout_mapping_by_gtfs)
    }

    async fn fetch_pattern_details_batch(
        &self,
        base_url: &str,
        patterns: &[NandiPattern],
    ) -> AppResult<Vec<NandiPatternDetails>> {
        let mut pattern_details = Vec::new();
        let chunks = patterns.chunks(self.config.process_batch_size);

        for chunk in chunks {
            let futures = chunk
                .iter()
                .map(|p| self.fetch_pattern_details(base_url, &p.id));
            let results = join_all(futures).await;

            for result in results {
                match result {
                    Ok(details) => pattern_details.push(details),
                    Err(e) => error!("Error fetching pattern details: {}", e),
                }
            }
        }
        Ok(pattern_details)
    }

    fn calculate_trip_counts(
        &self,
        pattern_details: &[NandiPatternDetails],
    ) -> HashMap<String, i32> {
        let mut counts = HashMap::new();
        for details in pattern_details {
            let route_code = details
                .route_id
                .split(':')
                .next_back()
                .unwrap_or(&details.route_id);
            *counts.entry(route_code.to_string()).or_insert(0) += details.trips.len() as i32;
        }
        counts
    }

    fn calculate_stop_counts(
        &self,
        pattern_details: &[NandiPatternDetails],
    ) -> HashMap<String, HashMap<String, usize>> {
        let mut counts: HashMap<String, HashMap<String, HashSet<String>>> = HashMap::new();
        for details in pattern_details {
            let parts: Vec<&str> = details.route_id.split(':').collect();
            if parts.len() < 2 {
                continue;
            }
            let gtfs_id = parts[0];
            let route_code = parts[1];

            let stop_codes = details
                .stops
                .iter()
                .map(|s| s.code.clone())
                .collect::<HashSet<String>>();
            counts
                .entry(gtfs_id.to_string())
                .or_default()
                .entry(route_code.to_string())
                .or_default()
                .extend(stop_codes);
        }
        counts
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().map(|(k2, v2)| (k2, v2.len())).collect()))
            .collect()
    }

    fn build_routes_by_gtfs(
        &self,
        routes: Vec<NandiRoutesRes>,
        trip_counts: &HashMap<String, i32>,
        stop_counts: &HashMap<String, HashMap<String, usize>>,
        route_service_tiers: &HashMap<String, HashMap<String, ServiceTierType>>,
    ) -> HashMap<String, HashMap<String, NandiRoutesRes>> {
        let mut routes_by_gtfs: HashMap<String, HashMap<String, NandiRoutesRes>> = HashMap::new();
        for route in routes {
            let parts: Vec<&str> = route.id.split(':').collect();
            if parts.len() < 2 {
                continue;
            }
            let gtfs_id = parts[0];
            let route_code = parts[1];

            let service_tier_type = route_service_tiers
                .get(gtfs_id)
                .and_then(|m| m.get(route_code))
                .cloned();

            let route_res = NandiRoutesRes {
                id: route_code.to_string(),
                short_name: route.short_name,
                long_name: route.long_name,
                mode: cast_vehicle_type(&route.mode),
                agency_name: route.agency_name,
                color: route.color,
                trip_count: route
                    .trip_count
                    .or_else(|| trip_counts.get(route_code).copied()),
                stop_count: route.stop_count.or_else(|| {
                    stop_counts
                        .get(gtfs_id)
                        .and_then(|r| r.get(route_code))
                        .copied()
                        .map(|c| c as i32)
                }),
                start_point: route.start_point,
                end_point: route.end_point,
                service_tier_type,
                applicable_service_types: None,
                encoded_polyline: None,
                // Preprocessed input never carries one (None here already); a DB
                // feed's gtfs_route.route_tag (set by GtfsDbSource::load_feed)
                // flows through instead of being discarded (section 18.18).
                route_tag: route.route_tag,
                is_active: route.is_active,
            };
            routes_by_gtfs
                .entry(gtfs_id.to_string())
                .or_default()
                .insert(route_code.to_string(), route_res);
        }
        routes_by_gtfs
    }

    /// Fills the fields a route only has in `route_internal` -- the feed carries neither, so
    /// `build_routes_by_gtfs` leaves them None and they are backfilled here. Every path that
    /// rebuilds routes calls this -- JSON build, snapshot, and both single-feed rebuilds -- so a
    /// field added here cannot go missing on one of them the way `service_tier_type` once did.
    ///
    /// `route_tag` is the one field with two possible sources (section 18.18): `gtfs_route` is
    /// primary -- a route the editor has given a tag keeps it, `route_internal` left unconsulted
    /// -- and `route_internal` only fills in a route the editor has never tagged. That is on
    /// purpose: `route_internal` is the one being retired, so a route "migrates" simply by being
    /// tagged in the editor once, no `route_internal` row to touch or delete.
    ///
    /// A failed lookup leaves existing values alone rather than clearing them: a stale tag is
    /// recoverable, every route silently losing its tag and repricing a city is not.
    async fn enrich_routes_from_route_internal(
        &self,
        routes_by_gtfs: &mut HashMap<String, HashMap<String, NandiRoutesRes>>,
    ) {
        let Some(op_svc) = self.operator_service.get() else {
            return;
        };
        for (gtfs_id, routes) in routes_by_gtfs.iter_mut() {
            // gtfs_route's own count, before route_internal gets a say (section 18.18):
            // how many of this feed's routes are already on the primary source.
            let already_tagged = routes.values().filter(|r| r.route_tag.is_some()).count();
            let rows = match op_svc.get_routes_list(gtfs_id).await {
                Ok(r) => r,
                Err(e) => {
                    warn!(
                        "enrich_routes_from_route_internal: get_routes_list({}) failed, routes left as-is: {}",
                        gtfs_id, e
                    );
                    continue;
                }
            };
            let mut tagged = 0usize;
            for row in rows {
                let Some(route) = routes.get_mut(&row.route_id.to_string()) else {
                    continue;
                };
                if row.encoded_polyline.is_some() {
                    route.encoded_polyline = row.encoded_polyline;
                }
                // gtfs_route already set one (built before this runs, section 18.18): leave it.
                if route.route_tag.is_none() {
                    route.route_tag = row
                        .route_tag
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string);
                    if route.route_tag.is_some() {
                        tagged += 1;
                    }
                }
            }
            if already_tagged > 0 || tagged > 0 {
                info!(
                    "enrich_routes_from_route_internal({}): {} routes already tagged from gtfs_route (primary), {} filled in from route_internal (fallback)",
                    gtfs_id, already_tagged, tagged
                );
            }
        }
    }

    // Snapshot-boot equivalent of build_route_service_tiers: fills service_tier_type
    // on routes that shipped without one from CSV, so snapshot boots match a JSON boot.
    async fn enrich_routes_with_db_service_tiers(
        &self,
        routes_by_gtfs: &mut HashMap<String, HashMap<String, NandiRoutesRes>>,
    ) {
        let csv_tiers = self
            .read_route_service_tiers_csv()
            .await
            .unwrap_or_default();
        for gtfs_id in chalo_gtfs_ids() {
            if let (Some(routes), Some(chalo_tiers)) =
                (routes_by_gtfs.get_mut(*gtfs_id), csv_tiers.get(*gtfs_id))
            {
                for (route_id, route) in routes.iter_mut() {
                    if route.service_tier_type.is_none() {
                        route.service_tier_type = chalo_tiers.get(route_id).cloned();
                    }
                }
            }
        }

        let Some(op_svc) = self.operator_service.get() else {
            return;
        };
        for (gtfs_id, routes) in routes_by_gtfs.iter_mut() {
            if !is_supported_operator_gtfs_id(gtfs_id.as_str()) {
                continue;
            }
            let uncovered: Vec<String> = routes
                .iter()
                .filter_map(|(rid, r)| r.service_tier_type.is_none().then(|| rid.clone()))
                .collect();
            if uncovered.is_empty() {
                continue;
            }
            match op_svc
                .get_service_tiers_for_routes(gtfs_id, &uncovered)
                .await
            {
                Ok(db_map) => {
                    info!(
                        "enrich_routes_with_db_service_tiers({}): resolved {}/{} uncovered routes",
                        gtfs_id,
                        db_map.len(),
                        uncovered.len()
                    );
                    for (route_id, tier) in db_map {
                        if let Some(route) = routes.get_mut(&route_id) {
                            route.service_tier_type = Some(tier);
                        }
                    }
                }
                Err(e) => warn!(
                    "enrich_routes_with_db_service_tiers({}): DB fallback failed ({}); leaving snapshot values as-is",
                    gtfs_id, e
                ),
            }
        }
    }

    fn build_alternate_stops_by_gtfs(
        &self,
        stops: Vec<GTFSStop>,
    ) -> HashMap<String, GTFSAlternateStopData> {
        let mut grouped: HashMap<(String, String), Vec<String>> = HashMap::new();
        let mut result: HashMap<String, GTFSAlternateStopData> = HashMap::new();
        for stop in stops {
            let (gtfs_id, stop_id) = match stop.id.split_once(':') {
                Some(v) => v,
                None => continue,
            };

            let normalized_name = normalize_stop_name(&stop.name);

            grouped
                .entry((gtfs_id.to_string(), normalized_name))
                .or_default()
                .push(stop_id.to_string());
        }

        for ((gtfs_id, _name), stop_ids) in grouped {
            if stop_ids.len() < 2 {
                continue;
            }

            let entry = result.entry(gtfs_id).or_default();

            for stop_id in &stop_ids {
                let alternates = stop_ids
                    .iter()
                    .filter(|id| *id != stop_id)
                    .cloned()
                    .collect();

                entry.alternate_stops.insert(stop_id.clone(), alternates);
            }
        }
        result
    }

    fn build_stops_by_gtfs(
        &self,
        stops: Vec<GTFSStop>,
        stop_regional_names_by_gtfs: &HashMap<String, HashMap<String, StopRegionalNameRecord>>,
    ) -> HashMap<String, GTFSStopData> {
        let mut stops_by_gtfs: HashMap<String, GTFSStopData> = HashMap::new();
        let mut by_cluster_set: HashMap<String, HashMap<String, HashSet<String>>> = HashMap::new();

        for stop in stops {
            let parts: Vec<&str> = stop.id.split(':').collect();
            if parts.len() < 2 {
                continue;
            }
            let gtfs_id = parts[0];
            // Key the stops map by the stop *code*, not the id segment. OTP
            // stop ids happen to carry the code as their second segment, but
            // preprocessed data builds ids from the raw GTFS stop_id — for
            // metro platforms that stop_id differs from the stop_code, so the
            // id segment is unsafe as a key. `stop.code` is the real code on
            // every path.
            let stop_code = stop.code.as_str();

            let stop_data = stops_by_gtfs.entry(gtfs_id.to_string()).or_default();
            let regional_name = stop_regional_names_by_gtfs
                .get(gtfs_id)
                .and_then(|m| m.get(stop_code));

            let cluster_id = parse_cluster_id_from_info_json(stop.info_json.as_deref());

            // Create a new GTFSStop with the clean stop code
            let stop_res = GTFSStop {
                id: stop.id.clone(),
                code: stop.code.clone(),
                name: stop.name.clone(),
                lat: stop.lat,
                lon: stop.lon,
                station_id: stop.station_id.clone(),
                cluster: stop.cluster.clone(),
                hindi_name: regional_name.map(|r| r.hindi_name.clone()),
                regional_name: regional_name.map(|r| r.regional_name.clone()),
                info_json: None,
                cluster_id: cluster_id.clone(),
                location_type: stop.location_type.clone(),
                platform_code: stop.platform_code.clone(),
                description: stop.description.clone(),
                geofence: stop.geofence.clone(),
                unserviceable: stop.unserviceable,
            };
            if stop.cluster.is_some() {
                let cluster_stop_res = GTFSStop {
                    id: stop.cluster.clone().unwrap(),
                    code: stop.code.clone(),
                    name: stop.name.clone(),
                    lat: stop.lat,
                    lon: stop.lon,
                    station_id: stop.station_id.clone(),
                    cluster: stop.cluster.clone(),
                    hindi_name: regional_name.map(|r| r.hindi_name.clone()),
                    regional_name: regional_name.map(|r| r.regional_name.clone()),
                    info_json: None,
                    cluster_id: None,
                    location_type: stop.location_type.clone(),
                    platform_code: stop.platform_code.clone(),
                    description: stop.description.clone(),
                    geofence: stop.geofence.clone(),
                    unserviceable: stop.unserviceable,
                };
                stop_data
                    .stops
                    .insert(stop.cluster.clone().unwrap(), cluster_stop_res);
            }

            if let Some(cid) = &cluster_id {
                by_cluster_set
                    .entry(gtfs_id.to_string())
                    .or_default()
                    .entry(cid.clone())
                    .or_default()
                    .insert(stop_code.to_string());
            }

            if let Some(cid) = &cluster_id {
                by_cluster_set
                    .entry(gtfs_id.to_string())
                    .or_default()
                    .entry(cid.clone())
                    .or_default()
                    .insert(stop_code.to_string());
            }

            // A station and its child platforms share one stop_code. Keep the
            // entry that carries a station_id (a child pointing at its parent)
            // so parent_stop_code resolution works — a bare station entry has
            // no station_id and must not clobber a resolved child.
            match stop_data.stops.get(stop_code) {
                Some(existing)
                    if existing.station_id.is_some() && stop_res.station_id.is_none() =>
                {
                    // Existing entry already resolves a parent; don't clobber it.
                }
                _ => {
                    stop_data.stops.insert(stop_code.to_string(), stop_res);
                }
            }
        }

        for (gtfs_id, per_cluster) in by_cluster_set {
            if let Some(stop_data) = stops_by_gtfs.get_mut(&gtfs_id) {
                for (cid, codes) in per_cluster {
                    let mut v: Vec<String> = codes.into_iter().collect();
                    v.sort();
                    stop_data.by_cluster_id.insert(cid, v);
                }
            }
        }

        for (gtfs_id, data) in &stops_by_gtfs {
            let total = data.stops.len();
            let clustered = data
                .stops
                .values()
                .filter(|s| s.cluster_id.is_some())
                .count();
            if clustered == 0 {
                warn!(
                    gtfs_id = %gtfs_id,
                    total_stops = total,
                    "No stops have a cluster_id; cluster destinations endpoint will fall back to single-stop walks for every request",
                );
            } else {
                info!(
                    gtfs_id = %gtfs_id,
                    total_stops = total,
                    clustered_stops = clustered,
                    distinct_clusters = data.by_cluster_id.len(),
                    "cluster_id coverage after build",
                );
            }
        }

        for (gtfs_id, data) in &stops_by_gtfs {
            let total = data.stops.len();
            let clustered = data
                .stops
                .values()
                .filter(|s| s.cluster_id.is_some())
                .count();
            if clustered == 0 {
                warn!(
                    gtfs_id = %gtfs_id,
                    total_stops = total,
                    "No stops have a cluster_id; cluster destinations endpoint will fall back to single-stop walks for every request",
                );
            } else {
                info!(
                    gtfs_id = %gtfs_id,
                    total_stops = total,
                    clustered_stops = clustered,
                    distinct_clusters = data.by_cluster_id.len(),
                    "cluster_id coverage after build",
                );
            }
        }

        stops_by_gtfs
    }

    #[allow(clippy::too_many_arguments)]
    fn build_route_data(
        &self,
        pattern_details: &[NandiPatternDetails],
        routes_by_gtfs: &HashMap<String, HashMap<String, NandiRoutesRes>>,
        stop_geojsons_by_gtfs: &HashMap<String, HashMap<String, StopGeojson>>,
        provider_stop_code_mapping: &HashMap<String, HashMap<String, String>>,
        stop_regional_names_by_gtfs: &HashMap<String, HashMap<String, StopRegionalNameRecord>>,
        suburban_stop_info_by_gtfs: &HashMap<String, HashMap<String, SuburbanStopInfo>>,
        stops_by_gtfs: &HashMap<String, GTFSStopData>,
    ) -> HashMap<String, GTFSRouteData> {
        // Pre-compute reverse lookup: gtfs_id -> (stop_code -> provider_stop_code)
        // Eliminates O(n) linear scan per stop in the inner loop
        let reverse_provider_map: HashMap<&str, HashMap<&str, &str>> = provider_stop_code_mapping
            .iter()
            .map(|(gtfs_id, mapping)| {
                let reverse: HashMap<&str, &str> = mapping
                    .iter()
                    .map(|(prov, stop)| (stop.as_str(), prov.as_str()))
                    .collect();
                (gtfs_id.as_str(), reverse)
            })
            .collect();

        // Feeds whose stop_headsign really is a fare stage: at least one stop
        // carries the generator's dict shape. On any other feed a bare numeric
        // headsign is a destination or route label, not a stage.
        let fare_stage_feeds: HashSet<&str> = pattern_details
            .iter()
            .filter(|p| {
                p.stops
                    .iter()
                    .any(|s| s.headsign.as_deref().is_some_and(is_fare_stage_dict))
            })
            .filter_map(|p| p.route_id.split(':').next())
            .collect();

        let mut route_data_by_gtfs: HashMap<String, GTFSRouteData> = HashMap::new();

        // Group patterns by route to find the longest pattern for each route
        let mut patterns_by_route: HashMap<String, Vec<&NandiPatternDetails>> = HashMap::new();
        for pattern in pattern_details {
            let parts: Vec<&str> = pattern.route_id.split(':').collect();
            if parts.len() < 2 {
                continue;
            }
            let gtfs_id = parts[0];
            let route_code = parts[1];
            let route_key = format!("{}:{}", gtfs_id, route_code);

            patterns_by_route
                .entry(route_key)
                .or_default()
                .push(pattern);
        }

        // Longest pattern per route, in sorted key order so route_data is deterministic (stable /stops across boots).
        let mut patterns_by_route: Vec<(String, Vec<&NandiPatternDetails>)> =
            patterns_by_route.into_iter().collect();
        patterns_by_route.sort_by(|a, b| a.0.cmp(&b.0));
        for (_route_key, patterns) in patterns_by_route {
            // Find the pattern with the most stops
            let longest_pattern = patterns
                .iter()
                .max_by_key(|pattern| pattern.stops.len())
                .unwrap();

            let parts: Vec<&str> = longest_pattern.route_id.split(':').collect();
            let gtfs_id = parts[0];
            let route_code = parts[1];

            // Intern vehicle_type and route_code: all mappings for this route share one Arc
            let vehicle_type: Arc<str> = routes_by_gtfs
                .get(gtfs_id)
                .and_then(|r| r.get(route_code))
                .map(|route| Arc::from(route.mode.as_str()))
                .unwrap_or_else(|| Arc::from("UNKNOWN"));
            let route_code_arc: Arc<str> = Arc::from(route_code);
            let fare_stage_feed = fare_stage_feeds.contains(gtfs_id);
            // An inactive route (docs/gtfs-editor.md section 18.17) keeps its
            // mappings, for a lookup by its code, but is in no stop's list:
            // the routes at a stop, between two stops, through a cluster, and
            // the stops list all start from `by_stop`.
            let listed = routes_by_gtfs
                .get(gtfs_id)
                .and_then(|r| r.get(route_code))
                .is_none_or(|route| route.is_active);

            let route_data = route_data_by_gtfs.entry(gtfs_id.to_string()).or_default();
            let mut visited_mapping: HashSet<String> = HashSet::new();
            // The stage whose first stop is out of use, until a stop in use
            // takes its place as the stage's first (section 21).
            let mut stage_to_open: Option<i32> = None;

            for (seq, stop) in longest_pattern.stops.iter().enumerate() {
                let stop_geojson = stop_geojsons_by_gtfs
                    .get(gtfs_id)
                    .and_then(|g| g.get(&stop.code))
                    .cloned();

                // Find provider stop code via O(1) reverse lookup
                let provider_code: Arc<str> = reverse_provider_map
                    .get(gtfs_id)
                    .and_then(|m| m.get(stop.code.as_str()))
                    .map(|s| Arc::from(*s))
                    .unwrap_or_else(|| Arc::from("GTFS"));

                // Platform label, preferring the hand-maintained suburban-rail
                // table where one exists; otherwise the feed's own platform_code
                // (for buses, the compass direction services leave the kerb on).
                // Without the fallback a bus platform reports no platform at all,
                // which is exactly what the station layer exists to expose.
                let platform: Option<Arc<str>> = suburban_stop_info_by_gtfs
                    .get(gtfs_id)
                    .and_then(|stops| stops.get(&stop.code))
                    .and_then(|suburban_stop| {
                        suburban_stop
                            .platforms
                            .first()
                            .map(|platform_info| Arc::from(platform_info.platforms.as_str()))
                    })
                    .or_else(|| {
                        stops_by_gtfs
                            .get(gtfs_id)
                            .and_then(|stops_data| stops_data.stops.get(&stop.code))
                            .and_then(|gtfs_stop| gtfs_stop.platform_code.as_deref())
                            .filter(|p| !p.is_empty())
                            .map(Arc::from)
                    });

                let (stage_number, mut is_stage_stop) =
                    if stop.stage_number.is_some() || stop.is_stage_stop.is_some() {
                        (stop.stage_number, stop.is_stage_stop)
                    } else {
                        stop.headsign
                            .as_deref()
                            .map(|h| parse_headsign_stage(h, fare_stage_feed))
                            .unwrap_or((None, None))
                    };
                if stop.unserviceable == Some(true) {
                    if is_stage_stop == Some(true) {
                        stage_to_open = stage_number;
                    }
                } else if let Some(stage) = stage_to_open.take() {
                    if stage_number == Some(stage) {
                        is_stage_stop = Some(true);
                    }
                }

                let mapping = Arc::new(RouteStopMapping {
                    estimated_travel_time_from_previous_stop: None,
                    stage_number,
                    is_stage_stop,
                    provider_code,
                    route_code: route_code_arc.clone(),
                    sequence_num: (seq + 1) as i32,
                    stop_code: Arc::from(stop.code.as_str()),
                    stop_name: Arc::from(stop.name.as_str()),
                    stop_point: LatLong {
                        lat: stop.lat,
                        lon: stop.lon,
                    },
                    parent_stop_code: stops_by_gtfs
                        .get(gtfs_id)
                        .and_then(|stops_data| stops_data.stops.get(&stop.code))
                        .and_then(|gtfs_stop| gtfs_stop.station_id.as_ref())
                        .and_then(|station_id| station_id.split(':').next_back())
                        .filter(|s| !s.is_empty())
                        .map(Arc::from),
                    cluster_id: stops_by_gtfs
                        .get(gtfs_id)
                        .and_then(|stops_data| stops_data.stops.get(&stop.code))
                        .and_then(|gtfs_stop| gtfs_stop.cluster_id.as_deref())
                        .map(Arc::from),
                    location_type: stops_by_gtfs
                        .get(gtfs_id)
                        .and_then(|stops_data| stops_data.stops.get(&stop.code))
                        .map(|gtfs_stop| gtfs_stop.location_type.clone())
                        .unwrap_or_else(default_location_type),
                    vehicle_type: vehicle_type.clone(),
                    // the stop_geojson table's fence where it has one, else
                    // the editor's gtfs_geofence (gps-processor locks a cab to
                    // a route from this)
                    geo_json: stop_geojson
                        .as_ref()
                        .map(|s| s.geo_json.clone())
                        .or_else(|| {
                            stops_by_gtfs
                                .get(gtfs_id)
                                .and_then(|stops_data| stops_data.stops.get(&stop.code))
                                .and_then(|gtfs_stop| gtfs_stop.geofence.clone())
                        }),
                    gates: stop_geojson.as_ref().and_then(|s| s.gates.clone()),
                    hindi_name: stop_regional_names_by_gtfs
                        .get(gtfs_id)
                        .and_then(|m| m.get(&stop.code))
                        .map(|r| Arc::from(r.hindi_name.as_str())),
                    regional_name: stop_regional_names_by_gtfs
                        .get(gtfs_id)
                        .and_then(|m| m.get(&stop.code))
                        .map(|r| Arc::from(r.regional_name.as_str())),
                    platform,
                    unserviceable: stop.unserviceable.filter(|&u| u),
                    // what was measured and stored: off_route_line::apply
                    off_route_line: None,
                });
                let hash = get_sha256_hash(&mapping);
                if !visited_mapping.insert(hash) {
                    continue;
                }

                let mapping_idx = route_data.mappings.len();

                route_data.mappings.push(mapping);

                route_data
                    .by_route
                    .entry(route_code.to_string())
                    .or_default()
                    .push(mapping_idx);
                if listed {
                    route_data
                        .by_stop
                        .entry(stop.code.clone())
                        .or_default()
                        .push(mapping_idx);
                }
            }
        }
        route_data_by_gtfs
    }

    fn update_start_end_points(
        &self,
        routes_by_gtfs: &mut HashMap<String, HashMap<String, NandiRoutesRes>>,
        route_data_by_gtfs: &HashMap<String, GTFSRouteData>,
    ) {
        for (gtfs_id, routes) in routes_by_gtfs.iter_mut() {
            if let Some(route_data) = route_data_by_gtfs.get(gtfs_id) {
                for (route_code, route) in routes.iter_mut() {
                    if let Some(indices) = route_data.by_route.get(route_code) {
                        if let Some(&first_idx) = indices.first() {
                            if let Some(first_stop) = route_data.mappings.get(first_idx) {
                                route.start_point = Some(first_stop.stop_point.clone());
                            }
                        }
                        if let Some(&last_idx) = indices.last() {
                            if let Some(last_stop) = route_data.mappings.get(last_idx) {
                                route.end_point = Some(last_stop.stop_point.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    fn build_children_mapping(
        &self,
        stops: Vec<GTFSStop>,
    ) -> HashMap<String, HashMap<String, HashSet<String>>> {
        let mut children_by_parent: HashMap<String, HashMap<String, HashSet<String>>> =
            HashMap::new();
        for stop in stops {
            if let Some(station_id) = &stop.station_id {
                let gtfs_id = stop.id.split(':').next().unwrap_or_default();
                let stop_code = stop.id.split(':').next_back().unwrap_or_default();
                let parent_code = station_id.split(':').next_back().unwrap_or_default();
                if !gtfs_id.is_empty() && !stop_code.is_empty() && !parent_code.is_empty() {
                    children_by_parent
                        .entry(gtfs_id.to_string())
                        .or_default()
                        .entry(parent_code.to_string())
                        .or_default()
                        .insert(stop_code.to_string());
                }
            }
        }
        children_by_parent
    }

    /// Each feed's stations and the platform codes beneath them, sorted.
    ///
    /// This is the station half of `children_by_parent`, and the difference is
    /// the whole point: a key here is only ever a **station row**
    /// (`location_type = 1`), the codes under it are only ever stops that name
    /// it as their parent, and the list is sorted so the same feed always
    /// answers in the same order.
    ///
    /// Two exclusions matter:
    ///
    /// - A stop whose parent is not a station row contributes nothing. That is
    ///   what keeps **preprocessed** feeds out of station expansion entirely:
    ///   they carry `stationId` (metro platforms point at their station) but no
    ///   `location_type = 1` row at all, so the map they produce is empty and
    ///   every read on them behaves exactly as it did.
    /// - A platform that shares its station's code is not listed under it.
    ///   Preprocessed metro data spells a station and its platform with one code
    ///   (`bangalore_metro:104` is the parent of `bangalore_metro:104_1`, both
    ///   `code = "104"`), and expanding such a code to itself would double every
    ///   row it answers with.
    fn build_station_platforms(
        stops: &[GTFSStop],
    ) -> HashMap<String, HashMap<String, Vec<String>>> {
        let mut stations: HashMap<&str, HashSet<&str>> = HashMap::new();
        for stop in stops {
            if stop.location_type != "1" {
                continue;
            }
            let gtfs_id = stop.id.split(':').next().unwrap_or_default();
            if !gtfs_id.is_empty() && !stop.code.is_empty() {
                stations
                    .entry(gtfs_id)
                    .or_default()
                    .insert(stop.code.as_str());
            }
        }
        if stations.is_empty() {
            return HashMap::new();
        }

        let mut out: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
        for stop in stops {
            let Some(station_id) = &stop.station_id else {
                continue;
            };
            let gtfs_id = stop.id.split(':').next().unwrap_or_default();
            let parent_code = station_id.split(':').next_back().unwrap_or_default();
            if parent_code.is_empty() || stop.code.is_empty() || parent_code == stop.code {
                continue;
            }
            let Some(feed_stations) = stations.get(gtfs_id) else {
                continue;
            };
            if !feed_stations.contains(parent_code) {
                continue;
            }
            out.entry(gtfs_id.to_string())
                .or_default()
                .entry(parent_code.to_string())
                .or_default()
                .push(stop.code.clone());
        }
        for platforms_by_station in out.values_mut() {
            for platforms in platforms_by_station.values_mut() {
                platforms.sort();
                platforms.dedup();
            }
        }
        out
    }

    /// Pre-compute unique stops list per GTFS feed with regional names populated.
    /// This avoids cloning and enriching on every /stops API request.
    /// A stop out of use is inactive (docs/gtfs-editor.md section 21), so it is
    /// not among them, and neither is a station with no platform in use.
    fn pre_compute_stops(
        route_data_by_gtfs: &HashMap<String, GTFSRouteData>,
        stop_regional_names_by_gtfs: &HashMap<String, HashMap<String, StopRegionalNameRecord>>,
        stops_by_gtfs: &HashMap<String, GTFSStopData>,
    ) -> HashMap<String, Vec<Arc<RouteStopMapping>>> {
        let mut result = HashMap::new();
        for (gtfs_id, route_data) in route_data_by_gtfs {
            let regional_names = stop_regional_names_by_gtfs.get(gtfs_id);
            let mut stops = Vec::with_capacity(route_data.by_stop.len());
            for stop_code in route_data.by_stop.keys() {
                if let Some(&i) = route_data.stop_calls(stop_code).first() {
                    if let Some(mapping) = route_data.mappings.get(i) {
                        let regional_record =
                            regional_names.and_then(|names| names.get(&*mapping.stop_code));
                        // One route's mapping stands for the stop here, so
                        // whether that route's line passes it is not the stop's.
                        if regional_record.is_some() || mapping.off_route_line.is_some() {
                            let mut enriched = (**mapping).clone();
                            if let Some(regional_record) = regional_record {
                                enriched.hindi_name =
                                    Some(Arc::from(regional_record.hindi_name.as_str()));
                                enriched.regional_name =
                                    Some(Arc::from(regional_record.regional_name.as_str()));
                            }
                            enriched.off_route_line = None;
                            stops.push(Arc::new(enriched));
                        } else {
                            stops.push(mapping.clone());
                        }
                    }
                }
            }
            // Stations carry no route-stop mappings -- nothing stops AT a
            // station, only at its platforms -- so the loop above can never
            // surface them. The app lists stations and folds platforms beneath
            // them, so they have to be in this payload; synthesise a mapping
            // per station, marked with the sentinel route the stop endpoints
            // already use for a stop that belongs to no route.
            if let Some(stop_data) = stops_by_gtfs.get(gtfs_id) {
                for stop in stop_data.stops.values() {
                    if stop.location_type != "1" || stop.out_of_use() {
                        continue;
                    }
                    let regional = regional_names.and_then(|names| names.get(stop.code.as_str()));
                    stops.push(Arc::new(RouteStopMapping {
                        estimated_travel_time_from_previous_stop: None,
                        stage_number: None,
                        is_stage_stop: None,
                        provider_code: Arc::from("GTFS"),
                        route_code: Arc::from("UNKNOWN"),
                        sequence_num: 0,
                        stop_code: Arc::from(stop.code.as_str()),
                        stop_name: Arc::from(stop.name.as_str()),
                        stop_point: LatLong {
                            lat: stop.lat,
                            lon: stop.lon,
                        },
                        vehicle_type: Arc::from("BUS"),
                        geo_json: stop.geofence.clone(),
                        gates: None,
                        hindi_name: regional
                            .map(|r| Arc::from(r.hindi_name.as_str()))
                            .or_else(|| stop.hindi_name.as_deref().map(Arc::from)),
                        regional_name: regional
                            .map(|r| Arc::from(r.regional_name.as_str()))
                            .or_else(|| stop.regional_name.as_deref().map(Arc::from)),
                        platform: None,
                        parent_stop_code: None,
                        cluster_id: stop.cluster_id.as_deref().map(Arc::from),
                        location_type: stop.location_type.clone(),
                        unserviceable: None,
                        off_route_line: None,
                    }));
                }
            }

            result.insert(gtfs_id.clone(), stops);
        }
        result
    }

    /// Replace each DB feed's preprocessed routes, patterns and stops with the
    /// DB's, in place. Returns the version each loaded feed was built at, its
    /// polylines, its merged-away stop aliases and - for a feed whose trips come
    /// from the tables - its trips. A feed that fails to load keeps its
    /// preprocessed data (and is absent from the returned versions, so the
    /// poller retries it).
    #[allow(clippy::type_complexity)]
    async fn overlay_db_feeds(
        &self,
        all_routes: &mut Vec<NandiRoutesRes>,
        all_patterns: &mut Vec<NandiPatternDetails>,
        all_stops: &mut Vec<GTFSStop>,
        preprocessed_gtfs_ids: &HashSet<String>,
    ) -> (
        HashMap<String, i64>,
        HashMap<String, HashMap<String, Option<String>>>,
        HashMap<String, HashMap<String, String>>,
        HashMap<String, HashMap<String, GTFSStop>>,
        HashMap<String, HashMap<String, Vec<String>>>,
        HashMap<String, Arc<DbTrips>>,
    ) {
        let mut versions = HashMap::new();
        let mut polylines = HashMap::new();
        let mut aliases = HashMap::new();
        let mut unlisted = HashMap::new();
        let mut replacements = HashMap::new();
        let mut trips = HashMap::new();
        let Some(db) = self.db_source.as_ref() else {
            return (versions, polylines, aliases, unlisted, replacements, trips);
        };
        for gtfs_id in db.feeds() {
            // a feed whose trips are in the tables needs nothing preprocessed
            if !preprocessed_gtfs_ids.contains(gtfs_id)
                && !db.trips_from_db(gtfs_id).await.unwrap_or(false)
            {
                warn!(
                    "DB feed {} has no preprocessed data to take trips from; not loading it",
                    gtfs_id
                );
                continue;
            }
            let overlays = overlays_from_patterns(all_patterns, gtfs_id);
            self.trip_overlays
                .write()
                .await
                .insert(gtfs_id.clone(), overlays.clone());
            match db.load_feed(gtfs_id, &overlays).await {
                Ok(feed) => {
                    let belongs = |id: &str| id.split(':').next() == Some(gtfs_id.as_str());
                    all_routes.retain(|r| !belongs(&r.id));
                    all_patterns.retain(|p| !belongs(&p.route_id));
                    all_stops.retain(|s| !belongs(&s.id));
                    all_routes.extend(feed.routes);
                    all_patterns.extend(feed.patterns);
                    all_stops.extend(feed.stops);
                    versions.insert(gtfs_id.clone(), feed.version);
                    polylines.insert(gtfs_id.clone(), feed.polylines);
                    aliases.insert(gtfs_id.clone(), feed.aliases);
                    unlisted.insert(gtfs_id.clone(), unlisted_by_code(feed.unlisted_stops));
                    replacements.insert(gtfs_id.clone(), feed.replacements);
                    if let Some(t) = feed.trips {
                        trips.insert(gtfs_id.clone(), t);
                    }
                }
                Err(e) => error!(
                    "DB feed {} failed to load ({}); serving its preprocessed data until the next poll",
                    gtfs_id, e
                ),
            }
        }
        (versions, polylines, aliases, unlisted, replacements, trips)
    }

    fn apply_db_polylines(
        routes_by_gtfs: &mut HashMap<String, HashMap<String, NandiRoutesRes>>,
        gtfs_id: &str,
        polylines: &HashMap<String, Option<String>>,
    ) {
        if let Some(routes) = routes_by_gtfs.get_mut(gtfs_id) {
            for (code, route) in routes.iter_mut() {
                if let Some(p) = polylines.get(code) {
                    route.encoded_polyline = p.clone();
                }
            }
        }
    }

    /// Snapshot boot: the snapshot carries built indexes but not the raw
    /// patterns, so each DB feed's trip overlay is recovered from what the
    /// snapshot did keep - the route's trip count and its example trip - and the
    /// feed is rebuilt from the DB on top.
    async fn overlay_db_feeds_on_snapshot(&self, data: &mut GTFSData) {
        let Some(db) = self.db_source.clone() else {
            return;
        };
        for gtfs_id in db.feeds() {
            match self.overlays_for_loaded_feed(data, gtfs_id).await {
                Some(overlays) => {
                    self.trip_overlays
                        .write()
                        .await
                        .insert(gtfs_id.clone(), overlays);
                }
                // a feed whose trips are in the tables needs nothing from the
                // snapshot to take them from
                None if db.trips_from_db(gtfs_id).await.unwrap_or(false) => {}
                None => {
                    warn!(
                        "DB feed {} is not in the snapshot; nothing to take trips from",
                        gtfs_id
                    );
                    continue;
                }
            }
            match self.rebuild_db_feed(data, gtfs_id).await {
                Ok((rebuilt, details)) => {
                    *data = rebuilt;
                    self.set_feed_trip_details(gtfs_id, details).await;
                }
                Err(e) => error!(
                    "DB feed {} failed to load over the snapshot ({}); serving snapshot data until the next poll",
                    gtfs_id, e
                ),
            }
        }
    }

    /// Trip overlays for `gtfs_id` derived from whatever it is currently
    /// serving: the route's trip count (from `data.routes_by_gtfs`) and its
    /// example trip (from the trip-details cache). This is the only overlay
    /// source that does not need the raw preprocessed patterns, so it covers
    /// two cases that don't have them to hand: a snapshot boot
    /// (`overlay_db_feeds_on_snapshot`), and loading a feed into DB mode for
    /// the first time after boot (`rebuild_db_feed`'s fallback below, driven
    /// by the poll loop). `None` when the feed has no routes or no cached
    /// trip details to take an example trip from.
    async fn overlays_for_loaded_feed(
        &self,
        data: &GTFSData,
        gtfs_id: &str,
    ) -> Option<HashMap<String, TripOverlay>> {
        let cache = self.trip_details_cache.read().await;
        let (routes, details) = (data.routes_by_gtfs.get(gtfs_id)?, cache.get(gtfs_id)?);
        Some(
            routes
                .iter()
                .filter_map(|(code, route)| {
                    let d = details.get(code)?;
                    Some((
                        code.clone(),
                        TripOverlay {
                            pattern_id: format!("{}:{}", gtfs_id, code),
                            desc: Some(format!("Pattern for route {}", code)),
                            trips: vec![crate::models::NandiTrip {
                                id: d.trip_id.clone(),
                                direction: None,
                            }],
                            trip_count: route.trip_count.unwrap_or(1),
                            start_seconds: d
                                .stops
                                .first()
                                .map(|s| s.scheduled_arrival)
                                .unwrap_or(0),
                            // The same timetable a JSON boot takes from the
                            // pattern, so a snapshot boot keeps a feed's real
                            // times instead of falling back to the generator's
                            // spacing for every route.
                            schedule: d
                                .stops
                                .iter()
                                .map(|s| {
                                    (
                                        s.stop_code.clone(),
                                        s.scheduled_arrival,
                                        s.scheduled_departure,
                                    )
                                })
                                .collect(),
                        },
                    ))
                })
                .collect(),
        )
    }

    async fn set_feed_trip_details(&self, gtfs_id: &str, mut details: TripDetailsCache) {
        let mut cache = self.trip_details_cache.write().await;
        match details.remove(gtfs_id) {
            Some(d) => {
                cache.insert(gtfs_id.to_string(), d);
            }
            None => {
                cache.remove(gtfs_id);
            }
        }
    }

    /// `base` with one DB feed rebuilt from the tables. Every other feed, and
    /// the CSV-derived lookups, are carried over untouched. The steps mirror
    /// `build_data` for a single feed - keep the two in step.
    async fn rebuild_db_feed(
        &self,
        base: &GTFSData,
        gtfs_id: &str,
    ) -> AppResult<(GTFSData, TripDetailsCache)> {
        let db = self
            .db_source
            .as_ref()
            .ok_or_else(|| AppError::Internal("no GTFS DB source configured".to_string()))?;
        let existing = self.trip_overlays.read().await.get(gtfs_id).cloned();
        let overlays = match existing {
            Some(o) => o,
            None => {
                // First time this feed is loaded as a DB feed: it was flipped
                // to data_source='db' after boot (or this is GIMS's first
                // poll since a restart), so overlay_db_feeds/
                // overlay_db_feeds_on_snapshot never ran for it. Derive its
                // overlays from what it is currently serving, same as a
                // snapshot boot does - unless its trips are in the tables,
                // when there is nothing to derive.
                match self.overlays_for_loaded_feed(base, gtfs_id).await {
                    Some(o) => {
                        self.trip_overlays
                            .write()
                            .await
                            .insert(gtfs_id.to_string(), o.clone());
                        o
                    }
                    None if db.trips_from_db(gtfs_id).await? => HashMap::new(),
                    None => {
                        return Err(AppError::Internal(format!(
                            "{} has no preprocessed routes/trip details to take trips from; \
                             cannot load it from the DB",
                            gtfs_id
                        )))
                    }
                }
            }
        };
        let feed = db.load_feed(gtfs_id, &overlays).await?;

        let mut data = base.clone();
        let csv_tiers = self.read_route_service_tiers_csv().await?;
        let tiers = self
            .build_route_service_tiers(csv_tiers, &feed.routes)
            .await;
        let trip_counts = self.calculate_trip_counts(&feed.patterns);
        let stop_counts = self.calculate_stop_counts(&feed.patterns);
        let mut routes =
            self.build_routes_by_gtfs(feed.routes.clone(), &trip_counts, &stop_counts, &tiers);
        let stops = self.build_stops_by_gtfs(feed.stops.clone(), &data.stop_regional_names_by_gtfs);
        let alternates = self.build_alternate_stops_by_gtfs(feed.stops.clone());
        let mut route_data = self.build_route_data(
            &feed.patterns,
            &routes,
            &data.stop_geojsons_by_gtfs,
            &data.provider_stop_code_mapping,
            &data.stop_regional_names_by_gtfs,
            &data.suburban_stop_info_by_gtfs,
            &stops,
        );
        let ids: HashSet<String> = [gtfs_id.to_string()].into_iter().collect();
        let (trip_map, trip_details) = Self::build_example_trip_from_patterns(&feed.patterns, &ids);
        self.update_start_end_points(&mut routes, &route_data);
        // Same order as build_data: route_internal first, then the feed's own polylines win.
        self.enrich_routes_from_route_internal(&mut routes).await;
        Self::apply_db_polylines(&mut routes, gtfs_id, &feed.polylines);
        // Its stops off their routes' lines, as last measured and stored: read
        // with the feed, so the data swapped in already carries them.
        let off_line = self.read_off_route_line(gtfs_id).await;
        if let (Some(stored), Some(rd)) = (&off_line, route_data.get_mut(gtfs_id)) {
            off_route_line::apply(rd, &stored.off);
        }
        let stations = Self::build_station_platforms(&feed.stops);
        let children = self.build_children_mapping(feed.stops);
        let pre_computed =
            Self::pre_compute_stops(&route_data, &data.stop_regional_names_by_gtfs, &stops);

        let routes_hash = routes.get(gtfs_id).map(|r| self.compute_data_hash(r));
        replace_feed_entry(&mut data.routes_by_gtfs, routes, gtfs_id);
        replace_feed_entry(&mut data.route_data_by_gtfs, route_data, gtfs_id);
        replace_feed_entry(&mut data.stops_by_gtfs, stops, gtfs_id);
        replace_feed_entry(&mut data.alternate_stop_by_gtfs, alternates, gtfs_id);
        replace_feed_entry(&mut data.children_by_parent, children, gtfs_id);
        // Rebuilt with the feed, so a station committed in the editor starts
        // expanding on the same poll that brings its rows in - and a station
        // dissolved there stops expanding on that same poll.
        replace_feed_entry(&mut data.station_platforms_by_gtfs, stations, gtfs_id);
        replace_feed_entry(&mut data.route_example_trip_by_gtfs, trip_map, gtfs_id);
        replace_feed_entry(&mut data.route_service_tiers_by_gtfs, tiers, gtfs_id);
        replace_feed_entry(&mut data.pre_computed_stops_by_gtfs, pre_computed, gtfs_id);
        match routes_hash {
            Some(h) => {
                data.data_hash.insert(
                    gtfs_id.to_string(),
                    db_feed_data_hash(&h, feed.version, off_line.as_ref().map(|s| s.revision)),
                );
            }
            None => {
                data.data_hash.remove(gtfs_id);
            }
        }
        data.db_feed_versions
            .insert(gtfs_id.to_string(), feed.version);
        match &off_line {
            Some(stored) => {
                data.off_route_line_revisions
                    .insert(gtfs_id.to_string(), stored.revision);
            }
            None => {
                data.off_route_line_revisions.remove(gtfs_id);
            }
        }
        // Rebuilt with the feed, so a merge committed in the editor starts
        // answering on the same poll that brings the merged rows in.
        replace_feed_entry(
            &mut data.stop_aliases_by_gtfs,
            [(gtfs_id.to_string(), feed.aliases)].into_iter().collect(),
            gtfs_id,
        );
        // and a stop the feed stops listing - its stages call elsewhere -
        // keeps answering its code from that same poll
        replace_feed_entry(
            &mut data.unlisted_stops_by_gtfs,
            [(gtfs_id.to_string(), unlisted_by_code(feed.unlisted_stops))]
                .into_iter()
                .collect(),
            gtfs_id,
        );
        // and its route lookups answer with what the stages call at instead
        replace_feed_entry(
            &mut data.stop_replacements_by_gtfs,
            [(gtfs_id.to_string(), feed.replacements)]
                .into_iter()
                .collect(),
            gtfs_id,
        );
        // and a trip committed there is served by /trip on that same poll
        replace_feed_entry(
            &mut data.db_trips_by_gtfs,
            feed.trips
                .map(|t| (gtfs_id.to_string(), t))
                .into_iter()
                .collect(),
            gtfs_id,
        );
        Ok((data, trip_details))
    }

    /// Rebuild one DB feed and swap it in. On failure the live data is untouched.
    pub async fn reload_db_feed(&self, gtfs_id: &str) -> AppResult<()> {
        let _reload = self.reload_lock.lock().await;
        let started = std::time::Instant::now();
        let current = self.data.load_full();
        let (rebuilt, details) = self.rebuild_db_feed(&current, gtfs_id).await?;
        let version = rebuilt.db_feed_versions.get(gtfs_id).copied();
        let built = started.elapsed();
        self.data.store(Arc::new(rebuilt));
        self.set_feed_trip_details(gtfs_id, details).await;
        self.update_cached_data_bytes().await;
        *self.last_update.write().await = Utc::now();
        info!(
            gtfs_id,
            version,
            build_ms = built.as_millis() as u64,
            total_ms = started.elapsed().as_millis() as u64,
            "DB feed reloaded"
        );
        Ok(())
    }

    /// `base` with one feed's entry rebuilt from preprocessed data instead of
    /// the DB - the reverse of `rebuild_db_feed`, for a feed the poll loop
    /// finds is no longer `data_source = 'db'`. Every other feed, and the
    /// CSV-derived lookups, are carried over untouched. Mirrors `build_data`'s
    /// treatment of an ordinary preprocessed feed for the one feed rebuilt,
    /// so a reverted feed looks exactly like it would have if it had never
    /// been in DB mode.
    async fn rebuild_preprocessed_feed(
        &self,
        base: &GTFSData,
        gtfs_id: &str,
    ) -> AppResult<(GTFSData, TripDetailsCache)> {
        if !self.config.use_preprocessed_data {
            return Err(AppError::Internal(
                "cannot revert to preprocessed data: use_preprocessed_data is false".to_string(),
            ));
        }
        let feeds = self
            .load_preprocessed_data(&self.config.preprocessed_data_dir)
            .await?;
        if !feeds.loaded.contains(gtfs_id) {
            return Err(AppError::Internal(format!(
                "{} has no preprocessed data to revert to{}",
                gtfs_id,
                feeds
                    .unreadable
                    .get(gtfs_id)
                    .map(|reason| format!(": {reason}"))
                    .unwrap_or_default()
            )));
        }
        let belongs = |id: &str| id.split(':').next() == Some(gtfs_id);
        let routes: Vec<_> = feeds
            .routes
            .into_iter()
            .filter(|r| belongs(&r.id))
            .collect();
        let patterns: Vec<_> = feeds
            .patterns
            .into_iter()
            .filter(|p| belongs(&p.route_id))
            .collect();
        let stops: Vec<_> = feeds.stops.into_iter().filter(|s| belongs(&s.id)).collect();

        let mut data = base.clone();
        let csv_tiers = self.read_route_service_tiers_csv().await?;
        let tiers = self.build_route_service_tiers(csv_tiers, &routes).await;
        let trip_counts = self.calculate_trip_counts(&patterns);
        let stop_counts = self.calculate_stop_counts(&patterns);
        let mut routes_by_gtfs =
            self.build_routes_by_gtfs(routes, &trip_counts, &stop_counts, &tiers);
        // Preprocessed routes get their polyline from route_internal, same as
        // a normal boot - unlike a DB feed, which takes it from gtfs_route.
        self.enrich_routes_from_route_internal(&mut routes_by_gtfs)
            .await;
        let stop_map = self.build_stops_by_gtfs(stops.clone(), &data.stop_regional_names_by_gtfs);
        let alternates = self.build_alternate_stops_by_gtfs(stops.clone());
        let route_data = self.build_route_data(
            &patterns,
            &routes_by_gtfs,
            &data.stop_geojsons_by_gtfs,
            &data.provider_stop_code_mapping,
            &data.stop_regional_names_by_gtfs,
            &data.suburban_stop_info_by_gtfs,
            &stop_map,
        );
        let ids: HashSet<String> = [gtfs_id.to_string()].into_iter().collect();
        let (trip_map, trip_details) = Self::build_example_trip_from_patterns(&patterns, &ids);
        self.update_start_end_points(&mut routes_by_gtfs, &route_data);
        let stations = Self::build_station_platforms(&stops);
        let children = self.build_children_mapping(stops);
        let pre_computed =
            Self::pre_compute_stops(&route_data, &data.stop_regional_names_by_gtfs, &stop_map);

        let routes_hash = routes_by_gtfs
            .get(gtfs_id)
            .map(|r| self.compute_data_hash(r));
        replace_feed_entry(&mut data.routes_by_gtfs, routes_by_gtfs, gtfs_id);
        replace_feed_entry(&mut data.route_data_by_gtfs, route_data, gtfs_id);
        replace_feed_entry(&mut data.stops_by_gtfs, stop_map, gtfs_id);
        replace_feed_entry(&mut data.alternate_stop_by_gtfs, alternates, gtfs_id);
        replace_feed_entry(&mut data.children_by_parent, children, gtfs_id);
        // Preprocessed data carries no station rows, so this drops the feed's
        // entry: it goes back to answering for the codes trips call at, which is
        // the behaviour it had before DB mode.
        replace_feed_entry(&mut data.station_platforms_by_gtfs, stations, gtfs_id);
        replace_feed_entry(&mut data.route_example_trip_by_gtfs, trip_map, gtfs_id);
        replace_feed_entry(&mut data.route_service_tiers_by_gtfs, tiers, gtfs_id);
        replace_feed_entry(&mut data.pre_computed_stops_by_gtfs, pre_computed, gtfs_id);
        match routes_hash {
            // Plain routes hash, not db_feed_data_hash: a preprocessed feed's
            // /version does not carry a gtfs_feed.version component.
            Some(h) => {
                data.data_hash.insert(gtfs_id.to_string(), h);
            }
            None => {
                data.data_hash.remove(gtfs_id);
            }
        }
        data.db_feed_versions.remove(gtfs_id);
        // nor off-route-line flags, which are measured for DB feeds only
        data.off_route_line_revisions.remove(gtfs_id);
        // Preprocessed data has no merges, so the feed goes back to answering
        // for live stop codes only - the behaviour it had before DB mode.
        data.stop_aliases_by_gtfs.remove(gtfs_id);
        // nor stops it lists nowhere: preprocessed data lists every stop it has
        data.unlisted_stops_by_gtfs.remove(gtfs_id);
        // so nothing stands in for one
        data.stop_replacements_by_gtfs.remove(gtfs_id);
        // and its /trip back to the preprocessed shards
        data.db_trips_by_gtfs.remove(gtfs_id);
        Ok((data, trip_details))
    }

    /// Revert one feed from DB mode to preprocessed data and swap it in - the
    /// live counterpart to `reload_db_feed`, for a feed whose `data_source`
    /// was flipped back to `preprocessed` while GIMS is running. On failure
    /// the live data is untouched and keeps serving DB data until this is
    /// retried on the next poll.
    pub async fn revert_db_feed_to_preprocessed(&self, gtfs_id: &str) -> AppResult<()> {
        let _reload = self.reload_lock.lock().await;
        let started = std::time::Instant::now();
        let current = self.data.load_full();
        let (rebuilt, details) = self.rebuild_preprocessed_feed(&current, gtfs_id).await?;
        self.data.store(Arc::new(rebuilt));
        self.set_feed_trip_details(gtfs_id, details).await;
        self.trip_overlays.write().await.remove(gtfs_id);
        self.update_cached_data_bytes().await;
        *self.last_update.write().await = Utc::now();
        info!(
            gtfs_id,
            total_ms = started.elapsed().as_millis() as u64,
            "Feed reverted to preprocessed data"
        );
        Ok(())
    }

    /// Every `gtfs_version_poll_seconds`, reconciles GIMS's live feed set
    /// against `gtfs_feed.data_source` - what an operator changes from the
    /// `/internal/gtfs-editor` dashboard's Feed settings page
    /// (docs/gtfs-editor.md "Feed data source") - no restart needed either
    /// way:
    ///
    ///   - a feed GIMS has not loaded from the DB yet whose row now says `db`
    ///     (freshly flipped, or this is the pod's first poll since boot): load it
    ///   - a feed GIMS has loaded from the DB whose version moved: reload it
    ///   - a feed GIMS has loaded from the DB whose version is unchanged: skip
    ///   - a feed GIMS has loaded from the DB that is no longer `data_source =
    ///     'db'` (flipped back to `preprocessed`): revert it to preprocessed data
    ///
    /// `gtfs_db_feeds` (the static config list) only fills in for a feed with
    /// no `gtfs_feed` row at all - see `GtfsDbSource::live_feeds`. Once a row
    /// exists, it is authoritative and the static list is ignored for that
    /// feed, in both directions.
    pub async fn start_db_version_polling(&self) {
        let Some(db) = self.db_source.clone() else {
            return;
        };
        let every = Duration::from_secs(self.config.gtfs_version_poll_seconds.max(1));
        let seed = self.webhook_policy.seed();
        info!(
            "Polling gtfs_feed.data_source/version every {:?} (static fallback feeds: {:?})",
            every,
            db.feeds()
        );
        info!(
            pod = %self.pod.pod_id,
            "Webhook policy seeded from this deployment as enabled={} hosts={:?}; \
             a saved gtfs_webhook_settings row supersedes it and is re-read every poll",
            seed.enabled, seed.allowed_hosts
        );
        loop {
            sleep(every).await;
            let live = match db.live_feeds(db.feeds()).await {
                Ok(v) => v,
                Err(e) => {
                    warn!("gtfs_feed poll failed: {}", e);
                    continue;
                }
            };
            let loaded_versions = self.data.load().db_feed_versions.clone();
            // feeds this pod could not load this tick, and the version it was
            // reaching for: reported in the heartbeat, because a pod serving
            // older data than the rest is exactly what must not be invisible
            let mut failures: HashMap<String, (i64, String)> = HashMap::new();
            for (gtfs_id, action) in plan_feed_actions(&live, &loaded_versions) {
                match action {
                    FeedAction::LoadOrReload => {
                        info!(
                            gtfs_id,
                            "gtfs_feed data_source/version changed; loading DB feed"
                        );
                        if let Err(e) = self.reload_db_feed(&gtfs_id).await {
                            error!(
                                "Loading/reloading DB feed {} failed ({}); keeping the data it had",
                                gtfs_id, e
                            );
                            let target = live.get(&gtfs_id).copied().flatten().unwrap_or(0);
                            failures.insert(gtfs_id.clone(), (target, e.to_string()));
                        }
                    }
                    FeedAction::Revert => {
                        info!(
                            gtfs_id,
                            "feed flipped back to data_source='preprocessed'; reverting"
                        );
                        if let Err(e) = self.revert_db_feed_to_preprocessed(&gtfs_id).await {
                            error!(
                                "Reverting feed {} to preprocessed data failed ({}); still serving DB data",
                                gtfs_id, e
                            );
                        }
                    }
                }
            }
            // then measure the stops off their routes' lines of a version just
            // loaded, if no pod has yet, and serve what any pod stored since -
            // for a feed reloaded above as much as for one that was not
            self.sync_off_route_line().await;
            // read every tick, never once before the loop: the policy now lives
            // in the database, so an admin turning webhooks on from the
            // dashboard - or taking a host out of the allow-list - has to reach
            // this pod within a poll interval, without a restart
            let effective = self.webhook_policy.get(db.pool()).await;
            if effective.policy.enabled {
                self.report_cache_state(db.pool(), &live, &failures).await;
                webhook::dispatch_tick(db.pool(), &self.http_client, &self.pod, &effective.policy)
                    .await;
            }
        }
    }

    /// Tell the other pods, and the dashboard, which version of each DB feed
    /// this pod is serving right now. Written every tick, not only on a change:
    /// the row is also this pod's proof of life, and a pod that stopped writing
    /// it would drop out of the fleet and let a webhook fire without it.
    ///
    /// A failure here is logged once and then swallowed. The version poll must
    /// keep the feed data fresh whatever the state of the webhook tables - an
    /// unapplied migration must not stop edits reaching the pods.
    async fn report_cache_state(
        &self,
        pool: &sqlx::postgres::PgPool,
        live: &HashMap<String, Option<i64>>,
        failures: &HashMap<String, (i64, String)>,
    ) {
        let loaded = self.data.load().db_feed_versions.clone();
        for (gtfs_id, version) in &loaded {
            let failure = failures.get(gtfs_id).cloned();
            if let Err(e) =
                webhook::heartbeat(pool, &self.pod, gtfs_id, *version, "db", failure).await
            {
                self.warn_once_about_cache_state(&e.to_string());
                return;
            }
        }
        // A feed this pod has reverted to preprocessed data keeps its row, so
        // the pod stays visibly alive, but says so: it has no feed version to
        // be in sync with and must not hold a webhook back.
        for gtfs_id in live.keys() {
            if loaded.contains_key(gtfs_id) {
                continue;
            }
            if let Err(e) =
                webhook::heartbeat(pool, &self.pod, gtfs_id, 0, "preprocessed", None).await
            {
                self.warn_once_about_cache_state(&e.to_string());
                return;
            }
        }
    }

    // ------------------------------------------------- stops off their routes' lines

    /// What was measured and stored for DB feed `gtfs_id`
    /// (docs/gtfs-editor.md section 27): revision 0 and no flags when it was
    /// never measured; `None` when it cannot be read, so the feed is served
    /// unflagged and the next version poll tries again.
    async fn read_off_route_line(&self, gtfs_id: &str) -> Option<off_route_line::Stored> {
        let db = self.db_source.as_ref()?;
        match off_route_line::read_stored(db.pool(), gtfs_id).await {
            Ok(stored) => Some(stored.unwrap_or_default()),
            Err(e) => {
                self.warn_once_about_off_route_line(&e.to_string());
                None
            }
        }
    }

    /// Each version poll, once the feeds that moved are loaded: measure every DB
    /// feed this pod serves on a version no stored run covers, and serve the
    /// flags stored since this pod last read them - by this pod just now, or by
    /// another. One small read when nothing moved. Every pod polls, so every pod
    /// reaches a new version within a poll of the others; the feed's advisory
    /// lock, taken before measuring, makes one of them spend the CPU and the
    /// rest pick up what it stored on a later poll.
    ///
    /// Returns, per DB feed this pod serves, whether it measured and stored,
    /// found the version measured already, or found another pod at it. A feed
    /// that could not be measured or stored is logged and left out.
    pub async fn sync_off_route_line(&self) -> BTreeMap<String, off_route_line::StoreOutcome> {
        use off_route_line::{Claimed, StoreOutcome};
        let mut out = BTreeMap::new();
        let Some(db) = self.db_source.clone() else {
            return out;
        };
        let runs = match off_route_line::runs(db.pool()).await {
            Ok(r) => r,
            Err(e) => {
                self.warn_once_about_off_route_line(&e.to_string());
                return out;
            }
        };
        let mut revisions: HashMap<String, i64> =
            runs.iter().map(|(g, r)| (g.clone(), r.revision)).collect();
        let data = self.data.load_full();
        let mut feeds: Vec<(String, i64)> = data
            .db_feed_versions
            .iter()
            .map(|(g, v)| (g.clone(), *v))
            .collect();
        feeds.sort();
        for (gtfs_id, version) in feeds {
            if runs.get(&gtfs_id).is_some_and(|r| r.covers(version)) {
                out.insert(gtfs_id, StoreOutcome::UpToDate);
                continue;
            }
            let claim = match off_route_line::claim(db.pool(), &gtfs_id, version).await {
                Ok(Claimed::Yours(c)) => c,
                Ok(Claimed::UpToDate) => {
                    out.insert(gtfs_id, StoreOutcome::UpToDate);
                    continue;
                }
                Ok(Claimed::Busy) => {
                    out.insert(gtfs_id, StoreOutcome::Busy);
                    continue;
                }
                Err(e) => {
                    self.warn_once_about_off_route_line(&e.to_string());
                    continue;
                }
            };
            // on the lines and stops this pod serves, off the async threads
            let started = std::time::Instant::now();
            let (snapshot, g) = (data.clone(), gtfs_id.clone());
            let measured = tokio::task::spawn_blocking(move || {
                let none = HashMap::new();
                match snapshot.route_data_by_gtfs.get(&g) {
                    Some(rd) => off_route_line::measure(
                        rd,
                        snapshot.routes_by_gtfs.get(&g).unwrap_or(&none),
                    ),
                    None => off_route_line::Measured::default(),
                }
            })
            .await;
            let measured = match measured {
                Ok(m) => m,
                Err(e) => {
                    // the claim drops here: rolled back, measured again next poll
                    error!(gtfs_id = %gtfs_id, "measuring stops off their routes' lines failed: {e}");
                    continue;
                }
            };
            let took_ms = started.elapsed().as_millis() as i64;
            match claim.store(&measured, took_ms, &self.pod.pod_id).await {
                Ok((changed, revision)) => {
                    info!(
                        gtfs_id = %gtfs_id,
                        feed_version = version,
                        routes = measured.routes_checked,
                        stops_flagged = measured.stops.len(),
                        took_ms,
                        changed,
                        revision,
                        "Measured stops off their routes' lines"
                    );
                    revisions.insert(gtfs_id.clone(), revision);
                    out.insert(gtfs_id, StoreOutcome::Stored { changed, revision });
                }
                Err(e) => {
                    self.warn_once_about_off_route_line(&e.to_string());
                }
            }
        }
        drop(data);
        self.pick_up_off_route_line(&revisions).await;
        out
    }

    /// Serve the stored flags of every DB feed this pod serves whose stored
    /// revision (`stored`; absent: never measured, revision 0) is not the one it
    /// serves: the feed's mappings and its `/version` hash change, nothing is
    /// rebuilt.
    async fn pick_up_off_route_line(&self, stored: &HashMap<String, i64>) {
        let behind = |data: &GTFSData, g: &str| {
            data.off_route_line_revisions.get(g).copied()
                != Some(stored.get(g).copied().unwrap_or(0))
        };
        let mut feeds: Vec<String> = {
            let data = self.data.load();
            data.db_feed_versions
                .keys()
                .filter(|g| behind(&data, g))
                .cloned()
                .collect()
        };
        feeds.sort();
        for gtfs_id in feeds {
            let Some(flags) = self.read_off_route_line(&gtfs_id).await else {
                continue;
            };
            let _reload = self.reload_lock.lock().await;
            let current = self.data.load_full();
            // reloaded or reverted while this was read: what it did stands
            let Some(&version) = current.db_feed_versions.get(&gtfs_id) else {
                continue;
            };
            if current.off_route_line_revisions.get(&gtfs_id) == Some(&flags.revision) {
                continue;
            }
            let mut next = (*current).clone();
            if let Some(rd) = next.route_data_by_gtfs.get_mut(&gtfs_id) {
                off_route_line::apply(rd, &flags.off);
            }
            if let Some(routes) = next.routes_by_gtfs.get(&gtfs_id) {
                let h = self.compute_data_hash(routes);
                next.data_hash.insert(
                    gtfs_id.clone(),
                    db_feed_data_hash(&h, version, Some(flags.revision)),
                );
            }
            next.off_route_line_revisions
                .insert(gtfs_id.clone(), flags.revision);
            self.data.store(Arc::new(next));
            self.update_cached_data_bytes().await;
            info!(
                gtfs_id = %gtfs_id,
                revision = flags.revision,
                routes = flags.off.len(),
                stops_flagged = flags.off.values().map(HashSet::len).sum::<usize>(),
                "Serving stops off their routes' lines"
            );
        }
    }

    /// The poll runs every few seconds, so a persistent fault would fill the
    /// log; the feed data is served either way, unflagged.
    fn warn_once_about_off_route_line(&self, error: &str) {
        if !self.off_route_line_warned.swap(true, Ordering::Relaxed) {
            warn!(
                "Reading or storing stops off their routes' lines failed ({error}); routes are \
                 served without the flag until this is fixed. Has \
                 db/gtfs_editor/0037_off_route_line.sql been applied? This is logged once."
            );
        }
    }

    /// The poll runs every few seconds, so a persistent fault - most likely
    /// `db/gtfs_editor/0013_webhooks.sql` not applied yet - would fill the log.
    fn warn_once_about_cache_state(&self, error: &str) {
        if !self.cache_state_warned.swap(true, Ordering::Relaxed) {
            warn!(
                "Reporting this pod's cache state failed ({error}); webhooks cannot fire until \
                 this is fixed. Has db/gtfs_editor/0013_webhooks.sql been applied? \
                 Feed data is unaffected. This is logged once."
            );
        }
    }

    fn compute_all_data_hashes(
        &self,
        routes_by_gtfs: &HashMap<String, HashMap<String, NandiRoutesRes>>,
    ) -> HashMap<String, String> {
        routes_by_gtfs
            .iter()
            .map(|(gtfs_id, routes)| (gtfs_id.clone(), self.compute_data_hash(routes)))
            .collect()
    }

    pub async fn start_polling(&self) -> AppResult<()> {
        info!("Starting GTFS data polling...");
        loop {
            sleep(Duration::from_secs(self.config.polling_interval)).await;
            match self.update_data().await {
                Ok(_) => debug!("Data update completed successfully"),
                Err(e) => error!("Error updating data: {}", e),
            }
        }
    }

    async fn update_data(&self) -> AppResult<()> {
        info!("Checking for GTFS data updates...");
        let _reload = self.reload_lock.lock().await;
        let start_time = std::time::Instant::now();
        match self.build_data().await {
            Ok((new_data, new_trip_details)) => {
                if self.check_for_changes(&new_data).await? {
                    info!("Changes detected, performing atomic update...");

                    // Atomic pointer swap - readers continue unblocked with old data
                    self.data.store(Arc::new(new_data));

                    // Swap the trip details cache with the data it describes. The
                    // build used to write it and this used to clear it straight
                    // after, so /example-trip 404'd for every preprocessed feed
                    // until a restart. Only data that did not refill it (Nandi
                    // feeds, whose details are fetched lazily) is cleared.
                    match new_trip_details {
                        Some(details) => *self.trip_details_cache.write().await = details,
                        None => self.trip_details_cache.write().await.clear(),
                    }

                    // Update pre-serialized cached data bytes
                    self.update_cached_data_bytes().await;

                    let mut last_update = self.last_update.write().await;
                    *last_update = Utc::now();
                    let duration = start_time.elapsed();
                    info!("Data updated atomically in {:?}", duration);

                    let mut is_ready = self.is_ready.write().await;
                    if !*is_ready {
                        *is_ready = true;
                        info!("Service is now ready.");
                    }
                } else {
                    info!("No changes in GTFS data detected. Skipping update.");
                }
                Ok(())
            }
            Err(e) => {
                error!("Failed to fetch and process data: {}", e);
                Err(e)
            }
        }
    }

    async fn check_for_changes(&self, new_data: &GTFSData) -> AppResult<bool> {
        let current_data = self.data.load_full();
        if new_data.data_hash.len() != current_data.data_hash.len() {
            return Ok(true);
        }

        for (gtfs_id, new_hash) in &new_data.data_hash {
            if let Some(current_hash) = current_data.data_hash.get(gtfs_id) {
                if new_hash != current_hash {
                    return Ok(true);
                }
            } else {
                return Ok(true); // New GTFS ID found
            }
        }
        Ok(false)
    }

    fn compute_data_hash(&self, data: &HashMap<String, NandiRoutesRes>) -> String {
        let btree_map: BTreeMap<_, _> = data.iter().collect();
        let json = serde_json::to_string(&btree_map).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(json.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    async fn fetch_with_retry<T>(&self, url_str: &str, service: &str) -> AppResult<T>
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        let start_time = std::time::Instant::now();
        let method = "GET";
        let host = Url::parse(url_str)
            .ok()
            .and_then(|url| url.host_str().map(|s| s.to_string()))
            .unwrap_or(url_str.to_string());
        for attempt in 0..self.config.max_retries {
            match self.http_client.get(url_str).send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        call_external_api!(
                            method,
                            host.as_str(),
                            service,
                            status.as_str(),
                            start_time
                        );
                        return response.json::<T>().await.map_err(|e| {
                            AppError::Internal(format!("Failed to deserialize response: {}", e))
                        });
                    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                        let retry_after = response
                            .headers()
                            .get("Retry-After")
                            .and_then(|h| h.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(self.config.retry_delay);
                        warn!("Rate limited, waiting {} seconds", retry_after);
                        sleep(Duration::from_secs(retry_after)).await;
                    } else {
                        let status = response.status();
                        let body = response.text().await.unwrap_or_default();
                        error!(
                            "HTTP request to URL {}/{} failed with status {}: {}",
                            host, service, status, body
                        );
                        call_external_api!(
                            method,
                            host.as_str(),
                            service,
                            status.as_str(),
                            start_time
                        );
                        return Err(AppError::Internal(format!(
                            "HTTP request failed: {} - {}",
                            status, body
                        )));
                    }
                }
                Err(e) => {
                    error!("Error fetching {}: {}", url_str, e);
                    if attempt < self.config.max_retries - 1 {
                        sleep(Duration::from_secs(
                            self.config.retry_delay * (attempt as u64 + 1),
                        ))
                        .await;
                    } else {
                        call_external_api!(method, host.as_str(), service, "500", start_time);
                        return Err(AppError::HttpRequest(e));
                    }
                }
            }
        }
        Err(AppError::Internal("All retry attempts failed".to_string()))
    }

    async fn fetch_patterns(&self, base_url: &str) -> AppResult<Vec<NandiPattern>> {
        let url = format!("{}/otp/routers/default/index/patterns", base_url);
        self.fetch_with_retry(&url, "fetch_patterns").await
    }

    async fn fetch_pattern_details(
        &self,
        base_url: &str,
        pattern_id: &str,
    ) -> AppResult<NandiPatternDetails> {
        let url = format!(
            "{}/otp/routers/default/index/patterns/{}",
            base_url, pattern_id
        );
        self.fetch_with_retry(&url, "fetch_pattern_details").await
    }

    async fn fetch_routes(&self, base_url: &str) -> AppResult<Vec<NandiRoutesRes>> {
        let url = format!("{}/otp/routers/default/index/routes", base_url);
        self.fetch_with_retry(&url, "fetch_routes").await
    }

    async fn fetch_stops(&self, base_url: &str) -> AppResult<Vec<GTFSStop>> {
        let url = format!("{}/otp/routers/default/index/stops", base_url);
        self.fetch_with_retry(&url, "fetch_stops").await
    }

    pub async fn is_ready(&self) -> bool {
        *self.is_ready.read().await
    }

    /// When the data snapshot was last replaced. Used by background tasks to
    /// detect a refresh and reload derived indexes.
    pub async fn last_updated_at(&self) -> DateTime<Utc> {
        *self.last_update.read().await
    }

    /// Whether the service is configured to serve from preprocessed data.
    pub fn use_preprocessed_data(&self) -> bool {
        self.config.use_preprocessed_data
    }

    /// Directory containing the preprocessed JSON files (and trip_stoptimes/ shards).
    pub fn preprocessed_data_dir(&self) -> String {
        self.config.preprocessed_data_dir.clone()
    }

    pub async fn get_route(&self, gtfs_id: &str, route_id: &str) -> AppResult<NandiRoutesRes> {
        let data = self.data.load_full();
        data.routes_by_gtfs
            .get(clean_identifier(gtfs_id).as_str())
            .and_then(|r| r.get(clean_identifier(route_id).as_str()))
            .cloned()
            .ok_or_else(|| AppError::NotFound("Route not found".to_string()))
    }

    /// The feed's routes, every active one: an inactive route is answered by
    /// [`Self::get_route`] and [`Self::get_routes_by_ids`] only.
    pub async fn get_routes(&self, gtfs_id: &str) -> AppResult<Vec<NandiRoutesRes>> {
        let data = self.data.load_full();
        data.routes_by_gtfs
            .get(clean_identifier(gtfs_id).as_str())
            .map(|r| r.values().filter(|r| r.is_active).cloned().collect())
            .ok_or_else(|| AppError::NotFound("GTFS ID not found".to_string()))
    }

    pub async fn get_routes_by_ids(
        &self,
        gtfs_id: &str,
        route_ids: Vec<String>,
    ) -> AppResult<Vec<NandiRoutesRes>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        let mut found_routes = Vec::new();

        if let Some(routes) = data.routes_by_gtfs.get(&gtfs_id) {
            for route_id in route_ids {
                let route_code = clean_identifier(&route_id);
                if let Some(route) = routes.get(&route_code) {
                    found_routes.push(route.clone());
                }
            }
        }

        Ok(found_routes)
    }

    pub async fn get_route_stop_mapping_by_route(
        &self,
        gtfs_id: &str,
        route_code: &str,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        self.get_route_stop_mapping_by_route_with_direction(gtfs_id, route_code, None)
            .await
    }

    pub async fn get_route_stop_mapping_by_route_with_direction(
        &self,
        gtfs_id: &str,
        route_code: &str,
        direction: Option<&str>,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        let route_code = clean_identifier(route_code);

        if let Some(route_data) = data.route_data_by_gtfs.get(&gtfs_id) {
            let indices = route_data.route_calls(&route_code);
            if !indices.is_empty() {
                let indices = &indices;
                let mut mappings = Vec::new();
                let mut found_direction_match = false;

                for &i in indices {
                    if let Some(mapping) = route_data.mappings.get(i) {
                        // If direction is specified, check if it matches
                        if let Some(direction_filter) = direction {
                            // Check if any platform in suburban stop info matches the direction
                            if let Some(suburban_stop_info) =
                                data.suburban_stop_info_by_gtfs.get(&gtfs_id)
                            {
                                if let Some(stop_info) = suburban_stop_info.get(&*mapping.stop_code)
                                {
                                    let has_matching_direction = stop_info
                                        .platforms
                                        .iter()
                                        .any(|platform| platform.direction == direction_filter);
                                    if has_matching_direction {
                                        mappings.push(mapping.clone());
                                        found_direction_match = true;
                                    }
                                }
                            }
                        } else {
                            // If no direction specified, include all mappings
                            mappings.push(mapping.clone());
                        }
                    }
                }

                // If direction was specified but no matches found, return all mappings with platform set to null
                if let Some(_direction_filter) = direction {
                    if !found_direction_match {
                        // Return all mappings for this route but with platform set to null
                        let mut all_mappings = Vec::new();
                        for &i in indices {
                            if let Some(mapping) = route_data.mappings.get(i) {
                                let mut modified_mapping = (**mapping).clone();
                                modified_mapping.platform = None;
                                all_mappings.push(Arc::new(modified_mapping));
                            }
                        }
                        return Ok(all_mappings);
                    }
                }

                if !mappings.is_empty() {
                    return Ok(mappings);
                }
            }
        }
        Err(AppError::NotFound("Route not found".to_string()))
    }

    pub async fn get_route_stop_mapping_by_stop(
        &self,
        gtfs_id: &str,
        stop_code: &str,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        self.get_route_stop_mapping_by_stop_with_direction(gtfs_id, stop_code, None)
            .await
    }

    pub async fn get_route_stop_mapping_by_stop_with_direction(
        &self,
        gtfs_id: &str,
        stop_code: &str,
        direction: Option<&str>,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        // A merged-away code answers as the stop that survived it.
        let stop_code = self.resolve_stop_code(&gtfs_id, stop_code);

        if let Some(route_data) = data.route_data_by_gtfs.get(&gtfs_id) {
            // A parent station fans out to its platforms; a platform resolves to
            // itself. Collect the union of their mapping indices so the rest of
            // the function is unchanged by which kind of code arrived.
            let mut codes = Self::resolve_stop_codes(&data, &gtfs_id, &stop_code);
            // A stop the stages left out - no route calls there any more -
            // answers with the stops its old routes call at instead.
            if let Some(with) = Self::replacement_in(&data, &gtfs_id, &stop_code) {
                self.log_replacement(&gtfs_id, &stop_code, with);
                codes = Self::replacement_source_codes(&data, &gtfs_id, with);
            }
            let indices: Vec<usize> = codes
                .iter()
                .flat_map(|c| route_data.stop_calls(c))
                .collect();
            if !indices.is_empty() {
                let indices = &indices;
                let mut mappings = Vec::new();
                let mut found_direction_match = false;

                for &i in indices {
                    if let Some(mapping) = route_data.mappings.get(i) {
                        // If direction is specified, check if it matches
                        if let Some(direction_filter) = direction {
                            // Check if any platform in suburban stop info matches the direction
                            if let Some(suburban_stop_info) =
                                data.suburban_stop_info_by_gtfs.get(&gtfs_id)
                            {
                                if let Some(stop_info) = suburban_stop_info.get(&*mapping.stop_code)
                                {
                                    let has_matching_direction = stop_info
                                        .platforms
                                        .iter()
                                        .any(|platform| platform.direction == direction_filter);
                                    if has_matching_direction {
                                        mappings.push(mapping.clone());
                                        found_direction_match = true;
                                    }
                                }
                            }
                        } else {
                            // If no direction specified, include all mappings
                            mappings.push(mapping.clone());
                        }
                    }
                }

                // If direction was specified but no matches found, return all mappings with platform set to null
                if let Some(_direction_filter) = direction {
                    if !found_direction_match {
                        // Return all mappings for this stop but with platform set to null
                        let mut all_mappings = Vec::new();
                        for &i in indices {
                            if let Some(mapping) = route_data.mappings.get(i) {
                                let mut modified_mapping = (**mapping).clone();
                                modified_mapping.platform = None;
                                all_mappings.push(Arc::new(modified_mapping));
                            }
                        }
                        return Ok(all_mappings);
                    }
                }

                if !mappings.is_empty() {
                    return Ok(mappings);
                }
            }
        }
        Err(AppError::NotFound("Stop not found".to_string()))
    }

    /// Routes passing through the queried stop's whole H3 cluster, deduped to one
    /// mapping per route.
    ///
    /// The stop is widened to its cluster siblings via `by_cluster_id` — the same
    /// widening the cluster endpoints use — so the two sides of a corridor, or a
    /// junction split across several stop_codes, answer as one place. Each sibling
    /// is resolved through the plain single-stop lookup, so the `direction` filter
    /// behaves exactly as it does without clustering.
    ///
    /// Dedup keeps one representative per route_code: the earliest `sequence_num`,
    /// i.e. where the route first serves the cluster (matching how
    /// `get_routes_between_stops` picks a representative), with stop_code breaking
    /// ties so the result is stable across rebuilds.
    ///
    /// A stop with no cluster_id, a cluster of one, or a feed with no stop data
    /// falls back to the plain lookup, so the result is never worse than an exact
    /// stop_code join.
    pub async fn get_route_stop_mapping_by_stop_across_cluster(
        &self,
        gtfs_id: &str,
        stop_code: &str,
        direction: Option<&str>,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        let gtfs_id = clean_identifier(gtfs_id);
        // A merged-away code answers as the stop that survived it, and it is
        // that stop's cluster the lookup widens to.
        let stop_code = self.resolve_stop_code(&gtfs_id, stop_code);

        let (cluster_id, siblings) = {
            let data = self.data.load_full();
            // A station widens from its platforms' clusters, not from its own -
            // it has none, so without this a station code would quietly fall
            // through to the exact-match lookup and answer without the cluster
            // dedup the caller asked for. Anything else resolves to itself and
            // takes the path it always did.
            let source_codes = self.expansion_source_codes(&data, &gtfs_id, &stop_code);
            data.stops_by_gtfs
                .get(&gtfs_id)
                .and_then(|stops_data| {
                    let mut cluster_ids: Vec<String> = Vec::new();
                    let mut siblings: Vec<String> = Vec::new();
                    for source_code in &source_codes {
                        let Some(cid) = stops_data
                            .stops
                            .get(source_code)
                            .and_then(|s| s.cluster_id.clone())
                        else {
                            continue;
                        };
                        let Some(cluster_siblings) = stops_data.by_cluster_id.get(&cid) else {
                            continue;
                        };
                        cluster_ids.push(cid);
                        siblings.extend(cluster_siblings.clone());
                    }
                    if siblings.is_empty() {
                        return None;
                    }
                    cluster_ids.sort();
                    cluster_ids.dedup();
                    siblings.sort();
                    siblings.dedup();
                    Some((cluster_ids.join(","), siblings))
                })
                .unzip()
        };

        let siblings = match siblings {
            Some(siblings) if siblings.len() > 1 => siblings,
            _ => {
                debug!(
                    gtfs_id = %gtfs_id,
                    stop_code = %stop_code,
                    "route-stop-mapping by cluster: no cluster siblings, falling back to single-stop lookup",
                );
                return self
                    .get_route_stop_mapping_by_stop_with_direction(&gtfs_id, &stop_code, direction)
                    .await;
            }
        };

        let mut best_by_route: HashMap<Arc<str>, Arc<RouteStopMapping>> = HashMap::new();
        for sibling in &siblings {
            let mappings = match self
                .get_route_stop_mapping_by_stop_with_direction(&gtfs_id, sibling, direction)
                .await
            {
                Ok(mappings) => mappings,
                // A sibling serving no route is not an error for the cluster.
                Err(AppError::NotFound(_)) => continue,
                Err(err) => return Err(err),
            };

            for mapping in mappings {
                let is_better = match best_by_route.get(&mapping.route_code) {
                    Some(current) => {
                        (mapping.sequence_num, mapping.stop_code.as_ref())
                            < (current.sequence_num, current.stop_code.as_ref())
                    }
                    None => true,
                };
                if is_better {
                    best_by_route.insert(mapping.route_code.clone(), mapping);
                }
            }
        }

        if best_by_route.is_empty() {
            return Err(AppError::NotFound("Stop not found".to_string()));
        }

        let mut mappings: Vec<Arc<RouteStopMapping>> = best_by_route.into_values().collect();
        mappings.sort_by(|a, b| {
            a.route_code
                .cmp(&b.route_code)
                .then(a.sequence_num.cmp(&b.sequence_num))
        });

        info!(
            gtfs_id = %gtfs_id,
            stop_code = %stop_code,
            cluster_id = ?cluster_id,
            siblings = siblings.len(),
            routes = mappings.len(),
            "route-stop-mapping by cluster: result",
        );
        Ok(mappings)
    }

    pub async fn get_stops(&self, gtfs_id: &str) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);

        data.pre_computed_stops_by_gtfs
            .get(&gtfs_id)
            .cloned()
            .ok_or_else(|| AppError::NotFound("GTFS ID not found".to_string()))
    }

    pub async fn get_alternate_stops(
        &self,
        gtfs_id: &str,
        stop_id: &str,
    ) -> AppResult<Vec<Arc<GTFSStop>>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        // A merged-away code answers with the survivor's alternates.
        let stop_id = self.resolve_stop_code(&gtfs_id, stop_id);

        let stop_ids = data
            .alternate_stop_by_gtfs
            .get(&gtfs_id)
            .ok_or_else(|| AppError::NotFound("GTFS ID not found".to_string()))?
            .alternate_stops
            .get(&stop_id)
            .cloned()
            .unwrap_or_default();
        let stops_by_gtfs = data
            .stops_by_gtfs
            .get(&gtfs_id)
            .ok_or_else(|| AppError::NotFound("GTFS ID not found".to_string()))?;
        let stops: Vec<Arc<GTFSStop>> = stop_ids
            .into_iter()
            .filter_map(|id| {
                stops_by_gtfs
                    .stops
                    .get(&id)
                    .map(|stop| Arc::new(stop.clone()))
            })
            .collect();
        Ok(stops)
    }

    pub fn get_cluster_destinations_for_stop(
        &self,
        gtfs_id: &str,
        stop_code: &str,
    ) -> AppResult<Vec<String>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        // A merged-away code walks from the stop that survived it.
        let stop_code = self.resolve_stop_code(&gtfs_id, stop_code);

        // Unknown gtfs_id is a configuration error → 404. Unknown stop_code
        // inside a known feed is semantically "no destinations" → 200 [].
        let stops_data = data.stops_by_gtfs.get(&gtfs_id).ok_or_else(|| {
            AppError::NotFound(format!("Stops data not found for gtfs_id: {}", gtfs_id))
        })?;

        // A station is not a place a bus calls at, so the walk starts from its
        // platforms; anything else starts from itself. One code in, one code
        // out, so a platform or a plain stop takes exactly the path it did.
        let source_codes = self.expansion_source_codes(&data, &gtfs_id, &stop_code);

        let mut sibling_codes: Vec<String> = Vec::new();
        let mut src_clusters: HashSet<String> = HashSet::new();
        let mut any_source_found = false;
        for source_code in &source_codes {
            let src_stop = match stops_data.stops.get(source_code) {
                Some(s) => s,
                None => continue,
            };
            any_source_found = true;
            match src_stop.cluster_id.as_ref() {
                Some(cid) => {
                    let siblings = stops_data
                        .by_cluster_id
                        .get(cid)
                        .cloned()
                        .unwrap_or_default();
                    info!(
                        gtfs_id = %gtfs_id,
                        stop_code = %source_code,
                        cluster_id = %cid,
                        siblings = siblings.len(),
                        "destinations: cluster walk",
                    );
                    src_clusters.insert(cid.clone());
                    sibling_codes.extend(siblings);
                }
                None => {
                    debug!(
                        gtfs_id = %gtfs_id,
                        stop_code = %source_code,
                        "destinations: no cluster_id, falling back to single-stop walk",
                    );
                    sibling_codes.push(source_code.clone());
                }
            }
        }
        if !any_source_found {
            info!(
                gtfs_id = %gtfs_id,
                stop_code = %stop_code,
                "destinations: stop not found in feed, returning empty list",
            );
            return Ok(Vec::new());
        }
        sibling_codes.sort();
        sibling_codes.dedup();

        let route_data = match data.route_data_by_gtfs.get(&gtfs_id) {
            Some(r) => r,
            None => return Ok(Vec::new()),
        };

        // For each sibling source stop, collect (route_code, src_seq) pairs.
        // Multiple siblings may serve the same route — keep the min src_seq so
        // we look as far downstream as possible on that route.
        let mut src_seq_by_route: HashMap<Arc<str>, i32> = HashMap::new();
        for sib in &sibling_codes {
            for i in route_data.stop_calls(sib) {
                if let Some(m) = route_data.mappings.get(i) {
                    src_seq_by_route
                        .entry(m.route_code.clone())
                        .and_modify(|existing| {
                            if m.sequence_num < *existing {
                                *existing = m.sequence_num;
                            }
                        })
                        .or_insert(m.sequence_num);
                }
            }
        }

        let mut rep_by_key: HashMap<String, String> = HashMap::new();
        for (route_code, src_seq) in &src_seq_by_route {
            for i in route_data.route_calls(route_code) {
                let m = match route_data.mappings.get(i) {
                    Some(m) => m,
                    None => continue,
                };
                if m.sequence_num <= *src_seq {
                    continue;
                }
                let dst_code = m.stop_code.as_ref();
                let dst_stop = match stops_data.stops.get(dst_code) {
                    Some(s) => s,
                    None => continue,
                };
                // Where the walk started is not a destination. Compared on
                // cluster identity, and on the source codes themselves when the
                // source carries no cluster at all - the same two tests as
                // before, over a set of sources instead of one, which is the
                // same thing for the one-source case.
                let from_source_cluster = dst_stop
                    .cluster_id
                    .as_deref()
                    .is_some_and(|d| src_clusters.contains(d));
                if from_source_cluster || source_codes.iter().any(|c| c == dst_code) {
                    continue;
                }
                let dedup_key = dst_stop
                    .cluster_id
                    .clone()
                    .unwrap_or_else(|| dst_code.to_string());
                rep_by_key
                    .entry(dedup_key)
                    .and_modify(|existing| {
                        if dst_code < existing.as_str() {
                            *existing = dst_code.to_string();
                        }
                    })
                    .or_insert_with(|| dst_code.to_string());
            }
        }

        let mut out: Vec<String> = rep_by_key.into_values().collect();
        out.sort();
        info!(
            gtfs_id = %gtfs_id,
            stop_code = %stop_code,
            destinations = out.len(),
            "destinations: result",
        );
        Ok(out)
    }

    /// Direct routes from one stop to another, matched at cluster granularity.
    ///
    /// Takes stop_codes rather than cluster ids: callers hold stop codes (see the
    /// rider-app's fetchPossibleRoutes), so resolving the cluster here saves them a
    /// lookup per request and keeps their cache keys on stop codes.
    ///
    /// Each stop is widened to its cluster siblings via `by_cluster_id`, then each
    /// sibling is resolved to `(route_code, sequence_num)` pairs through `by_stop`.
    /// A route qualifies when it serves both ends and the destination sits
    /// downstream of the source. No `by_route` scan is needed — `by_stop` already
    /// carries the sequence numbers.
    ///
    /// A stop with no cluster_id (unclustered, or at the sentinel coord) falls back
    /// to a single-stop match on its own code, so the result is never worse than an
    /// exact stop_code join.
    ///
    /// Direct routes only; transfers are not considered. Like the destinations
    /// endpoint, this walks the representative (longest) pattern per route built at
    /// startup, so shorter patterns on the same route are not enumerated.
    pub fn get_routes_between_stops(
        &self,
        gtfs_id: &str,
        from_stop_code: &str,
        to_stop_code: &str,
    ) -> AppResult<Vec<ClusterRouteConnection>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        // Either end may be a merged-away code; each answers as its survivor,
        // so an old pair still describes the journey between the two places.
        let from_stop_code = self.resolve_stop_code(&gtfs_id, from_stop_code);
        let to_stop_code = self.resolve_stop_code(&gtfs_id, to_stop_code);

        // Unknown gtfs_id is a configuration error → 404. Unknown stop_codes
        // inside a known feed are semantically "no connecting routes" → 200 [].
        let stops_data = data.stops_by_gtfs.get(&gtfs_id).ok_or_else(|| {
            AppError::NotFound(format!("Stops data not found for gtfs_id: {}", gtfs_id))
        })?;

        // Widen a stop to its cluster siblings, or to just itself when it carries
        // no cluster_id. A station widens from each of its platforms instead of
        // from itself - nothing calls at a station - so an end held as a station
        // code names the same journey as an end held as one of its platforms. An
        // unknown stop_code yields nothing to match on.
        let widen = |stop_code: &str, side: &str| -> Option<(Vec<String>, HashSet<String>)> {
            let source_codes = self.expansion_source_codes(&data, &gtfs_id, stop_code);
            let mut siblings: Vec<String> = Vec::new();
            let mut clusters: HashSet<String> = HashSet::new();
            let mut found = false;
            for source_code in &source_codes {
                let stop = match stops_data.stops.get(source_code) {
                    Some(s) => s,
                    None => continue,
                };
                found = true;
                match stop.cluster_id.as_ref() {
                    Some(cid) => {
                        clusters.insert(cid.clone());
                        match stops_data.by_cluster_id.get(cid) {
                            Some(cluster_siblings) => siblings.extend(cluster_siblings.clone()),
                            None => siblings.push(source_code.clone()),
                        }
                    }
                    None => {
                        debug!(
                            gtfs_id = %gtfs_id,
                            stop_code = %source_code,
                            side = %side,
                            "routes between stops: no cluster_id, falling back to single-stop match",
                        );
                        siblings.push(source_code.clone());
                    }
                }
            }
            if !found {
                info!(
                    gtfs_id = %gtfs_id,
                    stop_code = %stop_code,
                    side = %side,
                    "routes between stops: stop not found in feed",
                );
                return None;
            }
            siblings.sort();
            siblings.dedup();
            Some((siblings, clusters))
        };

        let (src_siblings, src_cluster) = match widen(&from_stop_code, "source") {
            Some(v) => v,
            None => return Ok(Vec::new()),
        };
        let (dst_siblings, dst_cluster) = match widen(&to_stop_code, "destination") {
            Some(v) => v,
            None => return Ok(Vec::new()),
        };

        // Same cluster (or literally the same stop) is not a journey. Compared on
        // cluster identity so the two sides of one junction don't count either.
        // Two stations that share a cluster, or a station and a platform of it,
        // are the same place for exactly the same reason.
        let same_place = if !src_cluster.is_empty() && !dst_cluster.is_empty() {
            src_cluster.intersection(&dst_cluster).next().is_some()
        } else {
            from_stop_code == to_stop_code
        };
        if same_place {
            info!(
                gtfs_id = %gtfs_id,
                from_stop_code = %from_stop_code,
                to_stop_code = %to_stop_code,
                "routes between stops: source and destination are the same place, returning empty list",
            );
            return Ok(Vec::new());
        }

        let src_siblings = &src_siblings;
        let dst_siblings = &dst_siblings;

        let route_data = match data.route_data_by_gtfs.get(&gtfs_id) {
            Some(r) => r,
            None => return Ok(Vec::new()),
        };

        // Earliest stop of the source cluster on each route — boarding as early as
        // possible maximises what is reachable downstream.
        let mut src_by_route: HashMap<Arc<str>, (Arc<str>, i32)> = HashMap::new();
        for sib in src_siblings {
            for i in route_data.stop_calls(sib) {
                if let Some(m) = route_data.mappings.get(i) {
                    src_by_route
                        .entry(m.route_code.clone())
                        .and_modify(|existing| {
                            if m.sequence_num < existing.1 {
                                *existing = (m.stop_code.clone(), m.sequence_num);
                            }
                        })
                        .or_insert((m.stop_code.clone(), m.sequence_num));
                }
            }
        }

        if src_by_route.is_empty() {
            return Ok(Vec::new());
        }

        // Probe the source index with the destination cluster's stops, keeping the
        // earliest qualifying alighting point downstream of boarding.
        let mut best_by_route: HashMap<Arc<str>, ClusterRouteConnection> = HashMap::new();
        for sib in dst_siblings {
            for i in route_data.stop_calls(sib) {
                let m = match route_data.mappings.get(i) {
                    Some(m) => m,
                    None => continue,
                };
                let (src_code, src_seq) = match src_by_route.get(&m.route_code) {
                    Some(v) => v,
                    None => continue,
                };
                if m.sequence_num <= *src_seq {
                    continue;
                }
                let candidate = ClusterRouteConnection {
                    route_code: m.route_code.to_string(),
                    source_stop_code: src_code.to_string(),
                    source_sequence_num: *src_seq,
                    destination_stop_code: m.stop_code.to_string(),
                    destination_sequence_num: m.sequence_num,
                };
                best_by_route
                    .entry(m.route_code.clone())
                    .and_modify(|existing| {
                        if candidate.destination_sequence_num < existing.destination_sequence_num {
                            *existing = candidate.clone();
                        }
                    })
                    .or_insert(candidate);
            }
        }

        let mut out: Vec<ClusterRouteConnection> = best_by_route.into_values().collect();
        out.sort_by(|a, b| a.route_code.cmp(&b.route_code));
        info!(
            gtfs_id = %gtfs_id,
            from_stop_code = %from_stop_code,
            to_stop_code = %to_stop_code,
            source_cluster_id = ?src_cluster,
            destination_cluster_id = ?dst_cluster,
            src_siblings = src_siblings.len(),
            dst_siblings = dst_siblings.len(),
            routes = out.len(),
            "routes between stops: result",
        );
        Ok(out)
    }

    pub async fn get_stop(
        &self,
        gtfs_id: &str,
        stop_code: &str,
    ) -> AppResult<(GTFSStop, Option<Arc<RouteStopMapping>>)> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        // A merged-away code answers as the stop that survived it, so the
        // response carries the survivor's stopCode - which is how a caller
        // holding the old id learns the new one.
        let stop_code = self.resolve_stop_code(&gtfs_id, stop_code);

        if !data.stops_by_gtfs.contains_key(&gtfs_id) {
            return Err(AppError::NotFound(format!(
                "Stops data not found for gtfs_id: {}",
                gtfs_id
            )));
        }

        let mut stop = Self::stop_by_code_in(&data, &gtfs_id, &stop_code).ok_or_else(|| {
            AppError::NotFound(format!(
                "Stop not found for stop_code: {} under gtfs_id: {}",
                stop_code, gtfs_id
            ))
        })?;

        if let Some(regional_record) = data
            .stop_regional_names_by_gtfs
            .get(&gtfs_id)
            .and_then(|names| names.get(&stop_code))
        {
            stop.hindi_name = Some(regional_record.hindi_name.clone());
            stop.regional_name = Some(regional_record.regional_name.clone());
        }
        let first_mapping = data
            .route_data_by_gtfs
            .get(&gtfs_id)
            .and_then(|route_data| {
                route_data
                    .by_stop
                    .get(&stop_code)
                    .and_then(|idx| idx.first())
                    .and_then(|&i| route_data.mappings.get(i).cloned())
                    // a stop only inactive routes serve is in no stop's list,
                    // but a lookup of it still reads its mapping on them
                    .or_else(|| {
                        data.routes_by_gtfs
                            .get(&gtfs_id)?
                            .iter()
                            .filter(|(_, r)| !r.is_active)
                            .filter_map(|(code, _)| {
                                route_data
                                    .by_route
                                    .get(code)?
                                    .iter()
                                    .filter_map(|&i| route_data.mappings.get(i))
                                    .find(|m| *m.stop_code == *stop_code)
                            })
                            .min_by(|a, b| a.route_code.cmp(&b.route_code))
                            .cloned()
                    })
            });

        Ok((stop, first_mapping))
    }

    pub async fn get_stops_by_ids(
        &self,
        gtfs_id: &str,
        stop_codes: Vec<String>,
    ) -> AppResult<Vec<GTFSStop>> {
        let data = self.data.load_full();
        let mut found_stops = Vec::new();

        let clean_gtfs_id = clean_identifier(gtfs_id);
        if data.stops_by_gtfs.contains_key(clean_gtfs_id.as_str()) {
            for stop_code in stop_codes {
                // Same redirect and the same unlisted stops as the singular
                // endpoint, per code.
                let clean_stop_code = self.resolve_stop_code(&clean_gtfs_id, &stop_code);
                if let Some(stop) = Self::stop_by_code_in(&data, &clean_gtfs_id, &clean_stop_code) {
                    found_stops.push(stop);
                }
            }
        }

        Ok(found_stops)
    }

    /// The stop a lookup by code answers with: one of the feed's listed stops,
    /// else - for a DB feed - a live stop no served row references (docs/
    /// gtfs-editor.md section 1, "A live stop answers its code"). `gtfs_id` is
    /// cleaned and `stop_code` already resolved through the alias map. Only a
    /// read of the stop itself falls back: every list, search and route mapping
    /// reads the listed stops alone, so an unlisted stop is offered nowhere.
    fn stop_by_code_in(data: &GTFSData, gtfs_id: &str, stop_code: &str) -> Option<GTFSStop> {
        data.stops_by_gtfs
            .get(gtfs_id)
            .and_then(|stops| stops.stops.get(stop_code))
            .or_else(|| data.unlisted_stops_by_gtfs.get(gtfs_id)?.get(stop_code))
            .cloned()
    }

    pub async fn get_route_stop_mappings_by_route_codes(
        &self,
        gtfs_id: &str,
        route_codes: Vec<String>,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        let data = self.data.load_full();
        let mut found_mappings = Vec::new();

        if let Some(route_data) = data
            .route_data_by_gtfs
            .get(clean_identifier(gtfs_id).as_str())
        {
            for route_code in route_codes {
                let clean_route_code = clean_identifier(&route_code);
                for i in route_data.route_calls(&clean_route_code) {
                    if let Some(mapping) = route_data.mappings.get(i) {
                        found_mappings.push(mapping.clone());
                    }
                }
            }
        }

        Ok(found_mappings)
    }

    pub async fn get_route_stop_mappings_by_stop_codes(
        &self,
        gtfs_id: &str,
        stop_codes: Vec<String>,
    ) -> AppResult<Vec<Arc<RouteStopMapping>>> {
        let data = self.data.load_full();
        let mut found_mappings = Vec::new();

        if let Some(route_data) = data
            .route_data_by_gtfs
            .get(clean_identifier(gtfs_id).as_str())
        {
            let clean_gtfs_id = clean_identifier(gtfs_id);
            let mut seen: HashSet<usize> = HashSet::new();
            for stop_code in stop_codes {
                // Same redirect as the singular endpoint, per code. Two codes
                // that merged into one stop therefore de-duplicate to that
                // stop's mappings, like asking for it twice.
                let clean_stop_code = self.resolve_stop_code(&clean_gtfs_id, &stop_code);
                // Same fan-out as the singular endpoint, and the same stand-ins
                // for a stop the stages left out. De-duplicate by index:
                // asking for a station and one of its platforms in the same
                // request must not return that platform's mappings twice.
                let codes = match Self::replacement_in(&data, &clean_gtfs_id, &clean_stop_code) {
                    Some(with) => {
                        self.log_replacement(&clean_gtfs_id, &clean_stop_code, with);
                        Self::replacement_source_codes(&data, &clean_gtfs_id, with)
                    }
                    None => Self::resolve_stop_codes(&data, &clean_gtfs_id, &clean_stop_code),
                };
                for code in codes {
                    for i in route_data.stop_calls(&code) {
                        if seen.insert(i) {
                            if let Some(mapping) = route_data.mappings.get(i) {
                                found_mappings.push(mapping.clone());
                            }
                        }
                    }
                }
            }
        }

        Ok(found_mappings)
    }

    /// `(old, new)` when `stop_code` names a stop the editor merged away, else
    /// `None`. `old` is the cleaned code as the lookups see it, so a caller can
    /// report the redirect verbatim (`X-Stop-Alias: old=new`).
    ///
    /// The alias map only ever names live stops (see `resolve_merge_chains`), so
    /// the answer is a code that exists; and a live stop is never a key, so this
    /// is `None` for every code that was not merged away - including an unknown
    /// one, which then 404s exactly as it did before aliases existed.
    pub fn stop_alias(&self, gtfs_id: &str, stop_code: &str) -> Option<(String, String)> {
        let data = self.data.load();
        let gtfs_id = clean_identifier(gtfs_id);
        let stop_code = clean_identifier(stop_code);
        let survivor = data
            .stop_aliases_by_gtfs
            .get(&gtfs_id)?
            .get(&stop_code)?
            .clone();
        self.log_alias(&gtfs_id, &stop_code, &survivor);
        Some((stop_code, survivor))
    }

    /// The code every stop-keyed read should look up for `stop_code`: the
    /// survivor of its merge chain when it was merged away, and the code itself
    /// (cleaned) otherwise.
    ///
    /// This is the one place a retired id becomes a live one. Every public read
    /// that turns a stop code into a stop calls it at its entry, so an OTP leg,
    /// a saved stop, a deep link or a GTFS-RT join made before a merge keeps
    /// answering afterwards, and answers about the stop that survived.
    ///
    /// It loads the live data itself rather than taking a caller's copy, so a
    /// reload landing between the two reads can resolve against the newer alias
    /// map and look up in the slightly older feed. Both maps only ever name
    /// stops that were live when they were built, so the worst case is one
    /// request answering as it would have a moment earlier - and keeping this in
    /// one place is worth more than closing a window a few microseconds wide.
    pub fn resolve_stop_code(&self, gtfs_id: &str, stop_code: &str) -> String {
        match self.stop_alias(gtfs_id, stop_code) {
            Some((_, survivor)) => survivor,
            None => clean_identifier(stop_code),
        }
    }

    /// `resolve_stop_code` against a snapshot the caller already holds, and
    /// without the log line. `gtfs_id` is already cleaned.
    fn resolve_stop_code_in(data: &GTFSData, gtfs_id: &str, stop_code: &str) -> String {
        let stop_code = clean_identifier(stop_code);
        data.stop_aliases_by_gtfs
            .get(gtfs_id)
            .and_then(|aliases| aliases.get(&stop_code))
            .cloned()
            .unwrap_or(stop_code)
    }

    /// The platforms beneath `stop_code` when it names a **station**, else
    /// `None` (docs/gtfs-editor.md section 1, "A station code answers everywhere
    /// a stop code does"). The first element of the pair is the station code the
    /// lookups see, so a caller can report the expansion verbatim
    /// (`X-Stop-Expanded: station=n`).
    ///
    /// The code is put through `resolve_stop_code` first, so a station code
    /// retired in favour of another expands to the **survivor's** platforms -
    /// the two maps compose in that order, and only that order makes sense: an
    /// alias names a live stop, and only a live stop can be a station.
    ///
    /// `None` for a platform, for a plain stop, for an unknown code, for a
    /// station whose platforms are all gone, and for every code in a feed with
    /// no station rows - so every one of those reads is untouched.
    pub fn station_platforms(
        &self,
        gtfs_id: &str,
        stop_code: &str,
    ) -> Option<(String, Vec<String>)> {
        let data = self.data.load();
        let gtfs_id = clean_identifier(gtfs_id);
        let (station, platforms) = Self::station_expansion_in(&data, &gtfs_id, stop_code)?;
        self.log_station_expansion(&gtfs_id, &station, platforms.len());
        Some((station, platforms))
    }

    /// `station_platforms` against a snapshot the caller already holds, and the
    /// one place the two maps are composed: the alias map first (a retired code
    /// becomes the live one), the station map second (a live code that is a
    /// station becomes its platforms). Only that order can work - an alias
    /// always names a live stop, and only a live stop is ever a station.
    fn station_expansion_in(
        data: &GTFSData,
        gtfs_id: &str,
        stop_code: &str,
    ) -> Option<(String, Vec<String>)> {
        let station = Self::resolve_stop_code_in(data, gtfs_id, stop_code);
        let platforms = Self::station_platforms_in(data, gtfs_id, &station)?.clone();
        Some((station, platforms))
    }

    /// The platforms listed under `stop_code`, without the alias step - for the
    /// callers that resolved the code once, at their entry.
    fn station_platforms_in<'a>(
        data: &'a GTFSData,
        gtfs_id: &str,
        stop_code: &str,
    ) -> Option<&'a Vec<String>> {
        data.station_platforms_by_gtfs
            .get(gtfs_id)
            .and_then(|stations| stations.get(stop_code))
            .filter(|platforms| !platforms.is_empty())
    }

    /// `(code, stand-ins)` when a stop's route-stop mappings for `stop_code`
    /// answer with the stops that stand in for it (docs/gtfs-editor.md section
    /// 1, "An unlisted stop answers a route lookup with its replacement"), else
    /// `None`. `code` is the cleaned code after the alias step, so a caller can
    /// report the redirect verbatim (`X-Stop-Replaced: code=a;b`).
    pub fn stop_replacement(
        &self,
        gtfs_id: &str,
        stop_code: &str,
    ) -> Option<(String, Vec<String>)> {
        let data = self.data.load();
        let gtfs_id = clean_identifier(gtfs_id);
        let stop_code = Self::resolve_stop_code_in(&data, &gtfs_id, stop_code);
        let with = Self::replacement_in(&data, &gtfs_id, &stop_code)?.clone();
        Some((stop_code, with))
    }

    /// The listed stops that stand in for `stop_code` in its route-stop
    /// mappings: only for a code with **no** mapping of its own - a stop no
    /// served row references, or a station none of whose platforms is listed -
    /// and only in a DB feed served from its stages. A stop any route calls at
    /// always answers for itself. `gtfs_id` is cleaned and `stop_code` already
    /// resolved through the alias map: a stop merged into one the stages left
    /// out lands on its stand-ins too.
    fn replacement_in<'a>(
        data: &'a GTFSData,
        gtfs_id: &str,
        stop_code: &str,
    ) -> Option<&'a Vec<String>> {
        let with = data
            .stop_replacements_by_gtfs
            .get(gtfs_id)?
            .get(stop_code)
            .filter(|with| !with.is_empty())?;
        let route_data = data.route_data_by_gtfs.get(gtfs_id);
        let has_own = Self::resolve_stop_codes(data, gtfs_id, stop_code)
            .iter()
            .any(|code| {
                route_data
                    .and_then(|rd| rd.by_stop.get(code.as_str()))
                    .is_some_and(|indices| !indices.is_empty())
            });
        (!has_own).then_some(with)
    }

    /// The codes to read mappings for in place of a replaced stop: each
    /// stand-in, best first, through the same station fan-out as any code, and
    /// each code once.
    fn replacement_source_codes(data: &GTFSData, gtfs_id: &str, with: &[String]) -> Vec<String> {
        let mut codes: Vec<String> = Vec::new();
        for stand_in in with {
            for code in Self::resolve_stop_codes(data, gtfs_id, stand_in) {
                if !codes.contains(&code) {
                    codes.push(code);
                }
            }
        }
        codes
    }

    /// Log a replacement at info, at most once an hour per stop, on the same
    /// terms as `log_alias`: enough to see which left-out stops callers still
    /// hold, not enough to matter on a hot path.
    fn log_replacement(&self, gtfs_id: &str, stop_code: &str, with: &[String]) {
        let Ok(mut seen) = self.replacement_log_seen.lock() else {
            return;
        };
        let now = std::time::Instant::now();
        let key = (gtfs_id.to_string(), stop_code.to_string());
        let due = match seen.get(&key) {
            Some(last) => now.duration_since(*last) >= ALIAS_LOG_EVERY,
            None => true,
        };
        if !due {
            return;
        }
        seen.insert(key, now);
        // Bounded by the number of left-out stops actually asked for.
        info!(
            gtfs_id = %gtfs_id,
            stop_code = %stop_code,
            replaced_by = %with.join(";"),
            "stop code is on no route; answering with the stops that stand in for it",
        );
    }

    /// The codes a read keyed on "the stop a bus calls at" should start from:
    /// a station's platforms, or the code itself for anything else.
    ///
    /// Nothing calls at a station - `stop_times` only ever names platforms - so
    /// a cluster walk, a destination walk or a routes-between match started at a
    /// station code matches nothing at all unless it is widened here first.
    fn expansion_source_codes(
        &self,
        data: &GTFSData,
        gtfs_id: &str,
        stop_code: &str,
    ) -> Vec<String> {
        match Self::station_platforms_in(data, gtfs_id, stop_code) {
            Some(platforms) => {
                self.log_station_expansion(gtfs_id, stop_code, platforms.len());
                platforms.clone()
            }
            None => vec![stop_code.to_string()],
        }
    }

    /// Log a station expansion at info, at most once an hour per station, on the
    /// same terms as `log_alias`: enough to see which stations callers are
    /// actually asking for, not enough to matter on a hot path.
    fn log_station_expansion(&self, gtfs_id: &str, station_code: &str, platforms: usize) {
        let Ok(mut seen) = self.station_log_seen.lock() else {
            return;
        };
        let now = std::time::Instant::now();
        let key = (gtfs_id.to_string(), station_code.to_string());
        let due = match seen.get(&key) {
            Some(last) => now.duration_since(*last) >= ALIAS_LOG_EVERY,
            None => true,
        };
        if !due {
            return;
        }
        seen.insert(key, now);
        // Bounded by the number of stations actually asked for.
        info!(
            gtfs_id = %gtfs_id,
            stop_code = %station_code,
            platforms,
            "stop code is a station; answering for its platforms",
        );
    }

    /// Log a redirect at info, at most once an hour per `(old, new)`: enough to
    /// see which retired ids are still in callers' hands, not enough to matter
    /// on a hot path. A poisoned lock is ignored - logging must never fail a
    /// read.
    fn log_alias(&self, gtfs_id: &str, old: &str, new: &str) {
        let Ok(mut seen) = self.alias_log_seen.lock() else {
            return;
        };
        let now = std::time::Instant::now();
        let key = (old.to_string(), new.to_string());
        let due = match seen.get(&key) {
            Some(last) => now.duration_since(*last) >= ALIAS_LOG_EVERY,
            None => true,
        };
        if !due {
            return;
        }
        seen.insert(key, now);
        // Bounded by the number of aliases actually asked for; a feed's whole
        // alias map is small (chennai_bus: see docs/gtfs-editor.md section 1).
        info!(
            gtfs_id = %gtfs_id,
            stop_code = %old,
            resolved_stop_code = %new,
            "stop code was merged away; answering with the surviving stop",
        );
    }

    /// Resolve a stop code to the codes that trips actually call at.
    ///
    /// Callers send whatever the rider picked. When that is a parent station
    /// (one place — e.g. all 17 kerbs of Parry's Corner) no trip references it
    /// directly, because stop_times only ever names platforms. So a station has
    /// to fan out to its children before any `by_stop` lookup, or it matches
    /// nothing at all.
    ///
    /// A platform has no children and resolves to itself, so callers never need
    /// to know which kind of code they are holding.
    fn resolve_stop_codes(data: &GTFSData, gtfs_id: &str, stop_code: &str) -> Vec<String> {
        // A station row answers from the sorted station map, so the union it
        // produces is in the same order on every pod and after every reload.
        // Only a feed that has station rows has an entry here, so a
        // preprocessed feed always falls through to `children_by_parent` and
        // its answer is exactly what it was.
        if let Some(platforms) = Self::station_platforms_in(data, gtfs_id, stop_code) {
            let mut codes = Vec::with_capacity(platforms.len() + 1);
            codes.push(stop_code.to_string());
            codes.extend(platforms.iter().cloned());
            return codes;
        }
        let children = data
            .children_by_parent
            .get(gtfs_id)
            .and_then(|p| p.get(stop_code));
        match children {
            Some(kids) if !kids.is_empty() => {
                // Keep the parent in the list: a feed may legitimately carry
                // mappings against it, and including it costs one missed lookup.
                let mut codes = Vec::with_capacity(kids.len() + 1);
                codes.push(stop_code.to_string());
                codes.extend(kids.iter().cloned());
                codes
            }
            _ => vec![stop_code.to_string()],
        }
    }

    pub async fn get_station_children(
        &self,
        gtfs_id: &str,
        stop_code: &str,
    ) -> AppResult<Vec<String>> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        // A station merged into another station lists the survivor's platforms.
        let stop_code = self.resolve_stop_code(&gtfs_id, stop_code);
        let mut children: Vec<String> = data
            .children_by_parent
            .get(gtfs_id.as_str())
            .and_then(|p| p.get(stop_code.as_str()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        // Sorted, because the set behind this is a `HashSet` and Rust seeds its
        // hasher per process: until now two pods - or the same pod after a
        // restart - answered this endpoint with the same codes in a different
        // order, which no caller can rely on and which makes any diff of two
        // GIMS builds unreadable. The membership is unchanged.
        children.sort();
        Ok(children)
    }

    pub async fn get_version(&self, gtfs_id: &str) -> AppResult<String> {
        let data = self.data.load_full();
        data.data_hash
            .get(clean_identifier(gtfs_id).as_str())
            .cloned()
            .ok_or_else(|| AppError::NotFound("GTFS ID not found".to_string()))
    }

    pub async fn get_provider_stop_code(
        &self,
        gtfs_id: &str,
        provider_stop_code: &str,
    ) -> AppResult<String> {
        let data = self.data.load_full();
        let gtfs_id = clean_identifier(gtfs_id);
        let provider_stop_code = clean_identifier(provider_stop_code);

        // The mapping is a static CSV, so it can still name a stop the editor
        // has merged away since; the answer is resolved so the caller is handed
        // a code that is live, not one that will 404 on the next call.
        data.provider_stop_code_mapping
            .get(&gtfs_id)
            .and_then(|mapping| mapping.get(&provider_stop_code))
            .map(|code| self.resolve_stop_code(&gtfs_id, code))
            .ok_or_else(|| AppError::NotFound("Provider stop code not found".to_string()))
    }

    // Memory monitoring utility
    pub async fn get_memory_stats(&self) -> serde_json::Value {
        let data = self.data.load_full();

        let total_routes: usize = data.routes_by_gtfs.values().map(|r| r.len()).sum();
        let (total_mappings, total_by_route, total_by_stop) =
            data.route_data_by_gtfs.values().fold((0, 0, 0), |acc, d| {
                (
                    acc.0 + d.mappings.len(),
                    acc.1 + d.by_route.len(),
                    acc.2 + d.by_stop.len(),
                )
            });
        let total_stops: usize = data.stops_by_gtfs.values().map(|s| s.stops.len()).sum();
        let total_pre_computed_stops: usize = data
            .pre_computed_stops_by_gtfs
            .values()
            .map(|s| s.len())
            .sum();

        let mem = data.memory_usage_bytes();

        serde_json::json!({
            "counts": {
                "gtfs_feeds": data.routes_by_gtfs.len(),
                "total_routes": total_routes,
                "total_mappings": total_mappings,
                "total_by_route_keys": total_by_route,
                "total_by_stop_keys": total_by_stop,
                "total_stops": total_stops,
                "total_pre_computed_stops": total_pre_computed_stops,
                "children_groups": data.children_by_parent.len(),
            },
            "memory_bytes": mem,
            "memory_mb": {
                "total": format!("{:.2}", mem.total_bytes as f64 / 1_048_576.0),
                "routes": format!("{:.2}", mem.routes_bytes as f64 / 1_048_576.0),
                "route_data": format!("{:.2}", mem.route_data_bytes as f64 / 1_048_576.0),
                "stops": format!("{:.2}", mem.stops_bytes as f64 / 1_048_576.0),
                "pre_computed_stops": format!("{:.2}", mem.pre_computed_stops_bytes as f64 / 1_048_576.0),
                "geojson": format!("{:.2}", mem.geojson_bytes as f64 / 1_048_576.0),
            }
        })
    }

    pub async fn get_fleet_service_type(&self, gtfs_id: &str, vehicle_no: &str) -> Option<String> {
        let data = self.data.load_full();
        data.static_fleet_info_by_gtfs
            .get(clean_identifier(gtfs_id).as_str())
            .and_then(|m| m.get(clean_identifier(vehicle_no).as_str()))
            .and_then(|info| info.service_type.clone())
    }

    /// Returns pre-serialized JSON bytes for the cached data endpoint.
    /// Avoids re-serialization and deep cloning on every request.
    pub async fn get_cached_data_bytes(&self) -> Arc<Vec<u8>> {
        self.cached_data_bytes.load_full()
    }

    /// Pre-serialize cached data after a data refresh so the /cached-data
    /// endpoint can serve bytes directly without lock contention or cloning.
    async fn update_cached_data_bytes(&self) {
        let data = self.data.load_full();
        // a dump is a list: inactive routes are left out of it, and the
        // mappings of stops out of use
        let route_data_by_gtfs = data
            .route_data_by_gtfs
            .iter()
            .map(|(gtfs_id, route_data)| {
                let inactive: HashSet<&str> = data
                    .routes_by_gtfs
                    .get(gtfs_id)
                    .map(|routes| {
                        routes
                            .iter()
                            .filter(|(_, r)| !r.is_active)
                            .map(|(code, _)| code.as_str())
                            .collect()
                    })
                    .unwrap_or_default();
                (gtfs_id.clone(), route_data.listed(&inactive))
            })
            .collect();
        let response = CachedDataResponse {
            route_data_by_gtfs,
            stops_by_gtfs: data.stops_by_gtfs.clone(),
            stop_geojsons_by_gtfs: data.stop_geojsons_by_gtfs.clone(),
        };
        match serde_json::to_vec(&response) {
            Ok(bytes) => {
                self.cached_data_bytes.store(Arc::new(bytes));
            }
            Err(e) => {
                error!("Failed to pre-serialize cached data: {}", e);
            }
        }
    }

    pub async fn get_feeds_in_memory(&self) -> Vec<String> {
        let data = self.data.load_full();
        data.route_data_by_gtfs.keys().cloned().collect()
    }

    pub async fn get_example_trip(
        &self,
        gtfs_id: &str,
        route_code: &str,
    ) -> AppResult<TripDetails> {
        let clean_gtfs = clean_identifier(gtfs_id);
        let clean_route = clean_identifier(route_code);

        // Check trip details cache first (separate lock from main data)
        {
            let cache = self.trip_details_cache.read().await;
            if let Some(cached) = cache
                .get(clean_gtfs.as_str())
                .and_then(|m| m.get(clean_route.as_str()))
            {
                return Ok(cached.clone());
            }
        }

        let data = self.data.load_full();
        let trip_feed = data
            .route_example_trip_by_gtfs
            .get(clean_gtfs.as_str())
            .and_then(|m| m.get(clean_route.as_str()))
            .cloned()
            .ok_or_else(|| AppError::NotFound("Example trip not found".to_string()))?;

        // Check if trip is in ignored list
        if self.config.ignored_trip_ids.contains(&trip_feed) {
            warn!("Trip {} is in ignored list, returning not found", trip_feed);
            return Err(AppError::NotFound(format!(
                "Example trip not found for route {}",
                route_code
            )));
        }

        drop(data);

        // Preprocessed mode: never call Nandi — a cache miss is NotFound.
        if self.config.use_preprocessed_data {
            warn!(
                "Example trip details for gtfs_id={} route={} (trip_feed={}) not in preprocessed cache; \
                 not calling Nandi (use_preprocessed_data=true)",
                clean_gtfs, clean_route, trip_feed
            );
            return Err(AppError::NotFound(format!(
                "Example trip details not found for route {}",
                route_code
            )));
        }

        // Query trip details by trip_feed
        let query = "query Trip($id: String!) { trip(id: $id) { gtfsId stoptimes { stop { id lat lon code platformCode name } scheduledArrival scheduledDeparture headsign stopPosition } } }";
        let variables = serde_json::json!({ "id": format!("{}:{}", &clean_gtfs, trip_feed) });
        let resp = self
            .execute_graphql_query("default", query, Some(variables), None, None)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to fetch trip details: {}", e)))?;

        let mut stops: Vec<crate::models::TripStopDetail> = Vec::new();
        if let Some(stoptimes) = resp
            .get("data")
            .and_then(|d| d.get("trip"))
            .and_then(|t| t.get("stoptimes"))
            .and_then(|s| s.as_array())
        {
            for st in stoptimes {
                let stop_obj = st.get("stop").cloned().unwrap_or(serde_json::Value::Null);
                let stop_code = stop_obj
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let stop_id = stop_obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let stop_name = stop_obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let platform_code = stop_obj
                    .get("platformCode")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let lat = stop_obj.get("lat").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let lon = stop_obj.get("lon").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let scheduled_arrival = st
                    .get("scheduledArrival")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                let scheduled_departure = st
                    .get("scheduledDeparture")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                let headsign = st
                    .get("headsign")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let stop_position =
                    st.get("stopPosition").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                if stop_code.is_empty() || stop_id.is_empty() {
                    continue;
                }
                stops.push(crate::models::TripStopDetail {
                    stop_id,
                    stop_code,
                    stop_name,
                    platform_code,
                    lat,
                    lon,
                    scheduled_arrival,
                    scheduled_departure,
                    headsign,
                    stop_position,
                });
            }
        }

        let details = TripDetails {
            trip_id: trip_feed.clone(),
            stops,
        };

        // Cache results in trip details cache (separate lock from main data)
        let mut cache = self.trip_details_cache.write().await;
        cache
            .entry(clean_gtfs)
            .or_default()
            .insert(clean_route, details.clone());

        Ok(details)
    }

    /// A trip of a feed whose trips come from the editor's tables (section
    /// 16.6): `None` when the feed does not (its trips are the preprocessed
    /// shards' or OTP's), `Some(None)` when it does and has no such trip.
    pub fn db_trip(&self, gtfs_id: &str, trip_id: &str) -> Option<Option<DbTrip>> {
        let data = self.data.load();
        let trips = data.db_trips_by_gtfs.get(gtfs_id)?;
        Some(trips.trip(trip_id))
    }

    /// Every listed route's example trip: an inactive route's is answered by
    /// [`Self::get_example_trip`] only.
    pub async fn get_route_example_trip_map(&self) -> HashMap<String, HashMap<String, String>> {
        let data = self.data.load_full();
        let mut map = data.route_example_trip_by_gtfs.clone();
        for (gtfs_id, trips) in map.iter_mut() {
            if let Some(routes) = data.routes_by_gtfs.get(gtfs_id) {
                trips.retain(|code, _| routes.get(code).is_none_or(|r| r.is_active));
            }
        }
        map
    }

    // GraphQL query execution
    pub async fn force_refresh_data(&self) -> AppResult<()> {
        info!("Force refresh triggered - checking for GTFS data updates...");
        let start_time = std::time::Instant::now();

        // Use the same efficient polling mechanism
        match self.update_data().await {
            Ok(_) => {
                let duration = start_time.elapsed();
                info!("Force refresh completed in {:?}", duration);
                Ok(())
            }
            Err(e) => {
                error!("Force refresh failed: {}", e);
                Err(e)
            }
        }
    }

    pub async fn execute_graphql_query(
        &self,
        city: &str,
        query: &str,
        variables: Option<serde_json::Value>,
        operation_name: Option<String>,
        gtfs_id: Option<String>,
    ) -> AppResult<serde_json::Value> {
        // Try to find instance by gtfs_id first, then by city, then fallback to default
        let instance = if let Some(gtfs_id) = gtfs_id {
            self.config
                .otp_instances
                .find_instance_by_gtfs_id(&gtfs_id)
                .or_else(|| self.config.otp_instances.find_instance_by_city(city))
                .unwrap_or_else(|| self.config.otp_instances.get_default_instance())
        } else {
            self.config
                .otp_instances
                .find_instance_by_city(city)
                .unwrap_or_else(|| self.config.otp_instances.get_default_instance())
        };

        let url: Url = Url::parse(&format!("{}/otp/gtfs/v1", instance.url))
            .map_err(|e| AppError::Internal(format!("Failed to parse URL: {}", e)))?;

        let mut request_body = serde_json::json!({
            "query": query
        });

        if let Some(vars) = variables {
            request_body["variables"] = vars;
        }

        if let Some(op_name) = operation_name {
            request_body["operationName"] = serde_json::Value::String(op_name);
        }

        call_api::<serde_json::Value, serde_json::Value>(
            Protocol::Http1,
            Method::POST,
            &url,
            vec![("Content-Type", "application/json")],
            Some(request_body),
            Some("execute_graphql_query"),
        )
        .await
        .map_err(|e| AppError::Internal(format!("Failed to call API: {}", e)))
    }

    async fn fetch_route_example_trip_for_all_feeds(
        &self,
    ) -> AppResult<HashMap<String, HashMap<String, String>>> {
        // GraphQL: trips(feeds:["<gtfs>"]){ gtfsId id route{ id } }
        let query =
            "query Trips($feeds: [String!]) { trips(feeds: $feeds) { gtfsId route { gtfsId } } }";
        let feed_query = "query Feed { feeds { feedId } }";

        let mut mapping: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut feed_to_instance: HashMap<String, String> = HashMap::new();

        // Iterate over all OTP instances to collect feeds and map them to their instances
        for otp_instance in self.config.otp_instances.get_all_instances() {
            info!(instance = %otp_instance.identifier, url = %otp_instance.url, "Fetching feeds from OTP instance");

            let resp = match self
                .execute_graphql_query(&otp_instance.identifier, feed_query, None, None, None)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    error!(instance = %otp_instance.identifier, error = %e, "GraphQL feeds fetch failed for instance");
                    return Err(e);
                }
            };

            if let Some(feeds_array) = resp
                .get("data")
                .and_then(|d| d.get("feeds"))
                .and_then(|f| f.as_array())
            {
                for feed in feeds_array {
                    if let Some(feed_id) = feed.get("feedId").and_then(|v| v.as_str()) {
                        feed_to_instance
                            .insert(feed_id.to_string(), otp_instance.identifier.clone());
                    }
                }
                info!(instance = %otp_instance.identifier, feeds = feeds_array.len(), "Collected feeds from instance");
            } else {
                warn!(instance = %otp_instance.identifier, "No feeds found in response from instance");
            }
        }

        info!(
            total_feeds = feed_to_instance.len(),
            "Collected feeds from all OTP instances"
        );
        debug!(feeds = ?feed_to_instance, "Feed to instance mapping created");

        // Now fetch example trips for each feed from its specific instance
        for (feed_id, instance_identifier) in feed_to_instance {
            info!(feed = %feed_id, instance = %instance_identifier, "Fetching example trips from specific instance");
            let variables = serde_json::json!({ "feeds": [feed_id] });

            let resp = match self
                .execute_graphql_query(&instance_identifier, query, Some(variables), None, None)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    error!(instance = %instance_identifier, feed = %feed_id, error = %e, "GraphQL trips fetch failed for feed");
                    return Err(e);
                }
            };

            if let Some(trips) = resp
                .get("data")
                .and_then(|d| d.get("trips"))
                .and_then(|t| t.as_array())
            {
                debug!(feed = %feed_id, instance = %instance_identifier, trips = trips.len(), "Trips array extracted from instance");
                for trip in trips {
                    let route_feed = trip
                        .get("route")
                        .and_then(|r| r.get("gtfsId"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let trip_feed = trip.get("gtfsId").and_then(|v| v.as_str()).unwrap_or("");
                    if route_feed.is_empty() || trip_feed.is_empty() {
                        warn!(feed = %feed_id, trip = ?trip, "Missing route.gtfsId or trip gtfsId in trip entry");
                        continue;
                    }
                    let clean_route_code = clean_identifier(route_feed);
                    let clean_trip_code = clean_identifier(trip_feed);
                    debug!(
                        feed = %feed_id,
                        route_feed = %route_feed,
                        route_code = %clean_route_code,
                        trip_feed = %trip_feed,
                        trip_code = %clean_trip_code,
                        "Cleaned route/trip feed IDs"
                    );
                    if clean_route_code.is_empty() || clean_trip_code.is_empty() {
                        warn!(
                            feed = %feed_id,
                            route_feed = %route_feed,
                            trip_feed = %trip_feed,
                            "Cleaned codes are empty, skipping"
                        );
                        continue;
                    }

                    // Skip trips that are in the ignored list
                    if self.config.ignored_trip_ids.contains(&clean_trip_code) {
                        debug!(
                            feed = %feed_id,
                            trip_code = %clean_trip_code,
                            "Trip is in ignored list, skipping"
                        );
                        continue;
                    }

                    mapping
                        .entry(feed_id.to_string())
                        .or_default()
                        .entry(clean_route_code)
                        .or_insert(clean_trip_code);
                }
                let inserted = mapping.get(&feed_id).map(|m| m.len()).unwrap_or(0);
                info!(feed = %feed_id, instance = %instance_identifier, routes = inserted, "Example trips mapped for feed");
            } else {
                warn!(feed = %feed_id, instance = %instance_identifier, "No trips found for feed in instance");
            }
        }

        let total_routes: usize = mapping.values().map(|m| m.len()).sum();
        info!(
            feeds = mapping.len(),
            total_routes = total_routes,
            "Finished building example trip map"
        );
        Ok(mapping)
    }

    /// Build route → example trip and trip details from pattern data for preprocessed feeds.
    /// This allows example-trip API to work without calling Nandi GraphQL when using preprocessed data.
    fn build_example_trip_from_patterns(
        all_pattern_details: &[NandiPatternDetails],
        preprocessed_gtfs_ids: &HashSet<String>,
    ) -> (
        HashMap<String, HashMap<String, String>>,
        HashMap<String, HashMap<String, TripDetails>>,
    ) {
        let mut trip_map: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut details_map: HashMap<String, HashMap<String, TripDetails>> = HashMap::new();

        for pattern in all_pattern_details {
            let (gtfs_id, route_code) = match pattern.route_id.split_once(':') {
                Some((g, r)) => (g.to_string(), r.to_string()),
                None => continue,
            };
            if !preprocessed_gtfs_ids.contains(&gtfs_id) {
                continue;
            }
            let clean_gtfs = clean_identifier(&gtfs_id);
            let clean_route = clean_identifier(&route_code);

            let trip_id = match pattern.trips.first() {
                Some(t) => clean_identifier(&t.id),
                None => continue,
            };
            if trip_id.is_empty() {
                continue;
            }

            // One example per route: first pattern wins
            trip_map
                .entry(clean_gtfs.clone())
                .or_default()
                .entry(clean_route.clone())
                .or_insert_with(|| trip_id.clone());

            // Build trip details from pattern stops so get_example_trip can
            // return without GraphQL. Schedule times come from the example
            // trip the preprocessor recorded (seconds since midnight, matching
            // OTP's scheduledArrival/Departure). Older data without times
            // defaults to 0 — same as before this field existed.
            let stops: Vec<TripStopDetail> = pattern
                .stops
                .iter()
                .enumerate()
                .map(|(i, s)| TripStopDetail {
                    stop_id: s.id.clone(),
                    stop_code: s.code.clone(),
                    stop_name: Some(s.name.clone()),
                    platform_code: s.platform_code.clone(),
                    lat: s.lat,
                    lon: s.lon,
                    scheduled_arrival: s.arrival_time.unwrap_or(0),
                    scheduled_departure: s.departure_time.unwrap_or(0),
                    headsign: s
                        .headsign
                        .as_deref()
                        .map(|h| serde_json::Value::String(h.to_string()))
                        .unwrap_or(serde_json::Value::Null),
                    stop_position: s.stop_sequence.unwrap_or(i as i32),
                })
                .collect();

            let details = TripDetails {
                trip_id: trip_id.clone(),
                stops,
            };
            details_map
                .entry(clean_gtfs.clone())
                .or_default()
                .entry(clean_route.clone())
                .or_insert(details);
        }

        (trip_map, details_map)
    }

    pub async fn get_seat_layout_id(&self, gtfs_id: &str, fleet_id: &str) -> Option<String> {
        let data = self.data.load_full();
        data.seat_layout_mapping_by_gtfs
            .get(gtfs_id)
            .and_then(|m| m.get(fleet_id))
            .cloned()
    }

    pub async fn get_seat_layout_id_by_fleet_id(&self, fleet_id: &str) -> Option<String> {
        let data = self.data.load_full();
        for mapping in data.seat_layout_mapping_by_gtfs.values() {
            if let Some(seat_layout_id) = mapping.get(fleet_id) {
                return Some(seat_layout_id.clone());
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "feed_data_tests.rs"]
mod feed_data_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chalo_route_tiers_split_route_18_by_tier() {
        let tiers = route_service_tiers::read_route_service_tiers_csv().await;
        let bhubaneshwar = &tiers["bhubaneshwar_bus"];
        assert_eq!(bhubaneshwar.get("fSmhjvrz"), Some(&vec!["AC".to_string()]));
        assert_eq!(
            bhubaneshwar.get("fPLgfoJH"),
            Some(&vec!["NON_AC".to_string()])
        );
    }

    // ------------------------------------------------- station -> platforms map

    /// A stop as the loaders hand it to the map builders: `id` is
    /// `{gtfs}:{stop_id}`, `code` is what the feed is served under, and
    /// `station_id` is `{gtfs}:{parent}` when it has a parent.
    fn stop(gtfs_id: &str, code: &str, location_type: &str, parent: Option<&str>) -> GTFSStop {
        GTFSStop {
            id: format!("{}:{}", gtfs_id, code),
            code: code.to_string(),
            name: code.to_string(),
            lat: 0.0,
            lon: 0.0,
            station_id: parent.map(|p| format!("{}:{}", gtfs_id, p)),
            location_type: location_type.to_string(),
            platform_code: None,
            cluster: None,
            hindi_name: None,
            regional_name: None,
            info_json: None,
            cluster_id: None,
            description: None,
            geofence: None,
            unserviceable: None,
        }
    }

    fn station(gtfs_id: &str, code: &str) -> GTFSStop {
        stop(gtfs_id, code, "1", None)
    }

    fn platform(gtfs_id: &str, code: &str, parent: &str) -> GTFSStop {
        stop(gtfs_id, code, "0", Some(parent))
    }

    fn plain(gtfs_id: &str, code: &str) -> GTFSStop {
        stop(gtfs_id, code, "0", None)
    }

    /// A feed whose stops are `stops`, with no aliases.
    fn data_with(stops: Vec<GTFSStop>) -> GTFSData {
        let mut data = GTFSData::new();
        data.station_platforms_by_gtfs = GTFSService::build_station_platforms(&stops);
        data
    }

    #[test]
    fn station_lists_its_platforms_sorted() {
        let stops = vec![
            station("g", "stn_a"),
            platform("g", "p2", "stn_a"),
            platform("g", "p1", "stn_a"),
            platform("g", "p3", "stn_a"),
        ];
        let map = GTFSService::build_station_platforms(&stops);
        assert_eq!(map["g"]["stn_a"], vec!["p1", "p2", "p3"]);
        assert_eq!(map["g"].len(), 1, "only the station is a key");
    }

    #[test]
    fn a_platform_is_not_a_key_and_a_plain_stop_is_not_either() {
        let stops = vec![
            station("g", "stn_a"),
            platform("g", "p1", "stn_a"),
            plain("g", "lonely"),
        ];
        let data = data_with(stops);
        assert!(GTFSService::station_platforms_in(&data, "g", "p1").is_none());
        assert!(GTFSService::station_platforms_in(&data, "g", "lonely").is_none());
        assert!(GTFSService::station_platforms_in(&data, "g", "nope").is_none());
        assert!(GTFSService::station_platforms_in(&data, "other", "stn_a").is_none());
    }

    #[test]
    fn a_station_with_no_live_platform_does_not_expand() {
        // Its platforms were all merged away or deleted, so the feed carries the
        // station row alone. Expanding it to nothing would turn a 404 into an
        // empty 200, so it must not be a key at all.
        let stops = vec![station("g", "stn_empty"), plain("g", "elsewhere")];
        let data = data_with(stops);
        assert!(GTFSService::station_platforms_in(&data, "g", "stn_empty").is_none());
        assert_eq!(
            GTFSService::resolve_stop_codes(&data, "g", "stn_empty"),
            vec!["stn_empty".to_string()],
        );
    }

    #[test]
    fn a_parent_that_is_not_a_station_row_builds_nothing() {
        // This is every preprocessed feed: metro platforms carry a stationId, but
        // no row in the feed is location_type = 1, so there is no station map and
        // station expansion cannot reach them.
        let stops = vec![
            plain("g", "104"),
            platform("g", "104_1", "104"),
            platform("g", "104_2", "104"),
        ];
        let map = GTFSService::build_station_platforms(&stops);
        assert!(map.is_empty(), "{map:?}");
    }

    #[test]
    fn a_platform_that_shares_its_stations_code_is_not_listed_under_it() {
        // Preprocessed metro spells a station and its platform with one code.
        // Listing it under itself would answer every row twice.
        let stops = vec![
            station("g", "104"),
            stop("g", "104", "0", Some("104")),
            platform("g", "104_2", "104"),
        ];
        let map = GTFSService::build_station_platforms(&stops);
        assert_eq!(map["g"]["104"], vec!["104_2"]);
    }

    #[test]
    fn feeds_do_not_bleed_into_each_other() {
        let stops = vec![
            station("a", "stn_1"),
            platform("a", "p_a", "stn_1"),
            station("b", "stn_1"),
            platform("b", "p_b", "stn_1"),
        ];
        let map = GTFSService::build_station_platforms(&stops);
        assert_eq!(map["a"]["stn_1"], vec!["p_a"]);
        assert_eq!(map["b"]["stn_1"], vec!["p_b"]);
    }

    // ------------------------------------------------------- the fan-out itself

    #[test]
    fn resolve_stop_codes_puts_the_station_first_then_its_platforms() {
        let stops = vec![
            station("g", "stn_a"),
            platform("g", "p2", "stn_a"),
            platform("g", "p1", "stn_a"),
        ];
        let data = data_with(stops);
        assert_eq!(
            GTFSService::resolve_stop_codes(&data, "g", "stn_a"),
            vec!["stn_a".to_string(), "p1".to_string(), "p2".to_string()],
        );
    }

    #[test]
    fn resolve_stop_codes_leaves_a_platform_and_an_unknown_code_alone() {
        let stops = vec![station("g", "stn_a"), platform("g", "p1", "stn_a")];
        let data = data_with(stops);
        assert_eq!(
            GTFSService::resolve_stop_codes(&data, "g", "p1"),
            vec!["p1".to_string()]
        );
        assert_eq!(
            GTFSService::resolve_stop_codes(&data, "g", "nope"),
            vec!["nope".to_string()]
        );
    }

    #[test]
    fn resolve_stop_codes_still_uses_children_by_parent_when_there_is_no_station_map() {
        // A preprocessed feed: `children_by_parent` is all there is, and the
        // answer is exactly what it was before the station map existed.
        let mut data = GTFSData::new();
        data.children_by_parent.insert(
            "g".to_string(),
            [(
                "104".to_string(),
                ["104_1".to_string()].into_iter().collect(),
            )]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            GTFSService::resolve_stop_codes(&data, "g", "104"),
            vec!["104".to_string(), "104_1".to_string()],
        );
    }

    // --------------------------------------------- composing with the alias map

    fn with_alias(mut data: GTFSData, gtfs_id: &str, old: &str, new: &str) -> GTFSData {
        data.stop_aliases_by_gtfs
            .entry(gtfs_id.to_string())
            .or_default()
            .insert(old.to_string(), new.to_string());
        data
    }

    #[test]
    fn a_station_merged_into_another_expands_to_the_survivors_platforms() {
        // merge-then-station: the code held is a retired *station*, and what
        // survived it is a station of its own.
        let stops = vec![
            station("g", "stn_new"),
            platform("g", "p1", "stn_new"),
            platform("g", "p2", "stn_new"),
        ];
        let data = with_alias(data_with(stops), "g", "stn_old", "stn_new");
        let (station_code, platforms) =
            GTFSService::station_expansion_in(&data, "g", "stn_old").expect("expands");
        assert_eq!(station_code, "stn_new");
        assert_eq!(platforms, vec!["p1".to_string(), "p2".to_string()]);
    }

    #[test]
    fn a_platform_merged_away_under_a_station_resolves_to_its_survivor_not_the_station() {
        // station-then-merge: the retired code is a *platform*, and its survivor
        // sits under a station. It must answer as that platform - expanding to
        // the whole station would widen the answer behind the caller's back.
        let stops = vec![
            station("g", "stn_a"),
            platform("g", "p_new", "stn_a"),
            platform("g", "p_other", "stn_a"),
        ];
        let data = with_alias(data_with(stops), "g", "p_old", "p_new");
        assert!(GTFSService::station_expansion_in(&data, "g", "p_old").is_none());
        assert_eq!(
            GTFSService::resolve_stop_code_in(&data, "g", "p_old"),
            "p_new"
        );
    }

    #[test]
    fn a_station_whose_platform_was_merged_away_lists_only_what_is_live() {
        // The merged-away platform is not in the feed's stops at all, so it is
        // not under the station; the survivor is, under its own parent.
        let stops = vec![station("g", "stn_a"), platform("g", "p_survivor", "stn_a")];
        let data = with_alias(data_with(stops), "g", "p_gone", "p_survivor");
        let (_, platforms) =
            GTFSService::station_expansion_in(&data, "g", "stn_a").expect("expands");
        assert_eq!(platforms, vec!["p_survivor".to_string()]);
    }

    #[test]
    fn an_unknown_code_expands_to_nothing_with_or_without_aliases() {
        let stops = vec![station("g", "stn_a"), platform("g", "p1", "stn_a")];
        let data = with_alias(data_with(stops), "g", "old", "p1");
        assert!(GTFSService::station_expansion_in(&data, "g", "nope").is_none());
        assert!(GTFSService::station_expansion_in(&data, "g", "old").is_none());
    }

    // ------------------------------------------------------ unlisted stops

    /// A DB feed listing `listed` and leaving `unlisted` out of every list.
    fn feed_listing(listed: Vec<GTFSStop>, unlisted: Vec<GTFSStop>) -> GTFSData {
        let mut data = GTFSData::new();
        let entry = data.stops_by_gtfs.entry("g".to_string()).or_default();
        for s in listed {
            entry.stops.insert(s.code.clone(), s);
        }
        data.unlisted_stops_by_gtfs
            .insert("g".to_string(), unlisted_by_code(unlisted));
        data
    }

    #[test]
    fn a_stop_the_feed_lists_nowhere_still_answers_its_code() {
        // chennai_bus at its stage switch: VELACHERY is live, but the stages
        // call at VELACHERY B.T, so no served row references it any more.
        let data = feed_listing(
            vec![plain("g", "velachery_bt")],
            vec![plain("g", "velachery")],
        );
        let stop = GTFSService::stop_by_code_in(&data, "g", "velachery").expect("answers");
        assert_eq!(stop.code, "velachery");
        assert_eq!(
            GTFSService::stop_by_code_in(&data, "g", "velachery_bt").map(|s| s.code),
            Some("velachery_bt".to_string())
        );
        // ... and is still in no list: the stops map is the listed ones alone
        assert!(!data.stops_by_gtfs["g"].stops.contains_key("velachery"));
    }

    #[test]
    fn a_listed_stop_wins_over_an_unlisted_one_with_its_code() {
        let mut listed = plain("g", "shared");
        listed.name = "LISTED".to_string();
        let mut unlisted = plain("g", "shared");
        unlisted.name = "UNLISTED".to_string();
        let data = feed_listing(vec![listed], vec![unlisted]);
        assert_eq!(
            GTFSService::stop_by_code_in(&data, "g", "shared").map(|s| s.name),
            Some("LISTED".to_string())
        );
    }

    #[test]
    fn an_unknown_code_or_feed_still_finds_nothing() {
        let data = feed_listing(vec![plain("g", "a")], vec![plain("g", "b")]);
        assert!(GTFSService::stop_by_code_in(&data, "g", "nope").is_none());
        assert!(GTFSService::stop_by_code_in(&data, "other", "b").is_none());
        // a preprocessed feed has no unlisted entry at all
        let mut data = GTFSData::new();
        data.stops_by_gtfs.entry("p".to_string()).or_default();
        assert!(GTFSService::stop_by_code_in(&data, "p", "b").is_none());
    }

    #[test]
    fn unlisted_stops_sharing_a_code_keep_the_last() {
        let mut first = plain("g", "dup");
        first.name = "FIRST".to_string();
        let mut last = plain("g", "dup");
        last.name = "LAST".to_string();
        let map = unlisted_by_code(vec![first, last]);
        assert_eq!(map["dup"].name, "LAST");
    }

    // ------------------------------------------------- stop replacements

    fn mapping(route: &str, stop: &str, seq: i32) -> Arc<RouteStopMapping> {
        Arc::new(RouteStopMapping {
            estimated_travel_time_from_previous_stop: None,
            provider_code: Arc::from("GTFS"),
            route_code: Arc::from(route),
            sequence_num: seq,
            stop_code: Arc::from(stop),
            stop_name: Arc::from(stop),
            stop_point: LatLong { lat: 0.0, lon: 0.0 },
            vehicle_type: Arc::from("BUS"),
            geo_json: None,
            gates: None,
            hindi_name: None,
            regional_name: None,
            platform: None,
            parent_stop_code: None,
            location_type: "0".to_string(),
            cluster_id: None,
            stage_number: None,
            is_stage_stop: None,
            unserviceable: None,
            off_route_line: None,
        })
    }

    /// Feed "g" with `stops`, the routes calling at `calls` as `(route, stop)`
    /// in sequence, and `replacements` as the loader built them.
    fn feed_replacing(
        stops: Vec<GTFSStop>,
        calls: &[(&str, &str)],
        replacements: &[(&str, &[&str])],
    ) -> GTFSData {
        let mut data = data_with(stops);
        let mut route_data = GTFSRouteData::default();
        for (i, (route, stop)) in calls.iter().enumerate() {
            route_data.mappings.push(mapping(route, stop, i as i32 + 1));
            route_data
                .by_route
                .entry(route.to_string())
                .or_default()
                .push(i);
            route_data
                .by_stop
                .entry(stop.to_string())
                .or_default()
                .push(i);
        }
        data.route_data_by_gtfs.insert("g".to_string(), route_data);
        data.stop_replacements_by_gtfs.insert(
            "g".to_string(),
            replacements
                .iter()
                .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
                .collect(),
        );
        data
    }

    #[test]
    fn a_stop_no_route_calls_at_answers_with_its_stand_ins() {
        // chennai_bus at its stage switch: route 21 calls at VELACHERY B.T now,
        // and a saved journey still names VELACHERY
        let data = feed_replacing(
            vec![plain("g", "velachery_bt")],
            &[("21", "velachery_bt"), ("21", "guindy")],
            &[("velachery", &["velachery_bt"])],
        );
        let with = GTFSService::replacement_in(&data, "g", "velachery").expect("replaced");
        assert_eq!(with, &vec!["velachery_bt".to_string()]);
        assert_eq!(
            GTFSService::replacement_source_codes(&data, "g", with),
            vec!["velachery_bt"]
        );
    }

    #[test]
    fn a_stop_a_route_calls_at_is_never_replaced() {
        // even with an entry - which the loader never builds for a listed stop
        let data = feed_replacing(
            vec![plain("g", "a"), plain("g", "b")],
            &[("1", "a"), ("1", "b")],
            &[("a", &["b"])],
        );
        assert!(GTFSService::replacement_in(&data, "g", "a").is_none());
    }

    #[test]
    fn a_station_none_of_whose_platforms_is_listed_answers_with_their_stand_ins() {
        // stn_air's platforms are both unlisted, so the station map has no
        // platform under it and the station alone would match no route
        let data = feed_replacing(
            vec![station("g", "stn_air"), plain("g", "air_new")],
            &[("A1", "air_new")],
            &[("stn_air", &["air_new"])],
        );
        assert!(GTFSService::station_platforms_in(&data, "g", "stn_air").is_none());
        assert_eq!(
            GTFSService::replacement_in(&data, "g", "stn_air"),
            Some(&vec!["air_new".to_string()])
        );
    }

    #[test]
    fn a_station_with_a_platform_a_route_calls_at_answers_for_itself() {
        let data = feed_replacing(
            vec![
                station("g", "stn"),
                platform("g", "p1", "stn"),
                plain("g", "x"),
            ],
            &[("1", "p1"), ("2", "x")],
            &[("stn", &["x"])],
        );
        assert!(GTFSService::replacement_in(&data, "g", "stn").is_none());
    }

    #[test]
    fn stand_ins_fan_out_like_any_code_and_each_code_comes_once() {
        // a stand-in that is a station answers with its platforms, after the
        // station itself, and a code two stand-ins share is read once
        let data = feed_replacing(
            vec![
                station("g", "stn"),
                platform("g", "p1", "stn"),
                plain("g", "x"),
            ],
            &[("1", "p1"), ("2", "x")],
            &[("old", &["x", "stn", "x"])],
        );
        let with = GTFSService::replacement_in(&data, "g", "old").expect("replaced");
        assert_eq!(
            GTFSService::replacement_source_codes(&data, "g", with),
            vec!["x", "stn", "p1"]
        );
    }

    #[test]
    fn no_replacement_without_an_entry_or_in_another_feed() {
        let data = feed_replacing(vec![plain("g", "a")], &[("1", "a")], &[("old", &["a"])]);
        assert!(GTFSService::replacement_in(&data, "g", "unknown").is_none());
        assert!(GTFSService::replacement_in(&data, "other", "old").is_none());
        // an entry naming nothing replaces nothing
        let data = feed_replacing(vec![plain("g", "a")], &[("1", "a")], &[("old", &[])]);
        assert!(GTFSService::replacement_in(&data, "g", "old").is_none());
    }

    // ------------------------------------------------- off the route's line

    #[test]
    fn the_stops_list_says_nothing_of_one_routes_line() {
        let mut rd = GTFSRouteData::default();
        rd.mappings.push(mapping("R", "far", 1));
        rd.by_route.insert("R".into(), vec![0]);
        rd.by_stop.insert("far".into(), vec![0]);
        let off: off_route_line::OffLineSet =
            [("R".to_string(), ["far".to_string()].into_iter().collect())]
                .into_iter()
                .collect();
        off_route_line::apply(&mut rd, &off);
        let rd: HashMap<String, GTFSRouteData> = [("g".to_string(), rd)].into_iter().collect();
        assert_eq!(
            rd["g"].mappings[0].off_route_line,
            Some(true),
            "the route's own mapping says so"
        );

        let listed = GTFSService::pre_compute_stops(&rd, &HashMap::new(), &HashMap::new());
        let far = &listed["g"][0];
        assert_eq!(far.off_route_line, None, "the stop-wide list does not");
        let json = serde_json::to_value(&**far).unwrap();
        assert!(json.get("offRouteLine").is_none(), "{json}");
    }

    #[test]
    fn the_stops_list_leaves_out_a_stop_out_of_use() {
        let closed = |stop_code: &str| {
            let mut m = (*mapping("R", stop_code, 1)).clone();
            m.unserviceable = Some(true);
            Arc::new(m)
        };
        let mut rd = GTFSRouteData::default();
        // two records share the code "shared", and one of them is in use
        rd.mappings = vec![
            mapping("R", "open", 1),
            closed("closed"),
            closed("shared"),
            mapping("Q", "shared", 1),
        ];
        rd.by_stop.insert("open".into(), vec![0]);
        rd.by_stop.insert("closed".into(), vec![1]);
        rd.by_stop.insert("shared".into(), vec![2, 3]);
        let rd: HashMap<String, GTFSRouteData> = [("g".to_string(), rd)].into_iter().collect();

        let mut stops = GTFSStopData::default();
        let mut shut = station("g", "shut");
        shut.unserviceable = Some(true);
        for s in [station("g", "stn"), shut] {
            stops.stops.insert(s.code.clone(), s);
        }
        let stops = [("g".to_string(), stops)].into_iter().collect();

        let listed = GTFSService::pre_compute_stops(&rd, &HashMap::new(), &stops);
        let mut codes: Vec<&str> = listed["g"].iter().map(|s| &*s.stop_code).collect();
        codes.sort();
        assert_eq!(codes, vec!["open", "shared", "stn"]);
        assert!(listed["g"].iter().all(|s| s.unserviceable.is_none()));
    }

    #[test]
    fn a_feeds_hash_moves_with_its_stored_flags_and_not_before_there_are_any() {
        let before = {
            // what db_feed_data_hash gave before the flags existed
            let mut hasher = Sha256::new();
            hasher.update(b"routes|gtfs_feed.version=7");
            format!("{:x}", hasher.finalize())
        };
        assert_eq!(db_feed_data_hash("routes", 7, None), before);
        assert_eq!(db_feed_data_hash("routes", 7, Some(0)), before);
        let one = db_feed_data_hash("routes", 7, Some(1));
        assert_ne!(one, before);
        assert_ne!(one, db_feed_data_hash("routes", 7, Some(2)));
        assert_eq!(one, db_feed_data_hash("routes", 7, Some(1)));
    }
}
