//! Per-day record of each trip's scheduled and actual times in `bus_trip_actual_internal`.
//! The shared schedule row is overwritten by the next run, so history lives only here.

use serde::Serialize;
use sqlx::{FromRow, PgPool};
use tracing::{error, warn};

use crate::tools::error::{AppError, AppResult};

const MAX_PAGE_SIZE: i64 = 500;
const DAY_MS: i64 = 86_400_000;

/// Epoch ms of `duty_date` + `col` (HH:MM) in IST, or NULL when either is malformed.
fn ms_expr(col: &str) -> String {
    format!(
        "CASE WHEN w.duty_date ~ '^\\d{{4}}-\\d{{2}}-\\d{{2}}$' AND {col} ~ '^([01]?\\d|2[0-3]):[0-5]\\d$' \
         THEN (extract(epoch FROM ((w.duty_date || ' ' || {col})::timestamp AT TIME ZONE 'Asia/Kolkata')) * 1000)::bigint END"
    )
}

fn scheduled_rows_sql(trips_join: &str, waybill_kind: &str) -> String {
    format!(
        "INSERT INTO bus_trip_actual_internal \
           (gtfs_id, waybill_id, trip_number, duty_date, waybill_no, entity_id, route_id, vehicle_no, \
            driver_token_no, conductor_token_no, scheduled_start, scheduled_end) \
         SELECT w.gtfs_id, w.waybill_id::text, t.trip_number, w.duty_date, w.waybill_no, w.entity_id::text, \
                t.route_number_id::text, w.vehicle_no, w.driver_token_no, w.conductor_token_no, \
                s.start_ms, CASE WHEN s.end_ms < s.start_ms THEN s.end_ms + {DAY_MS} ELSE s.end_ms END \
         FROM waybills_internal w {trips_join} \
         CROSS JOIN LATERAL (SELECT {start} AS start_ms, {end} AS end_ms) s \
         WHERE w.gtfs_id = $1 AND w.waybill_id::text = $2 AND w.deleted = false AND {waybill_kind} \
           AND w.duty_date IS NOT NULL \
         ON CONFLICT (gtfs_id, waybill_id, trip_number) DO NOTHING",
        start = ms_expr("t.start_time"),
        end = ms_expr("t.end_time"),
    )
}

fn scheduled_rows_regular_sql() -> String {
    scheduled_rows_sql(
        "JOIN bus_schedule_trip_detail_internal t ON t.schedule_trip_id::text = w.schedule_trip_id::text \
           AND t.gtfs_id = w.gtfs_id AND t.trip_type <> 'dead-trip' AND t.deleted = false \
           AND LOWER(COALESCE(t.status, 'active')) <> 'inactive'",
        "NOT w.is_flexi",
    )
}

fn scheduled_rows_flexi_sql() -> String {
    scheduled_rows_sql(
        "JOIN bus_schedule_trip_flexi_internal t ON t.waybill_id::text = w.waybill_id::text \
           AND t.gtfs_id = w.gtfs_id AND t.trip_type <> 'dead-trip' AND t.deleted = false",
        "w.is_flexi",
    )
}

/// Creates the waybill's trip rows as `scheduled`. Safe to repeat. Never fails the caller.
/// Whatever sets a waybill online must call this; `create_missing_scheduled_rows` catches the
/// writers that do not, but only after its next pass.
pub async fn create_scheduled_rows(pool: &PgPool, gtfs_id: &str, waybill_id: &str) {
    for sql in [scheduled_rows_regular_sql(), scheduled_rows_flexi_sql()] {
        if let Err(e) = sqlx::query(&sql)
            .bind(gtfs_id)
            .bind(waybill_id)
            .execute(pool)
            .await
        {
            error!("trip_actuals create_scheduled_rows failed for waybill_id={waybill_id}: {e}");
        }
    }
}

/// Makes sure the trip has a row before an action updates it. The schedule rows come first; when
/// they cannot be built (trip gone from the schedule, bad time), a bare row with no scheduled
/// times is added so the actual is kept instead of dropped.
async fn prepare_row(pool: &PgPool, gtfs_id: &str, waybill_id: &str, trip: i32) {
    create_scheduled_rows(pool, gtfs_id, waybill_id).await;
    let inserted = sqlx::query(
        "INSERT INTO bus_trip_actual_internal \
           (gtfs_id, waybill_id, trip_number, duty_date, waybill_no, entity_id, vehicle_no, \
            driver_token_no, conductor_token_no) \
         SELECT w.gtfs_id, w.waybill_id::text, $3, w.duty_date, w.waybill_no, w.entity_id::text, \
                w.vehicle_no, w.driver_token_no, w.conductor_token_no \
         FROM waybills_internal w \
         WHERE w.gtfs_id = $1 AND w.waybill_id::text = $2 AND w.deleted = false \
           AND w.duty_date IS NOT NULL \
         ON CONFLICT (gtfs_id, waybill_id, trip_number) DO NOTHING",
    )
    .bind(gtfs_id)
    .bind(waybill_id)
    .bind(trip)
    .execute(pool)
    .await;
    match inserted {
        Ok(r) if r.rows_affected() > 0 => {
            warn!("trip_actuals bare row for waybill_id={waybill_id} trip={trip}: not in the schedule rows");
        }
        Ok(_) => {
            let exists: Result<bool, _> = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM bus_trip_actual_internal \
                 WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number = $3)",
            )
            .bind(gtfs_id)
            .bind(waybill_id)
            .bind(trip)
            .fetch_one(pool)
            .await;
            if matches!(exists, Ok(false)) {
                error!("trip_actuals no row for waybill_id={waybill_id} trip={trip}: waybill unknown or has no duty_date, actual dropped");
            }
        }
        Err(e) => error!("trip_actuals bare row failed for waybill_id={waybill_id}: {e}"),
    }
}

async fn run(
    pool: &PgPool,
    what: &str,
    waybill_id: &str,
    query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) {
    if let Err(e) = query.execute(pool).await {
        error!("trip_actuals {what} failed for waybill_id={waybill_id}: {e}");
    }
}

/// Duty dates the catch-up covers: today and yesterday in IST (an overnight duty keeps its date).
pub fn ist_duty_dates(now: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    let today = (now + chrono::Duration::minutes(330)).date_naive();
    [today, today - chrono::Duration::days(1)]
        .iter()
        .map(|d| d.format("%Y-%m-%d").to_string())
        .collect()
}

/// Fills the trip rows of online waybills on `duty_dates` that have none, for whatever set them
/// online without calling `create_scheduled_rows`. Idempotent, so every replica may run it.
/// Returns how many waybills it tried; one with no schedule trips is tried again on each pass.
pub async fn create_missing_scheduled_rows(
    pool: &PgPool,
    duty_dates: &[String],
) -> AppResult<usize> {
    let missing: Vec<(String, String)> = sqlx::query_as(
        "SELECT w.gtfs_id, w.waybill_id::text FROM waybills_internal w \
         WHERE w.status = 'online' AND w.deleted = false AND w.duty_date = ANY($1) \
           AND NOT EXISTS (SELECT 1 FROM bus_trip_actual_internal a \
                           WHERE a.gtfs_id = w.gtfs_id AND a.waybill_id = w.waybill_id::text) \
         LIMIT 500",
    )
    .bind(duty_dates)
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::DbError(format!("trip_actuals missing rows: {e}")))?;
    for (gtfs_id, waybill_id) in &missing {
        create_scheduled_rows(pool, gtfs_id, waybill_id).await;
    }
    Ok(missing.len())
}

/// Start keeps the first real start, clears any end, and puts later trips back to scheduled.
pub async fn record_start(pool: &PgPool, gtfs_id: &str, waybill_id: &str, trip: i32, at_ms: i64) {
    prepare_row(pool, gtfs_id, waybill_id, trip).await;
    run(
        pool,
        "start",
        waybill_id,
        sqlx::query(
            "UPDATE bus_trip_actual_internal \
             SET actual_start = COALESCE(actual_start, $4), actual_end = NULL, status = 'started', updated_at = now() \
             WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number = $3 AND status <> 'cancelled'",
        )
        .bind(gtfs_id)
        .bind(waybill_id)
        .bind(trip)
        .bind(at_ms),
    )
    .await;
    run(
        pool,
        "start-later-trips",
        waybill_id,
        reset_query(RESET_LATER_SQL, gtfs_id, waybill_id, trip),
    )
    .await;
}

pub async fn record_end(pool: &PgPool, gtfs_id: &str, waybill_id: &str, trip: i32, at_ms: i64) {
    prepare_row(pool, gtfs_id, waybill_id, trip).await;
    run(
        pool,
        "end",
        waybill_id,
        sqlx::query(
            "UPDATE bus_trip_actual_internal SET actual_end = $4, status = 'completed', updated_at = now() \
             WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number = $3 AND status <> 'cancelled'",
        )
        .bind(gtfs_id)
        .bind(waybill_id)
        .bind(trip)
        .bind(at_ms),
    )
    .await;
}

/// Undo of a wrong tap: the trip goes back to scheduled with no actuals.
pub async fn record_rollback(pool: &PgPool, gtfs_id: &str, waybill_id: &str, trip: i32) {
    run(
        pool,
        "rollback",
        waybill_id,
        reset_query(RESET_THIS_SQL, gtfs_id, waybill_id, trip),
    )
    .await;
}

pub async fn record_cancel(pool: &PgPool, gtfs_id: &str, waybill_id: &str, trip: i32, at_ms: i64) {
    prepare_row(pool, gtfs_id, waybill_id, trip).await;
    run(
        pool,
        "cancel",
        waybill_id,
        sqlx::query(
            "UPDATE bus_trip_actual_internal SET status = 'cancelled', cancelled_at = $4, updated_at = now() \
             WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number = $3",
        )
        .bind(gtfs_id)
        .bind(waybill_id)
        .bind(trip)
        .bind(at_ms),
    )
    .await;
}

const RESET_THIS_SQL: &str = "UPDATE bus_trip_actual_internal \
    SET actual_start = NULL, actual_end = NULL, status = 'scheduled', updated_at = now() \
    WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number = $3 AND status IN ('started', 'completed')";

const RESET_LATER_SQL: &str = "UPDATE bus_trip_actual_internal \
    SET actual_start = NULL, actual_end = NULL, status = 'scheduled', updated_at = now() \
    WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number > $3 AND status IN ('started', 'completed')";

fn reset_query<'a>(
    sql: &'static str,
    gtfs_id: &'a str,
    waybill_id: &'a str,
    trip: i32,
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sql).bind(gtfs_id).bind(waybill_id).bind(trip)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripSort {
    ScheduledStart,
    StartDelay,
    EndDelay,
    Route,
    Status,
}

impl TripSort {
    pub fn parse(s: &str) -> AppResult<Self> {
        match s {
            "scheduledStart" => Ok(Self::ScheduledStart),
            "startDelay" => Ok(Self::StartDelay),
            "endDelay" => Ok(Self::EndDelay),
            "route" => Ok(Self::Route),
            "status" => Ok(Self::Status),
            other => Err(AppError::BadRequest(format!("Invalid sort: {other}"))),
        }
    }

    // Fixed SQL per key; never built from the request text. $5 is now, for the overdue fallback.
    fn expr(self) -> &'static str {
        match self {
            Self::ScheduledStart => "scheduled_start",
            Self::StartDelay => {
                "COALESCE(actual_start - scheduled_start, \
                    CASE WHEN status = 'scheduled' AND scheduled_start < $5 THEN $5 - scheduled_start END)"
            }
            Self::EndDelay => "(actual_end - scheduled_end)",
            Self::Route => "route_id",
            Self::Status => "status",
        }
    }
}

#[derive(Debug)]
pub struct TripActualsRequest {
    pub gtfs_id: String,
    pub duty_date: String,
    pub depot_id: Option<String>,
    pub route_id: Option<String>,
    pub status: Option<String>,
    pub on_time_within_minutes: i64,
    pub late_only: bool,
    pub sort: TripSort,
    pub descending: bool,
    pub page: i64,
    pub page_size: i64,
}

impl TripActualsRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gtfs_id: &str,
        duty_date: chrono::NaiveDate,
        depot_id: Option<String>,
        route_id: Option<String>,
        status: Option<String>,
        on_time_within_minutes: Option<i64>,
        late_only: Option<bool>,
        sort: Option<String>,
        order: Option<String>,
        page: Option<i64>,
        page_size: Option<i64>,
    ) -> AppResult<Self> {
        let sort = sort
            .as_deref()
            .map(TripSort::parse)
            .transpose()?
            .unwrap_or(TripSort::ScheduledStart);
        let descending = match order.as_deref() {
            None | Some("asc") => false,
            Some("desc") => true,
            Some(other) => return Err(AppError::BadRequest(format!("Invalid order: {other}"))),
        };
        if let Some(s) = status.as_deref() {
            if !["scheduled", "started", "completed", "cancelled"].contains(&s) {
                return Err(AppError::BadRequest(format!("Invalid status: {s}")));
            }
        }
        Ok(Self {
            gtfs_id: gtfs_id.to_owned(),
            duty_date: duty_date.format("%Y-%m-%d").to_string(),
            depot_id,
            route_id,
            status,
            on_time_within_minutes: on_time_within_minutes.unwrap_or(5).clamp(0, 24 * 60),
            late_only: late_only.unwrap_or(false),
            sort,
            descending,
            page: page.unwrap_or(1).max(1),
            page_size: page_size.unwrap_or(100).clamp(1, MAX_PAGE_SIZE),
        })
    }
}

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct TripActual {
    pub waybill_id: String,
    pub waybill_no: Option<String>,
    pub trip_number: i32,
    pub depot_id: Option<String>,
    pub route_id: Option<String>,
    pub vehicle_no: Option<String>,
    pub driver_token_no: Option<String>,
    pub conductor_token_no: Option<String>,
    pub scheduled_start: Option<i64>,
    pub scheduled_end: Option<i64>,
    pub actual_start: Option<i64>,
    pub actual_end: Option<i64>,
    pub status: String,
    pub cancelled_at: Option<i64>,
    pub cancel_reason: Option<String>,
    /// Actual minus scheduled, in seconds; negative when early.
    pub start_delay_sec: Option<i64>,
    pub end_delay_sec: Option<i64>,
    /// Seconds past the scheduled start for a trip that has not started.
    pub overdue_start_sec: Option<i64>,
}

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct TripActualCounts {
    pub planned: i64,
    pub started: i64,
    pub completed: i64,
    pub cancelled: i64,
    pub not_started_overdue: i64,
    pub started_on_time: i64,
    pub total_filtered: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TripActualsPage {
    pub counts: TripActualCounts,
    pub trips: Vec<TripActual>,
}

const FILTER: &str = "gtfs_id = $1 AND duty_date = $2 \
    AND ($3::text IS NULL OR entity_id = $3) AND ($4::text IS NULL OR route_id = $4)";

// Late: started or ended past the on-time window, or overdue to start. A cancelled trip is not late.
// $5 is now (ms) and $6 the on-time window (minutes).
const LATE: &str = "(status <> 'cancelled' AND ( \
    (actual_start IS NOT NULL AND actual_start - scheduled_start > $6 * 60000) \
    OR (actual_end IS NOT NULL AND actual_end - scheduled_end > $6 * 60000) \
    OR (status = 'scheduled' AND scheduled_start < $5)))";

// $7 status filter, $8 late-only. The summary counts ignore these; the page and totalFiltered use them.
const VIEW: &str = "($7::text IS NULL OR status = $7) AND (NOT $8 OR {LATE})";

pub async fn list(pool: &PgPool, req: &TripActualsRequest) -> AppResult<TripActualsPage> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let db_err = |e: sqlx::Error| AppError::DbError(format!("trip_actuals list: {e}"));
    let view = VIEW.replace("{LATE}", LATE);

    let counts_sql = format!(
        "SELECT count(*) AS planned, \
                count(*) FILTER (WHERE actual_start IS NOT NULL AND status <> 'cancelled') AS started, \
                count(*) FILTER (WHERE status = 'completed') AS completed, \
                count(*) FILTER (WHERE status = 'cancelled') AS cancelled, \
                count(*) FILTER (WHERE status = 'scheduled' AND scheduled_start < $5) AS not_started_overdue, \
                count(*) FILTER (WHERE actual_start IS NOT NULL AND status <> 'cancelled' \
                                   AND actual_start - scheduled_start <= $6 * 60000) AS started_on_time, \
                count(*) FILTER (WHERE {view}) AS total_filtered \
         FROM bus_trip_actual_internal WHERE {FILTER}"
    );
    let counts: TripActualCounts = sqlx::query_as(&counts_sql)
        .bind(&req.gtfs_id)
        .bind(&req.duty_date)
        .bind(&req.depot_id)
        .bind(&req.route_id)
        .bind(now_ms)
        .bind(req.on_time_within_minutes)
        .bind(&req.status)
        .bind(req.late_only)
        .fetch_one(pool)
        .await
        .map_err(db_err)?;

    let dir = if req.descending { "DESC" } else { "ASC" };
    let sort = req.sort.expr();
    let rows_sql = format!(
        "SELECT waybill_id, waybill_no, trip_number, entity_id AS depot_id, route_id, vehicle_no, \
                driver_token_no, conductor_token_no, scheduled_start, scheduled_end, actual_start, \
                actual_end, status, cancelled_at, cancel_reason, \
                (actual_start - scheduled_start) / 1000 AS start_delay_sec, \
                (actual_end - scheduled_end) / 1000 AS end_delay_sec, \
                CASE WHEN status = 'scheduled' AND scheduled_start < $5 \
                     THEN ($5 - scheduled_start) / 1000 END AS overdue_start_sec \
         FROM bus_trip_actual_internal WHERE {FILTER} AND {view} \
         ORDER BY {sort} {dir} NULLS LAST, scheduled_start NULLS LAST, waybill_no, trip_number \
         LIMIT $9 OFFSET $10"
    );
    let trips: Vec<TripActual> = sqlx::query_as(&rows_sql)
        .bind(&req.gtfs_id)
        .bind(&req.duty_date)
        .bind(&req.depot_id)
        .bind(&req.route_id)
        .bind(now_ms)
        .bind(req.on_time_within_minutes)
        .bind(&req.status)
        .bind(req.late_only)
        .bind(req.page_size)
        .bind((req.page - 1).saturating_mul(req.page_size))
        .fetch_all(pool)
        .await
        .map_err(db_err)?;

    Ok(TripActualsPage { counts, trips })
}
