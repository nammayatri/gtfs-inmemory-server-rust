use actix_web::{web, App, HttpServer};
use gtfs_routes_service::{
    environment,
    handlers::routes,
    middleware::*,
    swagger::ApiDoc,
    tools::{dhall::decrypt_dhall_imports, prometheus::prometheus_metrics},
};
use shared::tools::logger::setup_tracing;
use std::{env, net::Ipv4Addr};
use tracing::{error, info};
use tracing_actix_web::TracingLogger;
use utoipa::OpenApi;
use utoipa_swagger_ui::{Config, SwaggerUi};

#[actix_web::main]
async fn main() -> anyhow::Result<()> {
    // Load configuration from Dhall
    let dhall_config_path = env::var("DHALL_CONFIG")
        .unwrap_or_else(|_| "./dhall-configs/dev/gtfs_in_memory_server_rust.dhall".to_string());
    if let Err(err) = decrypt_dhall_imports(&dhall_config_path).await {
        println!("Dhall Secrets Decryption Error: {}", err);
        std::process::exit(1);
    }
    let app_config = environment::read_dhall_config(&dhall_config_path).unwrap_or_else(|err| {
        println!("Dhall Config Reading Error: {}", err);
        std::process::exit(1);
    });
    info!("Configuration loaded successfully from Dhall");

    let _guard = setup_tracing(app_config.logger_cfg);

    gtfs_routes_service::services::operator::init_operator_gtfs_ids(
        app_config.operator_gtfs_ids.clone(),
        app_config.internal_only_gtfs_ids.clone(),
        app_config.external_only_gtfs_ids.clone(),
    );

    // Build-snapshot mode (image-build time): serialize preprocessed data to snapshot.bin and exit.
    if env::args().any(|a| a == "--build-snapshot") {
        use gtfs_routes_service::services::gtfs_service::GTFSService;
        let service = GTFSService::new(app_config.clone()).await?;
        let path = service.build_snapshot().await?;
        info!("Snapshot build complete: {}", path.display());
        return Ok(());
    }

    // The weekly GPS polyline sync as its own process (the Kubernetes CronJob)
    if env::args().any(|a| a == "--gps-polyline-sync") {
        gtfs_routes_service::editor::gps_polyline_sync::run_job(&app_config)
            .await
            .map_err(anyhow::Error::msg)?;
        return Ok(());
    }

    // Drafts from a plan another job worked out (docs/gtfs-editor.md section 37)
    let args: Vec<String> = env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--draft-from-plan") {
        let (Some(plan), Some(out)) = (args.get(i + 1), args.get(i + 2)) else {
            anyhow::bail!("usage: --draft-from-plan <plan.json> <drafts.json>");
        };
        gtfs_routes_service::editor::plan_draft::run_job(&app_config, plan, out)
            .await
            .map_err(anyhow::Error::msg)?;
        return Ok(());
    }

    // Master to prod without a person moving the file (docs/gtfs-editor.md section 38)
    if let Some(i) = args.iter().position(|a| a == "--export-migration") {
        let (Some(g), Some(scopes), Some(zip), Some(out)) = (
            args.get(i + 1),
            args.get(i + 2),
            args.get(i + 3),
            args.get(i + 4),
        ) else {
            anyhow::bail!(
                "usage: --export-migration <feed> <scopes> <out.zip> <out.json> [version you have]"
            );
        };
        let have = args.get(i + 5).map(String::as_str);
        gtfs_routes_service::editor::migration_job::export_job(
            &app_config,
            g,
            scopes,
            have,
            zip,
            out,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--import-migration") {
        let (Some(g), Some(zip), Some(out)) = (args.get(i + 1), args.get(i + 2), args.get(i + 3))
        else {
            anyhow::bail!("usage: --import-migration <feed> <in.zip> <out.json>");
        };
        gtfs_routes_service::editor::migration_job::import_job(&app_config, g, zip, out)
            .await
            .map_err(anyhow::Error::msg)?;
        return Ok(());
    }

    // Create application state
    let port = app_config.port;
    let polling_enabled = app_config.polling_enabled;
    let repeater_lookahead_days = app_config.repeater_lookahead_days;
    let repeater_tick_interval_secs = app_config.repeater_tick_interval_secs;
    let repeater_min_run_interval_secs = app_config.repeater_min_run_interval_secs;
    let repeater_stuck_lock_timeout_secs = app_config.repeater_stuck_lock_timeout_secs;
    let editor_state = gtfs_routes_service::editor::EditorState::init(&app_config).await;
    let app_state = environment::AppState::new(app_config).await?;

    let warm = async {
        tokio::join!(
            app_state.db_vehicle_reader.warm_schedule_snapshot(),
            app_state
                .db_vehicle_reader_internal
                .warm_schedule_snapshots(),
        )
    };
    if tokio::time::timeout(std::time::Duration::from_secs(10), warm)
        .await
        .is_err()
    {
        error!("schedule snapshots not warmed within 10s, they load on first request");
    }

    app_state.route_service_tiers.clone().spawn_refresh(
        app_state.db_vehicle_reader.clone(),
        app_state.db_vehicle_reader_internal.clone(),
        app_state.gtfs_service.clone(),
        app_state.config.route_service_tiers_window_days,
    );

    // Start background polling task if enabled
    if polling_enabled {
        let gtfs_service_clone = app_state.gtfs_service.clone();
        tokio::spawn(async move {
            if let Err(e) = gtfs_service_clone.start_polling().await {
                error!("Polling task failed: {}", e);
            }
        });
    }

    // Reload DB-backed feeds when an editor commit moves gtfs_feed.version
    // (and measure their stops off their routes' lines, in the same poll)
    if app_state.gtfs_service.has_db_feeds() {
        let gtfs_service_clone = app_state.gtfs_service.clone();
        tokio::spawn(async move {
            gtfs_service_clone.start_db_version_polling().await;
        });
    }

    // Start background task to update CHALO vehicle cache every 10 seconds
    let chalo_cache_clone = app_state.chalo_vehicle_cache.clone();
    tokio::spawn(async move {
        chalo_cache_clone.start_background_update_task().await;
    });

    // Start background task to periodically refresh OSRTC station list
    if let Some(osrtc_cache) = app_state.osrtc_cache.clone() {
        tokio::spawn(async move {
            osrtc_cache.start_background_refresh_task().await;
        });
    }

    // Safety net: trip rows for waybills that went online without creating them.
    let trip_rows_reader = app_state.db_vehicle_reader_internal.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
        loop {
            tick.tick().await;
            let dates =
                gtfs_routes_service::services::trip_actuals::ist_duty_dates(chrono::Utc::now());
            match trip_rows_reader
                .create_missing_trip_actual_rows(&dates)
                .await
            {
                Ok(0) => {}
                Ok(n) => info!("trip actuals catch-up tried {n} waybills without trip rows"),
                Err(e) => error!("trip actuals catch-up failed: {e}"),
            }
        }
    });

    // Waybill repeater reconciler: safety net for the operators in
    // REPEATER_AUTOMATION_ENABLED_GTFS_IDS (empty by default). See operator.rs.
    let operator_service_clone = app_state.operator_service.clone();
    tokio::spawn(async move {
        gtfs_routes_service::services::operator::run_repeater_reconciler_tick(
            operator_service_clone,
            repeater_lookahead_days,
            repeater_tick_interval_secs,
            repeater_min_run_interval_secs,
            repeater_stuck_lock_timeout_secs,
        )
        .await;
    });

    // Keep the service-hopper indexes in step with the GTFS feed.
    //
    // The initial load happens in AppState::new. The Nandi preprocessor writes
    // metro_hops.json in the same run that produces the rest of the
    // preprocessed data, so a GTFS refresh is the signal that a newer artifact
    // may be on disk — watch the update timestamp and re-read when it moves.
    // Readers pick up the new indexes through a single atomic swap.
    if polling_enabled {
        let hopper_state = app_state.clone();
        tokio::spawn(async move {
            let mut seen = hopper_state.gtfs_service.last_updated_at().await;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let latest = hopper_state.gtfs_service.last_updated_at().await;
                if latest != seen {
                    seen = latest;
                    info!("GTFS data refreshed; reloading service hopper indexes");
                    hopper_state.rebuild_service_hopper();
                }
            }
        });
    }

    let prometheus = prometheus_metrics();

    let openapi = ApiDoc::openapi();

    // Create and run the web server with performance optimizations
    HttpServer::new(move || {
        App::new()
            .app_data(web::Data::new(app_state.clone()))
            .wrap(IncomingRequestMetrics)
            .wrap(TracingLogger::<DomainRootSpanBuilder>::new())
            .wrap(prometheus.clone())
            .service(
                // The spec is *served* at the app-relative "/api-docs/openapi.json", but the
                // frontend is told to *fetch* it via a relative "../api-docs/openapi.json".
                // The browser resolves that against whatever subpath the UI is actually
                // mounted under (e.g. "/gtfs-inmem/swagger-ui/" behind the reverse proxy ->
                // "/gtfs-inmem/api-docs/openapi.json"), so no prefix has to be hardcoded and
                // it still works when served at the root. See Config::new docs: it only
                // changes the fetch URL, not where SwaggerUi::url exposes the document.
                SwaggerUi::new("/swagger-ui/{_:.*}")
                    .url("/api-docs/openapi.json", openapi.clone())
                    .config(Config::new(["../api-docs/openapi.json"])),
            )
            .configure(|cfg| gtfs_routes_service::editor::configure(cfg, editor_state.clone()))
            .configure(routes::create_routes)
    })
    .bind((Ipv4Addr::UNSPECIFIED, port))?
    .workers(num_cpus::get())
    .run()
    .await?;

    Ok(())
}
