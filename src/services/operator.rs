use async_trait::async_trait;
use serde_json::Value;
use sqlx::postgres::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::models::{
    repeat_statuses, IdValue, RepeatWalkEntry, ScheduleTripRepeatConfig, ServiceTierType,
    VehicleVariant,
};
use crate::services::field_generator;
use crate::tools::error::{AppError, AppResult};
use chrono::{DateTime, Datelike, NaiveDate, Utc};

pub fn shift_types() -> Vec<&'static str> {
    vec![
        "am",
        "pm",
        "full-shift",
        "pm-night",
        "pm-am",
        "night-halt",
        "general-shift",
    ]
}

pub fn day_types() -> Vec<&'static str> {
    vec!["weekdays", "weekend", "alldays"]
}

pub fn trip_types() -> Vec<&'static str> {
    vec!["cut-trip", "regular-trip", "dead-trip"]
}

pub fn break_types() -> Vec<&'static str> {
    vec!["no-break", "food-break", "tea-break"]
}

pub fn waybill_statuses() -> Vec<&'static str> {
    vec![
        "online",
        "upcoming",
        "new",
        "processed",
        "audited",
        "closed",
    ]
}

const DEFAULT_SUPPORTED_OPERATOR_GTFS_IDS: &[&str] = &["chennai_bus", "kolkata_bus", "patna_bus"];

struct OperatorGtfsIds {
    supported: Vec<String>,
    internal_only: Vec<String>,
    external_only: Vec<String>,
}

static OPERATOR_GTFS_IDS: std::sync::OnceLock<OperatorGtfsIds> = std::sync::OnceLock::new();

fn owned(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

pub fn init_operator_gtfs_ids(
    supported: Option<Vec<String>>,
    internal_only: Option<Vec<String>>,
    external_only: Option<Vec<String>>,
) {
    let ids = OperatorGtfsIds {
        supported: supported.unwrap_or_else(|| owned(DEFAULT_SUPPORTED_OPERATOR_GTFS_IDS)),
        internal_only: internal_only.unwrap_or_else(|| owned(DEFAULT_INTERNAL_ONLY_GTFS_IDS)),
        external_only: external_only.unwrap_or_else(|| owned(DEFAULT_EXTERNAL_ONLY_GTFS_IDS)),
    };
    info!(
        "operator gtfs ids: supported={:?} internal_only={:?} external_only={:?}",
        ids.supported, ids.internal_only, ids.external_only
    );
    if OPERATOR_GTFS_IDS.set(ids).is_err() {
        warn!("operator gtfs ids were already initialised; the configured lists are ignored");
    }
}

fn operator_gtfs_ids() -> &'static OperatorGtfsIds {
    OPERATOR_GTFS_IDS.get_or_init(|| OperatorGtfsIds {
        supported: owned(DEFAULT_SUPPORTED_OPERATOR_GTFS_IDS),
        internal_only: owned(DEFAULT_INTERNAL_ONLY_GTFS_IDS),
        external_only: owned(DEFAULT_EXTERNAL_ONLY_GTFS_IDS),
    })
}

pub fn supported_operator_gtfs_ids() -> &'static [String] {
    &operator_gtfs_ids().supported
}

pub fn is_supported_operator_gtfs_id(gtfs_id: &str) -> bool {
    operator_gtfs_ids().supported.iter().any(|id| id == gtfs_id)
}

pub fn is_internal_only_gtfs_id(gtfs_id: &str) -> bool {
    operator_gtfs_ids()
        .internal_only
        .iter()
        .any(|id| id == gtfs_id)
}

pub fn is_external_only_gtfs_id(gtfs_id: &str) -> bool {
    operator_gtfs_ids()
        .external_only
        .iter()
        .any(|id| id == gtfs_id)
}

/// Master switch for the waybill repeater's automatic behaviours: auto-close on last trip,
/// the go-online fallback in resolve_waybill, successor-creation on close, and the reconciler
/// tick. Empty by default -- none of this fires for any operator until explicitly opted in here,
/// since all four touch waybill status directly and that feeds CUMTA-style settlement. Adding a
/// gtfs_id here requires a code change and a deploy, deliberately -- this is a rollout control,
/// not something meant to be toggled casually.
pub const REPEATER_AUTOMATION_ENABLED_GTFS_IDS: &[&str] = &["kolkata_bus"];

pub fn repeater_automation_enabled(gtfs_id: &str) -> bool {
    REPEATER_AUTOMATION_ENABLED_GTFS_IDS.contains(&gtfs_id)
}

/// Background safety net for the waybill repeater: periodically fills any missing occurrence for
/// every gtfs_id in REPEATER_AUTOMATION_ENABLED_GTFS_IDS, purely by calendar date -- it does not
/// care whether the prior occurrence's close (and the successor that should have triggered) ever
/// actually happened. Reuses generate_waybill_repeats, the exact same path a manual dashboard
/// generate call uses, so there is exactly one way waybills ever get created here, not two that
/// could drift apart.
pub async fn run_repeater_reconciler_tick(
    operator_service: Arc<dyn OperatorService>,
    lookahead_days: i64,
    tick_interval_secs: u64,
    min_run_interval_secs: i64,
    stuck_lock_timeout_secs: i64,
) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(tick_interval_secs));
    interval.tick().await; // discard the immediate first tick, matching the OSRTC cache pattern
    loop {
        interval.tick().await;
        if REPEATER_AUTOMATION_ENABLED_GTFS_IDS.is_empty() {
            continue;
        }
        let Some(pool) = operator_service.pool() else {
            continue; // mock/no-DB mode: nothing to reconcile
        };

        // Lease claim: a single auto-committed UPDATE, not a held transaction or advisory lock.
        // The WHERE clause is a compare-and-swap enforced by Postgres's own row lock on this
        // single-row table -- two pods racing here can't both match, so this alone is the entire
        // mutual-exclusion mechanism. It succeeds only when a run is actually due (last_run_at
        // unset or stale) AND nobody else currently holds a live claim (never claimed, the last
        // claim already finished, or the last claim is old enough to count as abandoned --
        // a crashed pod or panicked task that never got to write last_run_at).
        let claimed_at: Option<DateTime<Utc>> = match sqlx::query_scalar(
            "UPDATE public.repeater_reconciler_state
             SET lock_acquired_at = now()
             WHERE (last_run_at IS NULL OR now() - last_run_at >= $1 * INTERVAL '1 second')
               AND (lock_acquired_at IS NULL
                    OR last_run_at > lock_acquired_at
                    OR now() - lock_acquired_at > $2 * INTERVAL '1 second')
             RETURNING lock_acquired_at",
        )
        .bind(min_run_interval_secs)
        .bind(stuck_lock_timeout_secs)
        .fetch_optional(pool)
        .await
        {
            Ok(v) => v,
            Err(e) => {
                error!("repeater reconciler: could not claim the lease: {}", e);
                continue;
            }
        };
        let Some(claimed_at) = claimed_at else {
            continue; // not due yet, or another replica already holds a live claim
        };

        let today = crate::services::service_hopper::today_ist();
        let to = today + chrono::Duration::days(lookahead_days);
        for gtfs_id in REPEATER_AUTOMATION_ENABLED_GTFS_IDS {
            match operator_service
                .generate_waybill_repeats(gtfs_id, today, to, None)
                .await
            {
                Ok(entries) => {
                    let created = entries.iter().filter(|e| e.verdict == "created").count();
                    if created > 0 {
                        info!(
                            "repeater reconciler: created {} waybill(s) for gtfs_id={}",
                            created, gtfs_id
                        );
                    }
                }
                Err(e) => {
                    error!(
                        "repeater reconciler: generate failed for gtfs_id={}: {}",
                        gtfs_id, e
                    );
                }
            }
        }

        // Fenced on the exact claim made above: if this run's lease expired and got reclaimed by
        // another replica while this one was still (slowly) working, lock_acquired_at no longer
        // equals `claimed_at` and this matches zero rows -- it can't stomp on the new claimant.
        if let Err(e) = sqlx::query(
            "UPDATE public.repeater_reconciler_state SET last_run_at = now()
             WHERE lock_acquired_at = $1",
        )
        .bind(claimed_at)
        .execute(pool)
        .await
        {
            error!("repeater reconciler: could not record last_run_at: {}", e);
        }
    }
}

/// gtfs_ids that should only use the internal reader (no external fetch)
const DEFAULT_INTERNAL_ONLY_GTFS_IDS: &[&str] = &["kolkata_bus", "patna_bus"];

/// gtfs_ids that should only use the external reader (no internal fetch)
const DEFAULT_EXTERNAL_ONLY_GTFS_IDS: &[&str] = &[];

pub const MAX_QUERY_LIMIT: i64 = 1000;
pub const MAX_QUERY_FILTERS: usize = 5;
pub const MAX_UPSERT_BATCH_SIZE: usize = 500;

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct QueryBody {
    pub filters: Vec<Vec<String>>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub fn table_columns(table: &str) -> Option<&'static [&'static str]> {
    match table {
        "route_internal" => Some(&[
            "route_id",
            "created_at",
            "description",
            "route_direction",
            "route_group",
            "route_name",
            "route_number",
            "route_string",
            "route_type_id",
            "status",
            "updated_at",
            "via",
            "bus_service_type_id",
            "end_point_id",
            "start_point_id",
            "route_distance",
            "encoded_polyline",
            "route_tag",
            "gtfs_id",
        ]),
        "route_point_internal" => Some(&[
            "route_points_id",
            "created_at",
            "deleted",
            "fare_stage",
            "point_status",
            "route_order",
            "stage_no",
            "stage_name",
            "stop_type",
            "is_visible",
            "sub_stage",
            "travel_distance",
            "travel_time",
            "updated_at",
            "bus_stop_id",
            "route_id",
            "gtfs_id",
        ]),
        "bus_schedule_internal" => Some(&[
            "schedule_id",
            "created_at",
            "deleted",
            "effective_from",
            "effective_till",
            "route_code",
            "schedule_number",
            "service_code",
            "service_type_code",
            "schedule_type_code",
            "status",
            "updated_at",
            "entity_id",
            "route_id",
            "service_type_id",
            "schedule_type_id",
            "gtfs_id",
        ]),
        "bus_schedule_trip_internal" => Some(&[
            "schedule_trip_id",
            "created_at",
            "deleted",
            "effective_end_date",
            "effective_start_date",
            "no_trip",
            "schedule_number_name",
            "start_time",
            "status",
            "updated_at",
            "calendar_id",
            "schedule_id",
            "gtfs_id",
        ]),
        "bus_schedule_trip_detail_internal" => Some(&[
            "schedule_trip_detail_id",
            "break_time",
            "break_type",
            "created_at",
            "deleted",
            "distance",
            "end_time",
            "org_name",
            "running_time",
            "schedule_number",
            "shift_day_name",
            "shift_type_name",
            "start_time",
            "trip_number",
            "trip_order",
            "trip_type",
            "updated_at",
            "calendar_id",
            "route_number_id",
            "schedule_trip_id",
            "is_active_trip",
            "trip_end_time",
            "trip_start_time",
            "sync_end_time",
            "sync_start_time",
            "status",
            "gtfs_id",
        ]),
        "bus_schedule_trip_flexi_internal" => Some(&[
            "schedule_trip_flexi_id",
            "break_time",
            "break_type",
            "created_at",
            "deleted",
            "distance",
            "end_time",
            "org_name",
            "running_time",
            "schedule_number",
            "shift_day_name",
            "shift_type_name",
            "start_time",
            "trip_number",
            "trip_order",
            "trip_type",
            "updated_at",
            "calendar_id",
            "route_number_id",
            "schedule_trip_id",
            "waybill_id",
            "is_active_trip",
            "trip_end_time",
            "trip_start_time",
            "sync_end_time",
            "sync_start_time",
            "gtfs_id",
        ]),
        "service_type_internal" => Some(&[
            "service_type_id",
            "abbreviation",
            "created_at",
            "deleted",
            "service_type_code",
            "service_type_name",
            "status",
            "ticket_footer",
            "ticket_footer_local_lang",
            "updated_at",
            "gtfs_id",
        ]),
        "stop_internal" => Some(&[
            "bus_stop_id",
            "bus_stop_code",
            "bus_stop_name",
            "bus_stop_name_local_lang",
            "created_at",
            "deleted",
            "description",
            "fare_stage",
            "landmark",
            "latitude_current",
            "longitude_current",
            "route_status",
            "status",
            "source",
            "stop_direction",
            "stop_group_id",
            "stop_type_id",
            "sub_stage",
            "toll_fee",
            "toll_zone",
            "updated_at",
            "gtfs_id",
        ]),
        "designations_internal" => Some(&[
            "designation_id",
            "created_at",
            "deleted",
            "designation_name",
            "designation_remark",
            "designation_status",
            "is_default",
            "updated_at",
            "gtfs_id",
        ]),
        "employees_internal" => Some(&[
            "emp_id",
            "address",
            "basic_amount",
            "created_at",
            "da_amount",
            "dob",
            "deleted",
            "driving_license_expiry",
            "driving_license_number",
            "email",
            "father_name",
            "first_name",
            "gender",
            "last_name",
            "mobile_no",
            "status",
            "token_no",
            "updated_at",
            "week_off",
            "department_id",
            "designation_id",
            "entity_id",
            "organization_id",
            "gtfs_id",
        ]),
        "entities_internal" => Some(&[
            "entity_id",
            "created_at",
            "deleted",
            "entity_address",
            "entity_contact",
            "entity_email",
            "entity_name",
            "entity_name_local_lang",
            "entity_remark",
            "entity_status",
            "updated_at",
            "organization_id",
            "gtfs_id",
        ]),
        "vehicles_internal" => Some(&[
            "vehicle_id",
            "created_at",
            "deleted",
            "fleet_no",
            "tag_number",
            "status",
            "updated_at",
            "vehicle_no",
            "bus_service_type_id",
            "entity_id",
            "organization_id",
            "gtfs_id",
        ]),
        "waybill_device_internal" => Some(&[
            "waybill_device_id",
            "created_at",
            "deleted",
            "device_serial_no",
            "is_audited",
            "is_primary",
            "is_uploaded",
            "updated_at",
            "waybill_id",
            "gtfs_id",
        ]),
        "fleet_etm_mapping_internal" => Some(&[
            "fleet_etm_mapping_id",
            "vehicle_no",
            "gtfs_id",
            "etm_serial_no",
            "created_at",
            "updated_at",
            "deleted",
        ]),
        "fleet_obu_mapping_internal" => Some(&[
            "fleet_obu_mapping_id",
            "vehicle_no",
            "gtfs_id",
            "obu_id",
            "created_at",
            "updated_at",
            "deleted",
        ]),
        "waybills_internal" => Some(&[
            "waybill_id",
            "audited_date",
            "bag_master",
            "challan_no",
            "conductor_name",
            "conductor_token_no",
            "created_at",
            "dc_name",
            "dc_token_no",
            "deleted",
            "driver_name",
            "driver_token_no",
            "duty_date",
            "device_serial_number",
            "is_flexi",
            "no_of_device",
            "schedule_id",
            "schedule_no",
            "schedule_trip_name",
            "schedule_type",
            "service_type",
            "schedule_start_time",
            "status",
            "updated_at",
            "vehicle_no",
            "waybill_no",
            "entity_id",
            "schedule_trip_id",
            "service_type_id",
            "shift_type_id",
            "tablet_id",
            "gtfs_id",
        ]),
        "bus_shift_type_internal" => Some(&[
            "shift_type_id",
            "shift_type_code",
            "description",
            "gtfs_id",
            "deleted",
            "created_at",
            "updated_at",
        ]),
        "bus_schedule_type_internal" => Some(&[
            "schedule_type_id",
            "schedule_type_code",
            "schedule_type_name",
            "gtfs_id",
            "deleted",
            "created_at",
            "updated_at",
        ]),
        "vehicle_tag_internal" => Some(&[
            "vehicle_tag_id",
            "gtfs_id",
            "tag",
            "deleted",
            "created_at",
            "updated_at",
        ]),
        _ => None,
    }
}

pub fn table_pk(table: &str) -> Option<&'static str> {
    match table {
        "route_internal" => Some("route_id"),
        "route_point_internal" => Some("route_points_id"),
        "bus_schedule_internal" => Some("schedule_id"),
        "bus_schedule_trip_internal" => Some("schedule_trip_id"),
        "bus_schedule_trip_detail_internal" => Some("schedule_trip_detail_id"),
        "bus_schedule_trip_flexi_internal" => Some("schedule_trip_flexi_id"),
        "service_type_internal" => Some("service_type_id"),
        "stop_internal" => Some("bus_stop_id"),
        "designations_internal" => Some("designation_id"),
        "employees_internal" => Some("emp_id"),
        "entities_internal" => Some("entity_id"),
        "vehicles_internal" => Some("vehicle_id"),
        "waybill_device_internal" => Some("waybill_device_id"),
        "fleet_etm_mapping_internal" => Some("fleet_etm_mapping_id"),
        "fleet_obu_mapping_internal" => Some("fleet_obu_mapping_id"),
        "waybills_internal" => Some("waybill_id"),
        "bus_shift_type_internal" => Some("shift_type_id"),
        "bus_schedule_type_internal" => Some("schedule_type_id"),
        "vehicle_tag_internal" => Some("vehicle_tag_id"),
        _ => None,
    }
}

fn allowed_tables() -> &'static [&'static str] {
    &[
        "route_internal",
        "route_point_internal",
        "bus_schedule_internal",
        "bus_schedule_trip_internal",
        "bus_schedule_trip_detail_internal",
        "bus_schedule_trip_flexi_internal",
        "service_type_internal",
        "stop_internal",
        "designations_internal",
        "employees_internal",
        "entities_internal",
        "vehicles_internal",
        "waybill_device_internal",
        "fleet_etm_mapping_internal",
        "fleet_obu_mapping_internal",
        "waybills_internal",
        "bus_shift_type_internal",
        "bus_schedule_type_internal",
        "vehicle_tag_internal",
    ]
}

fn validate_column_name(col: &str) -> AppResult<()> {
    if col.is_empty() || col.len() > 64 {
        return Err(AppError::BadRequest(format!(
            "Invalid column name: {}",
            col
        )));
    }
    let mut chars = col.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() && first != '_' {
        return Err(AppError::BadRequest(format!(
            "Invalid column name: {}",
            col
        )));
    }
    for c in chars {
        if !c.is_ascii_alphanumeric() && c != '_' {
            return Err(AppError::BadRequest(format!(
                "Invalid column name: {}",
                col
            )));
        }
    }
    Ok(())
}

/// The master table whose `tag` is stored on vehicles_internal.vehicle_tags, with its in-use predicate.
fn vehicle_tag_master(table: &str) -> Option<&'static str> {
    match table {
        "vehicle_tag_internal" => Some("vehicle_tags @> ARRAY[$2]"),
        _ => None,
    }
}

/// The tags in `tags` that are not an active (`deleted = false`) tag of `table` for `gtfs_id`. Postgres cannot foreign-key
/// array elements, so the vehicle upsert -- the only writer of vehicle_tags -- checks them here.
async fn inactive_vehicle_tags(
    pool: &PgPool,
    table: &str,
    gtfs_id: &str,
    tags: &[String],
) -> AppResult<Vec<String>> {
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let active: HashSet<String> = sqlx::query_scalar::<_, String>(&format!(
        "SELECT tag FROM public.{} WHERE gtfs_id = $1 AND deleted = false AND tag = ANY($2)",
        table
    ))
    .bind(gtfs_id)
    .bind(tags)
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::DbError(format!("inactive_vehicle_tags {}: {}", table, e)))?
    .into_iter()
    .collect();
    Ok(tags
        .iter()
        .filter(|t| !active.contains(*t))
        .cloned()
        .collect())
}

/// Refuses to drop a tag that an active vehicle still carries, so vehicles_internal never points at a dead tag.
async fn ensure_vehicle_tag_unused(
    pool: &PgPool,
    table: &str,
    gtfs_id: &str,
    tag: &str,
) -> AppResult<()> {
    let Some(predicate) = vehicle_tag_master(table) else {
        return Ok(());
    };
    let in_use: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM public.vehicles_internal WHERE deleted = false AND gtfs_id = $1 AND {}",
        predicate
    ))
    .bind(gtfs_id)
    .bind(tag)
    .fetch_one(pool)
    .await
    .map_err(|e| AppError::DbError(format!("ensure_vehicle_tag_unused {}: {}", table, e)))?;
    if in_use > 0 {
        return Err(AppError::BadRequest(format!(
            "{}: tag '{}' is still on {} vehicle(s) of feed {}",
            table, tag, in_use, gtfs_id
        )));
    }
    Ok(())
}

fn validate_table(table: &str) -> AppResult<()> {
    if allowed_tables().contains(&table) {
        Ok(())
    } else {
        Err(AppError::BadRequest(format!("Unknown table: {}", table)))
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct ServiceTypeRow {
    pub service_type_id: IdValue,
    pub service_type_code: Option<String>,
    pub service_type_name: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct RouteRow {
    pub route_id: IdValue,
    pub route_number: Option<String>,
    pub route_name: Option<String>,
    pub route_direction: Option<String>,
    pub start_point_id: Option<IdValue>,
    pub end_point_id: Option<IdValue>,
    pub encoded_polyline: Option<String>,
    pub route_tag: Option<String>,
    pub route_distance: Option<f64>,
}

// ===== Stop & route management (clubber / editor) =====

/// Route point stop types. String values match the `stop_type` column / downstream script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopType {
    StageStop,
    IntermediateStop,
    RouteCorrection,
}

impl StopType {
    pub fn as_str(self) -> &'static str {
        match self {
            StopType::StageStop => "STAGE STOP",
            StopType::IntermediateStop => "INTERMEDIATE STOP",
            StopType::RouteCorrection => "ROUTE CORRECTION",
        }
    }

    /// Parse a `stop_type` value; anything not recognised defaults to INTERMEDIATE STOP.
    pub fn from_opt(s: Option<&str>) -> StopType {
        match s.map(|x| x.trim().to_uppercase()).as_deref() {
            Some("STAGE STOP") => StopType::StageStop,
            Some("ROUTE CORRECTION") => StopType::RouteCorrection,
            _ => StopType::IntermediateStop,
        }
    }
}

#[derive(Debug, serde::Serialize, Clone)]
pub struct StopRouteRef {
    pub route_id: String,
    pub route_number: Option<String>,
}

/// A stop enriched with route count / passing routes / source. Used by search & nearby.
#[derive(Debug, serde::Serialize)]
pub struct EnrichedStop {
    pub stop_id: String,
    pub code: Option<String>,
    pub name: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub source: Option<String>,
    pub status: Option<String>,
    pub route_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routes: Option<Vec<StopRouteRef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
}

/// One stop within a route, joined with stop details (route stops editor + single-route export).
#[derive(Debug, serde::Serialize)]
pub struct RouteStopDetail {
    pub route_point_id: String,
    pub bus_stop_id: String,
    pub stop_name: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub route_order: i64,
    pub stage_no: Option<i64>,
    pub stage_name: Option<String>,
    pub stop_type: Option<String>,
    pub is_visible: Option<bool>,
    pub travel_distance: Option<i64>,
    pub travel_time: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct RouteStopsResponse {
    pub route_id: String,
    pub route_number: Option<String>,
    pub route_name: Option<String>,
    pub encoded_polyline: Option<String>,
    pub stops: Vec<RouteStopDetail>,
}

#[derive(Debug, serde::Serialize)]
pub struct BulkReplaceResult {
    pub rows_affected: u64,
    pub affected_route_ids: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct ReprocessResult {
    pub route_id: String,
    pub stops_renumbered: i64,
    pub stages: i64,
    pub route_name: Option<String>,
    pub polyline: Option<String>,
}

// ----- private FromRow helpers for the SQL above -----

#[derive(sqlx::FromRow)]
struct EnrichedStopRow {
    bus_stop_id: String,
    bus_stop_code: Option<String>,
    bus_stop_name: Option<String>,
    latitude_current: f64,
    longitude_current: f64,
    source: Option<String>,
    status: Option<String>,
    route_count: i64,
    distance_m: Option<f64>,
}

#[derive(sqlx::FromRow)]
struct StopRouteJoinRow {
    bus_stop_id: String,
    route_id: String,
    route_number: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RouteStopJoinRow {
    route_points_id: String,
    bus_stop_id: String,
    stop_name: Option<String>,
    lat: f64,
    lon: f64,
    route_order: i64,
    stage_no: Option<i64>,
    stage_name: Option<String>,
    stop_type: Option<String>,
    is_visible: Option<bool>,
    travel_distance: Option<i64>,
    travel_time: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ReprocessPointRow {
    route_points_id: String,
    stop_type: Option<String>,
    stop_name: Option<String>,
    /// Current stored stage_name — used to detect a user override so reprocess
    /// doesn't clobber a manually-set stage name.
    existing_stage_name: Option<String>,
    lat: f64,
    lon: f64,
}

/// Attach the passing-routes list (when `with_routes`) to a set of enriched-stop rows.
async fn enrich_stops(
    pool: &PgPool,
    gtfs_id: &str,
    rows: Vec<EnrichedStopRow>,
    with_routes: bool,
) -> AppResult<Vec<EnrichedStop>> {
    let routes_map: HashMap<String, Vec<StopRouteRef>> = if with_routes && !rows.is_empty() {
        let ids: Vec<String> = rows.iter().map(|r| r.bus_stop_id.clone()).collect();
        let jr = sqlx::query_as::<_, StopRouteJoinRow>(
            "SELECT DISTINCT rp.bus_stop_id, rp.route_id, r.route_number \
             FROM route_point_internal rp \
             JOIN route_internal r ON r.route_id = rp.route_id AND r.gtfs_id = rp.gtfs_id AND r.deleted = false \
             WHERE rp.gtfs_id = $1 AND rp.deleted = false AND rp.bus_stop_id = ANY($2)",
        )
        .bind(gtfs_id)
        .bind(&ids)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::DbError(format!("enrich_stops routes: {}", e)))?;
        let mut m: HashMap<String, Vec<StopRouteRef>> = HashMap::new();
        for row in jr {
            m.entry(row.bus_stop_id).or_default().push(StopRouteRef {
                route_id: row.route_id,
                route_number: row.route_number,
            });
        }
        m
    } else {
        HashMap::new()
    };

    Ok(rows
        .into_iter()
        .map(|r| {
            let routes = if with_routes {
                Some(routes_map.get(&r.bus_stop_id).cloned().unwrap_or_default())
            } else {
                None
            };
            EnrichedStop {
                stop_id: r.bus_stop_id,
                code: r.bus_stop_code,
                name: r.bus_stop_name,
                lat: r.latitude_current,
                lon: r.longitude_current,
                source: r.source,
                status: r.status,
                route_count: r.route_count,
                routes,
                distance_m: r.distance_m,
            }
        })
        .collect())
}

/// Call OSRM `/route` with all stop coords (lat, lon) → (encoded polyline, per-leg (distance_m, duration_s)).
/// Returns None if `base` is None/empty, fewer than 2 coords, or any request/parse error.
pub(crate) async fn osrm_route(
    base: Option<&str>,
    coords: &[(f64, f64)],
) -> Option<(String, Vec<(f64, f64)>)> {
    let base = base.filter(|s| !s.is_empty())?;
    if coords.len() < 2 {
        return None;
    }
    let coord_str = coords
        .iter()
        .map(|(lat, lon)| format!("{},{}", lon, lat))
        .collect::<Vec<_>>()
        .join(";");
    let url = format!(
        "{}/route/v1/driving/{}?overview=full&geometries=polyline&annotations=distance,duration",
        base.trim_end_matches('/'),
        coord_str
    );
    let json: serde_json::Value = tokio::time::timeout(Duration::from_secs(5), async {
        reqwest::get(&url).await?.json::<serde_json::Value>().await
    })
    .await
    .ok()?
    .ok()?;
    let route0 = json.get("routes")?.as_array()?.first()?;
    let geometry = route0.get("geometry")?.as_str()?.to_string();
    let legs = route0
        .get("legs")?
        .as_array()?
        .iter()
        .map(|l| {
            let d = l.get("distance").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let t = l.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
            (d, t)
        })
        .collect();
    Some((geometry, legs))
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct DepotRow {
    pub entity_id: IdValue,
    pub entity_name: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct ScheduleNumberRow {
    pub schedule_id: IdValue,
    pub schedule_number: Option<String>,
}

/// `#[sqlx(default)]` on the trailing fields lets narrower SELECTs still decode; `skip_serializing_if` drops NULL columns from the JSON so the /fleets response stays additive vs its pre-merge shape.
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone, utoipa::ToSchema)]
pub struct FleetRow {
    pub vehicle_id: String,
    pub vehicle_no: Option<String>,
    pub fleet_no: Option<String>,
    #[sqlx(default)]
    pub tag_number: Option<String>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vehicle_variant: Option<String>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vehicle_tags: Option<Vec<String>>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<serde_json::Value>)]
    pub bus_service_type_id: Option<String>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<serde_json::Value>)]
    pub entity_id: Option<String>,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<serde_json::Value>)]
    pub organization_id: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct EmployeeRow {
    pub emp_id: IdValue,
    pub first_name: String,
    pub last_name: Option<String>,
    pub token_no: Option<String>,
    pub mobile_no: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct TripDetailRow {
    pub schedule_trip_detail_id: IdValue,
    pub trip_number: i32,
    pub trip_order: i32,
    pub trip_type: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub break_time: Option<String>,
    pub break_type: Option<String>,
    pub shift_type_name: Option<String>,
    pub distance: f32,
    pub schedule_trip_id: Option<IdValue>,
    pub is_active_trip: bool,
    pub route_id: Option<IdValue>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct RouteInternal {
    pub route_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub description: Option<String>,
    pub route_direction: Option<String>,
    pub route_group: Option<String>,
    pub route_name: Option<String>,
    pub route_number: Option<String>,
    pub route_string: Option<String>,
    pub route_type_id: IdValue,
    pub status: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub via: Option<String>,
    pub bus_service_type_id: Option<IdValue>,
    pub end_point_id: Option<IdValue>,
    pub start_point_id: Option<IdValue>,
    pub route_distance: Option<f64>,
    pub encoded_polyline: Option<String>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct RoutePointInternal {
    pub route_points_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub fare_stage: Option<String>,
    pub point_status: Option<String>,
    pub route_order: i64,
    pub stage_no: Option<i64>,
    pub stage_name: Option<String>,
    pub stop_type: Option<String>,
    pub is_visible: Option<bool>,
    pub sub_stage: Option<String>,
    pub travel_distance: Option<i64>,
    pub travel_time: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub bus_stop_id: Option<IdValue>,
    pub route_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct BusScheduleInternal {
    pub schedule_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub effective_from: Option<chrono::DateTime<chrono::Utc>>,
    pub effective_till: Option<chrono::DateTime<chrono::Utc>>,
    pub route_code: Option<String>,
    pub schedule_number: Option<String>,
    pub service_code: Option<String>,
    pub service_type_code: Option<String>,
    pub schedule_type_code: Option<String>,
    pub status: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub entity_id: Option<IdValue>,
    pub route_id: Option<IdValue>,
    pub service_type_id: Option<IdValue>,
    pub schedule_type_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct BusScheduleTripInternal {
    pub schedule_trip_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub effective_end_date: Option<chrono::DateTime<chrono::Utc>>,
    pub effective_start_date: Option<chrono::DateTime<chrono::Utc>>,
    pub no_trip: i64,
    pub schedule_number_name: Option<String>,
    pub start_time: Option<String>,
    pub status: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub calendar_id: Option<IdValue>,
    pub schedule_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct BusScheduleTripDetailInternal {
    pub schedule_trip_detail_id: IdValue,
    pub break_time: Option<String>,
    pub break_type: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub distance: f64,
    pub end_time: Option<String>,
    pub org_name: Option<String>,
    pub running_time: Option<String>,
    pub schedule_number: Option<String>,
    pub shift_day_name: Option<String>,
    pub shift_type_name: Option<String>,
    pub start_time: Option<String>,
    pub trip_number: i64,
    pub trip_order: i64,
    pub trip_type: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub calendar_id: Option<IdValue>,
    pub route_number_id: Option<IdValue>,
    pub schedule_trip_id: Option<IdValue>,
    pub is_active_trip: bool,
    pub is_completed: bool,
    pub trip_end_time: Option<i64>,
    pub trip_start_time: Option<i64>,
    pub sync_end_time: Option<i64>,
    pub sync_start_time: Option<i64>,
    pub gtfs_id: String,
    pub status: Option<String>,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct BusScheduleTripFlexiInternal {
    pub schedule_trip_flexi_id: IdValue,
    pub break_time: Option<String>,
    pub break_type: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub distance: f64,
    pub end_time: Option<String>,
    pub org_name: Option<String>,
    pub running_time: Option<String>,
    pub schedule_number: Option<String>,
    pub shift_day_name: Option<String>,
    pub shift_type_name: Option<String>,
    pub start_time: Option<String>,
    pub trip_number: i64,
    pub trip_order: i64,
    pub trip_type: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub calendar_id: Option<IdValue>,
    pub route_number_id: Option<IdValue>,
    pub schedule_trip_id: Option<IdValue>,
    pub waybill_id: Option<IdValue>,
    pub is_active_trip: bool,
    pub trip_end_time: Option<i64>,
    pub trip_start_time: Option<i64>,
    pub sync_end_time: Option<i64>,
    pub sync_start_time: Option<i64>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct ServiceTypeInternal {
    pub service_type_id: IdValue,
    pub abbreviation: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub service_type_code: Option<String>,
    pub service_type_name: Option<String>,
    pub status: Option<String>,
    pub ticket_footer: Option<String>,
    pub ticket_footer_local_lang: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct StopInternal {
    pub bus_stop_id: IdValue,
    pub bus_stop_code: Option<String>,
    pub bus_stop_name: Option<String>,
    pub bus_stop_name_local_lang: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub description: Option<String>,
    pub fare_stage: Option<String>,
    pub landmark: Option<String>,
    pub latitude_current: f64,
    pub longitude_current: f64,
    pub route_status: Option<String>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub stop_direction: Option<String>,
    pub stop_group_id: Option<IdValue>,
    pub stop_type_id: IdValue,
    pub sub_stage: Option<String>,
    pub toll_fee: Option<i64>,
    pub toll_zone: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct DesignationsInternal {
    pub designation_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub designation_name: String,
    pub designation_remark: Option<String>,
    pub designation_status: String,
    pub is_default: i64,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct EmployeesInternal {
    pub emp_id: IdValue,
    pub address: Option<String>,
    pub basic_amount: Option<f64>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub da_amount: Option<f64>,
    pub dob: Option<chrono::NaiveDate>,
    pub deleted: bool,
    pub driving_license_expiry: Option<String>,
    pub driving_license_number: Option<String>,
    pub email: Option<String>,
    pub father_name: Option<String>,
    pub first_name: String,
    pub gender: Option<String>,
    pub last_name: Option<String>,
    pub mobile_no: Option<String>,
    pub status: Option<String>,
    pub token_no: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub week_off: Option<String>,
    pub department_id: Option<IdValue>,
    pub designation_id: Option<IdValue>,
    pub entity_id: Option<IdValue>,
    pub organization_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct EntitiesInternal {
    pub entity_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub entity_address: Option<String>,
    pub entity_contact: Option<String>,
    pub entity_email: Option<String>,
    pub entity_name: String,
    pub entity_name_local_lang: Option<String>,
    pub entity_remark: Option<String>,
    pub entity_status: String,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub organization_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct VehiclesInternal {
    pub vehicle_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub fleet_no: Option<String>,
    pub tag_number: Option<String>,
    pub status: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub vehicle_no: Option<String>,
    pub bus_service_type_id: Option<IdValue>,
    pub entity_id: Option<IdValue>,
    pub organization_id: Option<IdValue>,
    pub gtfs_id: String,
}

/// Upsert body: `vehicle_no` is the natural identity (conflict key) and is required. `fleet_no` is required when creating a new vehicle; on update, `None` preserves the existing value. `tag_number`, `status`, `vehicle_variant`, `vehicle_tags`, `bus_service_type_id`, `entity_id` and `organization_id` are always optional; `None` preserves existing on UPDATE. Each of `vehicle_tags` must be an active tag of the feed's `vehicle_tag_internal` (checked here, before the write); `vehicle_tags` is ordered, highest priority first, and `[]` clears it.
#[derive(Debug, serde::Deserialize, Clone, utoipa::ToSchema)]
pub struct VehicleUpsertRequest {
    pub vehicle_no: String,
    pub fleet_no: Option<String>,
    pub tag_number: Option<String>,
    pub status: Option<String>,
    pub vehicle_variant: Option<VehicleVariant>,
    pub vehicle_tags: Option<Vec<String>>,
    // The three id columns accept a JSON number or string either way: they are mid bigint->text migration, so a caller may send "5" or 5 for the same parent.
    #[schema(value_type = Option<serde_json::Value>)]
    pub bus_service_type_id: Option<IdValue>,
    #[schema(value_type = Option<serde_json::Value>)]
    pub entity_id: Option<IdValue>,
    #[schema(value_type = Option<serde_json::Value>)]
    pub organization_id: Option<IdValue>,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct WaybillDeviceInternal {
    pub waybill_device_id: IdValue,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
    pub device_serial_no: Option<String>,
    pub is_audited: Option<bool>,
    pub is_primary: Option<bool>,
    pub is_uploaded: Option<bool>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub waybill_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct FleetEtmMappingInternal {
    pub fleet_etm_mapping_id: IdValue,
    pub vehicle_no: String,
    pub gtfs_id: String,
    pub etm_serial_no: String,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct FleetObuMappingInternal {
    pub fleet_obu_mapping_id: IdValue,
    pub vehicle_no: String,
    pub gtfs_id: String,
    pub obu_id: String,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deleted: bool,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct WaybillsInternal {
    pub waybill_id: IdValue,
    pub audited_date: Option<chrono::DateTime<chrono::Utc>>,
    pub bag_master: Option<String>,
    pub challan_no: Option<i64>,
    pub conductor_name: Option<String>,
    pub conductor_token_no: Option<String>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub dc_name: Option<String>,
    pub dc_token_no: Option<String>,
    pub deleted: bool,
    pub driver_name: Option<String>,
    pub driver_token_no: Option<String>,
    pub duty_date: Option<String>,
    pub device_serial_number: Option<String>,
    pub is_flexi: bool,
    pub no_of_device: i64,
    pub schedule_id: IdValue,
    pub schedule_no: Option<String>,
    pub schedule_trip_name: Option<String>,
    pub schedule_type: Option<String>,
    pub service_type: Option<String>,
    pub schedule_start_time: Option<String>,
    pub status: Option<String>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub vehicle_no: Option<String>,
    pub waybill_no: Option<String>,
    pub entity_id: Option<IdValue>,
    pub schedule_trip_id: Option<IdValue>,
    pub service_type_id: Option<IdValue>,
    pub shift_type_id: Option<IdValue>,
    pub tablet_id: Option<IdValue>,
    pub gtfs_id: String,
}
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct BusShiftTypeInternal {
    pub shift_type_id: IdValue,
    pub shift_type_code: Option<String>,
    pub description: Option<String>,
    pub gtfs_id: String,
    pub deleted: Option<bool>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct BusScheduleTypeInternal {
    pub schedule_type_id: IdValue,
    pub schedule_type_code: Option<String>,
    pub schedule_type_name: Option<String>,
    pub gtfs_id: String,
    pub deleted: Option<bool>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, sqlx::FromRow, Clone)]
pub struct VehicleTagInternal {
    pub vehicle_tag_id: String,
    pub gtfs_id: String,
    pub tag: String,
    pub deleted: bool,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
#[serde(untagged)]
pub enum InternalRow {
    RouteInternal(RouteInternal),
    RoutePointInternal(RoutePointInternal),
    BusScheduleInternal(BusScheduleInternal),
    BusScheduleTripInternal(BusScheduleTripInternal),
    BusScheduleTripDetailInternal(BusScheduleTripDetailInternal),
    BusScheduleTripFlexiInternal(BusScheduleTripFlexiInternal),
    ServiceTypeInternal(ServiceTypeInternal),
    StopInternal(StopInternal),
    DesignationsInternal(DesignationsInternal),
    EmployeesInternal(EmployeesInternal),
    EntitiesInternal(EntitiesInternal),
    VehiclesInternal(VehiclesInternal),
    WaybillDeviceInternal(WaybillDeviceInternal),
    FleetEtmMappingInternal(FleetEtmMappingInternal),
    FleetObuMappingInternal(FleetObuMappingInternal),
    WaybillsInternal(WaybillsInternal),
    BusShiftTypeInternal(BusShiftTypeInternal),
    BusScheduleTypeInternal(BusScheduleTypeInternal),
    VehicleTagInternal(VehicleTagInternal),
}

/// Deserialize a raw `row_to_json` value into the correct `InternalRow` variant
/// for the given table name.  Using `serde_json::from_value::<InternalRow>`
/// directly is wrong because the enum is `#[serde(untagged)]` and serde would
/// pick the first variant whose fields happen to match – almost always wrong.
fn row_from_value(table: &str, v: serde_json::Value) -> AppResult<InternalRow> {
    macro_rules! parse {
        ($variant:ident, $ty:ty) => {{
            serde_json::from_value::<$ty>(v)
                .map(InternalRow::$variant)
                .map_err(|e| AppError::Internal(format!("Failed to parse row: {}", e)))
        }};
    }
    match table {
        "route_internal" => parse!(RouteInternal, RouteInternal),
        "route_point_internal" => parse!(RoutePointInternal, RoutePointInternal),
        "bus_schedule_internal" => parse!(BusScheduleInternal, BusScheduleInternal),
        "bus_schedule_trip_internal" => parse!(BusScheduleTripInternal, BusScheduleTripInternal),
        "bus_schedule_trip_detail_internal" => {
            parse!(BusScheduleTripDetailInternal, BusScheduleTripDetailInternal)
        }
        "bus_schedule_trip_flexi_internal" => {
            parse!(BusScheduleTripFlexiInternal, BusScheduleTripFlexiInternal)
        }
        "service_type_internal" => parse!(ServiceTypeInternal, ServiceTypeInternal),
        "stop_internal" => parse!(StopInternal, StopInternal),
        "designations_internal" => parse!(DesignationsInternal, DesignationsInternal),
        "employees_internal" => parse!(EmployeesInternal, EmployeesInternal),
        "entities_internal" => parse!(EntitiesInternal, EntitiesInternal),
        "vehicles_internal" => parse!(VehiclesInternal, VehiclesInternal),
        "waybill_device_internal" => parse!(WaybillDeviceInternal, WaybillDeviceInternal),
        "fleet_etm_mapping_internal" => parse!(FleetEtmMappingInternal, FleetEtmMappingInternal),
        "fleet_obu_mapping_internal" => parse!(FleetObuMappingInternal, FleetObuMappingInternal),
        "waybills_internal" => parse!(WaybillsInternal, WaybillsInternal),
        "bus_shift_type_internal" => parse!(BusShiftTypeInternal, BusShiftTypeInternal),
        "bus_schedule_type_internal" => parse!(BusScheduleTypeInternal, BusScheduleTypeInternal),
        "vehicle_tag_internal" => parse!(VehicleTagInternal, VehicleTagInternal),
        other => Err(AppError::Internal(format!("Unknown table: {}", other))),
    }
}

#[async_trait]
pub trait OperatorService: Send + Sync {
    async fn get_one_row(
        &self,
        table: &str,
        gtfs_id: &str,
        query_params: HashMap<String, String>,
    ) -> AppResult<Option<InternalRow>>;

    async fn get_all_rows(
        &self,
        table: &str,
        gtfs_id: &str,
        limit: i64,
        offset: i64,
    ) -> AppResult<Vec<InternalRow>>;

    async fn delete_one_row(&self, table: &str, gtfs_id: &str, data: Value) -> AppResult<u64>;

    async fn upsert_one_row(
        &self,
        table: &str,
        gtfs_id: &str,
        data: Value,
        to_regen: Option<Vec<String>>,
    ) -> AppResult<Value>;

    async fn get_service_types_list(&self, gtfs_id: &str) -> AppResult<Vec<ServiceTypeRow>>;
    async fn get_routes_list(&self, gtfs_id: &str) -> AppResult<Vec<RouteRow>>;
    async fn get_depot_names_and_ids(&self, gtfs_id: &str) -> AppResult<Vec<DepotRow>>;

    // ── Waybill Repeater ────────────────────────────────────────────────
    // Recurrence lives on the schedule trip itself -- see ScheduleTripRepeatConfig.

    async fn get_schedule_trip_repeat_config(
        &self,
        gtfs_id: &str,
        schedule_trip_id: &str,
    ) -> AppResult<ScheduleTripRepeatConfig>;

    async fn set_schedule_trip_repeat_config(
        &self,
        gtfs_id: &str,
        schedule_trip_id: &str,
        repeat_status: &str,
        valid_from: Option<NaiveDate>,
        valid_until: Option<NaiveDate>,
        recurrence_days: Vec<i16>,
    ) -> AppResult<ScheduleTripRepeatConfig>;

    async fn preview_waybill_repeats(
        &self,
        gtfs_id: &str,
        from: NaiveDate,
        to: NaiveDate,
        schedule_trip_ids: Option<Vec<String>>,
    ) -> AppResult<Vec<RepeatWalkEntry>>;

    async fn generate_waybill_repeats(
        &self,
        gtfs_id: &str,
        from: NaiveDate,
        to: NaiveDate,
        schedule_trip_ids: Option<Vec<String>>,
    ) -> AppResult<Vec<RepeatWalkEntry>>;

    async fn query_vehicles(
        &self,
        gtfs_id: &str,
        vehicle_no: Option<&str>,
        tag_number: Option<&str>,
        fleet_no: Option<&str>,
        vehicle_tag: Option<&str>,
    ) -> AppResult<Vec<FleetRow>>;

    async fn upsert_vehicles(
        &self,
        gtfs_id: &str,
        items: Vec<VehicleUpsertRequest>,
    ) -> AppResult<Vec<FleetRow>>;

    async fn delete_vehicle_by_id(&self, gtfs_id: &str, vehicle_id: &str) -> AppResult<u64>;

    async fn get_schedule_numbers(&self, gtfs_id: &str) -> AppResult<Vec<ScheduleNumberRow>>;

    async fn get_schedule_trip_details_by_schedule_number(
        &self,
        gtfs_id: &str,
        schedule_number: &str,
    ) -> AppResult<Vec<TripDetailRow>>;

    async fn get_fleets(
        &self,
        gtfs_id: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> AppResult<Vec<FleetRow>>;

    async fn get_conductor_data(
        &self,
        gtfs_id: &str,
        token: &str,
    ) -> AppResult<Option<EmployeeRow>>;
    async fn get_driver_info(&self, gtfs_id: &str, token: &str) -> AppResult<Option<EmployeeRow>>;

    async fn get_device_ids(&self, gtfs_id: &str) -> AppResult<Vec<String>>;
    async fn get_tablet_ids(&self, gtfs_id: &str) -> AppResult<Vec<String>>;

    async fn get_operators(&self, gtfs_id: &str, role: &str) -> AppResult<Vec<EmployeeRow>>;

    async fn update_waybill_status(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        status: &str,
    ) -> AppResult<u64>;
    async fn update_waybill_status_v2(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        status: &str,
        reset_trips: bool,
    ) -> AppResult<u64>;
    async fn update_waybill_fleet_number(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        fleet_no: &str,
    ) -> AppResult<u64>;
    /// Granular update of a waybill's mutable operational fields (crew/fleet/devices) and optional status.
    async fn update_waybill_details(
        &self,
        gtfs_id: &str,
        body: &crate::models::UpdateWaybillDetailsBody,
    ) -> AppResult<u64>;
    async fn update_waybill_tablet_id(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        tablet_id: &str,
    ) -> AppResult<u64>;

    async fn get_waybills(
        &self,
        gtfs_id: &str,
        limit: i64,
        offset: i64,
    ) -> AppResult<Vec<WaybillsInternal>>;

    async fn query_rows(
        &self,
        table: &str,
        gtfs_id: &str,
        body: QueryBody,
    ) -> AppResult<Vec<InternalRow>>;

    // ===== Stop & route management =====

    /// Fuzzy stop search by name/code (ILIKE). `with_routes` adds passing-route list.
    async fn search_stops(
        &self,
        gtfs_id: &str,
        q: &str,
        limit: i64,
        with_routes: bool,
    ) -> AppResult<Vec<EnrichedStop>>;

    /// Stops within `radius_m` of (lat, lon), ordered by distance (PostGIS).
    async fn nearby_stops(
        &self,
        gtfs_id: &str,
        lat: f64,
        lon: f64,
        radius_m: f64,
        limit: i64,
        with_routes: bool,
    ) -> AppResult<Vec<EnrichedStop>>;

    /// Club stops: repoint every route_point from `from` ids to `to`, collapsing
    /// consecutive duplicates per affected route. Returns rows changed + affected routes.
    async fn bulk_replace_stops(
        &self,
        gtfs_id: &str,
        from: &[String],
        to: &str,
    ) -> AppResult<BulkReplaceResult>;

    /// Route points joined with stop details, ordered by route_order (editor feed).
    async fn get_route_stops(&self, gtfs_id: &str, route_id: &str)
        -> AppResult<RouteStopsResponse>;

    /// Insert a stop at position `position`, shifting existing route_order up by 1.
    async fn insert_route_stop(
        &self,
        gtfs_id: &str,
        route_id: &str,
        position: i64,
        data: Value,
    ) -> AppResult<Value>;

    /// Recompute route_order/stage_no/stage_name/route_name for each route; optionally polyline.
    async fn reprocess_routes(
        &self,
        gtfs_id: &str,
        route_ids: &[String],
        recompute_polyline: bool,
    ) -> AppResult<Vec<ReprocessResult>>;

    /// Full route-stop-mapping across all routes (for CSV export).
    async fn export_route_stop_mapping(&self, gtfs_id: &str) -> AppResult<Vec<Value>>;

    /// Resolves tier via route_internal → service_type_internal join. `Err` on DB failure so
    /// callers can distinguish "no tiers exist" (Ok(empty)) from "DB blip, don't overwrite state".
    async fn get_service_tiers_for_routes(
        &self,
        gtfs_id: &str,
        route_ids: &[String],
    ) -> AppResult<HashMap<String, ServiceTierType>>;

    /// Returns the underlying pool for streaming responses. None for mock implementations.
    fn pool(&self) -> Option<&PgPool> {
        None
    }
}

pub struct MockOperatorService;

impl Default for MockOperatorService {
    fn default() -> Self {
        Self::new()
    }
}

impl MockOperatorService {
    pub fn new() -> Self {
        Self
    }
}

macro_rules! mock_err {
    () => {
        Err(AppError::NotFound(
            "Database is not connected in local testing mode.".to_string(),
        ))
    };
}

#[async_trait]
impl OperatorService for MockOperatorService {
    async fn get_one_row(
        &self,
        _table: &str,
        _gtfs_id: &str,
        _query_params: HashMap<String, String>,
    ) -> AppResult<Option<InternalRow>> {
        mock_err!()
    }

    async fn get_all_rows(
        &self,
        _table: &str,
        _gtfs_id: &str,
        _limit: i64,
        _offset: i64,
    ) -> AppResult<Vec<InternalRow>> {
        mock_err!()
    }

    async fn delete_one_row(&self, _table: &str, _gtfs_id: &str, _data: Value) -> AppResult<u64> {
        mock_err!()
    }

    async fn upsert_one_row(
        &self,
        _table: &str,
        _gtfs_id: &str,
        _data: Value,
        _to_regen: Option<Vec<String>>,
    ) -> AppResult<Value> {
        mock_err!()
    }

    async fn get_service_types_list(&self, _gtfs_id: &str) -> AppResult<Vec<ServiceTypeRow>> {
        mock_err!()
    }

    async fn get_routes_list(&self, _gtfs_id: &str) -> AppResult<Vec<RouteRow>> {
        mock_err!()
    }

    async fn get_depot_names_and_ids(&self, _gtfs_id: &str) -> AppResult<Vec<DepotRow>> {
        mock_err!()
    }

    async fn get_schedule_trip_repeat_config(
        &self,
        _gtfs_id: &str,
        _schedule_trip_id: &str,
    ) -> AppResult<ScheduleTripRepeatConfig> {
        mock_err!()
    }

    async fn set_schedule_trip_repeat_config(
        &self,
        _gtfs_id: &str,
        _schedule_trip_id: &str,
        _repeat_status: &str,
        _valid_from: Option<NaiveDate>,
        _valid_until: Option<NaiveDate>,
        _recurrence_days: Vec<i16>,
    ) -> AppResult<ScheduleTripRepeatConfig> {
        mock_err!()
    }

    async fn preview_waybill_repeats(
        &self,
        _gtfs_id: &str,
        _from: NaiveDate,
        _to: NaiveDate,
        _schedule_trip_ids: Option<Vec<String>>,
    ) -> AppResult<Vec<RepeatWalkEntry>> {
        mock_err!()
    }

    async fn generate_waybill_repeats(
        &self,
        _gtfs_id: &str,
        _from: NaiveDate,
        _to: NaiveDate,
        _schedule_trip_ids: Option<Vec<String>>,
    ) -> AppResult<Vec<RepeatWalkEntry>> {
        mock_err!()
    }

    async fn query_vehicles(
        &self,
        _gtfs_id: &str,
        _vehicle_no: Option<&str>,
        _tag_number: Option<&str>,
        _fleet_no: Option<&str>,
        _vehicle_tag: Option<&str>,
    ) -> AppResult<Vec<FleetRow>> {
        mock_err!()
    }

    async fn upsert_vehicles(
        &self,
        _gtfs_id: &str,
        _items: Vec<VehicleUpsertRequest>,
    ) -> AppResult<Vec<FleetRow>> {
        mock_err!()
    }

    async fn delete_vehicle_by_id(&self, _gtfs_id: &str, _vehicle_id: &str) -> AppResult<u64> {
        mock_err!()
    }

    async fn get_schedule_numbers(&self, _gtfs_id: &str) -> AppResult<Vec<ScheduleNumberRow>> {
        mock_err!()
    }

    async fn get_schedule_trip_details_by_schedule_number(
        &self,
        _gtfs_id: &str,
        _schedule_number: &str,
    ) -> AppResult<Vec<TripDetailRow>> {
        mock_err!()
    }

    async fn get_fleets(
        &self,
        _gtfs_id: &str,
        _limit: Option<i64>,
        _offset: Option<i64>,
    ) -> AppResult<Vec<FleetRow>> {
        mock_err!()
    }

    async fn get_conductor_data(
        &self,
        _gtfs_id: &str,
        _token: &str,
    ) -> AppResult<Option<EmployeeRow>> {
        mock_err!()
    }

    async fn get_driver_info(
        &self,
        _gtfs_id: &str,
        _token: &str,
    ) -> AppResult<Option<EmployeeRow>> {
        mock_err!()
    }

    async fn get_device_ids(&self, _gtfs_id: &str) -> AppResult<Vec<String>> {
        mock_err!()
    }

    async fn get_tablet_ids(&self, _gtfs_id: &str) -> AppResult<Vec<String>> {
        mock_err!()
    }

    async fn get_operators(&self, _gtfs_id: &str, _role: &str) -> AppResult<Vec<EmployeeRow>> {
        mock_err!()
    }

    async fn update_waybill_status(
        &self,
        _gtfs_id: &str,
        _waybill_id: String,
        _status: &str,
    ) -> AppResult<u64> {
        mock_err!()
    }

    async fn update_waybill_status_v2(
        &self,
        _gtfs_id: &str,
        _waybill_id: String,
        _status: &str,
        _reset_trips: bool,
    ) -> AppResult<u64> {
        mock_err!()
    }

    async fn update_waybill_fleet_number(
        &self,
        _gtfs_id: &str,
        _waybill_id: String,
        _fleet_no: &str,
    ) -> AppResult<u64> {
        mock_err!()
    }

    async fn update_waybill_details(
        &self,
        _gtfs_id: &str,
        _body: &crate::models::UpdateWaybillDetailsBody,
    ) -> AppResult<u64> {
        mock_err!()
    }

    async fn update_waybill_tablet_id(
        &self,
        _gtfs_id: &str,
        _waybill_id: String,
        _tablet_id: &str,
    ) -> AppResult<u64> {
        mock_err!()
    }

    async fn get_waybills(
        &self,
        _gtfs_id: &str,
        _limit: i64,
        _offset: i64,
    ) -> AppResult<Vec<WaybillsInternal>> {
        mock_err!()
    }

    async fn query_rows(
        &self,
        _table: &str,
        _gtfs_id: &str,
        _body: QueryBody,
    ) -> AppResult<Vec<InternalRow>> {
        mock_err!()
    }

    async fn search_stops(
        &self,
        _gtfs_id: &str,
        _q: &str,
        _limit: i64,
        _with_routes: bool,
    ) -> AppResult<Vec<EnrichedStop>> {
        mock_err!()
    }

    async fn nearby_stops(
        &self,
        _gtfs_id: &str,
        _lat: f64,
        _lon: f64,
        _radius_m: f64,
        _limit: i64,
        _with_routes: bool,
    ) -> AppResult<Vec<EnrichedStop>> {
        mock_err!()
    }

    async fn bulk_replace_stops(
        &self,
        _gtfs_id: &str,
        _from: &[String],
        _to: &str,
    ) -> AppResult<BulkReplaceResult> {
        mock_err!()
    }

    async fn get_route_stops(
        &self,
        _gtfs_id: &str,
        _route_id: &str,
    ) -> AppResult<RouteStopsResponse> {
        mock_err!()
    }

    async fn insert_route_stop(
        &self,
        _gtfs_id: &str,
        _route_id: &str,
        _position: i64,
        _data: Value,
    ) -> AppResult<Value> {
        mock_err!()
    }

    async fn reprocess_routes(
        &self,
        _gtfs_id: &str,
        _route_ids: &[String],
        _recompute_polyline: bool,
    ) -> AppResult<Vec<ReprocessResult>> {
        mock_err!()
    }

    async fn export_route_stop_mapping(&self, _gtfs_id: &str) -> AppResult<Vec<Value>> {
        mock_err!()
    }

    async fn get_service_tiers_for_routes(
        &self,
        _gtfs_id: &str,
        _route_ids: &[String],
    ) -> AppResult<HashMap<String, ServiceTierType>> {
        Ok(HashMap::new())
    }
}

struct DeviceIdsCache {
    etm_ids: HashMap<String, (Vec<String>, SystemTime)>,
}

struct TabletIdsCache {
    tablet_ids: HashMap<String, (Vec<String>, SystemTime)>,
}

// Designation cache: gtfs_id → (name(lowercase) → id, loaded_at)
struct DesignationCache {
    by_gtfs: HashMap<String, (HashMap<String, String>, SystemTime)>,
}

// Stringified keys so Int(3) and Text("3") collide during bigint→text migration.
struct ServiceTypeNameCache {
    by_gtfs: HashMap<String, (HashMap<String, Option<ServiceTierType>>, SystemTime)>,
}

// route_internal.bus_service_type_id cache: (gtfs_id, route_id) → (id | None (route absent/NULL), loaded_at)
struct RouteBusServiceTypeCache {
    by_route: HashMap<(String, String), (Option<IdValue>, SystemTime)>,
}

const DEVICE_CACHE_SECS: u64 = 3600; // 1 hour
const DESIGNATION_CACHE_SECS: u64 = 43200; // 12 hours
const SERVICE_TYPE_NAME_CACHE_SECS: u64 = 21600; // 6 hours
const ROUTE_BUS_SERVICE_TYPE_CACHE_SECS: u64 = 1800; // 30 minutes

pub struct DBOperatorService {
    pool: PgPool,
    osrm_url: Option<String>,
    device_ids_cache: Arc<RwLock<DeviceIdsCache>>,
    tablet_ids_cache: Arc<RwLock<TabletIdsCache>>,
    designation_cache: Arc<RwLock<DesignationCache>>,
    service_type_name_cache: Arc<RwLock<ServiceTypeNameCache>>,
    route_bus_service_type_cache: Arc<RwLock<RouteBusServiceTypeCache>>,
}

impl DBOperatorService {
    pub fn new(pool: PgPool, osrm_url: Option<String>) -> Self {
        Self {
            pool,
            osrm_url: osrm_url.filter(|s| !s.is_empty()),
            device_ids_cache: Arc::new(RwLock::new(DeviceIdsCache {
                etm_ids: HashMap::new(),
            })),
            tablet_ids_cache: Arc::new(RwLock::new(TabletIdsCache {
                tablet_ids: HashMap::new(),
            })),
            designation_cache: Arc::new(RwLock::new(DesignationCache {
                by_gtfs: HashMap::new(),
            })),
            service_type_name_cache: Arc::new(RwLock::new(ServiceTypeNameCache {
                by_gtfs: HashMap::new(),
            })),
            route_bus_service_type_cache: Arc::new(RwLock::new(RouteBusServiceTypeCache {
                by_route: HashMap::new(),
            })),
        }
    }

    fn cache_expired(ts: SystemTime, secs: u64) -> bool {
        ts.elapsed().unwrap_or_default() >= Duration::from_secs(secs)
    }

    /// Load the designation name→id map for a gtfs_id if missing or expired (12h TTL).
    async fn ensure_designation_cache(&self, gtfs_id: &str) -> AppResult<()> {
        {
            let cache = self.designation_cache.read().await;
            if let Some((_, ts)) = cache.by_gtfs.get(gtfs_id) {
                if !Self::cache_expired(*ts, DESIGNATION_CACHE_SECS) {
                    return Ok(());
                }
            }
        }

        info!("Loading designation cache from DB for gtfs_id={}", gtfs_id);
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT designation_id::text, LOWER(designation_name) FROM designations_internal WHERE deleted = false AND gtfs_id = $1",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("designation cache load: {}", e)))?;

        let map: HashMap<String, String> = rows.into_iter().map(|(id, name)| (name, id)).collect();
        info!(
            "Designation cache loaded with {} entries for gtfs_id={}",
            map.len(),
            gtfs_id
        );

        let mut cache = self.designation_cache.write().await;
        cache
            .by_gtfs
            .insert(gtfs_id.to_string(), (map, SystemTime::now()));
        Ok(())
    }

    async fn designation_id_for(&self, gtfs_id: &str, role: &str) -> AppResult<String> {
        self.ensure_designation_cache(gtfs_id).await?;
        let cache = self.designation_cache.read().await;
        let map = cache
            .by_gtfs
            .get(gtfs_id)
            .map(|(m, _)| m)
            .expect("cache populated by ensure_designation_cache");
        // role could be "conductors" or "drivers"; strip trailing 's' for matching
        let search = role.trim_end_matches('s').to_lowercase();
        // Find partial match (e.g. "conductor" matches "conductor", "driver" matches "driver")
        map.iter()
            .find(|(name, _)| name.contains(&search))
            .map(|(_, id)| id.clone())
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "No designation found for role '{}' in gtfs_id '{}'",
                    role, gtfs_id
                ))
            })
    }

    async fn get_service_type_map(
        &self,
        gtfs_id: &str,
    ) -> AppResult<HashMap<String, Option<ServiceTierType>>> {
        {
            let cache = self.service_type_name_cache.read().await;
            if let Some((m, ts)) = cache.by_gtfs.get(gtfs_id) {
                if !Self::cache_expired(*ts, SERVICE_TYPE_NAME_CACHE_SECS) {
                    return Ok(m.clone());
                }
            }
        }

        let rows = self.get_service_types_list(gtfs_id).await?;

        let map: HashMap<String, Option<ServiceTierType>> = rows
            .into_iter()
            .map(|row| {
                let tier = row.service_type_name.as_deref().and_then(|name| {
                    serde_json::from_value::<ServiceTierType>(serde_json::Value::String(
                        name.to_string(),
                    ))
                    .ok()
                });
                if tier.is_none() {
                    if let Some(name) = row.service_type_name.as_deref() {
                        if !name.trim().is_empty() {
                            warn!(
                                "get_service_type_map({}): service_type_name '{}' (id {}) did not parse to ServiceTierType; cached as None for {}s",
                                gtfs_id, name, row.service_type_id, SERVICE_TYPE_NAME_CACHE_SECS
                            );
                        }
                    }
                }
                (row.service_type_id.to_string(), tier)
            })
            .collect();

        {
            let mut cache = self.service_type_name_cache.write().await;
            cache
                .by_gtfs
                .insert(gtfs_id.to_string(), (map.clone(), SystemTime::now()));
        }
        Ok(map)
    }

    // Batched raw read of route_internal.bus_service_type_id.
    async fn fetch_route_bus_service_type_ids(
        &self,
        gtfs_id: &str,
        route_ids: &[String],
    ) -> AppResult<Vec<(String, Option<IdValue>)>> {
        if route_ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as::<_, (String, Option<IdValue>)>(
            "SELECT route_id, bus_service_type_id \
             FROM route_internal \
             WHERE gtfs_id = $1 AND deleted = false AND route_id = ANY($2)",
        )
        .bind(gtfs_id)
        .bind(route_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("fetch_route_bus_service_type_ids: {}", e)))
    }
}

/// Resolve (schedule_number, org_name, shift_type_name) for a schedule_trip_id by walking
/// schedule_trip → schedule → entity and schedule → schedule_type. Used to enrich
/// trip-detail inserts so those columns are never left null. shift_type_name comes from
/// bus_schedule_type_internal.schedule_type_name (the source of truth) — no hardcoded map.
async fn fetch_schedule_meta_for_trip(
    pool: &PgPool,
    schedule_trip_id: &str,
) -> AppResult<Option<(Option<String>, Option<String>, Option<String>)>> {
    sqlx::query_as(
        "SELECT s.schedule_number, e.entity_name, st.schedule_type_name \
         FROM bus_schedule_trip_internal t \
         JOIN bus_schedule_internal s ON s.schedule_id = t.schedule_id \
         LEFT JOIN entities_internal e ON e.entity_id = s.entity_id AND e.gtfs_id = s.gtfs_id AND e.deleted = false \
         LEFT JOIN bus_schedule_type_internal st ON st.schedule_type_id = s.schedule_type_id \
         WHERE t.schedule_trip_id::text = $1 LIMIT 1",
    )
    .bind(schedule_trip_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::DbError(format!("fetch_schedule_meta_for_trip: {}", e)))
}

// ── Waybill Repeater: generation ─────────────────────────────────────────

/// Every non-derivable field on a repeat-generated waybill is copied forward from the most
/// recent real waybill on this schedule trip -- vehicle/crew/device/shift_type/schedule_type
/// have no other source at all, and entity_id/service_type_id/service_type are copied forward
/// too rather than re-derived from bus_schedule_internal/service_type_internal: simpler, and
/// consistent with how the rest of this struct already works. The tradeoff: if a schedule's
/// depot or service type is ever corrected after waybills already exist against it, that
/// correction won't reach newly-generated waybills until a waybill is created some other way
/// (e.g. manually) with the corrected value, since generation only ever looks backward at what
/// the last waybill said.
#[derive(Debug, sqlx::FromRow)]
struct LatestWaybillFields {
    vehicle_no: String,
    driver_token_no: String,
    conductor_token_no: Option<String>,
    driver_name: Option<String>,
    conductor_name: Option<String>,
    no_of_device: i32,
    device_serial_number: Option<String>,
    shift_type_id: String,
    schedule_type: Option<String>,
    schedule_no: Option<String>,
    entity_id: Option<String>,
    service_type_id: Option<String>,
    service_type: Option<String>,
}

async fn fetch_latest_waybill_fields(
    pool: &PgPool,
    gtfs_id: &str,
    schedule_trip_id: &str,
) -> AppResult<Option<LatestWaybillFields>> {
    sqlx::query_as::<_, LatestWaybillFields>(
        "SELECT vehicle_no, driver_token_no, conductor_token_no, driver_name, conductor_name,
                no_of_device, device_serial_number, shift_type_id::text, schedule_type,
                schedule_no, entity_id::text, service_type_id::text, service_type
         FROM public.waybills_internal
         WHERE gtfs_id = $1 AND schedule_trip_id::text = $2 AND deleted = false
         ORDER BY duty_date DESC
         LIMIT 1",
    )
    .bind(gtfs_id)
    .bind(schedule_trip_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::DbError(format!("fetch_latest_waybill_fields: {}", e)))
}

/// Single-row convenience over `create_repeat_waybills_bulk`, for the on-close trigger
/// (`fleet_operator.rs`) which only ever creates the one immediate successor date -- not worth
/// routing through the multi-date walk's bulk-batch path. `None` means no prior waybill to copy
/// from, or a concurrent caller's insert won the race first; the on-close trigger already
/// discards this result either way (the reconciler tick catches anything missed here).
pub(crate) async fn create_repeat_waybill(
    pool: &PgPool,
    gtfs_id: &str,
    schedule_trip_id: &str,
    duty_date: &str,
    schedule_id: &str,
    schedule_trip_name: Option<&str>,
    schedule_start_time: Option<&str>,
) -> AppResult<Option<(String, String)>> {
    let Some(latest) = fetch_latest_waybill_fields(pool, gtfs_id, schedule_trip_id).await? else {
        return Ok(None);
    };
    let duty_date = duty_date.to_string();
    let created = create_repeat_waybills_bulk(
        pool,
        gtfs_id,
        schedule_trip_id,
        std::slice::from_ref(&duty_date),
        schedule_id,
        schedule_trip_name,
        schedule_start_time,
        &latest,
    )
    .await?;
    Ok(created.into_values().next())
}

/// Bulk-creates every date in `missing_duty_dates` for one (gtfs_id, schedule_trip_id) in a
/// single statement instead of one insert per date. `latest` is the trip's most recent real
/// waybill, fetched once by the caller and reused for every date in this batch -- nothing about
/// "the latest waybill for this schedule trip" can legitimately change from one date in this run
/// to the next, so re-fetching it per date (as the old row-at-a-time version did) was redundant.
///
/// Returns only the dates that were actually inserted, keyed by (waybill_id, waybill_no). A date
/// missing from the result means ON CONFLICT DO NOTHING fired for it -- a concurrent caller
/// (another reconciler tick, or a manual /generate call) already created that exact
/// (gtfs_id, schedule_trip_id, duty_date) between our existence check and this insert. That's
/// unambiguous here, unlike the old per-row version where a conflict and "no prior waybill" both
/// collapsed to the same `None` -- the caller can now tell them apart and must not freeze the
/// watermark for a conflict the way it does for a genuine missing-history case.
///
/// `missing_duty_dates` is capped by the caller at `WAYBILL_BULK_INSERT_BATCH_SIZE` per call --
/// this issues one INSERT statement for the whole slice it's given, so an unbounded slice (e.g.
/// `repeater_lookahead_days` misconfigured to something huge) would otherwise build one
/// arbitrarily large statement.
///
/// `schedule_id`/`schedule_trip_name`/`schedule_start_time` come from the caller (already fetched
/// by `walk_schedule_trip_repeats`'s trips query).
#[allow(clippy::too_many_arguments)]
async fn create_repeat_waybills_bulk(
    pool: &PgPool,
    gtfs_id: &str,
    schedule_trip_id: &str,
    missing_duty_dates: &[String],
    schedule_id: &str,
    schedule_trip_name: Option<&str>,
    schedule_start_time: Option<&str>,
    latest: &LatestWaybillFields,
) -> AppResult<HashMap<String, (String, String)>> {
    let waybill_nos: Vec<String> = missing_duty_dates
        .iter()
        .map(|_| field_generator::generate_waybill_number())
        .collect();

    // duty_date is `character varying`, not a native `date` column (see waybills_internal
    // schema), so the UNNEST array stays text like the rest of this query's date handling.
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "INSERT INTO public.waybills_internal
           (waybill_no, gtfs_id, duty_date, schedule_trip_id, vehicle_no, driver_token_no,
            conductor_token_no, driver_name, conductor_name, no_of_device, device_serial_number,
            shift_type_id, schedule_type, schedule_id, schedule_no, schedule_trip_name,
            schedule_start_time, entity_id, service_type_id, service_type,
            status, deleted, is_flexi)
         SELECT u.waybill_no, $3, u.duty_date, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                $15, $16, $17, $18, $19, $20, 'upcoming', false, false
         FROM UNNEST($1::text[], $2::text[]) AS u(duty_date, waybill_no)
         ON CONFLICT (gtfs_id, schedule_trip_id, duty_date)
           WHERE deleted = false AND status NOT IN ('closed', 'audited') DO NOTHING
         RETURNING duty_date, waybill_id::text, waybill_no",
    )
    .bind(missing_duty_dates)
    .bind(&waybill_nos)
    .bind(gtfs_id)
    .bind(schedule_trip_id)
    .bind(&latest.vehicle_no)
    .bind(&latest.driver_token_no)
    .bind(&latest.conductor_token_no)
    .bind(&latest.driver_name)
    .bind(&latest.conductor_name)
    .bind(latest.no_of_device)
    .bind(&latest.device_serial_number)
    .bind(&latest.shift_type_id)
    .bind(&latest.schedule_type)
    .bind(schedule_id)
    .bind(&latest.schedule_no)
    .bind(schedule_trip_name)
    .bind(schedule_start_time)
    .bind(&latest.entity_id)
    .bind(&latest.service_type_id)
    .bind(&latest.service_type)
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::DbError(format!("create_repeat_waybills_bulk (insert): {}", e)))?;

    Ok(rows
        .into_iter()
        .map(|(duty_date, waybill_id, waybill_no)| (duty_date, (waybill_id, waybill_no)))
        .collect())
}

/// Cap on how many dates go into one `create_repeat_waybills_bulk` INSERT statement. Sized like
/// `MAX_UPSERT_BATCH_SIZE` elsewhere in this file -- a per-trip missing-date count this large
/// would mean `repeater_lookahead_days` (or a manual /generate range) is misconfigured, and this
/// keeps that from turning into one unbounded statement.
const WAYBILL_BULK_INSERT_BATCH_SIZE: usize = 500;

/// The shared walk behind both preview (dry_run=true) and generate (dry_run=false): every active
/// schedule trip, every calendar date in the range, classified against recurrence_days and the
/// valid window, with an existence check making repeated calls a no-op regardless of who's
/// calling -- a manual generate, the on-close trigger, or the reconciler tick (once those exist).
async fn walk_schedule_trip_repeats(
    pool: &PgPool,
    gtfs_id: &str,
    from: NaiveDate,
    to: NaiveDate,
    schedule_trip_ids: Option<&[String]>,
    dry_run: bool,
) -> AppResult<Vec<RepeatWalkEntry>> {
    // generated_till skips trips already fully walked through this window -- filtered here so
    // the DB query excludes them, not just the per-date loop.
    #[allow(clippy::type_complexity)]
    let trips: Vec<(
        String,
        NaiveDate,
        Option<NaiveDate>,
        Vec<i16>,
        String,
        Option<String>,
        Option<String>,
        Option<NaiveDate>,
    )> = match schedule_trip_ids {
        Some(ids) => sqlx::query_as(
            "SELECT schedule_trip_id::text, valid_from, valid_until, recurrence_days,
                    schedule_id::text, schedule_number_name, start_time, generated_till
             FROM public.bus_schedule_trip_internal
             WHERE gtfs_id = $1 AND repeat_status = 'active' AND valid_from IS NOT NULL
               AND schedule_trip_id::text = ANY($2)
               AND (generated_till IS NULL OR generated_till < $3)",
        )
        .bind(gtfs_id)
        .bind(ids)
        .bind(to)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::DbError(format!("walk_schedule_trip_repeats (trips): {}", e)))?,
        None => sqlx::query_as(
            "SELECT schedule_trip_id::text, valid_from, valid_until, recurrence_days,
                    schedule_id::text, schedule_number_name, start_time, generated_till
             FROM public.bus_schedule_trip_internal
             WHERE gtfs_id = $1 AND repeat_status = 'active' AND valid_from IS NOT NULL
               AND (generated_till IS NULL OR generated_till < $2)",
        )
        .bind(gtfs_id)
        .bind(to)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::DbError(format!("walk_schedule_trip_repeats (trips): {}", e)))?,
    };

    let mut entries = Vec::new();

    for (
        schedule_trip_id,
        valid_from,
        valid_until,
        recurrence_days,
        schedule_id,
        schedule_trip_name,
        schedule_start_time,
        generated_till,
    ) in trips
    {
        // Resume just past the watermark; `from` is still a floor.
        let start = generated_till
            .map(|g| std::cmp::max(from, g + chrono::Duration::days(1)))
            .unwrap_or(from);

        // Classify every date in-memory first (no DB call needed for out_of_window/off_day), so
        // only calendar-eligible dates ever need a round trip at all.
        enum PreVerdict {
            OutOfWindow,
            OffDay,
            Eligible,
        }
        let mut dates = Vec::new();
        let mut date = start;
        while date <= to {
            let duty_date = date.format("%Y-%m-%d").to_string();
            let iso_weekday = i16::try_from(date.weekday().number_from_monday()).unwrap_or(0);
            let pre_verdict = if date < valid_from || valid_until.is_some_and(|u| date > u) {
                PreVerdict::OutOfWindow
            } else if !recurrence_days.contains(&iso_weekday) {
                PreVerdict::OffDay
            } else {
                PreVerdict::Eligible
            };
            dates.push((date, duty_date, pre_verdict));
            date += chrono::Duration::days(1);
        }

        let eligible_duty_dates: Vec<String> = dates
            .iter()
            .filter(|(_, _, v)| matches!(v, PreVerdict::Eligible))
            .map(|(_, duty_date, _)| duty_date.clone())
            .collect();

        // One existence check per trip instead of one per date.
        let existing: HashMap<String, String> = if eligible_duty_dates.is_empty() {
            HashMap::new()
        } else {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT duty_date, waybill_id::text FROM public.waybills_internal
                 WHERE gtfs_id = $1 AND schedule_trip_id::text = $2 AND duty_date = ANY($3::text[])
                   AND deleted = false",
            )
            .bind(gtfs_id)
            .bind(&schedule_trip_id)
            .bind(&eligible_duty_dates)
            .fetch_all(pool)
            .await
            .map_err(|e| {
                AppError::DbError(format!("walk_schedule_trip_repeats (existence): {}", e))
            })?;
            rows.into_iter().collect()
        };

        let missing_duty_dates: Vec<String> = eligible_duty_dates
            .iter()
            .filter(|d| !existing.contains_key(*d))
            .cloned()
            .collect();

        // Fetched once per trip, not once per missing date: nothing about "the latest waybill
        // for this schedule trip" can legitimately change between one date in this run and the
        // next, so the old per-date fetch was pure redundant work.
        let latest = if !dry_run && !missing_duty_dates.is_empty() {
            fetch_latest_waybill_fields(pool, gtfs_id, &schedule_trip_id).await?
        } else {
            None
        };

        // Inserted in bounded-size batches, not all missing dates in one statement -- caps how
        // large a single INSERT gets if lookahead_days (or a manual /generate range) is large.
        let mut created: HashMap<String, (String, String)> = HashMap::new();
        if let Some(latest) = &latest {
            for chunk in missing_duty_dates.chunks(WAYBILL_BULK_INSERT_BATCH_SIZE) {
                let chunk_result = create_repeat_waybills_bulk(
                    pool,
                    gtfs_id,
                    &schedule_trip_id,
                    chunk,
                    &schedule_id,
                    schedule_trip_name.as_deref(),
                    schedule_start_time.as_deref(),
                    latest,
                )
                .await?;
                created.extend(chunk_result);
            }
        }

        // watermark_stuck freezes the watermark at skipped_no_prior_waybill -- every other
        // verdict is permanent, but a trip with no waybill history yet must keep retrying
        // rather than being marked "done" while still blocked.
        let mut watermark = generated_till;
        let mut watermark_stuck = false;

        for (date, duty_date, pre_verdict) in dates {
            match pre_verdict {
                PreVerdict::OutOfWindow | PreVerdict::OffDay => {
                    let verdict = if matches!(pre_verdict, PreVerdict::OutOfWindow) {
                        "out_of_window"
                    } else {
                        "off_day"
                    };
                    entries.push(RepeatWalkEntry {
                        schedule_trip_id: schedule_trip_id.clone(),
                        duty_date,
                        verdict: verdict.to_string(),
                        waybill_id: None,
                        waybill_no: None,
                    });
                    if !watermark_stuck {
                        watermark = Some(date);
                    }
                }
                PreVerdict::Eligible => {
                    if let Some(waybill_id) = existing.get(&duty_date) {
                        entries.push(RepeatWalkEntry {
                            schedule_trip_id: schedule_trip_id.clone(),
                            duty_date,
                            verdict: "exists".to_string(),
                            waybill_id: Some(waybill_id.clone()),
                            waybill_no: None,
                        });
                        if !watermark_stuck {
                            watermark = Some(date);
                        }
                    } else if dry_run {
                        entries.push(RepeatWalkEntry {
                            schedule_trip_id: schedule_trip_id.clone(),
                            duty_date,
                            verdict: "ok".to_string(),
                            waybill_id: None,
                            waybill_no: None,
                        });
                    } else if latest.is_none() {
                        entries.push(RepeatWalkEntry {
                            schedule_trip_id: schedule_trip_id.clone(),
                            duty_date,
                            verdict: "skipped_no_prior_waybill".to_string(),
                            waybill_id: None,
                            waybill_no: None,
                        });
                        watermark_stuck = true;
                    } else if let Some((waybill_id, waybill_no)) = created.get(&duty_date) {
                        entries.push(RepeatWalkEntry {
                            schedule_trip_id: schedule_trip_id.clone(),
                            duty_date,
                            verdict: "created".to_string(),
                            waybill_id: Some(waybill_id.clone()),
                            waybill_no: Some(waybill_no.clone()),
                        });
                        if !watermark_stuck {
                            watermark = Some(date);
                        }
                    } else {
                        // The bulk insert attempted this date but it wasn't in the RETURNING set:
                        // a concurrent caller (another reconciler tick, or a manual /generate
                        // call) created it between our existence check and this insert. That's
                        // the same as "exists" -- the waybill is there, the watermark can advance
                        // -- not the same as "no prior waybill", so it must not freeze it.
                        entries.push(RepeatWalkEntry {
                            schedule_trip_id: schedule_trip_id.clone(),
                            duty_date,
                            verdict: "exists".to_string(),
                            waybill_id: None,
                            waybill_no: None,
                        });
                        if !watermark_stuck {
                            watermark = Some(date);
                        }
                    }
                }
            }
        }

        // dry_run never writes anything, so it must not advance the watermark either.
        if !dry_run {
            if let Some(w) = watermark {
                if generated_till != Some(w) {
                    sqlx::query(
                        "UPDATE public.bus_schedule_trip_internal SET generated_till = $3
                         WHERE schedule_trip_id::text = $1 AND gtfs_id = $2",
                    )
                    .bind(&schedule_trip_id)
                    .bind(gtfs_id)
                    .bind(w)
                    .execute(pool)
                    .await
                    .map_err(|e| {
                        AppError::DbError(format!("walk_schedule_trip_repeats (watermark): {}", e))
                    })?;
                }
            }
        }
    }

    Ok(entries)
}

#[async_trait]
impl OperatorService for DBOperatorService {
    fn pool(&self) -> Option<&PgPool> {
        Some(&self.pool)
    }

    async fn get_one_row(
        &self,
        table: &str,
        gtfs_id: &str,
        query_params: HashMap<String, String>,
    ) -> AppResult<Option<InternalRow>> {
        validate_table(table)?;

        if query_params.is_empty() {
            return Err(AppError::BadRequest(
                "At least one query param required".to_string(),
            ));
        }

        for col in query_params.keys() {
            validate_column_name(col)?;
        }

        // Build WHERE clause dynamically; gtfs_id is always $1
        let cols: Vec<&str> = query_params.keys().map(|s| s.as_str()).collect();
        let vals: Vec<&str> = query_params.values().map(|s| s.as_str()).collect();

        // `::text` cast so equality works whether the column is `bigint` or `text`
        // (filter values arrive as strings) — same as query_rows.
        let extra_clause: String = cols
            .iter()
            .enumerate()
            .map(|(i, col)| format!("{}::text = ${}", col, i + 2))
            .collect::<Vec<_>>()
            .join(" AND ");

        let sql = format!(
            "SELECT row_to_json(t) FROM (SELECT * FROM public.{} WHERE gtfs_id = $1 AND {} AND deleted = false LIMIT 1) t",
            table, extra_clause
        );

        let mut q = sqlx::query_scalar::<_, Value>(&sql);
        q = q.bind(gtfs_id);
        for val in &vals {
            q = q.bind(val);
        }

        let val: Option<Value> = q
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("get_one_row {}: {}", table, e)))?;

        match val {
            Some(v) => Ok(Some(row_from_value(table, v)?)),
            None => Ok(None),
        }
    }

    async fn get_all_rows(
        &self,
        table: &str,
        gtfs_id: &str,
        limit: i64,
        offset: i64,
    ) -> AppResult<Vec<InternalRow>> {
        validate_table(table)?;
        // PKs are text UUIDs now, so `ORDER BY 1` is no longer newest-first; order by
        // created_at with the PK as a unique tiebreaker for stable LIMIT/OFFSET
        // pagination. Served by (gtfs_id, created_at DESC, pk DESC) partial indexes.
        let pk = table_pk(table)
            .ok_or_else(|| AppError::BadRequest(format!("No PK mapping for table: {}", table)))?;

        let sql = format!(
            "SELECT row_to_json(t) FROM (SELECT * FROM public.{} WHERE gtfs_id = $1 AND deleted = false ORDER BY created_at DESC, {} DESC LIMIT $2 OFFSET $3) t",
            table, pk
        );

        let vals: Vec<Value> = sqlx::query_scalar::<_, Value>(&sql)
            .bind(gtfs_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("get_all_rows {}: {}", table, e)))?;

        vals.into_iter().map(|v| row_from_value(table, v)).collect()
    }

    async fn query_rows(
        &self,
        table: &str,
        gtfs_id: &str,
        body: QueryBody,
    ) -> AppResult<Vec<InternalRow>> {
        validate_table(table)?;

        if body.filters.len() > MAX_QUERY_FILTERS {
            return Err(AppError::BadRequest(format!(
                "Too many filters: max {} allowed",
                MAX_QUERY_FILTERS
            )));
        }

        let known_cols: std::collections::HashSet<&str> = table_columns(table)
            .unwrap_or(&[])
            .iter()
            .copied()
            .collect();

        // Validated filters: (col, sql_op, val1)
        struct Filter {
            col: String,
            sql_op: &'static str,
            val1: String,
        }

        let mut valid_filters: Vec<Filter> = Vec::new();

        for f in &body.filters {
            if f.len() < 3 {
                return Err(AppError::BadRequest(
                    "Each filter must have at least 3 elements: [column, operator, value]"
                        .to_string(),
                ));
            }

            let col = &f[0];
            let op = f[1].as_str();

            let sql_op: &'static str = match op {
                "eq" => "=",
                "noteq" => "!=",
                "gt" => ">",
                "lt" => "<",
                "like" => "ILIKE",
                _ => {
                    return Err(AppError::BadRequest(format!(
                        "Unknown operator '{}'. Valid: eq, noteq, gt, lt, like",
                        op
                    )))
                }
            };

            // Automatically wrap the value with % wildcards for ILIKE
            let val1 = if op == "like" {
                format!("%{}%", f[2])
            } else {
                f[2].clone()
            };

            validate_column_name(col)?;

            if !known_cols.contains(col.as_str()) {
                return Err(AppError::BadRequest(format!(
                    "Unknown column '{}' for table '{}'",
                    col, table
                )));
            }

            valid_filters.push(Filter {
                col: col.clone(),
                sql_op,
                val1,
            });
        }

        if valid_filters.is_empty() {
            return Err(AppError::BadRequest(
                "At least one filter is required".to_string(),
            ));
        }

        // Build WHERE clause; gtfs_id = $1, filter params start at $2
        let mut param_idx: usize = 2;
        let mut where_parts: Vec<String> = Vec::new();
        let mut bind_vals: Vec<String> = Vec::new();

        for f in &valid_filters {
            where_parts.push(format!("{}::text {} ${}", f.col, f.sql_op, param_idx));
            bind_vals.push(f.val1.clone());
            param_idx += 1;
        }

        let limit = body.limit.unwrap_or(15).min(MAX_QUERY_LIMIT);
        let offset = body.offset.unwrap_or(0);

        // Same ordering rationale as get_all_rows: created_at + PK tiebreaker
        // instead of `ORDER BY 1` on a text-UUID primary key.
        let pk = table_pk(table)
            .ok_or_else(|| AppError::BadRequest(format!("No PK mapping for table: {}", table)))?;

        let sql = format!(
            "SELECT row_to_json(t) FROM (SELECT * FROM public.{} WHERE gtfs_id = $1 AND deleted = false AND {} ORDER BY created_at DESC, {} DESC LIMIT ${} OFFSET ${}) t",
            table,
            where_parts.join(" AND "),
            pk,
            param_idx,
            param_idx + 1,
        );

        let mut q = sqlx::query_scalar::<_, Value>(&sql);
        q = q.bind(gtfs_id);
        for v in &bind_vals {
            q = q.bind(v.as_str());
        }
        q = q.bind(limit).bind(offset);

        let vals: Vec<Value> = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("query_rows {}: {}", table, e)))?;

        vals.into_iter().map(|v| row_from_value(table, v)).collect()
    }

    async fn delete_one_row(&self, table: &str, gtfs_id: &str, data: Value) -> AppResult<u64> {
        validate_table(table)?;
        let pk = table_pk(table)
            .ok_or_else(|| AppError::Internal(format!("No PK for table: {}", table)))?;

        let obj = data
            .as_object()
            .ok_or_else(|| AppError::BadRequest("Body must be a JSON object".to_string()))?;

        let pk_value = obj.get(pk).ok_or_else(|| {
            AppError::BadRequest(format!("Body must contain the primary key: {}", pk))
        })?;

        let id = match pk_value {
            Value::Number(n) => n
                .as_i64()
                .map(|i| i.to_string())
                .or_else(|| n.as_f64().map(|f| f.to_string()))
                .ok_or_else(|| AppError::BadRequest("ID must be a number".to_string()))?,
            Value::String(s) => s.clone(),
            _ => {
                return Err(AppError::BadRequest(
                    "ID must be a string or number".to_string(),
                ))
            }
        };

        if vehicle_tag_master(table).is_some() {
            let tag: Option<String> = sqlx::query_scalar(&format!(
                "SELECT tag FROM public.{} WHERE {}::text = $1 AND gtfs_id = $2 AND deleted = false",
                table, pk
            ))
            .bind(&id)
            .bind(gtfs_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("delete_one_row {}: {}", table, e)))?;
            if let Some(tag) = tag {
                ensure_vehicle_tag_unused(&self.pool, table, gtfs_id, &tag).await?;
            }
        }

        // `::text` cast so the id predicate works whether the column is still
        // `bigint` (prod) or already migrated to `text` — bind the string either way.
        let sql = format!(
            "UPDATE public.{} SET deleted = true, updated_at = now() WHERE {}::text = $1 AND gtfs_id = $2 AND deleted = false",
            table, pk
        );

        let result = sqlx::query(&sql)
            .bind(&id)
            .bind(gtfs_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("delete_one_row {}: {}", table, e)))?;

        Ok(result.rows_affected())
    }

    async fn upsert_one_row(
        &self,
        table: &str,
        gtfs_id: &str,
        mut data: Value,
        to_regen: Option<Vec<String>>,
    ) -> AppResult<Value> {
        validate_table(table)?;
        let pk = table_pk(table)
            .ok_or_else(|| AppError::Internal(format!("No PK for table: {}", table)))?;

        let is_array = data.is_array();
        let mut arr = if let Some(a) = data.as_array_mut() {
            std::mem::take(a)
        } else if data.is_object() {
            vec![data]
        } else {
            return Err(AppError::BadRequest(
                "Body must be a JSON object or array of objects".to_string(),
            ));
        };

        if arr.is_empty() {
            return Err(AppError::BadRequest("Body is empty".to_string()));
        }

        // vehicles_internal stores these tags, so a tag is unique per feed, fixed once created, and a row is only
        // dropped through /crud/{table}/delete, which checks no vehicle still carries it.
        if vehicle_tag_master(table).is_some() {
            let mut sent: HashMap<String, Option<String>> = HashMap::new();
            for val in &arr {
                let Some(Value::String(tag)) = val.as_object().and_then(|o| o.get("tag")) else {
                    continue;
                };
                let id = match val.get(pk) {
                    Some(Value::String(id)) => Some(id.clone()),
                    _ => None,
                };
                if sent.insert(tag.clone(), id).is_some() {
                    return Err(AppError::BadRequest(format!(
                        "upsert_one_row {}: tag '{}' appears twice in the request",
                        table, tag
                    )));
                }
            }
            if !sent.is_empty() {
                let tags: Vec<String> = sent.keys().cloned().collect();
                let taken: Vec<(String, String)> = sqlx::query_as(&format!(
                    "SELECT {}, tag FROM public.{} WHERE gtfs_id = $1 AND tag = ANY($2)",
                    pk, table
                ))
                .bind(gtfs_id)
                .bind(&tags)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| AppError::DbError(format!("upsert_one_row {}: {}", table, e)))?;
                for (owner_id, tag) in taken {
                    if sent.get(&tag).and_then(|id| id.as_ref()) != Some(&owner_id) {
                        return Err(AppError::BadRequest(format!(
                            "upsert_one_row {}: tag '{}' already exists ({} = {}); send that id to update it",
                            table, tag, pk, owner_id
                        )));
                    }
                }
            }

            let mut existing_ids: Vec<String> = Vec::new();
            for val in &arr {
                let Some(obj) = val.as_object() else {
                    continue;
                };
                if obj.get("deleted").and_then(Value::as_bool) == Some(true) {
                    return Err(AppError::BadRequest(format!(
                        "upsert_one_row {}: delete through /crud/{}/delete, not by setting deleted",
                        table, table
                    )));
                }
                if let Some(Value::String(id)) = obj.get(pk) {
                    existing_ids.push(id.clone());
                }
            }
            if !existing_ids.is_empty() {
                let stored: HashMap<String, String> =
                    sqlx::query_as::<_, (String, String)>(&format!(
                        "SELECT {}, tag FROM public.{} WHERE {} = ANY($1) AND gtfs_id = $2",
                        pk, table, pk
                    ))
                    .bind(&existing_ids)
                    .bind(gtfs_id)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|e| AppError::DbError(format!("upsert_one_row {}: {}", table, e)))?
                    .into_iter()
                    .collect();
                for val in &arr {
                    let Some(obj) = val.as_object() else {
                        continue;
                    };
                    let (Some(Value::String(id)), Some(Value::String(tag))) =
                        (obj.get(pk), obj.get("tag"))
                    else {
                        continue;
                    };
                    if let Some(old) = stored.get(id) {
                        if old != tag {
                            return Err(AppError::BadRequest(format!(
                                "upsert_one_row {}: tag '{}' cannot be changed (vehicles store it); create a new row instead",
                                table, old
                            )));
                        }
                    }
                }
            }
        }

        // Auto-inject PK with a random ID if missing or null
        for val in arr.iter_mut() {
            if let Some(obj) = val.as_object_mut() {
                let missing = obj.get(pk).map_or(true, |v| v.is_null());
                if missing {
                    obj.insert(
                        pk.to_string(),
                        Value::String(field_generator::gen_random_id()),
                    );
                }
            }
        }

        // Enrich bus_schedule_trip_detail_internal: derive schedule_number / org_name /
        // shift_type_name from the parent schedule (via schedule_trip_id) when the caller
        // didn't supply them. The single-row create UI omits these, and the trip-detail
        // read path requires a non-null schedule_number, so we backfill here for all callers.
        if table == "bus_schedule_trip_detail_internal" {
            for val in arr.iter_mut() {
                let Some(obj) = val.as_object_mut() else {
                    continue;
                };
                let needs_enrich = ["schedule_number", "org_name", "shift_type_name"]
                    .iter()
                    .any(|k| obj.get(*k).map_or(true, |v| v.is_null()));
                let trip_id = obj
                    .get("schedule_trip_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                if let (true, Some(trip_id)) = (needs_enrich, trip_id) {
                    if let Some((schedule_number, org_name, shift_type_name)) =
                        fetch_schedule_meta_for_trip(&self.pool, &trip_id).await?
                    {
                        let mut set_if_absent = |key: &str, value: Option<String>| {
                            if let Some(v) = value {
                                if obj.get(key).map_or(true, |x| x.is_null()) {
                                    obj.insert(key.to_string(), Value::String(v));
                                }
                            }
                        };
                        set_if_absent("schedule_number", schedule_number);
                        set_if_absent("org_name", org_name);
                        set_if_absent("shift_type_name", shift_type_name);
                    }
                }
            }
        }

        // Apply field regeneration if requested
        if let Some(ref regen_fields) = to_regen {
            if let Some(columns) = table_columns(table) {
                field_generator::apply_regeneration(&mut arr, regen_fields, columns)?;
            } else {
                return Err(AppError::BadRequest(format!(
                    "Cannot regenerate fields: unknown table '{}'",
                    table
                )));
            }
        }

        let first_obj = arr[0]
            .as_object()
            .ok_or_else(|| AppError::BadRequest("Array must contain JSON objects".to_string()))?;

        if first_obj.is_empty() {
            return Err(AppError::BadRequest("First object is empty".to_string()));
        }

        // Build column list from caller's keys, excluding gtfs_id (we inject it ourselves)
        // Also exclude keys whose value is JSON null — omit-null semantics so that a partial
        // update (e.g. just {waybill_id, duty_date}) never triggers NOT NULL violations on
        // columns the caller didn't intend to touch.
        let mut cols: Vec<&str> = first_obj
            .keys()
            .filter(|k| k.as_str() != "gtfs_id" && !first_obj[k.as_str()].is_null())
            .map(|s| s.as_str())
            .collect();
        cols.push("gtfs_id"); // gtfs_id always last

        let update_set: Vec<String> = cols
            .iter()
            .map(|c| format!("{} = EXCLUDED.{}", c, c))
            .collect();

        let mut placeholders = Vec::new();
        let mut bind_index = 1;

        for _ in 0..arr.len() {
            let row_placeholders: Vec<String> = (0..cols.len())
                .map(|_| {
                    let s = format!("${}", bind_index);
                    bind_index += 1;
                    s
                })
                .collect();
            placeholders.push(format!("({})", row_placeholders.join(", ")));
        }

        let sql = format!(
            "INSERT INTO public.{} ({}) VALUES {} ON CONFLICT ({}) DO UPDATE SET {} RETURNING row_to_json({}) AS result",
            table,
            cols.join(", "),
            placeholders.join(", "),
            pk,
            update_set.join(", "),
            table
        );

        // Fetch the table's real column types so we coerce ids correctly across the
        // bigint->text migration: a numeric id may target a still-`bigint` column
        // (bind i64) or an already-migrated `text` column (bind String), and the
        // caller (old or new frontend) may send either a JSON number or string.
        // (Per-call lookup; cache by table name if this ever gets hot.)
        let col_types: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = $1",
        )
        .bind(table)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("upsert_one_row col types {}: {}", table, e)))?
        .into_iter()
        .collect();
        let is_int_col = |c: &str| {
            matches!(
                col_types.get(c).map(|s| s.as_str()),
                Some("bigint") | Some("integer") | Some("smallint")
            )
        };

        let mut q = sqlx::query_scalar::<_, Value>(&sql);

        for val in &arr {
            let obj = val.as_object().ok_or_else(|| {
                AppError::BadRequest("Array must contain JSON objects".to_string())
            })?;
            // bind all cols except gtfs_id first
            for col in cols.iter().filter(|c| **c != "gtfs_id") {
                let col_val = obj.get(*col).unwrap_or(&Value::Null);
                let int_col = is_int_col(col);
                match col_val {
                    Value::String(s) => {
                        if int_col {
                            // numeric string into a bigint/int column -> bind i64
                            match s.parse::<i64>() {
                                Ok(i) => q = q.bind(i),
                                Err(_) => {
                                    return Err(AppError::BadRequest(format!(
                                        "Column '{}' is integer but value '{}' is not numeric",
                                        col, s
                                    )))
                                }
                            }
                        } else if col.ends_with("_at") || col.starts_with("effective_") {
                            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                                q = q.bind(dt.with_timezone(&chrono::Utc));
                            } else if let Ok(dt) = s.parse::<chrono::DateTime<chrono::Utc>>() {
                                q = q.bind(dt);
                            } else {
                                q = q.bind(s.as_str());
                            }
                        } else {
                            q = q.bind(s.as_str());
                        }
                    }
                    Value::Number(n) => {
                        if int_col {
                            // bigint/int column -> bind the integer directly
                            if let Some(i) = n.as_i64() {
                                q = q.bind(i);
                            } else {
                                return Err(AppError::BadRequest(format!(
                                    "Column '{}': numeric value not representable as integer",
                                    col
                                )));
                            }
                        } else if col.ends_with("_id") {
                            // already-migrated text id column -> coerce number to string
                            if let Some(i) = n.as_i64() {
                                q = q.bind(i.to_string());
                            } else if let Some(f) = n.as_f64() {
                                q = q.bind(f.to_string());
                            } else {
                                return Err(AppError::BadRequest(format!(
                                    "Column '{}': numeric value not representable as string",
                                    col
                                )));
                            }
                        } else if let Some(i) = n.as_i64() {
                            q = q.bind(i);
                        } else if let Some(f) = n.as_f64() {
                            q = q.bind(f);
                        } else {
                            return Err(AppError::BadRequest(format!(
                                "Column '{}': numeric value not representable",
                                col
                            )));
                        }
                    }
                    Value::Bool(b) => q = q.bind(b),
                    Value::Null => q = q.bind(Option::<String>::None),
                    _ => {
                        return Err(AppError::BadRequest(
                            "Unsupported JSON value type for key".to_string(),
                        ))
                    }
                }
            }
            // inject gtfs_id last
            q = q.bind(gtfs_id);
        }

        let results = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("upsert_one_row {}: {}", table, e)))?;

        let ret = if is_array {
            Value::Array(results)
        } else {
            results.into_iter().next().unwrap_or(Value::Null)
        };
        Ok(ret)
    }

    async fn get_service_types_list(&self, gtfs_id: &str) -> AppResult<Vec<ServiceTypeRow>> {
        sqlx::query_as::<_, ServiceTypeRow>(
            "SELECT service_type_id, service_type_code, service_type_name
             FROM public.service_type_internal
             WHERE deleted = false AND gtfs_id = $1
             ORDER BY service_type_name",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_service_types_list: {}", e)))
    }

    async fn get_routes_list(&self, gtfs_id: &str) -> AppResult<Vec<RouteRow>> {
        sqlx::query_as::<_, RouteRow>(
            "SELECT route_id, route_number, route_name, route_direction, start_point_id, end_point_id, encoded_polyline, route_tag, route_distance::float8 AS route_distance
             FROM public.route_internal
             WHERE deleted = false AND gtfs_id = $1
             ORDER BY route_number",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_routes_list: {}", e)))
    }

    async fn get_depot_names_and_ids(&self, gtfs_id: &str) -> AppResult<Vec<DepotRow>> {
        sqlx::query_as::<_, DepotRow>(
            "SELECT entity_id, entity_name
             FROM public.entities_internal
             WHERE deleted = false AND gtfs_id = $1
             ORDER BY entity_name",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_depot_names_and_ids: {}", e)))
    }

    // ── Waybill Repeater ────────────────────────────────────────────────
    // Recurrence lives on the schedule trip itself -- no separate table, and deliberately no
    // vehicle/crew/device here (generation derives those from the most recent actual waybill).

    async fn get_schedule_trip_repeat_config(
        &self,
        gtfs_id: &str,
        schedule_trip_id: &str,
    ) -> AppResult<ScheduleTripRepeatConfig> {
        sqlx::query_as::<_, ScheduleTripRepeatConfig>(
            "SELECT schedule_trip_id::text, repeat_status, valid_from, valid_until, recurrence_days
             FROM public.bus_schedule_trip_internal
             WHERE schedule_trip_id::text = $1 AND gtfs_id = $2",
        )
        .bind(schedule_trip_id)
        .bind(gtfs_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_schedule_trip_repeat_config: {}", e)))?
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "schedule_trip_id '{}' not found for gtfs_id '{}'",
                schedule_trip_id, gtfs_id
            ))
        })
    }

    async fn set_schedule_trip_repeat_config(
        &self,
        gtfs_id: &str,
        schedule_trip_id: &str,
        repeat_status: &str,
        valid_from: Option<NaiveDate>,
        valid_until: Option<NaiveDate>,
        recurrence_days: Vec<i16>,
    ) -> AppResult<ScheduleTripRepeatConfig> {
        if !repeat_statuses().contains(&repeat_status) {
            return Err(AppError::BadRequest(format!(
                "Invalid repeat_status '{}'. Valid: {:?}",
                repeat_status,
                repeat_statuses()
            )));
        }
        // Activating with no start date or no days picked is never meaningful -- it would either
        // not know when to start, or never fire at all. Deactivating has no such requirement.
        if repeat_status == "active" {
            if valid_from.is_none() {
                return Err(AppError::BadRequest(
                    "valid_from is required to activate a repeat".to_string(),
                ));
            }
            if recurrence_days.is_empty() {
                return Err(AppError::BadRequest(
                    "recurrence_days must include at least one day to activate a repeat"
                        .to_string(),
                ));
            }
        }
        if let (Some(from), Some(until)) = (valid_from, valid_until) {
            if until < from {
                return Err(AppError::BadRequest(
                    "valid_until cannot be before valid_from".to_string(),
                ));
            }
        }
        for day in &recurrence_days {
            if !(1..=7).contains(day) {
                return Err(AppError::BadRequest(format!(
                    "recurrence_days values must be 1-7 (ISO weekday, 1=Monday), got {}",
                    day
                )));
            }
        }

        // Reset generated_till -- a changed window/day set can un-skip a previously out_of_window
        // or off_day date, so a stale watermark must not survive the edit.
        sqlx::query_as::<_, ScheduleTripRepeatConfig>(
            "UPDATE public.bus_schedule_trip_internal
             SET repeat_status = $3, valid_from = $4, valid_until = $5, recurrence_days = $6,
                 generated_till = NULL, updated_at = now()
             WHERE schedule_trip_id::text = $1 AND gtfs_id = $2
             RETURNING schedule_trip_id::text, repeat_status, valid_from, valid_until, recurrence_days",
        )
        .bind(schedule_trip_id)
        .bind(gtfs_id)
        .bind(repeat_status)
        .bind(valid_from)
        .bind(valid_until)
        .bind(&recurrence_days)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("set_schedule_trip_repeat_config: {}", e)))?
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "schedule_trip_id '{}' not found for gtfs_id '{}'",
                schedule_trip_id, gtfs_id
            ))
        })
    }

    async fn preview_waybill_repeats(
        &self,
        gtfs_id: &str,
        from: NaiveDate,
        to: NaiveDate,
        schedule_trip_ids: Option<Vec<String>>,
    ) -> AppResult<Vec<RepeatWalkEntry>> {
        walk_schedule_trip_repeats(
            &self.pool,
            gtfs_id,
            from,
            to,
            schedule_trip_ids.as_deref(),
            true,
        )
        .await
    }

    async fn generate_waybill_repeats(
        &self,
        gtfs_id: &str,
        from: NaiveDate,
        to: NaiveDate,
        schedule_trip_ids: Option<Vec<String>>,
    ) -> AppResult<Vec<RepeatWalkEntry>> {
        walk_schedule_trip_repeats(
            &self.pool,
            gtfs_id,
            from,
            to,
            schedule_trip_ids.as_deref(),
            false,
        )
        .await
    }

    async fn query_vehicles(
        &self,
        gtfs_id: &str,
        vehicle_no: Option<&str>,
        tag_number: Option<&str>,
        fleet_no: Option<&str>,
        vehicle_tag: Option<&str>,
    ) -> AppResult<Vec<FleetRow>> {
        if vehicle_no.is_none()
            && tag_number.is_none()
            && fleet_no.is_none()
            && vehicle_tag.is_none()
        {
            return Err(AppError::BadRequest(
                "queryVehicle: at least one of vehicle_no, tag_number, fleet_no, or vehicle_tag must be provided"
                    .to_string(),
            ));
        }

        let mut where_parts: Vec<String> =
            vec!["gtfs_id = $1".to_string(), "deleted = false".to_string()];
        let mut param_idx = 2usize;
        if vehicle_no.is_some() {
            where_parts.push(format!("vehicle_no = ${}", param_idx));
            param_idx += 1;
        }
        if tag_number.is_some() {
            where_parts.push(format!("tag_number = ${}", param_idx));
            param_idx += 1;
        }
        if fleet_no.is_some() {
            where_parts.push(format!("fleet_no = ${}", param_idx));
            param_idx += 1;
        }
        if vehicle_tag.is_some() {
            where_parts.push(format!("vehicle_tags @> ARRAY[${}]::text[]", param_idx));
        }

        let sql = format!(
            "SELECT vehicle_id, created_at, fleet_no, tag_number, status, updated_at, vehicle_no, vehicle_variant, vehicle_tags, bus_service_type_id, entity_id, organization_id \
             FROM public.vehicles_internal \
             WHERE {} \
             ORDER BY created_at DESC NULLS LAST, vehicle_id DESC \
             LIMIT {}",
            where_parts.join(" AND "),
            MAX_QUERY_LIMIT,
        );

        let mut q = sqlx::query_as::<_, FleetRow>(&sql).bind(gtfs_id);
        if let Some(v) = vehicle_no {
            q = q.bind(v);
        }
        if let Some(t) = tag_number {
            q = q.bind(t);
        }
        if let Some(f) = fleet_no {
            q = q.bind(f);
        }
        if let Some(t) = vehicle_tag {
            q = q.bind(t);
        }
        q.fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("query_vehicles: {}", e)))
    }

    async fn upsert_vehicles(
        &self,
        gtfs_id: &str,
        mut items: Vec<VehicleUpsertRequest>,
    ) -> AppResult<Vec<FleetRow>> {
        if items.is_empty() {
            return Err(AppError::BadRequest(
                "upsertVehicles: body must contain at least one vehicle".to_string(),
            ));
        }
        if items.len() > MAX_UPSERT_BATCH_SIZE {
            return Err(AppError::BadRequest(format!(
                "upsertVehicles: batch size {} exceeds max {}",
                items.len(),
                MAX_UPSERT_BATCH_SIZE
            )));
        }

        // Only the Text form needs canonicalising; a JSON number arrives already exact.
        let norm_id = |i: usize, field: &str, slot: &mut Option<IdValue>| -> AppResult<()> {
            let trimmed = match slot.as_ref() {
                Some(IdValue::Text(s)) => s.trim().to_string(),
                _ => return Ok(()),
            };
            if trimmed.is_empty() {
                return Err(AppError::BadRequest(format!(
                    "upsertVehicles: items[{}].{}, when provided, must be non-empty",
                    i, field
                )));
            }
            *slot = Some(IdValue::Text(trimmed));
            Ok(())
        };

        let mut seen_vehicle_no: HashMap<String, usize> = HashMap::with_capacity(items.len());
        let mut seen_fleet: HashMap<String, usize> = HashMap::new();
        let mut vehicle_nos: Vec<String> = Vec::with_capacity(items.len());
        // Trim + length-cap here so canonical form flows into dedup, pre-check maps, and the unique indexes; varchar(N) breaches surface as 400 instead of 22001 500.
        for (i, v) in items.iter_mut().enumerate() {
            let vehicle_no = v.vehicle_no.trim().to_string();
            if vehicle_no.is_empty() {
                return Err(AppError::BadRequest(format!(
                    "upsertVehicles: items[{}].vehicle_no must be non-empty",
                    i
                )));
            }
            let vn_chars = vehicle_no.chars().count();
            if vn_chars > 12 {
                return Err(AppError::BadRequest(format!(
                    "upsertVehicles: items[{}].vehicle_no exceeds 12 chars (got {})",
                    i, vn_chars
                )));
            }
            v.vehicle_no = vehicle_no.clone();

            if let Some(fn_raw) = v.fleet_no.as_deref() {
                let fleet_no = fn_raw.trim().to_string();
                if fleet_no.is_empty() {
                    return Err(AppError::BadRequest(format!(
                        "upsertVehicles: items[{}].fleet_no, when provided, must be non-empty",
                        i
                    )));
                }
                let fn_chars = fleet_no.chars().count();
                if fn_chars > 25 {
                    return Err(AppError::BadRequest(format!(
                        "upsertVehicles: items[{}].fleet_no exceeds 25 chars (got {})",
                        i, fn_chars
                    )));
                }
                if let Some(prev_i) = seen_fleet.insert(fleet_no.clone(), i) {
                    return Err(AppError::BadRequest(format!(
                        "upsertVehicles: duplicate fleet_no '{}' at items[{}] and items[{}]",
                        fleet_no, prev_i, i
                    )));
                }
                v.fleet_no = Some(fleet_no);
            }

            if let Some(tn_raw) = v.tag_number.as_deref() {
                let tn = tn_raw.trim().to_string();
                if tn.is_empty() {
                    return Err(AppError::BadRequest(format!(
                        "upsertVehicles: items[{}].tag_number, when provided, must be non-empty",
                        i
                    )));
                }
                v.tag_number = Some(tn);
            }

            if let Some(st_raw) = v.status.as_deref() {
                let st = st_raw.trim().to_string();
                if st.is_empty() {
                    return Err(AppError::BadRequest(format!(
                        "upsertVehicles: items[{}].status, when provided, must be non-empty",
                        i
                    )));
                }
                let st_chars = st.chars().count();
                if st_chars > 50 {
                    return Err(AppError::BadRequest(format!(
                        "upsertVehicles: items[{}].status exceeds 50 chars (got {})",
                        i, st_chars
                    )));
                }
                v.status = Some(st);
            }

            if let Some(tags) = v.vehicle_tags.as_mut() {
                let mut seen_tags: HashSet<String> = HashSet::with_capacity(tags.len());
                for (j, tag) in tags.iter_mut().enumerate() {
                    let t = tag.trim().to_string();
                    if t.is_empty() {
                        return Err(AppError::BadRequest(format!(
                            "upsertVehicles: items[{}].vehicle_tags[{}] must be non-empty",
                            i, j
                        )));
                    }
                    if !seen_tags.insert(t.clone()) {
                        return Err(AppError::BadRequest(format!(
                            "upsertVehicles: items[{}].vehicle_tags repeats '{}'",
                            i, t
                        )));
                    }
                    *tag = t;
                }
            }

            norm_id(i, "bus_service_type_id", &mut v.bus_service_type_id)?;
            norm_id(i, "entity_id", &mut v.entity_id)?;
            norm_id(i, "organization_id", &mut v.organization_id)?;

            if let Some(prev_i) = seen_vehicle_no.insert(vehicle_no.clone(), i) {
                return Err(AppError::BadRequest(format!(
                    "upsertVehicles: duplicate vehicle_no '{}' at items[{}] and items[{}]",
                    vehicle_no, prev_i, i
                )));
            }
            vehicle_nos.push(vehicle_no);
        }

        let tags_to_check: Vec<String> = items
            .iter()
            .flat_map(|v| v.vehicle_tags.iter().flatten().cloned())
            .collect::<HashSet<String>>()
            .into_iter()
            .collect();
        let unknown =
            inactive_vehicle_tags(&self.pool, "vehicle_tag_internal", gtfs_id, &tags_to_check)
                .await?;
        if !unknown.is_empty() {
            return Err(AppError::BadRequest(format!(
                "upsertVehicles: vehicle_tags {:?} not active in vehicle_tag_internal for feed {}",
                unknown, gtfs_id
            )));
        }

        // The column list built below is shared across every row, so all items must have the same optional-field pattern — otherwise mismatched items either silently drop columns or bind NULL through a NOT NULL column.
        let shape = |v: &VehicleUpsertRequest| {
            (
                v.fleet_no.is_some(),
                v.tag_number.is_some(),
                v.status.is_some(),
                v.vehicle_variant.is_some(),
                v.vehicle_tags.is_some(),
                v.bus_service_type_id.is_some(),
                v.entity_id.is_some(),
                v.organization_id.is_some(),
            )
        };
        let shape0 = shape(&items[0]);
        for (i, item) in items.iter().enumerate().skip(1) {
            if shape(item) != shape0 {
                return Err(AppError::BadRequest(format!(
                    "upsertVehicles: items[{}] must set the same combination of fleet_no/tag_number/status/vehicle_variant/vehicle_tags/bus_service_type_id/entity_id/organization_id as items[0]",
                    i
                )));
            }
        }

        // Generate vehicle_id in app code — every other insert path uses field_generator, so the schema's DEFAULT nextval() sequence is stale (bulk CSV imports skip it) and relying on it 23505s the pkey. Excluded from UPDATE SET so ON CONFLICT preserves the existing vehicle_id.
        let mut cols: Vec<&str> = vec!["vehicle_id", "vehicle_no"];
        if shape0.0 {
            cols.push("fleet_no");
        }
        if shape0.1 {
            cols.push("tag_number");
        }
        if shape0.2 {
            cols.push("status");
        }
        if shape0.3 {
            cols.push("vehicle_variant");
        }
        if shape0.4 {
            cols.push("vehicle_tags");
        }
        if shape0.5 {
            cols.push("bus_service_type_id");
        }
        if shape0.6 {
            cols.push("entity_id");
        }
        if shape0.7 {
            cols.push("organization_id");
        }
        cols.push("gtfs_id");

        let per_row = cols.len() - 1;
        let gtfs_param = items.len() * per_row + 1;
        let mut placeholders = Vec::with_capacity(items.len());
        let mut idx = 1usize;
        for _ in 0..items.len() {
            let row: Vec<String> = (0..per_row)
                .map(|_| {
                    let p = format!("${}", idx);
                    idx += 1;
                    p
                })
                .chain(std::iter::once(format!("${}", gtfs_param)))
                .collect();
            placeholders.push(format!("({})", row.join(", ")));
        }

        let update_set: String = cols
            .iter()
            .filter(|c| **c != "vehicle_no" && **c != "gtfs_id" && **c != "vehicle_id")
            .map(|c| format!("{} = EXCLUDED.{}", c, c))
            .chain(std::iter::once("updated_at = now()".to_string()))
            .collect::<Vec<_>>()
            .join(", ");

        let sql = format!(
            "INSERT INTO public.vehicles_internal ({}) VALUES {} \
             ON CONFLICT (gtfs_id, vehicle_no) WHERE deleted = false \
             DO UPDATE SET {} \
             RETURNING vehicle_id, vehicle_no, fleet_no, tag_number, created_at, status, updated_at, vehicle_variant, vehicle_tags, bus_service_type_id, entity_id, organization_id",
            cols.join(", "),
            placeholders.join(", "),
            update_set
        );

        let mut q = sqlx::query_as::<_, FleetRow>(&sql);
        for item in &items {
            let vid: String = field_generator::gen_random_id();
            q = q.bind(vid);
            q = q.bind(item.vehicle_no.clone());
            if cols.contains(&"fleet_no") {
                q = q.bind(item.fleet_no.clone());
            }
            if cols.contains(&"tag_number") {
                q = q.bind(item.tag_number.clone());
            }
            if cols.contains(&"status") {
                q = q.bind(item.status.clone());
            }
            if cols.contains(&"vehicle_variant") {
                q = q.bind(item.vehicle_variant.map(|v| v.as_str()));
            }
            if cols.contains(&"vehicle_tags") {
                q = q.bind(item.vehicle_tags.clone());
            }
            // Bound as text like vehicle_id above: these columns were carried to text by the same id migration, so Int(5) and Text("5") must land identically.
            if cols.contains(&"bus_service_type_id") {
                q = q.bind(item.bus_service_type_id.as_ref().map(|v| v.to_string()));
            }
            if cols.contains(&"entity_id") {
                q = q.bind(item.entity_id.as_ref().map(|v| v.to_string()));
            }
            if cols.contains(&"organization_id") {
                q = q.bind(item.organization_id.as_ref().map(|v| v.to_string()));
            }
        }
        q = q.bind(gtfs_id);

        // 23505 (unique_violation), 23502 (not_null_violation), 23503/23514 (foreign_key/check_violation), 42P10 (undefined_object — the (gtfs_id, vehicle_no) unique index is missing or INVALID after a failed CONCURRENTLY build), 42804 (datatype_mismatch — an id column not yet migrated off bigint). Rewrite all as 400 so ops sees an actionable message rather than a 500.
        let returned = match q.fetch_all(&self.pool).await {
            Ok(rows) => rows,
            Err(sqlx::Error::Database(db_err))
                if matches!(
                    db_err.code().as_deref(),
                    Some("23505")
                        | Some("23502")
                        | Some("23503")
                        | Some("23514")
                        | Some("42P10")
                        | Some("42804")
                ) =>
            {
                return Err(AppError::BadRequest(format!(
                    "upsertVehicles: {} ({})",
                    db_err.message(),
                    db_err.code().as_deref().unwrap_or("?"),
                )));
            }
            Err(e) => return Err(AppError::DbError(format!("upsert_vehicles: {}", e))),
        };

        // RETURNING order isn't guaranteed for multi-row upsert — restore input order by vehicle_no.
        let mut by_vn: HashMap<String, FleetRow> = returned
            .into_iter()
            .filter_map(|r| r.vehicle_no.clone().map(|vn| (vn, r)))
            .collect();
        vehicle_nos
            .iter()
            .enumerate()
            .map(|(i, vn)| {
                by_vn.remove(vn).ok_or_else(|| {
                    AppError::Internal(format!(
                        "upsert_vehicles: no returned row for items[{}] vehicle_no '{}'",
                        i, vn
                    ))
                })
            })
            .collect()
    }

    async fn delete_vehicle_by_id(&self, gtfs_id: &str, vehicle_id: &str) -> AppResult<u64> {
        if vehicle_id.trim().is_empty() {
            return Err(AppError::BadRequest(
                "deleteVehicle: vehicle_id path segment is required".to_string(),
            ));
        }
        let result = sqlx::query(
            "UPDATE public.vehicles_internal \
                SET deleted = true, updated_at = now() \
              WHERE vehicle_id = $1 \
                AND gtfs_id = $2 \
                AND deleted = false",
        )
        .bind(vehicle_id)
        .bind(gtfs_id)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("delete_vehicle_by_id: {}", e)))?;

        Ok(result.rows_affected())
    }

    async fn get_schedule_numbers(&self, gtfs_id: &str) -> AppResult<Vec<ScheduleNumberRow>> {
        sqlx::query_as::<_, ScheduleNumberRow>(
            "SELECT schedule_id, schedule_number
             FROM public.bus_schedule_internal
             WHERE deleted = false AND gtfs_id = $1
             ORDER BY schedule_number",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_schedule_numbers: {}", e)))
    }

    async fn get_schedule_trip_details_by_schedule_number(
        &self,
        gtfs_id: &str,
        schedule_number: &str,
    ) -> AppResult<Vec<TripDetailRow>> {
        sqlx::query_as::<_, TripDetailRow>(
            r#"
            SELECT
                d.schedule_trip_detail_id,
                d.trip_number,
                d.trip_order,
                d.trip_type,
                d.start_time,
                d.end_time,
                d.break_time,
                d.break_type,
                d.shift_type_name,
                d.distance,
                d.route_number_id as route_id,
                d.schedule_trip_id,
                d.is_active_trip
            FROM public.bus_schedule_trip_detail_internal d
            JOIN public.bus_schedule_trip_internal t USING (schedule_trip_id)
            JOIN public.bus_schedule_internal s USING (schedule_id)
            WHERE s.schedule_number = $1
              AND d.deleted = false
              AND d.gtfs_id = $2
            ORDER BY d.trip_order
            "#,
        )
        .bind(schedule_number)
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_schedule_trip_details: {}", e)))
    }

    async fn get_fleets(
        &self,
        gtfs_id: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> AppResult<Vec<FleetRow>> {
        let mut sql = String::from(
            "SELECT vehicle_id, vehicle_no, fleet_no, tag_number, created_at, status, updated_at, vehicle_variant, vehicle_tags, bus_service_type_id, entity_id, organization_id \
             FROM public.vehicles_internal \
             WHERE deleted = false AND gtfs_id = $1 \
             ORDER BY vehicle_no",
        );
        let mut param_idx = 2usize;
        if limit.is_some() {
            sql.push_str(&format!(" LIMIT ${}", param_idx));
            param_idx += 1;
        }
        if offset.is_some() {
            sql.push_str(&format!(" OFFSET ${}", param_idx));
        }
        let mut q = sqlx::query_as::<_, FleetRow>(&sql).bind(gtfs_id);
        if let Some(l) = limit {
            q = q.bind(l);
        }
        if let Some(o) = offset {
            q = q.bind(o);
        }
        q.fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("get_fleets: {}", e)))
    }

    async fn get_conductor_data(
        &self,
        gtfs_id: &str,
        token: &str,
    ) -> AppResult<Option<EmployeeRow>> {
        let designation_id = self.designation_id_for(gtfs_id, "conductors").await?;

        sqlx::query_as::<_, EmployeeRow>(
            "SELECT emp_id, first_name, last_name, token_no, mobile_no
             FROM public.employees_internal
             WHERE token_no = $1
               AND designation_id::text = $2
               AND deleted = false
               AND gtfs_id = $3
             LIMIT 1",
        )
        .bind(token)
        .bind(designation_id)
        .bind(gtfs_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_conductor_data: {}", e)))
    }

    async fn get_driver_info(&self, gtfs_id: &str, token: &str) -> AppResult<Option<EmployeeRow>> {
        let designation_id = self.designation_id_for(gtfs_id, "drivers").await?;

        sqlx::query_as::<_, EmployeeRow>(
            "SELECT emp_id, first_name, last_name, token_no, mobile_no
             FROM public.employees_internal
             WHERE token_no = $1
               AND designation_id::text = $2
               AND deleted = false
               AND gtfs_id = $3
             LIMIT 1",
        )
        .bind(token)
        .bind(designation_id)
        .bind(gtfs_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_driver_info: {}", e)))
    }

    async fn get_device_ids(&self, gtfs_id: &str) -> AppResult<Vec<String>> {
        {
            let cache = self.device_ids_cache.read().await;
            if let Some((ids, ts)) = cache.etm_ids.get(gtfs_id) {
                if !Self::cache_expired(*ts, DEVICE_CACHE_SECS) {
                    info!("device_ids cache HIT");
                    return Ok(ids.clone());
                }
            }
        }

        info!("device_ids cache MISS");
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT DISTINCT etm_serial_no
             FROM public.fleet_etm_mapping_internal
             WHERE deleted = false AND etm_serial_no IS NOT NULL AND gtfs_id = $1
             ORDER BY etm_serial_no",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_device_ids: {}", e)))?;

        let ids: Vec<String> = rows.into_iter().map(|(s,)| s).collect();

        let mut cache = self.device_ids_cache.write().await;
        cache
            .etm_ids
            .insert(gtfs_id.to_string(), (ids.clone(), SystemTime::now()));
        Ok(ids)
    }

    async fn get_tablet_ids(&self, gtfs_id: &str) -> AppResult<Vec<String>> {
        {
            let cache = self.tablet_ids_cache.read().await;
            if let Some((ids, ts)) = cache.tablet_ids.get(gtfs_id) {
                if !Self::cache_expired(*ts, DEVICE_CACHE_SECS) {
                    info!("tablet_ids cache HIT");
                    return Ok(ids.clone());
                }
            }
        }

        info!("tablet_ids cache MISS");
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT DISTINCT obu_id
             FROM public.fleet_obu_mapping_internal
             WHERE deleted = false AND obu_id IS NOT NULL AND gtfs_id = $1
             ORDER BY obu_id",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_tablet_ids: {}", e)))?;

        let ids: Vec<String> = rows.into_iter().map(|(s,)| s).collect();

        let mut cache = self.tablet_ids_cache.write().await;
        cache
            .tablet_ids
            .insert(gtfs_id.to_string(), (ids.clone(), SystemTime::now()));
        Ok(ids)
    }

    async fn get_operators(&self, gtfs_id: &str, role: &str) -> AppResult<Vec<EmployeeRow>> {
        let designation_id = self.designation_id_for(gtfs_id, role).await?;

        sqlx::query_as::<_, EmployeeRow>(
            "SELECT emp_id, first_name, last_name, token_no, mobile_no
             FROM public.employees_internal
             WHERE designation_id::text = $1
               AND deleted = false
               AND gtfs_id = $2
             ORDER BY first_name",
        )
        .bind(designation_id)
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_operators: {}", e)))
    }

    async fn update_waybill_status(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        status: &str,
    ) -> AppResult<u64> {
        if !waybill_statuses().contains(&status) {
            return Err(AppError::BadRequest(format!(
                "Invalid status '{}'. Valid: {:?}",
                status,
                waybill_statuses()
            )));
        }

        // First, get the schedule_trip_id for this waybill.
        // `::text` casts make the id predicates work whether the column is still
        // `bigint` (prod) or already migrated to `text` (local) — bind a string either way.
        let schedule_trip_id: Option<String> = sqlx::query_scalar(
            "SELECT schedule_trip_id::text FROM public.waybills_internal WHERE waybill_id::text = $1 AND gtfs_id = $2",
        )
        .bind(&waybill_id)
        .bind(gtfs_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("Failed to get schedule_trip_id: {}", e)))?;

        // Update the waybill status
        let query_str = if status == "audited" {
            "UPDATE public.waybills_internal SET status = $1, updated_at = now(), audited_date = now() WHERE waybill_id::text = $2 AND gtfs_id = $3"
        } else {
            "UPDATE public.waybills_internal SET status = $1, updated_at = now() WHERE waybill_id::text = $2 AND gtfs_id = $3"
        };
        let result = sqlx::query(query_str)
            .bind(status)
            .bind(&waybill_id)
            .bind(gtfs_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("update_waybill_status: {}", e)))?;
        if status == "online" {
            crate::services::trip_actuals::create_scheduled_rows(&self.pool, gtfs_id, &waybill_id)
                .await;
        }

        // If status is 'closed' or 'audited' and we have a schedule_trip_id,
        // set all is_active_trip to false and is_completed to false in bus_schedule_trip_detail_internal
        if (status == "closed" || status == "audited") && schedule_trip_id.is_some() {
            sqlx::query(
                "UPDATE public.bus_schedule_trip_detail_internal SET is_active_trip = false, is_completed = false, is_cancelled = false WHERE schedule_trip_id::text = $1 AND gtfs_id = $2",
            )
            .bind(schedule_trip_id)
            .bind(gtfs_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("Failed to update is_active_trip/is_completed: {}", e)))?;
        }

        Ok(result.rows_affected())
    }

    async fn update_waybill_status_v2(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        status: &str,
        reset_trips: bool,
    ) -> AppResult<u64> {
        if !waybill_statuses().contains(&status) {
            return Err(AppError::BadRequest(format!(
                "Invalid status '{}'. Valid: {:?}",
                status,
                waybill_statuses()
            )));
        }

        let query_str = if status == "audited" {
            "UPDATE public.waybills_internal SET status = $1, updated_at = now(), audited_date = now() WHERE waybill_id::text = $2 AND gtfs_id = $3"
        } else {
            "UPDATE public.waybills_internal SET status = $1, updated_at = now() WHERE waybill_id::text = $2 AND gtfs_id = $3"
        };
        let result = sqlx::query(query_str)
            .bind(status)
            .bind(&waybill_id)
            .bind(gtfs_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("update_waybill_status_v2: {}", e)))?;
        if status == "online" {
            crate::services::trip_actuals::create_scheduled_rows(&self.pool, gtfs_id, &waybill_id)
                .await;
        }

        if reset_trips {
            // Only look up the schedule_trip_id when we actually need to reset trips.
            let schedule_trip_id: Option<String> = sqlx::query_scalar(
                "SELECT schedule_trip_id::text FROM public.waybills_internal WHERE waybill_id::text = $1 AND gtfs_id = $2",
            )
            .bind(&waybill_id)
            .bind(gtfs_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("Failed to get schedule_trip_id: {}", e)))?;

            if let Some(stid) = schedule_trip_id {
                sqlx::query(
                    "UPDATE public.bus_schedule_trip_detail_internal SET is_active_trip = false, is_completed = false, is_cancelled = false WHERE schedule_trip_id::text = $1 AND gtfs_id = $2",
                )
                .bind(stid)
                .bind(gtfs_id)
                .execute(&self.pool)
                .await
                .map_err(|e| AppError::DbError(format!("reset_trips update failed: {}", e)))?;
            }
        }

        Ok(result.rows_affected())
    }

    async fn update_waybill_fleet_number(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        fleet_no: &str,
    ) -> AppResult<u64> {
        let result = sqlx::query(
            "UPDATE public.waybills_internal SET vehicle_no = $1, updated_at = now() WHERE waybill_id::text = $2 AND gtfs_id = $3",
        )
        .bind(fleet_no)
        .bind(waybill_id)
        .bind(gtfs_id)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("update_waybill_fleet_number: {}", e)))?;

        Ok(result.rows_affected())
    }

    async fn update_waybill_details(
        &self,
        gtfs_id: &str,
        body: &crate::models::UpdateWaybillDetailsBody,
    ) -> AppResult<u64> {
        if let Some(status) = body.status.as_deref() {
            if !waybill_statuses().contains(&status) {
                return Err(AppError::BadRequest(format!(
                    "Invalid status '{}'. Valid: {:?}",
                    status,
                    waybill_statuses()
                )));
            }
        }
        // COALESCE => only provided (non-null) fields change; identity/schedule columns are never listed,
        // so they cannot be modified through this endpoint.
        let result = sqlx::query(
            "UPDATE public.waybills_internal SET \
               vehicle_no = COALESCE($1, vehicle_no), \
               driver_token_no = COALESCE($2, driver_token_no), \
               driver_name = COALESCE($3, driver_name), \
               conductor_token_no = COALESCE($4, conductor_token_no), \
               conductor_name = COALESCE($5, conductor_name), \
               no_of_device = COALESCE($6, no_of_device), \
               device_serial_number = COALESCE($7, device_serial_number), \
               status = COALESCE($8, status), \
               audited_date = CASE WHEN $8 = 'audited' THEN now() ELSE audited_date END, \
               updated_at = now() \
             WHERE waybill_id::text = $9 AND gtfs_id = $10",
        )
        .bind(body.vehicle_no.as_deref())
        .bind(body.driver_token_no.as_deref())
        .bind(body.driver_name.as_deref())
        .bind(body.conductor_token_no.as_deref())
        .bind(body.conductor_name.as_deref())
        .bind(body.no_of_device)
        .bind(body.device_serial_number.as_deref())
        .bind(body.status.as_deref())
        .bind(body.waybill_id.to_string())
        .bind(gtfs_id)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("update_waybill_details: {}", e)))?;

        // Mirror update_waybill_status: closing/auditing a waybill also clears its trips'
        // runtime flags. Only looked up when the status actually calls for it.
        let closes_waybill = matches!(body.status.as_deref(), Some("closed") | Some("audited"));
        if closes_waybill && result.rows_affected() > 0 {
            let schedule_trip_id: Option<String> = sqlx::query_scalar(
                "SELECT schedule_trip_id::text FROM public.waybills_internal WHERE waybill_id::text = $1 AND gtfs_id = $2",
            )
            .bind(body.waybill_id.to_string())
            .bind(gtfs_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("Failed to get schedule_trip_id: {}", e)))?;

            if let Some(stid) = schedule_trip_id {
                sqlx::query(
                    "UPDATE public.bus_schedule_trip_detail_internal SET is_active_trip = false, is_completed = false, is_cancelled = false WHERE schedule_trip_id::text = $1 AND gtfs_id = $2",
                )
                .bind(stid)
                .bind(gtfs_id)
                .execute(&self.pool)
                .await
                .map_err(|e| {
                    AppError::DbError(format!("Failed to update is_active_trip/is_completed: {}", e))
                })?;
            }
        }

        Ok(result.rows_affected())
    }

    async fn update_waybill_tablet_id(
        &self,
        gtfs_id: &str,
        waybill_id: String,
        tablet_id: &str,
    ) -> AppResult<u64> {
        let result = sqlx::query(
            "UPDATE public.waybills_internal SET tablet_id = $1, updated_at = now() WHERE waybill_id::text = $2 AND gtfs_id = $3",
        )
        .bind(tablet_id)
        .bind(waybill_id)
        .bind(gtfs_id)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("update_waybill_tablet_id: {}", e)))?;

        Ok(result.rows_affected())
    }

    async fn get_waybills(
        &self,
        gtfs_id: &str,
        limit: i64,
        offset: i64,
    ) -> AppResult<Vec<WaybillsInternal>> {
        let vals: Vec<Value> = sqlx::query_scalar::<_, Value>(
            "SELECT row_to_json(t) FROM (
                SELECT * FROM public.waybills_internal
                WHERE gtfs_id = $1
                ORDER BY waybill_id DESC
                LIMIT $2 OFFSET $3
             ) t",
        )
        .bind(gtfs_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_waybills: {}", e)))?;

        vals.into_iter()
            .map(|v| {
                serde_json::from_value(v)
                    .map_err(|e| AppError::Internal(format!("Failed to parse waybill: {}", e)))
            })
            .collect()
    }

    async fn search_stops(
        &self,
        gtfs_id: &str,
        q: &str,
        limit: i64,
        with_routes: bool,
    ) -> AppResult<Vec<EnrichedStop>> {
        let pattern = format!("%{}%", q);
        let rows = sqlx::query_as::<_, EnrichedStopRow>(
            "SELECT s.bus_stop_id, s.bus_stop_code, s.bus_stop_name, s.latitude_current, s.longitude_current, \
                s.source, s.status, \
                (SELECT COUNT(DISTINCT rp.route_id) FROM route_point_internal rp \
                   WHERE rp.bus_stop_id = s.bus_stop_id AND rp.gtfs_id = s.gtfs_id AND rp.deleted = false) AS route_count, \
                NULL::double precision AS distance_m \
             FROM stop_internal s \
             WHERE s.gtfs_id = $1 AND s.deleted = false AND LOWER(COALESCE(s.status,'active')) <> 'inactive' \
               AND (s.bus_stop_name ILIKE $2 OR s.bus_stop_code ILIKE $2) \
             ORDER BY s.bus_stop_name LIMIT $3",
        )
        .bind(gtfs_id)
        .bind(&pattern)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("search_stops: {}", e)))?;
        enrich_stops(&self.pool, gtfs_id, rows, with_routes).await
    }

    async fn nearby_stops(
        &self,
        gtfs_id: &str,
        lat: f64,
        lon: f64,
        radius_m: f64,
        limit: i64,
        with_routes: bool,
    ) -> AppResult<Vec<EnrichedStop>> {
        // No PostGIS dependency: a cheap lat/lon bounding-box prefilter narrows candidates,
        // then the great-circle (haversine) distance is computed in SQL for exact filtering and
        // ordering. Bounding box is computed here to keep the query index-friendly.
        // $1=gtfs_id $2=lat $3=lon $4=radius_m $5=limit $6..$9=bbox (min/max lat, min/max lon).
        const M_PER_DEG_LAT: f64 = 111_320.0;
        let lat_delta = radius_m / M_PER_DEG_LAT;
        // Guard against division by ~0 near the poles; clamp cos(lat) to a small floor.
        let cos_lat = lat.to_radians().cos().abs().max(1e-6);
        let lon_delta = radius_m / (M_PER_DEG_LAT * cos_lat);
        let (min_lat, max_lat) = (lat - lat_delta, lat + lat_delta);
        let (min_lon, max_lon) = (lon - lon_delta, lon + lon_delta);
        let rows = sqlx::query_as::<_, EnrichedStopRow>(
            "SELECT * FROM ( \
               SELECT s.bus_stop_id, s.bus_stop_code, s.bus_stop_name, s.latitude_current, s.longitude_current, \
                 s.source, s.status, \
                 (SELECT COUNT(DISTINCT rp.route_id) FROM route_point_internal rp \
                    WHERE rp.bus_stop_id = s.bus_stop_id AND rp.gtfs_id = s.gtfs_id AND rp.deleted = false) AS route_count, \
                 6371000.0 * acos(LEAST(1.0, GREATEST(-1.0, \
                   sin(radians($2)) * sin(radians(s.latitude_current)) \
                   + cos(radians($2)) * cos(radians(s.latitude_current)) \
                     * cos(radians(s.longitude_current) - radians($3)) \
                 ))) AS distance_m \
               FROM stop_internal s \
               WHERE s.gtfs_id = $1 AND s.deleted = false AND LOWER(COALESCE(s.status,'active')) <> 'inactive' \
                 AND s.latitude_current BETWEEN $6 AND $7 \
                 AND s.longitude_current BETWEEN $8 AND $9 \
             ) t \
             WHERE t.distance_m <= $4 \
             ORDER BY t.distance_m LIMIT $5",
        )
        .bind(gtfs_id)
        .bind(lat)
        .bind(lon)
        .bind(radius_m)
        .bind(limit)
        .bind(min_lat)
        .bind(max_lat)
        .bind(min_lon)
        .bind(max_lon)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("nearby_stops: {}", e)))?;
        enrich_stops(&self.pool, gtfs_id, rows, with_routes).await
    }

    async fn bulk_replace_stops(
        &self,
        gtfs_id: &str,
        from: &[String],
        to: &str,
    ) -> AppResult<BulkReplaceResult> {
        if from.is_empty() {
            return Err(AppError::BadRequest("from list is empty".to_string()));
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::DbError(format!("bulk_replace begin: {}", e)))?;

        let affected: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT route_id FROM route_point_internal \
             WHERE gtfs_id=$1 AND deleted=false AND bus_stop_id = ANY($2) AND bus_stop_id <> $3",
        )
        .bind(gtfs_id)
        .bind(from)
        .bind(to)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::DbError(format!("bulk_replace affected: {}", e)))?;
        let affected_route_ids: Vec<String> = affected.into_iter().map(|(r,)| r).collect();

        let res = sqlx::query(
            "UPDATE route_point_internal SET bus_stop_id=$3, updated_at=now() \
             WHERE gtfs_id=$1 AND deleted=false AND bus_stop_id = ANY($2) AND bus_stop_id <> $3",
        )
        .bind(gtfs_id)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::DbError(format!("bulk_replace update: {}", e)))?;
        let rows_affected = res.rows_affected();

        if !affected_route_ids.is_empty() {
            sqlx::query(
                "WITH ordered AS ( \
                   SELECT route_points_id, bus_stop_id, \
                     LAG(bus_stop_id) OVER (PARTITION BY route_id ORDER BY route_order, created_at, route_points_id) AS prev_stop \
                   FROM route_point_internal \
                   WHERE gtfs_id=$1 AND deleted=false AND route_id = ANY($2) \
                 ) \
                 UPDATE route_point_internal rp SET deleted=true, updated_at=now() \
                 FROM ordered o WHERE rp.route_points_id = o.route_points_id AND o.bus_stop_id = o.prev_stop",
            )
            .bind(gtfs_id)
            .bind(&affected_route_ids)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::DbError(format!("bulk_replace collapse: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| AppError::DbError(format!("bulk_replace commit: {}", e)))?;
        Ok(BulkReplaceResult {
            rows_affected,
            affected_route_ids,
        })
    }

    async fn get_route_stops(
        &self,
        gtfs_id: &str,
        route_id: &str,
    ) -> AppResult<RouteStopsResponse> {
        let header: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT route_number, route_name, encoded_polyline FROM route_internal \
             WHERE gtfs_id=$1 AND route_id=$2 AND deleted=false LIMIT 1",
        )
        .bind(gtfs_id)
        .bind(route_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_route_stops header: {}", e)))?;
        let (route_number, route_name, encoded_polyline) =
            header.ok_or_else(|| AppError::NotFound(format!("route {} not found", route_id)))?;

        let rows = sqlx::query_as::<_, RouteStopJoinRow>(
            "SELECT rp.route_points_id, rp.bus_stop_id, s.bus_stop_name AS stop_name, \
                COALESCE(s.latitude_current,0)::double precision AS lat, COALESCE(s.longitude_current,0)::double precision AS lon, \
                rp.route_order::bigint AS route_order, rp.stage_no::bigint AS stage_no, \
                rp.stage_name, rp.stop_type, rp.is_visible, rp.travel_distance::bigint AS travel_distance, rp.travel_time \
             FROM route_point_internal rp \
             LEFT JOIN stop_internal s ON s.bus_stop_id = rp.bus_stop_id AND s.gtfs_id = rp.gtfs_id AND s.deleted=false \
             WHERE rp.gtfs_id=$1 AND rp.route_id=$2 AND rp.deleted=false \
             ORDER BY rp.route_order, rp.created_at, rp.route_points_id",
        )
        .bind(gtfs_id)
        .bind(route_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("get_route_stops: {}", e)))?;

        let stops = rows
            .into_iter()
            .map(|r| RouteStopDetail {
                route_point_id: r.route_points_id,
                bus_stop_id: r.bus_stop_id,
                stop_name: r.stop_name,
                lat: r.lat,
                lon: r.lon,
                route_order: r.route_order,
                stage_no: r.stage_no,
                stage_name: r.stage_name,
                stop_type: r.stop_type,
                is_visible: r.is_visible,
                travel_distance: r.travel_distance,
                travel_time: r.travel_time,
            })
            .collect();

        Ok(RouteStopsResponse {
            route_id: route_id.to_string(),
            route_number,
            route_name,
            encoded_polyline,
            stops,
        })
    }

    async fn insert_route_stop(
        &self,
        gtfs_id: &str,
        route_id: &str,
        position: i64,
        data: Value,
    ) -> AppResult<Value> {
        let bus_stop_id = data
            .get("bus_stop_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::BadRequest("bus_stop_id is required".to_string()))?;
        let travel_distance = data.get("travel_distance").and_then(|v| v.as_i64());
        let stop_type = data
            .get("stop_type")
            .and_then(|v| v.as_str())
            .unwrap_or("INTERMEDIATE STOP");
        let stage_no = data.get("stage_no").and_then(|v| v.as_i64());
        let stage_name = data.get("stage_name").and_then(|v| v.as_str());
        let travel_time = data.get("travel_time").and_then(|v| v.as_str());
        // New route stops are visible and active by default.
        let is_visible = data
            .get("is_visible")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let new_id = field_generator::gen_random_id();

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::DbError(format!("insert_route_stop begin: {}", e)))?;

        sqlx::query(
            "UPDATE route_point_internal SET route_order = route_order + 1, updated_at = now() \
             WHERE gtfs_id=$1 AND route_id=$2 AND deleted=false AND route_order >= $3",
        )
        .bind(gtfs_id)
        .bind(route_id)
        .bind(position)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::DbError(format!("insert_route_stop shift: {}", e)))?;

        sqlx::query(
            "INSERT INTO route_point_internal \
               (route_points_id, route_id, gtfs_id, route_order, bus_stop_id, travel_distance, travel_time, stop_type, stage_no, stage_name, is_visible, point_status, deleted) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'active',false)",
        )
        .bind(&new_id)
        .bind(route_id)
        .bind(gtfs_id)
        .bind(position)
        .bind(bus_stop_id)
        .bind(travel_distance)
        .bind(travel_time)
        .bind(stop_type)
        .bind(stage_no)
        .bind(stage_name)
        .bind(is_visible)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::DbError(format!("insert_route_stop insert: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| AppError::DbError(format!("insert_route_stop commit: {}", e)))?;

        Ok(serde_json::json!({ "route_points_id": new_id, "route_order": position }))
    }

    async fn reprocess_routes(
        &self,
        gtfs_id: &str,
        route_ids: &[String],
        recompute_polyline: bool,
    ) -> AppResult<Vec<ReprocessResult>> {
        let mut out = Vec::new();
        for route_id in route_ids {
            let pts = sqlx::query_as::<_, ReprocessPointRow>(
                "SELECT rp.route_points_id, rp.stop_type, s.bus_stop_name AS stop_name, \
                    rp.stage_name AS existing_stage_name, \
                    COALESCE(s.latitude_current,0) AS lat, COALESCE(s.longitude_current,0) AS lon \
                 FROM route_point_internal rp \
                 LEFT JOIN stop_internal s ON s.bus_stop_id = rp.bus_stop_id AND s.gtfs_id = rp.gtfs_id AND s.deleted=false \
                 WHERE rp.gtfs_id=$1 AND rp.route_id=$2 AND rp.deleted=false \
                 ORDER BY rp.route_order, rp.created_at, rp.route_points_id",
            )
            .bind(gtfs_id)
            .bind(route_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::DbError(format!("reprocess fetch {}: {}", route_id, e)))?;

            if pts.is_empty() {
                out.push(ReprocessResult {
                    route_id: route_id.clone(),
                    stops_renumbered: 0,
                    stages: 0,
                    route_name: None,
                    polyline: None,
                });
                continue;
            }

            // Pass 1: assign each point a stage number. A new stage opens at the first
            // point and at every stage stop.
            let mut stage = 1i64;
            let mut max_stage = 1i64;
            let mut point_stage: Vec<i64> = Vec::with_capacity(pts.len());
            for (i, p) in pts.iter().enumerate() {
                let st = StopType::from_opt(p.stop_type.as_deref());
                if i == 0 {
                    stage = 1;
                } else if st == StopType::StageStop {
                    stage += 1;
                }
                max_stage = max_stage.max(stage);
                point_stage.push(stage);
            }

            // Stage names are always manual — never derived from the stop name. A stage's
            // name is the stored stage_name of the first point in that stage that has one;
            // stages nobody named stay blank until set manually.
            let mut stage_name_map: HashMap<i64, String> = HashMap::new();
            for (i, p) in pts.iter().enumerate() {
                if let Some(existing) = p.existing_stage_name.as_deref() {
                    let e = existing.trim();
                    if !e.is_empty() {
                        stage_name_map
                            .entry(point_stage[i])
                            .or_insert_with(|| e.to_string());
                    }
                }
            }

            // Pass 2: build the per-point updates, propagating each stage's manual name.
            // (route_points_id, new_order, stage_no, stage_name)
            let mut updates: Vec<(String, i64, i64, String)> = Vec::with_capacity(pts.len());
            for (i, p) in pts.iter().enumerate() {
                let s = point_stage[i];
                let name = stage_name_map.get(&s).cloned().unwrap_or_default();
                updates.push((p.route_points_id.clone(), (i as i64) + 1, s, name));
            }

            // route_name = "<first stop> - <last stop>". Fall back to whichever endpoint
            // has a name so a route with one unnamed terminal still gets named.
            let route_name = match (
                pts.first().and_then(|p| p.stop_name.clone()),
                pts.last().and_then(|p| p.stop_name.clone()),
            ) {
                (Some(a), Some(b)) => Some(format!("{} - {}", a, b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            let ids: Vec<&str> = updates.iter().map(|(id, _, _, _)| id.as_str()).collect();
            let orders: Vec<i64> = updates.iter().map(|(_, o, _, _)| *o).collect();
            let stage_nos: Vec<i64> = updates.iter().map(|(_, _, s, _)| *s).collect();
            let stage_names: Vec<&str> = updates.iter().map(|(_, _, _, n)| n.as_str()).collect();

            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| AppError::DbError(format!("reprocess begin: {}", e)))?;
            sqlx::query(
                "UPDATE route_point_internal AS rp \
                 SET route_order = u.route_order, stage_no = u.stage_no, stage_name = u.stage_name, updated_at = now() \
                 FROM (SELECT UNNEST($1::text[]) AS route_points_id, \
                              UNNEST($2::bigint[]) AS route_order, \
                              UNNEST($3::bigint[]) AS stage_no, \
                              UNNEST($4::text[]) AS stage_name) AS u \
                 WHERE rp.route_points_id = u.route_points_id AND rp.gtfs_id = $5",
            )
            .bind(&ids)
            .bind(&orders)
            .bind(&stage_nos)
            .bind(&stage_names)
            .bind(gtfs_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::DbError(format!("reprocess update points: {}", e)))?;
            if let Some(ref rn) = route_name {
                sqlx::query(
                    "UPDATE route_internal SET route_name=$2, updated_at=now() WHERE route_id=$1 AND gtfs_id=$3",
                )
                .bind(route_id)
                .bind(rn)
                .bind(gtfs_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::DbError(format!("reprocess route_name: {}", e)))?;
            }
            tx.commit()
                .await
                .map_err(|e| AppError::DbError(format!("reprocess commit: {}", e)))?;

            let mut polyline_out = None;
            if recompute_polyline {
                let coords: Vec<(f64, f64)> = pts.iter().map(|p| (p.lat, p.lon)).collect();
                match osrm_route(self.osrm_url.as_deref(), &coords).await {
                    Some((geom, legs)) => {
                        if let Err(e) = sqlx::query(
                            "UPDATE route_internal SET encoded_polyline=$2, updated_at=now() WHERE route_id=$1 AND gtfs_id=$3",
                        )
                        .bind(route_id)
                        .bind(&geom)
                        .bind(gtfs_id)
                        .execute(&self.pool)
                        .await
                        {
                            error!("reprocess_routes: failed to persist polyline for route {}: {}", route_id, e);
                        }
                        // leg[i] is between pts[i] and pts[i+1] → assign to pts[i+1]
                        for (i, (dist, dur)) in legs.iter().enumerate() {
                            if let Some(p) = pts.get(i + 1) {
                                if let Err(e) = sqlx::query(
                                    "UPDATE route_point_internal SET travel_distance=$2, travel_time=$3, updated_at=now() \
                                     WHERE route_points_id=$1 AND gtfs_id=$4",
                                )
                                .bind(&p.route_points_id)
                                .bind(*dist as i64)
                                .bind(format!("{}", (*dur * 1000.0) as i64))
                                .bind(gtfs_id)
                                .execute(&self.pool)
                                .await
                                {
                                    error!("reprocess_routes: failed to persist leg distance for point {}: {}", p.route_points_id, e);
                                }
                            }
                        }
                        polyline_out = Some(geom);
                    }
                    None => {
                        warn!(
                            "reprocess_routes: OSRM unavailable for route {}, polyline not updated",
                            route_id
                        );
                    }
                }
            }

            out.push(ReprocessResult {
                route_id: route_id.clone(),
                stops_renumbered: updates.len() as i64,
                stages: max_stage,
                route_name,
                polyline: polyline_out,
            });
        }
        Ok(out)
    }

    async fn export_route_stop_mapping(&self, gtfs_id: &str) -> AppResult<Vec<Value>> {
        let rows = sqlx::query_scalar::<_, Value>(
            "SELECT row_to_json(t) FROM ( \
               SELECT rp.route_id AS \"routeId\", r.route_number AS \"routeNumber\", \
                 rp.bus_stop_id AS \"stopId\", s.bus_stop_name AS \"stopName\", \
                 s.latitude_current AS latitude, s.longitude_current AS longitude, \
                 rp.stop_type AS \"stopType\", rp.stage_no AS \"stageNo\", \
                 rp.route_order AS \"stopSequence\", rp.stage_name AS \"stageName\", \
                 rp.route_id AS \"providerId\" \
               FROM route_point_internal rp \
               JOIN route_internal r ON r.route_id = rp.route_id AND r.gtfs_id = rp.gtfs_id AND r.deleted=false \
               LEFT JOIN stop_internal s ON s.bus_stop_id = rp.bus_stop_id AND s.gtfs_id = rp.gtfs_id AND s.deleted=false \
               WHERE rp.gtfs_id=$1 AND rp.deleted=false \
               ORDER BY rp.route_id, rp.route_order \
             ) t",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::DbError(format!("export_route_stop_mapping: {}", e)))?;
        Ok(rows)
    }

    async fn get_service_tiers_for_routes(
        &self,
        gtfs_id: &str,
        route_ids: &[String],
    ) -> AppResult<HashMap<String, ServiceTierType>> {
        if route_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut resolved_ids: HashMap<String, Option<IdValue>> =
            HashMap::with_capacity(route_ids.len());
        let mut to_fetch: Vec<String> = Vec::new();

        {
            let cache = self.route_bus_service_type_cache.read().await;
            for route_id in route_ids {
                let key = (gtfs_id.to_string(), route_id.clone());
                match cache.by_route.get(&key) {
                    Some((v, ts))
                        if !Self::cache_expired(*ts, ROUTE_BUS_SERVICE_TYPE_CACHE_SECS) =>
                    {
                        resolved_ids.insert(route_id.clone(), v.clone());
                    }
                    _ => to_fetch.push(route_id.clone()),
                }
            }
        }

        if !to_fetch.is_empty() {
            let rows = self
                .fetch_route_bus_service_type_ids(gtfs_id, &to_fetch)
                .await?;
            let returned: HashMap<String, Option<IdValue>> = rows.into_iter().collect();
            let now = SystemTime::now();
            let mut cache = self.route_bus_service_type_cache.write().await;
            for route_id in &to_fetch {
                let value = returned.get(route_id).cloned().unwrap_or(None);
                cache.by_route.insert(
                    (gtfs_id.to_string(), route_id.clone()),
                    (value.clone(), now),
                );
                resolved_ids.insert(route_id.clone(), value);
            }
        }

        if !resolved_ids.values().any(|v| v.is_some()) {
            return Ok(HashMap::new());
        }

        let name_map = self.get_service_type_map(gtfs_id).await?;
        if name_map.is_empty() {
            return Ok(HashMap::new());
        }

        let mut result = HashMap::with_capacity(resolved_ids.len());
        for (route_id, opt_id) in resolved_ids {
            if let Some(id) = opt_id {
                if let Some(Some(tier)) = name_map.get(&id.to_string()) {
                    result.insert(route_id, tier.clone());
                }
            }
        }
        Ok(result)
    }
}
