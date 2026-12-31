//! GTFS metadata editor: see docs/gtfs-editor.md.
//!
//! Everything lives under `/internal/gtfs-editor`. The dashboard's static files
//! (`/ui/`) are open - Pomerium sits in front of them - and every API call goes
//! through [`auth::guard`], which verifies Pomerium's signed JWT, then each
//! handler checks the session, and the role it needs on the feed it is about
//! (docs/gtfs-editor.md section 15). Nothing else in GIMS changes:
//! the editor has its own small, lazily-connected pool on the internal DB, so a
//! database outage cannot stop GIMS from booting.

pub mod auth;
pub mod bulk;
pub mod context;
pub mod crypto;
pub mod draft;
pub mod draft_import;
pub mod error;
pub mod feed_io;
pub mod feed_lock;
pub mod geofence;
pub mod gps_line;
pub mod gps_polyline_sync;
pub mod handlers;
pub mod history;
pub mod import_jobs;
pub mod jwt;
pub mod map_tiles;
pub mod migration;
pub mod migration_job;
pub mod plan_draft;
pub mod position_reviews;
pub mod proposals;
pub mod records;
pub mod route_copy;
pub mod route_issues;
pub mod route_lines;
pub mod served;
pub mod service;
pub mod stage_reviews;
pub mod stages;
pub mod static_ui;
pub mod trips;
pub mod validation;
pub mod variants;
pub mod webhooks;

use crate::environment::AppConfig;
use actix_web::{middleware::from_fn, web};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

pub struct EditorState {
    pub pool: PgPool,
    pub jwks: jwt::JwksCache,
    pub audience: String,
    pub bootstrap_admins: HashSet<String>,
    pub secrets: crypto::SecretBox,
    pub session_hours: i64,
    pub ui_dir: PathBuf,
    pub osrm_url: Option<String>,
    /// Whether webhooks may fire, and which hosts they may be pointed at. Holds
    /// the deployment's dhall values as a seed and reads the saved policy per
    /// request, because this same API edits it. See `webhooks`.
    pub webhook_policy: crate::services::webhook::LivePolicy,
    /// Map lines from GPS (docs section 17); None when not configured.
    pub gps_line: Option<Arc<gps_line::GpsLine>>,
    /// Weekly drafts of map lines from GPS (docs section 19); None when not configured.
    pub gps_polyline_sync: Option<Arc<gps_polyline_sync::SyncSettings>>,
    /// For the OSRM calls.
    pub http: reqwest::Client,
    /// Release to Nandi targets master Nandi, not prod (dhall `is_master`).
    pub is_master: bool,
    /// The dashboard's base map: OpenStreetMap, or Google's (section 30).
    pub map_tiles: map_tiles::MapTiles,
}

pub struct EditorSettings {
    pub jwks_url: String,
    pub audience: String,
    pub bootstrap_admins: Vec<String>,
    pub totp_key_b64: String,
    pub session_hours: i64,
    pub ui_dir: PathBuf,
    pub osrm_url: Option<String>,
    pub webhook_policy: crate::services::webhook::LivePolicy,
}

impl EditorState {
    pub fn build(pool: PgPool, s: EditorSettings) -> Result<Self, String> {
        if s.audience.trim().is_empty() {
            return Err("gtfs_editor_audience is empty".into());
        }
        if !(s.jwks_url.starts_with("https://")
            || s.jwks_url.starts_with("http://")
            || s.jwks_url.starts_with("file://"))
        {
            return Err("gtfs_editor_pomerium_jwks_url must be http(s):// or file://".into());
        }
        Ok(Self {
            pool,
            jwks: jwt::JwksCache::new(s.jwks_url),
            audience: s.audience.trim().to_string(),
            bootstrap_admins: s
                .bootstrap_admins
                .iter()
                .map(|e| e.trim().to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect(),
            secrets: crypto::SecretBox::from_base64(&s.totp_key_b64)?,
            session_hours: s.session_hours.clamp(1, 24 * 7),
            ui_dir: s.ui_dir,
            osrm_url: s.osrm_url,
            webhook_policy: s.webhook_policy,
            gps_line: None,
            gps_polyline_sync: None,
            is_master: false,
            map_tiles: map_tiles::MapTiles::default(),
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|_| "cannot build the HTTP client".to_string())?,
        })
    }

    /// Turn on map lines from GPS.
    pub fn with_gps_line(mut self, gps: gps_line::GpsLine) -> Self {
        self.gps_line = Some(Arc::new(gps));
        self
    }

    /// Build from the GIMS config. `None` when the editor is disabled or its
    /// config is incomplete - logged, never fatal, so GIMS still serves.
    pub async fn init(config: &AppConfig) -> Option<Arc<Self>> {
        if !config.gtfs_editor_enabled {
            info!("GTFS editor disabled");
            return None;
        }
        fn missing(what: &str) -> Option<Arc<EditorState>> {
            error!("GTFS editor enabled but {what} is not set; editor disabled");
            None
        }
        let Some(db_url) = config.internal_database_url.clone() else {
            return missing("internal_database_url");
        };
        let Some(jwks_url) = config.gtfs_editor_pomerium_jwks_url.clone() else {
            return missing("gtfs_editor_pomerium_jwks_url");
        };
        let Some(audience) = config.gtfs_editor_audience.clone() else {
            return missing("gtfs_editor_audience");
        };
        let Some(totp_key_b64) = config.gtfs_editor_totp_key.clone() else {
            return missing("gtfs_editor_totp_key");
        };
        let pool = match PgPoolOptions::new()
            .max_connections(5)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(10))
            .idle_timeout(Duration::from_secs(600))
            .connect_lazy(&db_url)
        {
            Ok(p) => p,
            Err(_) => {
                error!("GTFS editor database url is invalid; editor disabled");
                return None;
            }
        };
        let settings = EditorSettings {
            jwks_url,
            audience,
            bootstrap_admins: config.gtfs_editor_bootstrap_admins.clone(),
            totp_key_b64,
            session_hours: config.gtfs_editor_session_hours.unwrap_or(12) as i64,
            ui_dir: PathBuf::from(
                config
                    .gtfs_editor_ui_dir
                    .clone()
                    .unwrap_or_else(|| "./editor-ui".to_string()),
            ),
            osrm_url: config.osrm_url.clone(),
            webhook_policy: crate::services::webhook::LivePolicy::new(config.webhook_policy()),
        };
        match Self::build(pool, settings) {
            Ok(mut state) => {
                info!("GTFS editor enabled at /internal/gtfs-editor");
                state.is_master = config.is_master;
                match map_tiles::MapTiles::from_config(config.gtfs_editor_map_tiles.as_ref()) {
                    Ok(t) => state.map_tiles = t,
                    Err(e) => error!(
                        "gtfs_editor_map_tiles is invalid: {e}; the dashboard uses OpenStreetMap"
                    ),
                }
                if let Some(gps) = &config.gtfs_gps {
                    let settings = gps_line::settings_from_config(
                        gps,
                        config.gtfs_gps_clickhouse_password.clone(),
                    );
                    let feeds = settings.feeds.clone();
                    match gps_line::GpsLine::new(settings) {
                        Ok(g) => {
                            info!("GTFS editor: map lines from GPS for {feeds:?}");
                            state = state.with_gps_line(g);
                        }
                        Err(e) => error!(
                            "GTFS editor GPS config is invalid: {e}; map lines from GPS disabled"
                        ),
                    }
                }
                if let Some(c) = &config.gtfs_gps_polyline_sync {
                    match gps_polyline_sync::SyncSettings::from_config(c) {
                        Ok(_) if state.gps_line.is_none() => {
                            error!("GPS polyline sync needs gtfs_gps; weekly sync disabled")
                        }
                        Ok(s) => {
                            info!(
                                "GTFS editor: GPS polyline sync for {:?}, run by the CronJob",
                                s.feeds
                            );
                            state.gps_polyline_sync = Some(Arc::new(s));
                        }
                        Err(e) => {
                            error!("GPS polyline sync config is invalid: {e}; weekly sync disabled")
                        }
                    }
                }
                Some(Arc::new(state))
            }
            Err(e) => {
                error!("GTFS editor config is invalid: {e}; editor disabled");
                None
            }
        }
    }
}

/// Register the editor's routes. A disabled editor registers nothing.
pub fn configure(cfg: &mut web::ServiceConfig, state: Option<Arc<EditorState>>) {
    let Some(state) = state else {
        return;
    };
    let audience = state.audience.clone();
    let data = web::Data::from(state);

    // `/` on the SSO host only; every other host keeps GIMS's own `/` handling.
    cfg.service(
        web::resource("/")
            .guard(actix_web::guard::fn_guard(move |ctx| {
                static_ui::is_editor_host(ctx.head(), &audience)
            }))
            .route(web::get().to(static_ui::root_redirect)),
    );

    // The UI scope must be registered first: the API scope's prefix also
    // matches /internal/gtfs-editor/ui.
    cfg.service(
        web::scope("/internal/gtfs-editor/ui")
            .app_data(data.clone())
            .route("", web::get().to(static_ui::redirect_to_slash))
            .route("/{tail:.*}", web::get().to(static_ui::serve)),
    );

    use handlers as h;
    cfg.service(
        web::scope("/internal/gtfs-editor")
            .app_data(data)
            .app_data(
                web::JsonConfig::default()
                    .limit(8 * 1024 * 1024)
                    .error_handler(h::json_error),
            )
            .app_data(web::QueryConfig::default().error_handler(h::query_error))
            .app_data(web::PathConfig::default().error_handler(h::path_error))
            .wrap(from_fn(auth::guard))
            // auth
            .route("/auth/me", web::get().to(h::me))
            .route("/map-tiles", web::get().to(h::map_tiles))
            .route("/auth/totp/enroll", web::post().to(h::totp_enroll))
            .route("/auth/totp/confirm", web::post().to(h::totp_confirm))
            .route("/auth/session", web::post().to(h::session_create))
            .route("/auth/session", web::delete().to(h::session_delete))
            // live data
            .route("/gtfs-spec", web::get().to(h::gtfs_spec))
            // POST: a new feed from its zip, the body - up to 64 MB, as an import
            .service(
                web::resource("/feeds")
                    .app_data(web::PayloadConfig::new(64 * 1024 * 1024))
                    .route(web::get().to(h::feeds))
                    .route(web::post().to(h::feed_create)),
            )
            .route("/feeds/{gtfs_id}/gtfs.zip", web::get().to(h::feed_gtfs_zip))
            .route("/feeds/{gtfs_id}/files", web::get().to(h::files))
            .route(
                "/feeds/{gtfs_id}/validation",
                web::get().to(h::feed_validation),
            )
            .route("/feeds/{gtfs_id}/files/{file}", web::get().to(h::file_rows))
            .route(
                "/feeds/{gtfs_id}/files/{file}/{key}",
                web::get().to(h::file_row),
            )
            // a feed's zip is the body: allowed up to 64 MB (chennai_bus's is 12)
            .service(
                web::resource("/feeds/{gtfs_id}/import")
                    .app_data(web::PayloadConfig::new(64 * 1024 * 1024))
                    .route(web::post().to(h::feed_import)),
            )
            // a fresh reload of a feed from its zip, confirmed twice (section 18.16)
            .service(
                web::resource("/feeds/{gtfs_id}/reload")
                    .app_data(web::PayloadConfig::new(64 * 1024 * 1024))
                    .route(web::post().to(h::feed_reload)),
            )
            // master's work moved to prod as a file (section 23): written on
            // master, read in on prod - the file is the body, up to 64 MB
            .route(
                "/feeds/{gtfs_id}/migration",
                web::get().to(h::feed_migration),
            )
            .service(
                web::resource("/feeds/{gtfs_id}/migrations")
                    .app_data(web::PayloadConfig::new(64 * 1024 * 1024))
                    .route(web::get().to(h::migration_imports))
                    .route(web::post().to(h::migration_import)),
            )
            .route("/import-jobs/{job_id}", web::get().to(h::import_job))
            .route("/feeds/{gtfs_id}/config", web::get().to(h::feed_config))
            .route("/feeds/{gtfs_id}/stops", web::get().to(h::stops))
            .route("/feeds/{gtfs_id}/stops/{stop_id}", web::get().to(h::stop))
            .route(
                "/feeds/{gtfs_id}/stops/{stop_id}/context",
                web::get().to(h::stop_context),
            )
            // a node's versions, and a rollback to one into a draft (section 26)
            .route(
                "/feeds/{gtfs_id}/history/{entity}/{key}",
                web::get().to(h::node_history),
            )
            .route(
                "/feeds/{gtfs_id}/history/{entity}/{key}/rollback",
                web::post().to(h::node_rollback),
            )
            .route("/feeds/{gtfs_id}/routes", web::get().to(h::routes))
            // routes as CSV files the bulk import reads (section 34): POST takes
            // a list of ids too long for an address
            .route(
                "/feeds/{gtfs_id}/routes:export",
                web::get().to(h::routes_export),
            )
            .route(
                "/feeds/{gtfs_id}/routes:export",
                web::post().to(h::routes_export_post),
            )
            // a new route made from this one, into a draft (section 34)
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}:clone",
                web::post().to(h::route_clone),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}",
                web::get().to(h::route),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/context",
                web::get().to(h::route_context),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/stages",
                web::get().to(h::route_stages),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/variants",
                web::get().to(h::route_variants),
            )
            .route("/feeds/{gtfs_id}/diversions", web::get().to(h::diversions))
            .route(
                "/feeds/{gtfs_id}/unserviceable-stops",
                web::get().to(h::unserviceable_stops),
            )
            .route("/feeds/{gtfs_id}/stages", web::get().to(h::stages))
            .route(
                "/feeds/{gtfs_id}/stages/{stage_id}",
                web::get().to(h::stage),
            )
            .route(
                "/feeds/{gtfs_id}/stages/{stage_id}/similar",
                web::get().to(h::stage_similar),
            )
            .route(
                "/feeds/{gtfs_id}/stage-twins",
                web::get().to(h::stage_twins),
            )
            .route(
                "/feeds/{gtfs_id}/open-reviews",
                web::get().to(h::open_reviews),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/polyline:osrm",
                web::post().to(h::polyline_osrm),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/polyline:gps",
                web::post().to(h::polyline_gps),
            )
            .route(
                "/feeds/{gtfs_id}/polyline:road",
                web::post().to(h::polyline_road),
            )
            .route(
                "/feeds/{gtfs_id}/polyline:snap",
                web::post().to(h::polyline_snap),
            )
            .route(
                "/feeds/{gtfs_id}/gps-polyline-sync",
                web::post().to(h::gps_polyline_sync),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/gps-trips",
                web::get().to(h::route_gps_trips),
            )
            .route(
                "/feeds/{gtfs_id}/gps-jobs/{job_id}",
                web::get().to(h::gps_job),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/patterns/{pattern_key}",
                web::get().to(h::route_pattern),
            )
            .route(
                "/feeds/{gtfs_id}/routes/{route_id}/trips",
                web::get().to(h::route_trips),
            )
            .route("/feeds/{gtfs_id}/services", web::get().to(h::services))
            .route("/feeds/{gtfs_id}/geofences", web::get().to(h::geofences))
            .route("/feeds/{gtfs_id}/audit", web::get().to(h::audit))
            // drafts
            .route(
                "/feeds/{gtfs_id}/change-sets",
                web::get().to(h::change_sets),
            )
            .route(
                "/feeds/{gtfs_id}/change-sets",
                web::post().to(h::change_set_create),
            )
            .route(
                "/feeds/{gtfs_id}/change-sets/submit",
                web::post().to(h::change_sets_submit),
            )
            .route(
                "/feeds/{gtfs_id}/change-sets/approve",
                web::post().to(h::change_sets_approve),
            )
            .route(
                "/feeds/{gtfs_id}/change-sets/commit",
                web::post().to(h::change_sets_commit),
            )
            .route("/change-sets/{id}", web::get().to(h::change_set))
            .route(
                "/change-sets/{id}/migration",
                web::get().to(h::change_set_migration),
            )
            .route("/change-sets/{id}/changes", web::post().to(h::change_add))
            .route(
                "/change-sets/{id}/changes/{change_id}",
                web::put().to(h::change_update),
            )
            .route(
                "/change-sets/{id}/changes/{change_id}",
                web::delete().to(h::change_delete),
            )
            .route(
                "/change-sets/{id}/preview/routes/{route_id}",
                web::get().to(h::change_set_preview_route),
            )
            .route(
                "/change-sets/{id}/preview/routes/{route_id}/patterns/{pattern_key}",
                web::get().to(h::change_set_preview_pattern),
            )
            .route(
                "/change-sets/{id}/preview/files/{file}",
                web::get().to(h::change_set_preview_file),
            )
            .route(
                "/change-sets/{id}/preview/routes/{route_id}/trips",
                web::get().to(h::change_set_preview_trips),
            )
            .route(
                "/change-sets/{id}/preview/routes/{route_id}/variants",
                web::get().to(h::change_set_preview_route_variants),
            )
            .route(
                "/change-sets/{id}/preview/routes/{route_id}/stages",
                web::get().to(h::change_set_preview_route_stages),
            )
            .route(
                "/change-sets/{id}/preview/stages/{stage_id}",
                web::get().to(h::change_set_preview_stage),
            )
            .route(
                "/change-sets/{id}/preview/stages/{stage_id}/similar",
                web::get().to(h::change_set_preview_stage_similar),
            )
            .route(
                "/change-sets/{id}/preview/stages/{stage_id}/merge",
                web::get().to(h::change_set_preview_stage_merge),
            )
            .route("/change-sets/{id}/submit", web::post().to(h::submit))
            .route("/change-sets/{id}/reopen", web::post().to(h::reopen))
            .route("/change-sets/{id}/approve", web::post().to(h::approve))
            .route("/change-sets/{id}/reject", web::post().to(h::reject))
            .route("/change-sets/{id}/commit", web::post().to(h::commit))
            .route("/change-sets/{id}/discard", web::post().to(h::discard))
            .route("/change-sets/{id}/bulk", web::post().to(h::bulk_import))
            // station proposals
            .route(
                "/feeds/{gtfs_id}/station-proposals",
                web::get().to(h::station_proposals),
            )
            .route(
                "/feeds/{gtfs_id}/station-proposals/summary",
                web::get().to(h::station_proposal_summary),
            )
            .route(
                "/feeds/{gtfs_id}/station-proposals/approve",
                web::post().to(h::station_proposals_approve),
            )
            .route(
                "/station-proposals/{id}",
                web::get().to(h::station_proposal),
            )
            .route(
                "/station-proposals/{id}/approve",
                web::post().to(h::station_proposal_approve),
            )
            .route(
                "/station-proposals/{id}/reject",
                web::post().to(h::station_proposal_reject),
            )
            .route(
                "/station-proposals/{id}/reopen",
                web::post().to(h::station_proposal_reopen),
            )
            // coordinate reviews
            .route(
                "/feeds/{gtfs_id}/position-reviews",
                web::get().to(h::position_reviews),
            )
            .route(
                "/feeds/{gtfs_id}/position-reviews/summary",
                web::get().to(h::position_review_summary),
            )
            .route("/position-reviews/{id}", web::get().to(h::position_review))
            .route(
                "/position-reviews/{id}/move",
                web::post().to(h::position_review_move),
            )
            .route(
                "/position-reviews/{id}/split",
                web::post().to(h::position_review_split),
            )
            .route(
                "/position-reviews/{id}/merge",
                web::post().to(h::position_review_merge),
            )
            .route(
                "/position-reviews/{id}/confirm",
                web::post().to(h::position_review_confirm),
            )
            .route(
                "/position-reviews/{id}/reopen",
                web::post().to(h::position_review_reopen),
            )
            .route(
                "/feeds/{gtfs_id}/stage-reviews",
                web::get().to(h::stage_reviews),
            )
            .route(
                "/feeds/{gtfs_id}/stage-reviews/summary",
                web::get().to(h::stage_review_summary),
            )
            .route("/stage-reviews/{id}", web::get().to(h::stage_review))
            .route(
                "/stage-reviews/{id}/close",
                web::post().to(h::stage_review_close),
            )
            .route(
                "/stage-reviews/{id}/reopen",
                web::post().to(h::stage_review_reopen),
            )
            .route(
                "/feeds/{gtfs_id}/route-issues",
                web::get().to(h::route_issues),
            )
            .route(
                "/feeds/{gtfs_id}/route-issues/summary",
                web::get().to(h::route_issue_summary),
            )
            .route("/route-issues/{id}", web::get().to(h::route_issue))
            .route(
                "/route-issues/{id}/close",
                web::post().to(h::route_issue_close),
            )
            .route(
                "/route-issues/{id}/reopen",
                web::post().to(h::route_issue_reopen),
            )
            // cache state and webhooks
            .route(
                "/feeds/{gtfs_id}/cache-state",
                web::get().to(h::cache_state),
            )
            .route("/webhook-settings", web::get().to(h::webhook_settings))
            .route(
                "/webhook-settings",
                web::put().to(h::webhook_settings_update),
            )
            .route("/feeds/{gtfs_id}/webhooks", web::get().to(h::webhook_list))
            .route(
                "/feeds/{gtfs_id}/webhooks",
                web::post().to(h::webhook_create),
            )
            .route(
                "/feeds/{gtfs_id}/webhook-deliveries",
                web::get().to(h::webhook_deliveries),
            )
            .route("/webhooks/{id}", web::patch().to(h::webhook_update))
            .route("/webhooks/{id}", web::delete().to(h::webhook_delete))
            .route("/webhooks/{id}/test", web::post().to(h::webhook_test))
            .route("/feeds/{gtfs_id}/release", web::post().to(h::feed_release))
            // admin
            .route("/users", web::get().to(h::users))
            .route("/users", web::post().to(h::user_create))
            .route("/users/{user_id}", web::patch().to(h::user_update))
            .route(
                "/users/{user_id}/reset-totp",
                web::post().to(h::user_reset_totp),
            )
            .route(
                "/users/{user_id}/feeds/{gtfs_id}",
                web::put().to(h::user_feed_put),
            )
            .route(
                "/users/{user_id}/feeds/{gtfs_id}",
                web::delete().to(h::user_feed_delete),
            )
            .default_service(web::to(h::not_found)),
    );
}

#[cfg(test)]
mod tests {
    use crate::environment::read_dhall_config;

    #[test]
    fn existing_configs_parse_with_the_editor_off() {
        let cfg =
            read_dhall_config("./dhall-configs/dev/gtfs_in_memory_server_rust.dhall").unwrap();
        assert!(!cfg.gtfs_editor_enabled);
        assert!(cfg.gtfs_editor_bootstrap_admins.is_empty());
        assert!(cfg.gtfs_editor_totp_key.is_none());
    }

    #[test]
    fn editor_fields_parse_when_set() {
        let dev =
            std::fs::canonicalize("./dhall-configs/dev/gtfs_in_memory_server_rust.dhall").unwrap();
        let dir =
            std::env::temp_dir().join(format!("editor-dhall-{}", super::crypto::random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("editor.dhall");
        std::fs::write(
            &path,
            format!(
                "{} // {{ gtfs_editor_enabled = True, \
                   gtfs_editor_pomerium_jwks_url = Some \"https://authenticate.example/.well-known/pomerium/jwks.json\", \
                   gtfs_editor_audience = Some \"gtfs.sso.example\", \
                   gtfs_editor_bootstrap_admins = [\"ops@example.com\"], \
                   gtfs_editor_totp_key = Some \"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\", \
                   gtfs_editor_session_hours = Some 8, \
                   gtfs_editor_ui_dir = Some \"./editor-ui\" }}",
                dev.display()
            ),
        )
        .unwrap();
        let cfg = read_dhall_config(path.to_str().unwrap()).unwrap();
        assert!(cfg.gtfs_editor_enabled);
        assert_eq!(cfg.gtfs_editor_bootstrap_admins, vec!["ops@example.com"]);
        assert_eq!(cfg.gtfs_editor_session_hours, Some(8));
        assert_eq!(
            cfg.gtfs_editor_audience.as_deref(),
            Some("gtfs.sso.example")
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_gps_block_is_off_in_dev_and_parses_when_set() {
        let cfg =
            read_dhall_config("./dhall-configs/dev/gtfs_in_memory_server_rust.dhall").unwrap();
        assert!(cfg.gtfs_gps.is_none());
        let dev =
            std::fs::canonicalize("./dhall-configs/dev/gtfs_in_memory_server_rust.dhall").unwrap();
        let dir = std::env::temp_dir().join(format!("gps-dhall-{}", super::crypto::random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gps.dhall");
        std::fs::write(
            &path,
            format!(
                "{} // {{ gtfs_gps = Some {{ url = \"https://ch.example:8443\", user = \"reader\" }}, \
                   gtfs_gps_clickhouse_password = Some \"pw\" }}",
                dev.display()
            ),
        )
        .unwrap();
        let cfg = read_dhall_config(path.to_str().unwrap()).unwrap();
        let gps = cfg.gtfs_gps.clone().unwrap();
        assert_eq!(gps.url, "https://ch.example:8443");
        assert!(gps.table.is_none() && gps.days.is_none() && gps.feeds.is_none());
        let s =
            super::gps_line::settings_from_config(&gps, cfg.gtfs_gps_clickhouse_password.clone());
        assert_eq!(s.table, super::gps_line::DEFAULT_TABLE);
        assert_eq!(s.days, 7);
        assert_eq!(s.feeds, vec!["chennai_bus".to_string()]);
        assert_eq!(s.page_rows, 100);
        assert_eq!(s.enough_bus_days, 12);
        // inside the 30 s the load balancer in front of the editor waits
        assert_eq!(s.timeout, std::time::Duration::from_secs(25));
        assert_eq!(s.bus_days_budget, std::time::Duration::from_secs(12));
        assert_eq!(s.osrm_reserve, std::time::Duration::from_secs(5));
        assert_eq!(s.clickhouse.max_concurrent, 3);
        // a timeout past what the load balancer in front allows is held under it
        let mut long = gps.clone();
        long.timeout_seconds = Some(300);
        long.enough_bus_days = Some(500);
        let l = super::gps_line::settings_from_config(&long, None);
        assert_eq!(l.timeout, std::time::Duration::from_secs(27));
        assert_eq!(l.enough_bus_days, l.max_bus_days);
        assert!(super::gps_line::GpsLine::new(s).is_ok());
        std::fs::remove_dir_all(dir).ok();
    }
}
