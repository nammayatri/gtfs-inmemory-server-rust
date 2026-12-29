//! Database work for the editor: reads of the live tables, change sets, and the
//! one piece everything else leans on - [`evaluate`].
//!
//! `evaluate` applies a change set's changes, in order, inside the caller's
//! transaction, each in its own savepoint. A change the database or the rules
//! refuse is rolled back to its savepoint and reported against its change id;
//! the rest carry on. Viewing a draft, previewing a route and submitting all run
//! it in a transaction that is then rolled back, so validation always uses the
//! same code path - and the same constraints - as the real commit, which runs it
//! and commits.
//!
//! Every transaction that runs `evaluate`, or writes a draft, first takes the
//! feed's advisory lock (`feed_lock.rs`) so two of them never deadlock on the
//! live rows, and is retried by [`retry_transient`] should one still hit a
//! serialization failure - which is never reported as a change's own finding.

use super::auth::{self, Ctx};
use super::error::{EditorError, EditorResult};
use super::feed_lock::{is_transient, lock_feed, lock_feed_of_set, retry_transient};
use super::validation::{
    check_payload, check_route_rows_for, create_id_field, grade_against_live, grade_repointed,
    haversine_m, merge_effect, mint_stop_id, settle_create_key, station_members, Finding, Level,
    MemberSpec, RouteRow, SequencedStop, MERGE_FAR_METRES, MOVE_WARNING_METRES, ROUTE_RULE_CODES,
    STATION_MERGE_FAR_METRES,
};
use super::EditorState;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

// ---------------------------------------------------------------- paging

pub const DEFAULT_LIMIT: i64 = 50;
pub const MAX_LIMIT: i64 = 500;

pub struct Page {
    pub limit: i64,
    pub offset: i64,
}

impl Page {
    pub fn parse(limit: Option<i64>, cursor: Option<&str>) -> EditorResult<Page> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(EditorError::bad_request(
                "invalid_limit",
                format!("limit must be between 1 and {MAX_LIMIT}"),
            ));
        }
        let offset = match cursor.filter(|c| !c.is_empty()) {
            None => 0,
            Some(c) => URL_SAFE_NO_PAD
                .decode(c)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|s| s.strip_prefix("o:").and_then(|n| n.parse::<i64>().ok()))
                .filter(|o| *o >= 0)
                .ok_or_else(|| EditorError::bad_request("invalid_cursor", "cursor is not valid"))?,
        };
        Ok(Page { limit, offset })
    }

    /// Wrap `items` (fetched with `limit + 1`) into `{items, next_cursor}`.
    pub fn wrap(&self, mut items: Vec<Value>) -> Value {
        let more = items.len() as i64 > self.limit;
        items.truncate(self.limit as usize);
        json!({"items": items, "next_cursor": self.next_cursor(more)})
    }

    /// The cursor of the page after this one, when there is one.
    pub fn next_cursor(&self, more: bool) -> Option<String> {
        more.then(|| URL_SAFE_NO_PAD.encode(format!("o:{}", self.offset + self.limit)))
    }
}

pub fn like_pattern(q: &str) -> String {
    let escaped = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

pub(super) fn json_col(r: &PgRow, col: &str) -> Result<Value, sqlx::Error> {
    let raw: Option<String> = r.try_get(col)?;
    Ok(raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null))
}

// ---------------------------------------------------------------- feeds

pub async fn feed_version(conn: &mut PgConnection, gtfs_id: &str) -> EditorResult<i64> {
    let row = sqlx::query("SELECT version FROM gtfs_feed WHERE gtfs_id = $1")
        .bind(gtfs_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| EditorError::not_found("feed_not_found", format!("no feed {gtfs_id}")))?;
    Ok(row.try_get("version")?)
}

/// The feeds the caller may see - every feed for an admin, else the ones they
/// hold a grant on - each with `my_role`, the role they hold there.
pub async fn feeds(state: &EditorState, ctx: &Ctx) -> EditorResult<Value> {
    // a feed the caller holds no grant on does not exist for them
    let granted: Vec<String> = ctx.user.grants.keys().cloned().collect();
    let rows = sqlx::query(
        "SELECT gtfs_id, display_name, version, data_source, released_version, released_at, updated_at, \
                use_stages \
         FROM gtfs_feed WHERE $1 OR gtfs_id = ANY($2) ORDER BY gtfs_id",
    )
    .bind(ctx.is_admin())
    .bind(&granted)
    .fetch_all(&state.pool)
    .await?;
    let items = rows
        .iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            Ok(json!({
                "gtfs_id": r.try_get::<String, _>("gtfs_id")?,
                "display_name": r.try_get::<String, _>("display_name")?,
                "version": r.try_get::<i64, _>("version")?,
                "data_source": r.try_get::<String, _>("data_source")?,
                "released_version": r.try_get::<Option<i64>, _>("released_version")?,
                "released_at": r.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("released_at")?,
                "updated_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("updated_at")?,
                "my_role": ctx.feed_role(&r.try_get::<String, _>("gtfs_id")?).map(auth::Role::as_str),
                // whether this feed is served from its stages: the dashboard
                // offers nothing about stages on a feed where it is off
                "use_stages": r.try_get::<bool, _>("use_stages")?,
            }))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"items": items, "next_cursor": null}))
}

/// `GET /feeds/{g}/config` (docs/gtfs-editor.md "Feed data source"): which data
/// source GIMS serves the feed from, its trips settings (section 16), and the
/// open change sets that would change them. Nothing writes it here: a switch is
/// a `feed_config` change in a draft.
pub async fn feed_config(state: &EditorState, gtfs_id: &str) -> EditorResult<Value> {
    let mut conn = state.pool.acquire().await?;
    let mut out = feed_config_row(&mut conn, gtfs_id).await?;
    let pending = sqlx::query(
        "SELECT cs.change_set_id, cs.title, cs.status, c.change_id, c.after->>'data_source' AS data_source, \
                c.after::text AS after \
         FROM gtfs_change_set cs \
         JOIN gtfs_change c ON c.change_set_id = cs.change_set_id \
         WHERE cs.gtfs_id = $1 AND cs.status IN ('draft', 'submitted', 'approved') \
           AND c.entity = 'feed_config' AND c.entity_key = $1 \
         ORDER BY cs.updated_at DESC, cs.change_set_id, c.position",
    )
    .bind(gtfs_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<Value, sqlx::Error> {
        Ok(json!({
            "change_set_id": r.try_get::<Uuid, _>("change_set_id")?,
            "change_set_title": r.try_get::<String, _>("title")?,
            "status": r.try_get::<String, _>("status")?,
            "change_id": r.try_get::<i64, _>("change_id")?,
            "data_source": r.try_get::<Option<String>, _>("data_source")?,
            "after": json_col(r, "after")?,
        }))
    })
    .collect::<Result<Vec<_>, _>>()?;
    out["pending"] = json!(pending);
    Ok(out)
}

/// The feed's row as a `feed_config` change snapshots it, the read shape of
/// `GET /feeds/{g}/config`: `{gtfs_id, data_source, version}` and, since
/// section 16, the trips settings.
async fn feed_config_row(conn: &mut PgConnection, gtfs_id: &str) -> EditorResult<Value> {
    let row = sqlx::query(
        "SELECT gtfs_id, data_source, version, trips_source, default_run_s, default_dwell_s, \
                schedule_sync, sync_running_times, use_stages FROM gtfs_feed WHERE gtfs_id = $1",
    )
    .bind(gtfs_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| EditorError::not_found("feed_not_found", format!("no feed {gtfs_id}")))?;
    Ok(json!({
        "gtfs_id": row.try_get::<String, _>("gtfs_id")?,
        "data_source": row.try_get::<String, _>("data_source")?,
        "version": row.try_get::<i64, _>("version")?,
        "trips_source": row.try_get::<String, _>("trips_source")?,
        "default_run_s": row.try_get::<i32, _>("default_run_s")?,
        "default_dwell_s": row.try_get::<i32, _>("default_dwell_s")?,
        "schedule_sync": row.try_get::<String, _>("schedule_sync")?,
        "sync_running_times": row.try_get::<bool, _>("sync_running_times")?,
        // whether the feed is served from its stages (migration 0027)
        "use_stages": row.try_get::<bool, _>("use_stages")?,
    }))
}

// ---------------------------------------------------------------- stops

/// Distinct routes calling at a stop, for a query aliasing gtfs_stop as `s`.
const ROUTE_COUNT: &str = "(SELECT count(DISTINCT rs.route_id) FROM gtfs_route_stop_effective rs \
     WHERE rs.gtfs_id = s.gtfs_id AND rs.stop_id = s.stop_id) AS route_count";

/// A station's live platforms, for the same query: the map ties a station to
/// its platforms, and this tells it whether it has them all (section 11).
const PLATFORM_COUNT: &str = "(SELECT count(*) FROM gtfs_stop c \
     WHERE c.gtfs_id = s.gtfs_id AND c.parent_station = s.stop_id AND NOT c.deleted) AS platform_count";

fn stop_json_counted(r: &PgRow) -> Result<Value, sqlx::Error> {
    let mut v = stop_json(r)?;
    v["route_count"] = json!(r.try_get::<i64, _>("route_count")?);
    v["platform_count"] = json!(r.try_get::<i64, _>("platform_count")?);
    Ok(v)
}

const STOP_COLS: &str = "stop_id, stop_code, name, lat, lon, location_type, parent_station, \
     platform_code, description, cluster_id, regional_name, hindi_name, \
     info_json::text AS info_json, position_source, provenance::text AS provenance, deleted, \
     unserviceable, is_depot, row_version, updated_at, updated_by";

fn stop_json(r: &PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "stop_id": r.try_get::<String, _>("stop_id")?,
        "stop_code": r.try_get::<Option<String>, _>("stop_code")?,
        "name": r.try_get::<String, _>("name")?,
        "lat": r.try_get::<f64, _>("lat")?,
        "lon": r.try_get::<f64, _>("lon")?,
        "location_type": r.try_get::<i16, _>("location_type")?,
        "parent_station": r.try_get::<Option<String>, _>("parent_station")?,
        "platform_code": r.try_get::<Option<String>, _>("platform_code")?,
        "description": r.try_get::<Option<String>, _>("description")?,
        "cluster_id": r.try_get::<Option<String>, _>("cluster_id")?,
        "regional_name": r.try_get::<Option<String>, _>("regional_name")?,
        "hindi_name": r.try_get::<Option<String>, _>("hindi_name")?,
        "info_json": json_col(r, "info_json")?,
        "position_source": r.try_get::<Option<String>, _>("position_source")?,
        "provenance": json_col(r, "provenance")?,
        "deleted": r.try_get::<bool, _>("deleted")?,
        // out of use for a while: the row stays, no trip calls there (section 21)
        "unserviceable": r.try_get::<bool, _>("unserviceable")?,
        // a depot's own geofence lives in gtfs_geofence, not here (section 24)
        "is_depot": r.try_get::<bool, _>("is_depot")?,
        "row_version": r.try_get::<i32, _>("row_version")?,
        "updated_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("updated_at")?,
        "updated_by": r.try_get::<Option<String>, _>("updated_by")?,
    }))
}

pub async fn stop_row(
    conn: &mut PgConnection,
    gtfs_id: &str,
    stop_id: &str,
) -> EditorResult<Option<Value>> {
    let row = sqlx::query(&format!(
        "SELECT {STOP_COLS} FROM gtfs_stop WHERE gtfs_id = $1 AND stop_id = $2"
    ))
    .bind(gtfs_id)
    .bind(stop_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(stop_json).transpose()?)
}

/// Stop rows in read shape by id, in one query (a bulk upload's `before`s).
pub async fn stop_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    stop_ids: &[String],
) -> EditorResult<HashMap<String, Value>> {
    if stop_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(&format!(
        "SELECT {STOP_COLS} FROM gtfs_stop WHERE gtfs_id = $1 AND stop_id = ANY($2)"
    ))
    .bind(gtfs_id)
    .bind(stop_ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in &rows {
        let row = stop_json(r)?;
        out.insert(row["stop_id"].as_str().unwrap_or("").to_string(), row);
    }
    Ok(out)
}

/// The live platforms of each station, `(stop_id, platform_code)` in id order:
/// what a station's `before` lists as `member_stop_ids` and `members`.
pub async fn stations_members(
    conn: &mut PgConnection,
    gtfs_id: &str,
    station_ids: &[String],
) -> EditorResult<HashMap<String, Vec<(String, Option<String>)>>> {
    let mut out: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
    if station_ids.is_empty() {
        return Ok(out);
    }
    for r in sqlx::query(
        "SELECT parent_station, stop_id, platform_code FROM gtfs_stop \
         WHERE gtfs_id = $1 AND parent_station = ANY($2) AND NOT deleted ORDER BY stop_id",
    )
    .bind(gtfs_id)
    .bind(station_ids)
    .fetch_all(&mut *conn)
    .await?
    {
        out.entry(r.try_get("parent_station")?)
            .or_default()
            .push((r.try_get("stop_id")?, r.try_get("platform_code")?));
    }
    Ok(out)
}

/// Add a station's members to its row, as a station change's `before` has them.
pub fn with_members(row: &mut Value, members: &[(String, Option<String>)]) {
    row["member_stop_ids"] = json!(members.iter().map(|m| &m.0).collect::<Vec<_>>());
    row["members"] = json!(members
        .iter()
        .map(|(id, code)| json!({"stop_id": id, "platform_code": code}))
        .collect::<Vec<_>>());
}

pub struct StopQuery {
    pub q: Option<String>,
    pub bbox: Option<(f64, f64, f64, f64)>,
    pub station: Option<String>,
}

pub async fn list_stops(
    state: &EditorState,
    gtfs_id: &str,
    query: &StopQuery,
    page: &Page,
) -> EditorResult<Value> {
    let q = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (min_lat, min_lon, max_lat, max_lon) = match query.bbox {
        Some((a, b, c, d)) => (Some(a), Some(b), Some(c), Some(d)),
        None => (None, None, None, None),
    };
    let rows = sqlx::query(&format!(
        "SELECT {STOP_COLS}, {ROUTE_COUNT}, {PLATFORM_COUNT} \
         FROM gtfs_stop s \
         WHERE s.gtfs_id = $1 AND NOT s.deleted \
           AND ($2::text IS NULL OR s.stop_id = $2 OR s.stop_code = $2 \
                OR s.name ILIKE $3 OR s.name % $2) \
           AND ($4::float8 IS NULL OR (s.lat BETWEEN $4 AND $6 AND s.lon BETWEEN $5 AND $7)) \
           AND ($8::text IS NULL OR ($8 = 'true' AND s.location_type = 1) OR s.parent_station = $8) \
         ORDER BY (s.stop_id = $2 OR s.stop_code = $2) DESC NULLS LAST, \
                  similarity(s.name, coalesce($2, '')) DESC, s.stop_id \
         LIMIT $9 OFFSET $10"
    ))
    .bind(gtfs_id)
    .bind(q)
    .bind(q.map(like_pattern))
    .bind(min_lat)
    .bind(min_lon)
    .bind(max_lat)
    .bind(max_lon)
    .bind(query.station.as_deref())
    .bind(page.limit + 1)
    .bind(page.offset)
    .fetch_all(&state.pool)
    .await?;
    let items = rows
        .iter()
        .map(stop_json_counted)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(page.wrap(items))
}

/// Every stop out of use right now, with the routes that call at it (docs
/// section 21). Nothing takes a stop back into use on its own, so this is the
/// list somebody checks.
pub async fn unserviceable_stops(
    conn: &mut PgConnection,
    gtfs_id: &str,
) -> EditorResult<Vec<Value>> {
    let rows = sqlx::query(&format!(
        "SELECT {STOP_COLS}, {ROUTE_COUNT}, {PLATFORM_COUNT} FROM gtfs_stop s \
         WHERE s.gtfs_id = $1 AND s.unserviceable AND NOT s.deleted \
         ORDER BY s.name, s.stop_id"
    ))
    .bind(gtfs_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .map(stop_json_counted)
        .collect::<Result<Vec<_>, _>>()?)
}

pub async fn stop_detail(
    conn: &mut PgConnection,
    gtfs_id: &str,
    stop_id: &str,
) -> EditorResult<Value> {
    let mut stop = stop_row(conn, gtfs_id, stop_id)
        .await?
        .ok_or_else(|| EditorError::not_found("stop_not_found", format!("no stop {stop_id}")))?;
    // the rest of its stops.txt fields, by their GTFS names (section 18)
    stop["gtfs"] = super::records::gtfs_fields(
        conn,
        gtfs_id,
        "stops.txt",
        stop_id,
        super::records::STOP_GTFS_FIELDS,
    )
    .await?;
    // every call, on every stop order of the route (a pattern past the first
    // is a metro short turn or express run, section 16): the stop is used there.
    // A call on another stop order than the route's stop list says which.
    let routes = sqlx::query(
        "SELECT rs.route_id, r.short_name, r.long_name, r.active, rs.pattern_key, rs.sequence, rs.stop_type, rs.stage_no \
         FROM gtfs_route_stop_effective rs \
         JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id \
         WHERE rs.gtfs_id = $1 AND rs.stop_id = $2 ORDER BY rs.route_id, rs.pattern_key, rs.sequence",
    )
    .bind(gtfs_id)
    .bind(stop_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<Value, sqlx::Error> {
        let mut v = json!({
            "route_id": r.try_get::<String, _>("route_id")?,
            "short_name": r.try_get::<Option<String>, _>("short_name")?,
            "long_name": r.try_get::<Option<String>, _>("long_name")?,
            "sequence": r.try_get::<i32, _>("sequence")?,
            "stop_type": r.try_get::<String, _>("stop_type")?,
            "stage_no": r.try_get::<i32, _>("stage_no")?,
            "active": r.try_get::<bool, _>("active")?,
        });
        let pattern: i16 = r.try_get("pattern_key")?;
        if pattern != FIRST_PATTERN {
            v["pattern_key"] = json!(pattern);
        }
        Ok(v)
    })
    .collect::<Result<Vec<_>, _>>()?;
    let children = sqlx::query(&format!(
        "SELECT {STOP_COLS}, {ROUTE_COUNT}, {PLATFORM_COUNT} FROM gtfs_stop s \
         WHERE s.gtfs_id = $1 AND s.parent_station = $2 AND NOT s.deleted ORDER BY s.stop_id"
    ))
    .bind(gtfs_id)
    .bind(stop_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(stop_json_counted)
    .collect::<Result<Vec<_>, _>>()?;
    let parent = match stop["parent_station"].as_str() {
        Some(p) => stop_row(conn, gtfs_id, p).await?,
        None => None,
    };

    let (lat, lon) = (
        stop["lat"].as_f64().unwrap_or(0.0),
        stop["lon"].as_f64().unwrap_or(0.0),
    );
    let nearby = sqlx::query(&format!(
        "SELECT {STOP_COLS}, {ROUTE_COUNT}, {PLATFORM_COUNT} FROM gtfs_stop s \
         WHERE s.gtfs_id = $1 AND s.stop_id <> $2 AND NOT s.deleted \
           AND s.lat BETWEEN $3 - 0.0006 AND $3 + 0.0006 AND s.lon BETWEEN $4 - 0.0007 AND $4 + 0.0007"
    ))
    .bind(gtfs_id)
    .bind(stop_id)
    .bind(lat)
    .bind(lon)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(stop_json_counted)
    .collect::<Result<Vec<_>, _>>()?
    .into_iter()
    .filter_map(|mut s| {
        let d = haversine_m(lat, lon, s["lat"].as_f64()?, s["lon"].as_f64()?);
        (d <= 60.0).then(|| {
            s["distance_m"] = json!((d * 10.0).round() / 10.0);
            s
        })
    })
    .collect::<Vec<_>>();
    let mut nearby = nearby;
    nearby.sort_by(|a, b| {
        a["distance_m"]
            .as_f64()
            .partial_cmp(&b["distance_m"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    stop["route_count"] = json!(routes
        .iter()
        .filter_map(|r| r["route_id"].as_str())
        .collect::<HashSet<_>>()
        .len());
    stop["routes"] = json!(routes);
    stop["platform_count"] = json!(children.len());
    stop["children"] = json!(children);
    stop["nearby"] = json!(nearby);
    stop["parent"] = parent.unwrap_or(Value::Null);
    Ok(stop)
}

// ---------------------------------------------------------------- routes

const ROUTE_COLS: &str =
    "route_id, short_name, long_name, route_type, agency_id, color, text_color, \
     encoded_polyline, polyline_source, service_type, provenance::text AS provenance, deleted, \
     row_version, updated_at, updated_by, schedule_source, active, route_tag";

fn route_json(r: &PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "route_id": r.try_get::<String, _>("route_id")?,
        "short_name": r.try_get::<Option<String>, _>("short_name")?,
        "long_name": r.try_get::<Option<String>, _>("long_name")?,
        "route_type": r.try_get::<i16, _>("route_type")?,
        "agency_id": r.try_get::<Option<String>, _>("agency_id")?,
        "color": r.try_get::<Option<String>, _>("color")?,
        "text_color": r.try_get::<Option<String>, _>("text_color")?,
        "encoded_polyline": r.try_get::<Option<String>, _>("encoded_polyline")?,
        "polyline_source": r.try_get::<Option<String>, _>("polyline_source")?,
        "service_type": r.try_get::<Option<String>, _>("service_type")?,
        "provenance": json_col(r, "provenance")?,
        "deleted": r.try_get::<bool, _>("deleted")?,
        "row_version": r.try_get::<i32, _>("row_version")?,
        "updated_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("updated_at")?,
        "updated_by": r.try_get::<Option<String>, _>("updated_by")?,
        "schedule_source": r.try_get::<String, _>("schedule_source")?,
        // false: kept, and answered by its id, but in no list GIMS gives
        "active": r.try_get::<bool, _>("active")?,
        // the fare classification GIMS reports as routeTag (section 18.18)
        "route_tag": r.try_get::<Option<String>, _>("route_tag")?,
    }))
}

pub async fn route_row(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_id: &str,
) -> EditorResult<Option<Value>> {
    let row = sqlx::query(&format!(
        "SELECT {ROUTE_COLS} FROM gtfs_route WHERE gtfs_id = $1 AND route_id = $2"
    ))
    .bind(gtfs_id)
    .bind(route_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(route_json).transpose()?)
}

/// A feed's live routes matching `q`; with `active`, only the active ones or
/// only the inactive ones (section 18.17).
pub async fn list_routes(
    state: &EditorState,
    gtfs_id: &str,
    q: Option<&str>,
    active: Option<bool>,
    page: &Page,
) -> EditorResult<Value> {
    let mut conn = state.pool.acquire().await?;
    list_routes_on(&mut conn, gtfs_id, q, active, page).await
}

/// [`list_routes`] on `conn`: inside a transaction that has applied a draft,
/// the routes as that draft makes them (section 34). Each item also counts
/// the route's stop orders and trips.
pub async fn list_routes_on(
    conn: &mut PgConnection,
    gtfs_id: &str,
    q: Option<&str>,
    active: Option<bool>,
    page: &Page,
) -> EditorResult<Value> {
    let q = q.map(str::trim).filter(|s| !s.is_empty());
    let rows = sqlx::query(&format!(
        "SELECT {ROUTE_COLS}, \
            (SELECT count(*) FROM gtfs_route_stop_effective rs WHERE rs.gtfs_id = r.gtfs_id \
               AND rs.route_id = r.route_id AND rs.pattern_key = 1 \
               AND rs.stop_type NOT IN ('ROUTE CORRECTION', 'JUMP STOP', 'HIDDEN STOP')) AS stop_count, \
            (SELECT count(*) FROM gtfs_pattern p \
               WHERE p.gtfs_id = r.gtfs_id AND p.route_id = r.route_id) AS pattern_count, \
            (SELECT count(*) FROM gtfs_trip t \
               WHERE t.gtfs_id = r.gtfs_id AND t.route_id = r.route_id) AS trip_count \
         FROM gtfs_route r \
         WHERE r.gtfs_id = $1 AND NOT r.deleted \
           AND ($2::text IS NULL OR r.route_id = $2 OR r.short_name ILIKE $3 OR r.long_name ILIKE $3) \
           AND ($6::boolean IS NULL OR r.active = $6) \
         ORDER BY (r.route_id = $2 OR lower(r.short_name) = lower($2)) DESC NULLS LAST, \
                  r.short_name, r.route_id \
         LIMIT $4 OFFSET $5"
    ))
    .bind(gtfs_id)
    .bind(q)
    .bind(q.map(like_pattern))
    .bind(page.limit + 1)
    .bind(page.offset)
    .bind(active)
    .fetch_all(&mut *conn)
    .await?;
    let items = rows
        .iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            let mut v = route_json(r)?;
            let has = v["encoded_polyline"]
                .as_str()
                .is_some_and(|p| !p.is_empty());
            if let Some(o) = v.as_object_mut() {
                o.remove("encoded_polyline");
            }
            v["has_polyline"] = json!(has);
            v["stop_count"] = json!(r.try_get::<i64, _>("stop_count")?);
            v["pattern_count"] = json!(r.try_get::<i64, _>("pattern_count")?);
            v["trip_count"] = json!(r.try_get::<i64, _>("trip_count")?);
            Ok(v)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(page.wrap(items))
}

/// The stop order every route has (section 16): what everything that names no
/// pattern means, so that code written before patterns keeps its meaning.
pub const FIRST_PATTERN: i16 = 1;

const ROUTE_ROW_COLS: &str = "stop_id, stop_type, stage_no, stage_name, marker_id, marker_name, \
     marker_lat, marker_lon, stop_name_override, provider_id, pickup_type, drop_off_type, timepoint, \
     stop_headsign, stop_sequence, continuous_pickup, continuous_drop_off, shape_dist_traveled, \
     pickup_booking_rule_id, drop_off_booking_rule_id";

fn route_row_from(r: &PgRow) -> Result<RouteRow, sqlx::Error> {
    Ok(RouteRow {
        stop_id: r.try_get("stop_id")?,
        stop_type: r.try_get("stop_type")?,
        stage_no: r.try_get("stage_no")?,
        stage_name: r.try_get("stage_name")?,
        marker_id: r.try_get("marker_id")?,
        marker_name: r.try_get("marker_name")?,
        marker_lat: r.try_get("marker_lat")?,
        marker_lon: r.try_get("marker_lon")?,
        stop_name_override: r.try_get("stop_name_override")?,
        provider_id: r.try_get("provider_id")?,
        pickup_type: r.try_get("pickup_type")?,
        drop_off_type: r.try_get("drop_off_type")?,
        timepoint: r.try_get("timepoint")?,
        stop_headsign: r.try_get("stop_headsign")?,
        stop_sequence: r.try_get("stop_sequence")?,
        continuous_pickup: r.try_get("continuous_pickup")?,
        continuous_drop_off: r.try_get("continuous_drop_off")?,
        shape_dist_traveled: r.try_get("shape_dist_traveled")?,
        pickup_booking_rule_id: r.try_get("pickup_booking_rule_id")?,
        drop_off_booking_rule_id: r.try_get("drop_off_booking_rule_id")?,
    })
}

/// A route's stop list: its rows of pattern 1, in sequence order.
pub async fn load_route_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_id: &str,
) -> EditorResult<Vec<RouteRow>> {
    load_pattern_rows(conn, gtfs_id, route_id, FIRST_PATTERN).await
}

/// The rows of one of a route's stop orders, in sequence order. A pattern that
/// does not exist has none.
pub async fn load_pattern_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_id: &str,
    pattern_key: i16,
) -> EditorResult<Vec<RouteRow>> {
    // The view, not the table: on a feed served from its stages a route's
    // rows ARE what its stages say (migration 0027), so "the live rows" and "the
    // stages flattened" are the same thing by construction and no stage edit can
    // find a route out of step with its stages.
    let rows = sqlx::query(&format!(
        "SELECT {ROUTE_ROW_COLS} FROM gtfs_route_stop_effective \
         WHERE gtfs_id = $1 AND route_id = $2 AND pattern_key = $3 ORDER BY sequence"
    ))
    .bind(gtfs_id)
    .bind(route_id)
    .bind(pattern_key)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(route_row_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// [`load_route_rows`] for many routes in one query. Routes without rows are
/// absent.
pub async fn load_routes_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_ids: &[String],
) -> EditorResult<HashMap<String, Vec<RouteRow>>> {
    let keys: Vec<(String, i16)> = route_ids
        .iter()
        .map(|r| (r.clone(), FIRST_PATTERN))
        .collect();
    Ok(load_patterns_rows(conn, gtfs_id, &keys)
        .await?
        .into_iter()
        .map(|((route, _), rows)| (route, rows))
        .collect())
}

/// [`load_pattern_rows`] for many `(route, pattern)` in one query. Those without
/// rows are absent.
pub async fn load_patterns_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    keys: &[(String, i16)],
) -> EditorResult<HashMap<(String, i16), Vec<RouteRow>>> {
    let (routes, patterns): (Vec<String>, Vec<i16>) = keys.iter().cloned().unzip();
    // `route_id = ANY($2)` says again what the join says, and is not redundant:
    // a join is not pushed into the view, so without it every route of the feed
    // is flattened from its stages (1.6 s on chennai_bus) to keep a handful
    let rows = sqlx::query(&format!(
        "SELECT rs.route_id, rs.pattern_key, {} FROM gtfs_route_stop_effective rs \
         JOIN (SELECT DISTINCT * FROM UNNEST($2::text[], $3::int2[])) AS k(route_id, pattern_key) \
           ON k.route_id = rs.route_id AND k.pattern_key = rs.pattern_key \
         WHERE rs.gtfs_id = $1 AND rs.route_id = ANY($2) \
         ORDER BY rs.route_id, rs.pattern_key, rs.sequence",
        ROUTE_ROW_COLS
            .split(", ")
            .map(|c| format!("rs.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ")
    ))
    .bind(gtfs_id)
    .bind(&routes)
    .bind(&patterns)
    .fetch_all(&mut *conn)
    .await?;
    let mut out: HashMap<(String, i16), Vec<RouteRow>> = HashMap::new();
    for r in &rows {
        out.entry((r.try_get("route_id")?, r.try_get("pattern_key")?))
            .or_default()
            .push(route_row_from(r)?);
    }
    Ok(out)
}

/// The rows of many routes in read shape (the route detail's `rows`), in one
/// query. Routes without rows are absent.
pub async fn load_routes_read_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_ids: &[String],
) -> EditorResult<HashMap<String, Vec<Value>>> {
    let keys: Vec<(String, i16)> = route_ids
        .iter()
        .map(|r| (r.clone(), FIRST_PATTERN))
        .collect();
    Ok(load_patterns_read_rows(conn, gtfs_id, &keys)
        .await?
        .into_iter()
        .map(|((route, _), rows)| (route, rows))
        .collect())
}

/// [`load_routes_read_rows`] for `(route, pattern)` pairs.
pub async fn load_patterns_read_rows(
    conn: &mut PgConnection,
    gtfs_id: &str,
    keys: &[(String, i16)],
) -> EditorResult<HashMap<(String, i16), Vec<Value>>> {
    let (routes, patterns): (Vec<String>, Vec<i16>) = keys.iter().cloned().unzip();
    let rows = sqlx::query(
        "SELECT rs.route_id, rs.pattern_key, rs.sequence, rs.stop_id, \
                coalesce(rs.stop_name_override, s.name) AS stop_name, \
                s.lat, s.lon, s.deleted AS stop_deleted, s.parent_station, \
                rs.stop_type, rs.stage_no, rs.stage_name, rs.marker_id, rs.marker_name, rs.marker_lat, \
                rs.marker_lon, rs.stop_name_override, rs.provider_id, \
                rs.pickup_type, rs.drop_off_type, rs.timepoint, rs.stop_headsign, rs.stop_sequence, \
                rs.continuous_pickup, rs.continuous_drop_off, rs.shape_dist_traveled, \
                rs.pickup_booking_rule_id, rs.drop_off_booking_rule_id \
         FROM gtfs_route_stop_effective rs \
         JOIN (SELECT DISTINCT * FROM UNNEST($2::text[], $3::int2[])) AS k(route_id, pattern_key) \
           ON k.route_id = rs.route_id AND k.pattern_key = rs.pattern_key \
         LEFT JOIN gtfs_stop s ON s.gtfs_id = rs.gtfs_id AND s.stop_id = rs.stop_id \
         WHERE rs.gtfs_id = $1 AND rs.route_id = ANY($2) \
         ORDER BY rs.route_id, rs.pattern_key, rs.sequence",
    )
    .bind(gtfs_id)
    .bind(&routes)
    .bind(&patterns)
    .fetch_all(&mut *conn)
    .await?;
    let mut out: HashMap<(String, i16), Vec<Value>> = HashMap::new();
    for r in &rows {
        let mut row = json!({
            "sequence": r.try_get::<i32, _>("sequence")?,
            "stop_id": r.try_get::<Option<String>, _>("stop_id")?,
            "stop_name": r.try_get::<Option<String>, _>("stop_name")?,
            "lat": r.try_get::<Option<f64>, _>("lat")?,
            "lon": r.try_get::<Option<f64>, _>("lon")?,
            "stop_deleted": r.try_get::<Option<bool>, _>("stop_deleted")?,
            "parent_station": r.try_get::<Option<String>, _>("parent_station")?,
            "stop_type": r.try_get::<String, _>("stop_type")?,
            "stage_no": r.try_get::<i32, _>("stage_no")?,
            "stage_name": r.try_get::<String, _>("stage_name")?,
            "marker_id": r.try_get::<Option<String>, _>("marker_id")?,
            "marker_name": r.try_get::<Option<String>, _>("marker_name")?,
            "marker_lat": r.try_get::<Option<f64>, _>("marker_lat")?,
            "marker_lon": r.try_get::<Option<f64>, _>("marker_lon")?,
            "stop_name_override": r.try_get::<Option<String>, _>("stop_name_override")?,
            "provider_id": r.try_get::<Option<String>, _>("provider_id")?,
        });
        // the GTFS fields only where a row has them, so a stop list that has
        // none reads exactly as it did before they were read
        for k in [
            "pickup_type",
            "drop_off_type",
            "timepoint",
            "continuous_pickup",
            "continuous_drop_off",
        ] {
            if let Some(v) = r.try_get::<Option<i16>, _>(k)? {
                row[k] = json!(v);
            }
        }
        for k in [
            "stop_headsign",
            "pickup_booking_rule_id",
            "drop_off_booking_rule_id",
        ] {
            if let Some(v) = r.try_get::<Option<String>, _>(k)? {
                row[k] = json!(v);
            }
        }
        if let Some(v) = r.try_get::<Option<i32>, _>("stop_sequence")? {
            row["stop_sequence"] = json!(v);
        }
        if let Some(v) = r.try_get::<Option<f64>, _>("shape_dist_traveled")? {
            row["shape_dist_traveled"] = json!(v);
        }
        out.entry((r.try_get("route_id")?, r.try_get("pattern_key")?))
            .or_default()
            .push(row);
    }
    Ok(out)
}

/// Fingerprint of a route's whole stop order; a `route_stops` replace carries
/// the one it was based on, and commit refuses it if the route moved on.
pub fn rows_hash(rows: &[RouteRow]) -> String {
    super::crypto::sha256_hex(
        serde_json::to_string(rows)
            .expect("route rows serialize")
            .as_bytes(),
    )
}

pub async fn route_detail(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_id: &str,
) -> EditorResult<Value> {
    route_pattern_detail(conn, gtfs_id, route_id, FIRST_PATTERN).await
}

/// The route detail with the rows of one of its stop orders (section 16):
/// `rows`, `rows_hash` and `stop_count` are that pattern's, and the route's
/// timetable - its patterns, profiles and trips' hash - comes with it.
pub async fn route_pattern_detail(
    conn: &mut PgConnection,
    gtfs_id: &str,
    route_id: &str,
    pattern_key: i16,
) -> EditorResult<Value> {
    let mut route = route_row(conn, gtfs_id, route_id)
        .await?
        .ok_or_else(|| EditorError::not_found("route_not_found", format!("no route {route_id}")))?;
    let key = (route_id.to_string(), pattern_key);
    let rows = load_patterns_read_rows(conn, gtfs_id, std::slice::from_ref(&key))
        .await?
        .remove(&key)
        .unwrap_or_default();
    let hash = rows_hash(&load_pattern_rows(conn, gtfs_id, route_id, pattern_key).await?);
    let served = rows
        .iter()
        .filter(|r| {
            r["stop_type"]
                .as_str()
                .is_some_and(|t| !super::validation::UNSERVED_TYPES.contains(&t))
        })
        .count();
    route["stop_count"] = json!(served);
    route["pattern_key"] = json!(pattern_key);
    // the rest of its routes.txt fields, by their GTFS names (section 18)
    let fields: Vec<&str> = super::records::ROUTE_GTFS_FIELDS
        .iter()
        .copied()
        .chain(["agency_id", "route_type", "route_text_color"])
        .collect();
    route["gtfs"] =
        super::records::gtfs_fields(conn, gtfs_id, "routes.txt", route_id, &fields).await?;
    route["rows"] = json!(rows);
    route["rows_hash"] = json!(hash);
    if let (Some(r), Value::Object(t)) = (
        route.as_object_mut(),
        super::trips::route_timetable(conn, gtfs_id, route_id).await?,
    ) {
        r.extend(t);
    }
    Ok(route)
}

/// One point a polyline should pass through, and which row it came from, so
/// that a router's complaint about "coordinate 7" can name the stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Waypoint {
    pub lat: f64,
    pub lon: f64,
    pub sequence: Option<i64>,
    /// The stop id, or the marker id of a shaping marker.
    pub id: Option<String>,
    pub name: Option<String>,
    pub marker: bool,
}

/// Every boarded stop and every shaping marker, in order. Jump and hidden
/// stops are not on the bus's path.
pub fn polyline_waypoint_rows(detail: &Value) -> Vec<Waypoint> {
    let text = |v: &Value| v.as_str().map(str::to_string);
    detail["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| match r["stop_type"].as_str()? {
                    super::validation::ROUTE_CORRECTION => Some(Waypoint {
                        lat: r["marker_lat"].as_f64()?,
                        lon: r["marker_lon"].as_f64()?,
                        sequence: r["sequence"].as_i64(),
                        id: text(&r["marker_id"]),
                        name: text(&r["marker_name"]),
                        marker: true,
                    }),
                    super::validation::JUMP_STOP | super::validation::HIDDEN_STOP => None,
                    _ => Some(Waypoint {
                        lat: r["lat"].as_f64()?,
                        lon: r["lon"].as_f64()?,
                        sequence: r["sequence"].as_i64(),
                        id: text(&r["stop_id"]),
                        name: text(&r["stop_name"]),
                        marker: false,
                    }),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Coordinates a polyline should pass through: [`polyline_waypoint_rows`].
pub fn polyline_waypoints(detail: &Value) -> Vec<(f64, f64)> {
    polyline_waypoint_rows(detail)
        .into_iter()
        .map(|w| (w.lat, w.lon))
        .collect()
}

// ---------------------------------------------------------------- change sets

#[derive(Debug, Clone)]
pub struct ChangeRow {
    pub change_id: i64,
    pub position: i32,
    pub entity: String,
    pub entity_key: String,
    pub op: String,
    pub base_row_version: Option<i32>,
    pub before: Value,
    pub after: Value,
    pub created_by: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl ChangeRow {
    fn json(&self) -> Value {
        json!({
            "change_id": self.change_id,
            "position": self.position,
            "entity": self.entity,
            "entity_key": self.entity_key,
            "op": self.op,
            "base_row_version": self.base_row_version,
            "before": self.before,
            "after": self.after,
            "created_by": self.created_by,
            "created_at": self.created_at,
        })
    }
}

pub async fn load_changes(
    conn: &mut PgConnection,
    change_set_id: Uuid,
) -> EditorResult<Vec<ChangeRow>> {
    select_changes(conn, change_set_id, Befores::All, None).await
}

/// A set's changes as [`evaluate`] needs them: without the `before` snapshots,
/// which only a `feed_config` change's conflict check reads. A draft of
/// thousands of stop lists or trip lists replays without carrying them.
pub async fn load_changes_to_apply(
    conn: &mut PgConnection,
    change_set_id: Uuid,
) -> EditorResult<Vec<ChangeRow>> {
    select_changes(conn, change_set_id, Befores::FeedConfigOnly, None).await
}

/// One page of a set's changes, in position order, with their snapshots.
pub async fn load_changes_page(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    page: &Page,
) -> EditorResult<Vec<ChangeRow>> {
    select_changes(conn, change_set_id, Befores::All, Some(page)).await
}

#[derive(Clone, Copy, PartialEq)]
enum Befores {
    All,
    FeedConfigOnly,
}

async fn select_changes(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    befores: Befores,
    page: Option<&Page>,
) -> EditorResult<Vec<ChangeRow>> {
    let rows = sqlx::query(
        "SELECT change_id, position, entity, entity_key, op, base_row_version, \
                CASE WHEN $2 OR entity = 'feed_config' THEN before::text END AS before, \
                after::text AS after, created_by, created_at \
         FROM gtfs_change WHERE change_set_id = $1 ORDER BY position \
         LIMIT $3 OFFSET $4",
    )
    .bind(change_set_id)
    .bind(befores == Befores::All)
    .bind(page.map(|p| p.limit + 1))
    .bind(page.map(|p| p.offset).unwrap_or(0))
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|r| -> Result<ChangeRow, sqlx::Error> {
            Ok(ChangeRow {
                change_id: r.try_get("change_id")?,
                position: r.try_get("position")?,
                entity: r.try_get("entity")?,
                entity_key: r.try_get("entity_key")?,
                op: r.try_get("op")?,
                base_row_version: r.try_get("base_row_version")?,
                before: json_col(r, "before")?,
                after: json_col(r, "after")?,
                created_by: r.try_get("created_by")?,
                created_at: r.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

#[derive(Debug, Clone)]
pub struct ChangeSet {
    pub change_set_id: Uuid,
    pub gtfs_id: String,
    pub status: String,
    pub created_by: Uuid,
    pub submitted_by: Option<Uuid>,
    /// Approved by the admin who submitted it (docs/gtfs-editor.md section 2).
    pub self_approved: bool,
    pub json: Value,
}

const SET_SELECT: &str = "SELECT cs.change_set_id, cs.gtfs_id, cs.title, cs.description, cs.status, \
        cs.created_by, cu.email AS created_by_email, cs.created_at, cs.updated_at, \
        cs.submitted_by, su.email AS submitted_by_email, cs.submitted_at, \
        cs.reviewed_by, ru.email AS reviewed_by_email, cs.reviewed_at, cs.review_comment, \
        cs.self_approved, \
        cs.committed_by, mu.email AS committed_by_email, cs.committed_at, \
        cs.base_version, cs.committed_version, \
        (SELECT count(*) FROM gtfs_change c WHERE c.change_set_id = cs.change_set_id) AS change_count \
     FROM gtfs_change_set cs \
     LEFT JOIN gtfs_editor_user cu ON cu.user_id = cs.created_by \
     LEFT JOIN gtfs_editor_user su ON su.user_id = cs.submitted_by \
     LEFT JOIN gtfs_editor_user ru ON ru.user_id = cs.reviewed_by \
     LEFT JOIN gtfs_editor_user mu ON mu.user_id = cs.committed_by";

fn set_from_row(r: &PgRow) -> Result<ChangeSet, sqlx::Error> {
    type Ts = Option<chrono::DateTime<chrono::Utc>>;
    let json = json!({
        "change_set_id": r.try_get::<Uuid, _>("change_set_id")?,
        "gtfs_id": r.try_get::<String, _>("gtfs_id")?,
        "title": r.try_get::<String, _>("title")?,
        "description": r.try_get::<Option<String>, _>("description")?,
        "status": r.try_get::<String, _>("status")?,
        "created_by": r.try_get::<Uuid, _>("created_by")?,
        "created_by_email": r.try_get::<Option<String>, _>("created_by_email")?,
        "created_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")?,
        "updated_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("updated_at")?,
        "submitted_by": r.try_get::<Option<Uuid>, _>("submitted_by")?,
        "submitted_by_email": r.try_get::<Option<String>, _>("submitted_by_email")?,
        "submitted_at": r.try_get::<Ts, _>("submitted_at")?,
        "reviewed_by": r.try_get::<Option<Uuid>, _>("reviewed_by")?,
        "reviewed_by_email": r.try_get::<Option<String>, _>("reviewed_by_email")?,
        "reviewed_at": r.try_get::<Ts, _>("reviewed_at")?,
        "review_comment": r.try_get::<Option<String>, _>("review_comment")?,
        "self_approved": r.try_get::<bool, _>("self_approved")?,
        "committed_by": r.try_get::<Option<Uuid>, _>("committed_by")?,
        "committed_by_email": r.try_get::<Option<String>, _>("committed_by_email")?,
        "committed_at": r.try_get::<Ts, _>("committed_at")?,
        "base_version": r.try_get::<i64, _>("base_version")?,
        "committed_version": r.try_get::<Option<i64>, _>("committed_version")?,
        "change_count": r.try_get::<i64, _>("change_count")?,
    });
    Ok(ChangeSet {
        change_set_id: r.try_get("change_set_id")?,
        gtfs_id: r.try_get("gtfs_id")?,
        status: r.try_get("status")?,
        created_by: r.try_get("created_by")?,
        submitted_by: r.try_get("submitted_by")?,
        self_approved: r.try_get("self_approved")?,
        json,
    })
}

pub async fn load_set(conn: &mut PgConnection, id: Uuid, lock: bool) -> EditorResult<ChangeSet> {
    if lock {
        sqlx::query("SELECT 1 FROM gtfs_change_set WHERE change_set_id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    }
    let row = sqlx::query(&format!("{SET_SELECT} WHERE cs.change_set_id = $1"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| EditorError::not_found("change_set_not_found", "no such change set"))?;
    Ok(set_from_row(&row)?)
}

pub async fn list_sets(
    state: &EditorState,
    gtfs_id: &str,
    status: Option<&str>,
    page: &Page,
) -> EditorResult<Value> {
    let rows = sqlx::query(&format!(
        "{SET_SELECT} WHERE cs.gtfs_id = $1 \
           AND ($2::text IS NULL OR cs.status = ANY(string_to_array($2, ','))) \
         ORDER BY cs.updated_at DESC, cs.change_set_id LIMIT $3 OFFSET $4"
    ))
    .bind(gtfs_id)
    .bind(status)
    .bind(page.limit + 1)
    .bind(page.offset)
    .fetch_all(&state.pool)
    .await?;
    let items = rows
        .iter()
        .map(|r| set_from_row(r).map(|s| s.json))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(page.wrap(items))
}

pub async fn create_set(
    state: &EditorState,
    ctx: &Ctx,
    gtfs_id: &str,
    title: &str,
    description: Option<&str>,
) -> EditorResult<Value> {
    if title.trim().is_empty() {
        return Err(EditorError::bad_request(
            "title_required",
            "give the change set a title",
        ));
    }
    let mut tx = state.pool.begin().await?;
    let version = feed_version(&mut tx, gtfs_id).await?;
    let id: Uuid = sqlx::query(
        "INSERT INTO gtfs_change_set (gtfs_id, title, description, created_by, base_version) \
         VALUES ($1, $2, $3, $4, $5) RETURNING change_set_id",
    )
    .bind(gtfs_id)
    .bind(title.trim())
    .bind(description)
    .bind(ctx.user.user_id)
    .bind(version)
    .fetch_one(&mut *tx)
    .await?
    .try_get("change_set_id")?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_set_created",
        Some(gtfs_id),
        Some(id),
        json!({"title": title.trim()}),
    )
    .await?;
    let set = load_set(&mut tx, id, false).await?;
    tx.commit().await?;
    Ok(set.json)
}

// ---------------------------------------------------------------- new rows

/// `n` stop ids nobody uses: not a row of the feed (deleted rows included), and
/// not the id of a stop or station an open draft of the feed creates.
pub async fn mint_stop_ids(
    conn: &mut PgConnection,
    gtfs_id: &str,
    n: usize,
) -> EditorResult<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(n);
    let mut seen: HashSet<String> = HashSet::with_capacity(n);
    for _ in 0..8 {
        let need = n - out.len();
        if need == 0 {
            break;
        }
        let candidates: Vec<String> = (0..need)
            .map(|_| mint_stop_id())
            .filter(|c| seen.insert(c.clone()))
            .collect();
        let used: HashSet<String> = sqlx::query(
            "SELECT c.id FROM UNNEST($2::text[]) AS c(id) \
             WHERE EXISTS (SELECT 1 FROM gtfs_stop s WHERE s.gtfs_id = $1 AND s.stop_id = c.id) \
                OR EXISTS (SELECT 1 FROM gtfs_change ch \
                           JOIN gtfs_change_set cs ON cs.change_set_id = ch.change_set_id \
                           WHERE cs.gtfs_id = $1 AND cs.status NOT IN ('committed', 'discarded') \
                             AND ch.entity IN ('stop', 'station') AND ch.op = 'create' \
                             AND ch.entity_key = c.id)",
        )
        .bind(gtfs_id)
        .bind(&candidates)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|r| r.try_get("id"))
        .collect::<Result<_, _>>()?;
        out.extend(candidates.into_iter().filter(|c| !used.contains(c)));
    }
    if out.len() < n {
        return Err(EditorError::internal("could not mint unused stop ids"));
    }
    Ok(out)
}

/// The agency most of the feed's routes belong to: a new route's default.
pub async fn usual_agency(conn: &mut PgConnection, gtfs_id: &str) -> EditorResult<Option<String>> {
    Ok(sqlx::query(
        "SELECT agency_id FROM gtfs_route WHERE gtfs_id = $1 AND agency_id IS NOT NULL \
         GROUP BY agency_id ORDER BY count(*) DESC, agency_id LIMIT 1",
    )
    .bind(gtfs_id)
    .fetch_optional(&mut *conn)
    .await?
    .map(|r| r.try_get("agency_id"))
    .transpose()?)
}

/// A change to append to a set.
pub struct ChangeInsert {
    pub entity: String,
    pub op: String,
    pub entity_key: String,
    pub base_row_version: Option<i32>,
    pub before: Value,
    pub after: Value,
}

/// Append changes after the set's last position, in order, in one statement.
/// The caller holds the set's row lock. Returns the new change ids in order.
pub async fn insert_changes(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    created_by: Uuid,
    changes: &[ChangeInsert],
) -> EditorResult<Vec<i64>> {
    if changes.is_empty() {
        return Ok(vec![]);
    }
    let last: i32 = sqlx::query(
        "SELECT coalesce(max(position), 0) AS last FROM gtfs_change WHERE change_set_id = $1",
    )
    .bind(change_set_id)
    .fetch_one(&mut *conn)
    .await?
    .try_get("last")?;
    let positions: Vec<i32> = (1..=changes.len() as i32).map(|i| last + i).collect();
    let json_text = |v: &Value| (!v.is_null()).then(|| v.to_string());
    let rows = sqlx::query(
        "INSERT INTO gtfs_change (change_set_id, position, entity, entity_key, op, base_row_version, \
                                  before, after, created_by) \
         SELECT $1, u.pos, u.entity, u.key, u.op, u.base, u.before::jsonb, u.after::jsonb, $2 \
         FROM UNNEST($3::int4[], $4::text[], $5::text[], $6::text[], $7::int4[], $8::text[], $9::text[]) \
              AS u(pos, entity, key, op, base, before, after) \
         RETURNING change_id, position",
    )
    .bind(change_set_id)
    .bind(created_by)
    .bind(&positions)
    .bind(changes.iter().map(|c| c.entity.clone()).collect::<Vec<_>>())
    .bind(changes.iter().map(|c| c.entity_key.clone()).collect::<Vec<_>>())
    .bind(changes.iter().map(|c| c.op.clone()).collect::<Vec<_>>())
    .bind(changes.iter().map(|c| c.base_row_version).collect::<Vec<_>>())
    .bind(changes.iter().map(|c| json_text(&c.before)).collect::<Vec<_>>())
    .bind(changes.iter().map(|c| json_text(&c.after)).collect::<Vec<_>>())
    .fetch_all(&mut *conn)
    .await?;
    let by_position: HashMap<i32, i64> = rows
        .iter()
        .map(|r| -> Result<(i32, i64), sqlx::Error> {
            Ok((r.try_get("position")?, r.try_get("change_id")?))
        })
        .collect::<Result<_, _>>()?;
    positions
        .iter()
        .map(|p| {
            by_position
                .get(p)
                .copied()
                .ok_or_else(|| EditorError::internal("a change was not stored"))
        })
        .collect()
}

// ---------------------------------------------------------------- evaluate

#[derive(Debug, Default)]
pub struct Evaluation {
    pub validation: Vec<Value>,
    pub conflicts: Vec<Value>,
    /// One entry per stop merge that applied: `{change_id, from, into, routes,
    /// rows, keep_name, keep_position}`; commit audits them.
    pub merges: Vec<Value>,
    /// One entry per station merge that applied: `{change_id, from, into,
    /// platforms_moved, keep_name, keep_position}`; commit audits them.
    pub station_merges: Vec<Value>,
    /// One entry per `feed_config` change that switched the data source:
    /// `{gtfs_id, from, to, change_id}`; commit audits them.
    pub feed_configs: Vec<Value>,
    /// One entry per other feed setting a `feed_config` change switched
    /// (section 16): `{gtfs_id, setting, from, to, change_id}`; commit audits them.
    pub feed_settings: Vec<Value>,
}

impl Evaluation {
    pub fn has_errors(&self) -> bool {
        self.validation.iter().any(|v| v["level"] == "error")
    }
}

pub(super) enum ApplyError {
    Findings(Vec<Finding>),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ApplyError {
    fn from(e: sqlx::Error) -> Self {
        ApplyError::Db(e)
    }
}

impl From<EditorError> for ApplyError {
    fn from(e: EditorError) -> Self {
        ApplyError::Findings(vec![Finding::error(e.code, "", e.message)])
    }
}

pub(super) fn fail(code: &str, message: impl Into<String>) -> ApplyError {
    ApplyError::Findings(vec![Finding::error(code, "", message)])
}

fn finding_json(change_id: Option<i64>, f: &Finding) -> Value {
    json!({"change_id": change_id, "level": f.level, "code": f.code, "message": f.message})
}

/// What a database error inside a change's savepoint means: a finding against
/// the change when the database refused it (a constraint, a bad value); or, for
/// a deadlock or serialization failure, which says nothing about the change,
/// the error itself, 503 `try_again`, so the whole transaction is retried and
/// the change is never blamed.
fn db_failure(e: sqlx::Error) -> Result<Finding, EditorError> {
    // a missing migration is not the change's fault either
    if is_transient(&e) || super::error::is_schema_behind(&e) {
        return Err(e.into());
    }
    Ok(db_finding(&e))
}

fn db_finding(e: &sqlx::Error) -> Finding {
    match e.as_database_error() {
        Some(d) => {
            let code = match d.code().as_deref() {
                Some("23503") => "foreign_key_violation",
                Some("23505") => "unique_violation",
                Some("23514") => "check_violation",
                Some("23502") => "not_null_violation",
                _ => "database_rejected",
            };
            Finding::error(code, "", d.message().to_string())
        }
        None => {
            tracing::error!(tag = "[GTFS EDITOR APPLY]", error = %e);
            Finding::error("database_rejected", "", "the database refused this change")
        }
    }
}

pub(super) fn field<'a>(m: &'a Map<String, Value>, key: &str) -> (bool, Option<&'a str>) {
    match m.get(key) {
        None => (false, None),
        Some(v) => (true, v.as_str()),
    }
}

/// A text a passenger reads (platform label, description): trimmed, and blank
/// clears it like `null` does.
pub(super) fn text_field<'a>(m: &'a Map<String, Value>, key: &str) -> (bool, Option<&'a str>) {
    let (has, text) = field(m, key);
    (has, text.map(str::trim).filter(|t| !t.is_empty()))
}

fn conflict(c: &ChangeRow, reason: &str, expected: Value, actual: Value) -> Value {
    conflict_on(c, &c.entity_key, reason, expected, actual)
}

/// The stop order a change names (section 16): its `pattern_key`, or pattern 1.
pub fn pattern_of(after: &Value) -> i16 {
    after["pattern_key"]
        .as_i64()
        .filter(|k| (1..=i16::MAX as i64).contains(k))
        .map(|k| k as i16)
        .unwrap_or(FIRST_PATTERN)
}

/// A conflict on `key`, which is the change's own row or - for a merge - the
/// stop it merges into.
fn conflict_on(c: &ChangeRow, key: &str, reason: &str, expected: Value, actual: Value) -> Value {
    let pattern = pattern_of(&c.after);
    let what = match c.entity.as_str() {
        "route_stops" if pattern != FIRST_PATTERN => {
            format!("The stop list of pattern {pattern} of route {key}")
        }
        "route_stops" => format!("The stop list of route {key}"),
        "route" => format!("Route {key}"),
        "pattern" => format!("Pattern {pattern} of route {key}"),
        "timing_profile" => format!(
            "Timing profile {} of pattern {pattern} of route {key}",
            c.after["profile_key"]
        ),
        "route_trips" => format!("The trips of route {key}"),
        "service" => format!("Service {key}"),
        "geofence" => format!("The geofence of stop {key}"),
        "stage" => format!("Stage {key}"),
        "route_stages" => format!("The stages of route {key}"),
        // the change is the route's; which of its lists is in the payload
        "route_variant" => match c.after["variant_id"].as_str().map(str::trim) {
            Some(v) if !v.is_empty() => format!("The stages of temporary route {v} on route {key}"),
            _ => format!("The stages of the normal route {key}"),
        },
        "station" if key != c.entity_key => {
            format!("Station {key} (kept by the merge of {})", c.entity_key)
        }
        "station" => format!("Station {key}"),
        "feed_config" => format!("The data source of feed {key}"),
        e if super::records::spec_for(e).is_some() => {
            super::records::describe(super::records::spec_for(e).expect("a record file"), key)
        }
        _ if key != c.entity_key => format!("Stop {key} (kept by the merge of {})", c.entity_key),
        _ => format!("Stop {key}"),
    };
    let message = match reason {
        "missing" => format!("{what} no longer exists."),
        "exists" => format!("{what} was created by another commit after this edit was made."),
        _ => format!("{what} was changed by another commit after this edit was made."),
    };
    json!({
        "change_id": c.change_id, "entity": c.entity, "entity_key": key,
        "reason": reason, "expected": expected, "actual": actual, "message": message,
    })
}

async fn live_row_version(
    conn: &mut PgConnection,
    table: &str,
    id_col: &str,
    g: &str,
    key: &str,
) -> EditorResult<Option<i32>> {
    Ok(sqlx::query(&format!(
        "SELECT row_version FROM {table} WHERE gtfs_id = $1 AND {id_col} = $2"
    ))
    .bind(g)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?
    .map(|r| r.try_get("row_version"))
    .transpose()?)
}

/// A stage's live `row_version`, by the pair that names it.
async fn live_stage_version(
    conn: &mut PgConnection,
    g: &str,
    key: &super::stages::StageKey,
) -> EditorResult<Option<i32>> {
    Ok(sqlx::query(
        "SELECT row_version FROM gtfs_stage \
          WHERE gtfs_id = $1 AND stage_id = $2 AND direction = $3",
    )
    .bind(g)
    .bind(&key.stage_id)
    .bind(&key.direction)
    .fetch_optional(&mut *conn)
    .await?
    .map(|r| r.try_get("row_version"))
    .transpose()?)
}

/// What a stage is, for telling an edit of it from a version that moved
/// without one: its name, description, whether it is deleted, and its stops in
/// order with what a stage edit writes of each. Its review flag, version and
/// timestamps, and the routes using it, are not the stage. `s` is a stage as
/// [`super::stages::stage_snapshot`] shows it.
fn stage_content(s: &Value) -> Value {
    const ROW: [&str; 7] = [
        "stop_id",
        "stop_type",
        "marker_id",
        "marker_lat",
        "marker_lon",
        "marker_name",
        "stop_name_override",
    ];
    let rows: Vec<Value> = s["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| ROW.iter().map(|k| (k.to_string(), r[*k].clone())).collect())
                .collect()
        })
        .unwrap_or_default();
    json!({
        "name": s["name"],
        "description": s["description"],
        "deleted": s["deleted"],
        "rows": rows,
    })
}

/// Whether the stage is still what the change's snapshot of it (`before`)
/// shows ([`stage_content`]). A set is evaluated without its snapshots, so it
/// is read here, for the few changes whose version moved. A change without a
/// snapshot is never unchanged.
async fn stage_unchanged(
    conn: &mut PgConnection,
    g: &str,
    sk: &super::stages::StageKey,
    c: &ChangeRow,
) -> EditorResult<bool> {
    let before: Value = if c.before.is_object() {
        c.before.clone()
    } else {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT before::text FROM gtfs_change WHERE change_id = $1",
        )
        .bind(c.change_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
    };
    if !before.is_object() || before["rows"].is_null() {
        return Ok(false);
    }
    Ok(match super::stages::stage_snapshot(conn, g, sk).await? {
        Some((live, _)) => stage_content(&live) == stage_content(&before),
        None => false,
    })
}

fn version_conflict(
    c: &ChangeRow,
    key: &str,
    live: Option<i32>,
    base: Option<i32>,
) -> Option<Value> {
    match (live, base) {
        (None, _) => Some(conflict_on(c, key, "missing", json!(base), Value::Null)),
        (Some(v), Some(b)) if v != b => Some(conflict_on(c, key, "changed", json!(b), json!(v))),
        _ => None,
    }
}

/// What an earlier change of a set creates, for [`conflict_for`]: `(kind, key)`
/// with kind `stop` (a stop or station), `route`, `stage`, `service` or `pattern`
/// (`{route}#{pattern_key}`). Such a row has no live version to be stale
/// against.
fn created_by(c: &ChangeRow) -> Vec<(&'static str, String)> {
    let key = c.entity_key.clone();
    match (c.entity.as_str(), c.op.as_str()) {
        ("stop" | "station", "create") => vec![("stop", key)],
        ("route", "create") => vec![
            ("pattern", format!("{key}#{FIRST_PATTERN}")),
            ("route", key),
        ],
        ("service", "create") => vec![("service", key)],
        ("geofence", "create") => vec![("geofence", key)],
        // named by its id alone, with the direction in `after`; recorded as the
        // pair, so making `143|down` cannot hide a conflict on the live `143|up`
        ("stage", "create" | "split") => vec![(
            "stage",
            super::stages::StageKey::new(&key, c.after["direction"].as_str()).entity_key(),
        )],
        (e, "create") if super::records::spec_for(e).is_some() => {
            vec![("record", format!("{e}#{key}"))]
        }
        // replacing a stop order that does not exist creates it
        ("route_stops", "replace") => vec![("pattern", format!("{key}#{}", pattern_of(&c.after)))],
        _ => vec![],
    }
}

/// Whether `want`, a stage as a change names it, is the stage `made`, an
/// `id|direction` pair from [`created_by`]. The pair must match both ways; a
/// bare id, from before direction joined the key, names the stage whichever way
/// it runs.
fn same_stage(want: &str, made: &str) -> bool {
    let made = super::stages::StageKey::parse(made);
    match want.split_once('|') {
        Some((id, direction)) => id == made.stage_id && direction == made.direction,
        None => want == made.stage_id,
    }
}

/// The list of stages a change writes, as (route, variant), where the empty
/// variant is the route's normal list. A later change based on a list this set
/// has already written is based on the set, not on the live rows, so its hash
/// is not compared against them.
fn lists_written(c: &ChangeRow) -> Vec<(String, String)> {
    let route = c.entity_key.clone();
    let variant = || {
        c.after["variant_id"]
            .as_str()
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    match (c.entity.as_str(), c.op.as_str()) {
        // a route's first temporary route turns its stops into stages, so the
        // normal list is written too
        ("route_variant", "create") => vec![(route.clone(), variant()), (route, String::new())],
        ("route_variant", "update" | "delete") => vec![(route, variant())],
        ("route_stages", "replace") => vec![(route, String::new())],
        _ => Vec::new(),
    }
}

/// Has the live data moved on since the change was made? `in_draft(kind, key)`
/// says whether an earlier change in the same set creates a row
/// ([`created_by`]): such a row has no live version to be stale against.
/// `list_in_draft` says the same of a list of stages (see [`lists_written`]).
async fn conflict_for(
    conn: &mut PgConnection,
    g: &str,
    c: &ChangeRow,
    in_draft: &dyn Fn(&str, &str) -> bool,
    list_in_draft: &dyn Fn(&str, &str) -> bool,
) -> EditorResult<Vec<Value>> {
    let key = c.entity_key.as_str();
    let mut out = Vec::new();
    match (c.entity.as_str(), c.op.as_str()) {
        ("stop", "update" | "delete") | ("station", "update" | "delete")
            if !in_draft("stop", key) =>
        {
            let live = live_row_version(conn, "gtfs_stop", "stop_id", g, key).await?;
            out.extend(version_conflict(c, key, live, c.base_row_version));
        }
        ("route", "update" | "delete") if !in_draft("route", key) => {
            let live = live_row_version(conn, "gtfs_route", "route_id", g, key).await?;
            out.extend(version_conflict(c, key, live, c.base_row_version));
        }
        ("stage", "update" | "delete" | "merge") if !in_draft("stage", key) => {
            // A stage is keyed by its id AND its direction, and the change
            // writes the pair as `159|down`. Looking that up as a bare stage id
            // matches no row, and every stage change then reports a conflict
            // that is not there, so the key is read back before it is used.
            let sk = super::stages::key_of_change(conn, g, key).await;
            let live = live_stage_version(conn, g, &sk).await?;
            if let Some(found) = version_conflict(c, key, live, c.base_row_version) {
                // A version that moved while the stage stayed what the edit was
                // made against is nothing to rebase onto. Before migration 0029
                // closing or reopening its review moved it, and every draft
                // fixing a stage and then marking it fixed was stuck.
                if live.is_none() || !stage_unchanged(conn, g, &sk, c).await? {
                    out.push(found);
                }
            }
        }
        // a temporary route's change is based on the list it names: the one it
        // switches to, or the one it edits. A list this set has already written
        // -- the temporary route it just added, or the normal list that adding
        // it converted -- is the set's own work, not a stale read of live.
        ("route_variant", "activate") | ("route_variant", "update") => {
            let variant = c.after["variant_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if !list_in_draft(key, variant.unwrap_or("")) && !in_draft("route", key) {
                if let Some(expected) = c.after["base_stages_hash"].as_str() {
                    let actual = super::variants::live_variant_hash(conn, g, key, variant).await?;
                    if expected != actual {
                        out.push(conflict(c, "changed", json!(expected), json!(actual)));
                    }
                }
            }
        }
        ("route_stages", "replace") if !list_in_draft(key, "") && !in_draft("route", key) => {
            // a route without stages hashes like []
            let expected = c.after["base_stages_hash"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let actual = super::stages::live_links_hash(conn, g, key, None).await?;
            if expected != actual {
                out.push(conflict(c, "changed", json!(expected), json!(actual)));
            }
        }
        // a merge is two rows: the one that goes away and the one that stays,
        // and either moving on under the editor's feet is a conflict
        ("stop", "merge") | ("station", "merge") => {
            let into_field = if c.entity == "station" {
                "into_station_id"
            } else {
                "into_stop_id"
            };
            if !in_draft("stop", key) {
                let live = live_row_version(conn, "gtfs_stop", "stop_id", g, key).await?;
                out.extend(version_conflict(c, key, live, c.base_row_version));
            }
            if let Some(into) = c.after[into_field].as_str().map(str::trim) {
                if !in_draft("stop", into) {
                    let base = c.after["into_row_version"].as_i64().map(|v| v as i32);
                    let live = live_row_version(conn, "gtfs_stop", "stop_id", g, into).await?;
                    out.extend(version_conflict(c, into, live, base));
                }
            }
        }
        ("stage", "split") => {
            // the stage it makes is new; the one it takes routes off is the row
            // that can have moved under it
            let from = c.after["from_stage_id"].as_str().unwrap_or("").trim();
            if !from.is_empty() && !in_draft("stage", from) {
                let sk = super::stages::key_of_change(conn, g, from).await;
                let live = live_stage_version(conn, g, &sk).await?;
                if live.is_none() {
                    out.push(conflict_on(c, from, "missing", Value::Null, Value::Null));
                }
            }
        }
        // A stage is its id AND its direction, and a create is keyed by the id
        // alone: looked up by id, the other direction of the same stage reads as
        // this one, so whichever of a stage's two directions commits second is
        // refused as overtaken. The master v156 migration split 935 and 1942
        // across two drafts that way.
        ("stage", "create") => {
            let mut sk = super::stages::StageKey::parse(key);
            if let Some(d) = super::stages::direction_in(&c.after).flatten() {
                sk.direction = d;
            }
            if live_stage_version(conn, g, &sk).await?.is_some() {
                out.push(conflict(c, "exists", Value::Null, json!(sk.entity_key())));
            }
        }
        ("stop" | "station" | "route" | "service" | "geofence", "create") => {
            let (table, id_col) = match c.entity.as_str() {
                "route" => ("gtfs_route", "route_id"),
                "service" => ("gtfs_service", "service_id"),
                "geofence" => ("gtfs_geofence", "stop_id"),
                _ => ("gtfs_stop", "stop_id"),
            };
            let exists = live_row_version(conn, table, id_col, g, key).await?;
            if exists.is_some() {
                out.push(conflict(c, "exists", Value::Null, json!(key)));
            }
        }
        ("service", "update" | "delete") if !in_draft("service", key) => {
            let live = live_row_version(conn, "gtfs_service", "service_id", g, key).await?;
            out.extend(version_conflict(c, key, live, c.base_row_version));
        }
        ("geofence", "update" | "delete") if !in_draft("geofence", key) => {
            let live = live_row_version(conn, "gtfs_geofence", "stop_id", g, key).await?;
            out.extend(version_conflict(c, key, live, c.base_row_version));
        }
        ("feed_config", "update") => {
            // the feed's version moves with every commit, so the base is the
            // value itself: each setting the change sets, as it was when the
            // change was made
            let live = match feed_config_row(conn, g).await {
                Ok(v) => Some(v),
                Err(e) if e.code == "feed_not_found" => None,
                Err(e) => return Err(e),
            };
            let fields: Vec<&str> = c
                .after
                .as_object()
                .map(|m| m.keys().map(String::as_str).collect())
                .unwrap_or_default();
            for f in fields {
                let expected = c.before[f].clone();
                match &live {
                    None => {
                        out.push(conflict(c, "missing", expected, Value::Null));
                        break;
                    }
                    Some(live) if live[f] != expected => {
                        let mut found = conflict(c, "changed", expected, live[f].clone());
                        if f != "data_source" {
                            found["message"] = json!(format!(
                                "The {f} of feed {key} was changed by another commit after this edit was made."
                            ));
                        }
                        out.push(found);
                    }
                    Some(_) => {}
                }
            }
        }
        ("route_stops", "replace") => {
            // a route or pattern created in the draft has no rows: its base is
            // the hash of []
            let expected = c.after["base_rows_hash"].as_str().unwrap_or("").to_string();
            let pattern = pattern_of(&c.after);
            let actual = rows_hash(&load_pattern_rows(conn, g, key, pattern).await?);
            if expected != actual {
                out.push(conflict(c, "changed", json!(expected), json!(actual)));
            }
        }
        ("route_trips", "replace") => {
            let expected = c.after["base_trips_hash"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let actual =
                super::trips::trips_hash(&super::trips::load_route_trips(conn, g, key).await?);
            if expected != actual {
                out.push(conflict(c, "changed", json!(expected), json!(actual)));
            }
        }
        ("pattern", "update" | "delete") => {
            let pattern = pattern_of(&c.after);
            let live = super::trips::pattern_json(conn, g, key, pattern)
                .await?
                .map(|(_, v)| v);
            if live.is_some() || !in_draft("pattern", &format!("{key}#{pattern}")) {
                out.extend(version_conflict(c, key, live, c.base_row_version));
            }
        }
        ("timing_profile", "replace") => {
            // a profile the change creates is based on nothing
            let expected = c.after["base_hash"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(super::trips::empty_hash);
            let (pattern, profile) = (pattern_of(&c.after), c.after["profile_key"].as_i64());
            let live = super::trips::load_profiles(conn, g, key, Some(pattern))
                .await?
                .into_iter()
                .find(|p| Some(p.profile_key as i64) == profile);
            let actual = super::trips::profile_hash(live.as_ref());
            if expected != actual {
                let reason = if expected == super::trips::empty_hash() {
                    "exists"
                } else if live.is_none() {
                    "missing"
                } else {
                    "changed"
                };
                out.push(conflict(c, reason, json!(expected), json!(actual)));
            }
        }
        ("timing_profile", "delete") => {
            let (pattern, profile) = (pattern_of(&c.after), c.after["profile_key"].as_i64());
            let live = super::trips::load_profiles(conn, g, key, Some(pattern))
                .await?
                .into_iter()
                .find(|p| Some(p.profile_key as i64) == profile)
                .map(|p| p.row_version);
            if live.is_some() || c.base_row_version.is_some() {
                out.extend(version_conflict(c, key, live, c.base_row_version));
            }
        }
        (e, op) if super::records::spec_for(e).is_some() => {
            let fspec = super::records::spec_for(e).expect("a record file");
            if op == "create" {
                if super::records::live_version(conn, g, fspec, key)
                    .await?
                    .is_some()
                {
                    out.push(conflict(c, "exists", Value::Null, json!(key)));
                }
            } else if !in_draft("record", &format!("{e}#{key}")) {
                let live = super::records::live_version(conn, g, fspec, key).await?;
                out.extend(version_conflict(c, key, live, c.base_row_version));
            }
        }
        _ => {}
    }
    Ok(out)
}

/// What applying one change needs to know about the rest of the set.
struct ApplyState<'a> {
    changes: &'a [ChangeRow],
    /// stop or station merged away by an applied change -> (the row kept, that
    /// change, whether it was a station)
    merged_away: HashMap<String, (String, i64, bool)>,
    merges: Vec<Value>,
    station_merges: Vec<Value>,
    feed_configs: Vec<Value>,
    feed_settings: Vec<Value>,
}

/// Apply every change in order inside `conn`'s transaction; see the module doc.
pub async fn evaluate(
    conn: &mut PgConnection,
    g: &str,
    changes: &[ChangeRow],
    actor: &str,
) -> EditorResult<Evaluation> {
    let mut ev = Evaluation::default();
    let mut created: HashSet<(&'static str, String)> = HashSet::new();
    let mut lists: HashSet<(String, String)> = HashSet::new();
    for c in changes {
        let found = conflict_for(
            conn,
            g,
            c,
            &|kind, key| {
                created.iter().any(|(k, v)| {
                    *k == kind
                        && if kind == "stage" {
                            same_stage(key, v)
                        } else {
                            v.as_str() == key
                        }
                })
            },
            &|route, variant| lists.contains(&(route.to_string(), variant.to_string())),
        )
        .await?;
        ev.conflicts.extend(found);
        created.extend(created_by(c));
        lists.extend(lists_written(c));
    }
    let mut state = ApplyState {
        changes,
        merged_away: HashMap::new(),
        merges: Vec::new(),
        station_merges: Vec::new(),
        feed_configs: Vec::new(),
        feed_settings: Vec::new(),
    };
    for c in changes {
        sqlx::query("SAVEPOINT editor_change")
            .execute(&mut *conn)
            .await?;
        match apply_change(conn, g, c, actor, &mut state).await {
            Ok(warnings) => {
                sqlx::query("RELEASE SAVEPOINT editor_change")
                    .execute(&mut *conn)
                    .await?;
                ev.validation
                    .extend(warnings.iter().map(|f| finding_json(Some(c.change_id), f)));
            }
            Err(err) => {
                sqlx::query("ROLLBACK TO SAVEPOINT editor_change")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT editor_change")
                    .execute(&mut *conn)
                    .await?;
                let findings = match err {
                    ApplyError::Findings(f) => f,
                    ApplyError::Db(e) => vec![db_failure(e)?],
                };
                ev.validation
                    .extend(findings.iter().map(|f| finding_json(Some(c.change_id), f)));
            }
        }
    }
    ev.merges = state.merges;
    ev.station_merges = state.station_merges;
    ev.feed_configs = state.feed_configs;
    ev.feed_settings = state.feed_settings;
    // parent_station is DEFERRABLE: check it now rather than at COMMIT.
    sqlx::query("SAVEPOINT editor_constraints")
        .execute(&mut *conn)
        .await?;
    match sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *conn)
        .await
    {
        Ok(_) => {
            sqlx::query("SET CONSTRAINTS ALL DEFERRED")
                .execute(&mut *conn)
                .await?;
            sqlx::query("RELEASE SAVEPOINT editor_constraints")
                .execute(&mut *conn)
                .await?;
        }
        Err(e) => {
            sqlx::query("ROLLBACK TO SAVEPOINT editor_constraints")
                .execute(&mut *conn)
                .await?;
            ev.validation.push(finding_json(None, &db_failure(e)?));
        }
    }
    Ok(ev)
}

/// What [`evaluate`] would find for one more change, `after` on row `key`,
/// applied after `changes`: that change's findings as `{level, code, message}`,
/// in a savepoint that is rolled back. The caller is in a transaction. This is
/// how a merge is asked about before it is drafted (section 8.2) - the same
/// apply, so the same answer the draft would give once the change is in it.
pub async fn findings_for(
    conn: &mut PgConnection,
    g: &str,
    changes: &[ChangeRow],
    (entity, op, key): (&str, &str, &str),
    after: &Value,
    actor: &str,
) -> EditorResult<Vec<Value>> {
    const PROBE: i64 = 0;
    let mut all = changes.to_vec();
    all.push(ChangeRow {
        change_id: PROBE,
        position: i32::MAX,
        entity: entity.into(),
        entity_key: key.into(),
        op: op.into(),
        base_row_version: None,
        before: Value::Null,
        after: after.clone(),
        created_by: Uuid::nil(),
        created_at: chrono::Utc::now(),
    });
    sqlx::query("SAVEPOINT editor_probe")
        .execute(&mut *conn)
        .await?;
    let ev = evaluate(conn, g, &all, actor).await;
    sqlx::query("ROLLBACK TO SAVEPOINT editor_probe")
        .execute(&mut *conn)
        .await?;
    sqlx::query("RELEASE SAVEPOINT editor_probe")
        .execute(&mut *conn)
        .await?;
    Ok(ev?
        .validation
        .into_iter()
        .filter(|v| v["change_id"] == PROBE)
        .map(|v| json!({"level": v["level"], "code": v["code"], "message": v["message"]}))
        .collect())
}

/// Every stop id a change uses (not the rows it creates).
fn referenced_stops(c: &ChangeRow) -> Vec<String> {
    let mut ids: Vec<String> = match (c.entity.as_str(), c.op.as_str()) {
        ("stop", "update" | "delete") | ("station", "delete") => vec![c.entity_key.clone()],
        ("stop", "merge") | ("station", "merge") => {
            let into_field = if c.entity == "station" {
                "into_station_id"
            } else {
                "into_stop_id"
            };
            let mut v = vec![c.entity_key.clone()];
            v.extend(c.after[into_field].as_str().map(|s| s.trim().to_string()));
            v
        }
        ("station", "create" | "update") => {
            let mut v: Vec<String> = c
                .after
                .as_object()
                .and_then(station_members)
                .map(|m| m.into_iter().map(|m| m.stop_id).collect())
                .unwrap_or_default();
            // an update also uses the station it edits, which an earlier
            // station merge in the same draft may have retired
            if c.op == "update" {
                v.push(c.entity_key.clone());
            }
            v
        }
        (e, "create" | "update") if super::records::spec_for(e).is_some() => {
            super::records::referenced_stops(
                super::records::spec_for(e).expect("a record file"),
                &c.after,
            )
        }
        ("route_stops", "replace") | ("stage", "create" | "update" | "split") => c.after["rows"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|r| r["stop_type"] != super::validation::ROUTE_CORRECTION)
                    .filter_map(|r| r["stop_id"].as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        _ => vec![],
    };
    ids.sort();
    ids.dedup();
    ids
}

async fn apply_change(
    conn: &mut PgConnection,
    g: &str,
    c: &ChangeRow,
    actor: &str,
    state: &mut ApplyState<'_>,
) -> Result<Vec<Finding>, ApplyError> {
    check_payload(&c.entity, &c.op, &c.entity_key, &c.after)
        .map_err(|f| ApplyError::Findings(vec![f]))?;
    // a stop or station an earlier change merged away is gone for every later
    // change
    let gone: Vec<Finding> = referenced_stops(c)
        .iter()
        .filter_map(|id| {
            let (into, by, was_station) = state.merged_away.get(id)?;
            let kind = if *was_station { "station" } else { "stop" };
            Some(Finding::error(
                if *was_station { "station_merged_away" } else { "stop_merged_away" },
                id.as_str(),
                format!("{kind} {id} is merged into {into} by change {by} earlier in this draft; use {into}"),
            ))
        })
        .collect();
    if !gone.is_empty() {
        return Err(ApplyError::Findings(gone));
    }
    let key = c.entity_key.as_str();
    // A temporary route exists only on a feed served from its stages, and a
    // change to one anywhere else is refused here, in one place. Stages and a
    // route's list of them may be built on a feed that is not served from them
    // yet - a migration from master does (section 23) - where they change
    // nothing it serves: its routes stay their stop lists until a feed_config
    // change turns use_stages on.
    if c.entity == "route_variant" {
        super::stages::require_stages(conn, g).await?;
    }
    match (c.entity.as_str(), c.op.as_str()) {
        ("stop", "update") => stop_update(conn, g, key, &c.after, actor).await,
        ("stop", "create") => stop_create(conn, g, &c.after, actor).await,
        ("stop", "delete") => stop_delete(conn, g, key, actor).await,
        ("stop", "merge") => stop_merge(conn, g, c, actor, state).await,
        ("route", "create") => route_create(conn, g, &c.after, actor).await,
        ("route", "update") => route_update(conn, g, key, &c.after, actor).await,
        ("route", "delete") => route_delete(conn, g, c, actor, state.changes).await,
        ("route_stops", "replace") => route_stops_replace(conn, g, key, &c.after, actor).await,
        ("stage", "create") => super::stages::stage_create(conn, g, key, &c.after, actor).await,
        ("stage", "update") => super::stages::stage_update(conn, g, key, &c.after, actor).await,
        ("stage", "delete") => super::stages::stage_delete(conn, g, key, actor).await,
        ("stage", "merge") => super::stages::stage_merge(conn, g, key, &c.after, actor).await,
        ("stage", "split") => super::stages::stage_split(conn, g, key, &c.after, actor).await,
        ("route_stages", "replace") => {
            super::stages::route_stages_replace(conn, g, key, &c.after, actor).await
        }
        ("route_variant", "create") => {
            super::variants::variant_create(conn, g, key, &c.after, actor).await
        }
        ("route_variant", "update") => {
            super::variants::variant_update(conn, g, key, &c.after, actor).await
        }
        ("route_variant", "activate") => {
            super::variants::variant_activate(conn, g, key, &c.after, actor).await
        }
        ("route_variant", "delete") => {
            super::variants::variant_delete(conn, g, key, &c.after, actor).await
        }
        ("station", "create") => station_create(conn, g, &c.after, actor).await,
        ("station", "update") => station_update(conn, g, key, &c.after, actor).await,
        ("station", "delete") => station_delete(conn, g, key, actor).await,
        ("station", "merge") => station_merge(conn, g, c, actor, state).await,
        ("feed_config", "update") => feed_config_update(conn, g, c, state).await,
        ("pattern", "update") => super::trips::pattern_update(conn, g, key, &c.after, actor).await,
        ("pattern", "delete") => super::trips::pattern_delete(conn, g, key, &c.after).await,
        ("timing_profile", "replace") => {
            super::trips::timing_profile_replace(conn, g, key, &c.after, actor).await
        }
        ("timing_profile", "delete") => {
            super::trips::timing_profile_delete(conn, g, key, &c.after).await
        }
        ("route_trips", "replace") => {
            super::trips::route_trips_replace(conn, g, key, &c.after, actor).await
        }
        ("service", "create") => super::trips::service_create(conn, g, &c.after, actor).await,
        ("service", "update") => super::trips::service_update(conn, g, key, &c.after, actor).await,
        ("service", "delete") => super::trips::service_delete(conn, g, key).await,
        ("geofence", "create") => super::geofence::geofence_create(conn, g, &c.after, actor).await,
        ("geofence", "update") => {
            super::geofence::geofence_update(conn, g, key, &c.after, actor).await
        }
        ("geofence", "delete") => super::geofence::geofence_delete(conn, g, key).await,
        (e, _) if super::records::spec_for(e).is_some() => {
            let fspec = super::records::spec_for(e).expect("a record file");
            super::records::apply(conn, g, fspec, c, actor).await
        }
        (e, o) => Err(fail(
            "invalid_change",
            format!("unsupported change {e}/{o}"),
        )),
    }
}

/// What a person calls a location type.
pub(super) fn stop_kind(location_type: i16) -> &'static str {
    match location_type {
        0 => "a stop",
        1 => "a station",
        2 => "an entrance or exit",
        3 => "a generic node",
        4 => "a boarding area",
        _ => "a location",
    }
}

struct LiveStop {
    lat: f64,
    lon: f64,
    location_type: i16,
    deleted: bool,
    parent_station: Option<String>,
    /// Out of use: its row stays, no trip calls there (section 21).
    unserviceable: bool,
}

async fn live_stop(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
) -> Result<Option<LiveStop>, sqlx::Error> {
    sqlx::query(
        "SELECT lat, lon, location_type, deleted, parent_station, unserviceable FROM gtfs_stop \
         WHERE gtfs_id = $1 AND stop_id = $2 FOR UPDATE",
    )
    .bind(g)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .map(|r| -> Result<LiveStop, sqlx::Error> {
        Ok(LiveStop {
            lat: r.try_get("lat")?,
            lon: r.try_get("lon")?,
            location_type: r.try_get("location_type")?,
            deleted: r.try_get("deleted")?,
            parent_station: r.try_get("parent_station")?,
            unserviceable: r.try_get("unserviceable")?,
        })
    })
    .transpose()
}

async fn stop_update(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let live = live_stop(conn, g, id)
        .await?
        .ok_or_else(|| fail("stop_not_found", format!("no stop {id}")))?;
    if live.deleted {
        return Err(fail("stop_deleted", format!("stop {id} is deleted")));
    }
    if live.location_type == 1 {
        return Err(fail(
            "use_station_change",
            format!("{id} is a station; edit it as a station"),
        ));
    }
    let m = after.as_object().expect("payload checked");
    let before = super::records::gtfs_row(conn, g, "stops.txt", id)
        .await?
        .unwrap_or_default();
    let mut warnings = Vec::new();
    let moved = m.contains_key("lat");
    let (lat, lon) = (
        m.get("lat").and_then(Value::as_f64).unwrap_or(live.lat),
        m.get("lon").and_then(Value::as_f64).unwrap_or(live.lon),
    );
    if moved {
        let d = haversine_m(live.lat, live.lon, lat, lon);
        if d > MOVE_WARNING_METRES {
            warnings.push(Finding::warning(
                "stop_moved_far",
                id,
                format!("stop {id} moves {:.0} m; check it is the same place", d),
            ));
        }
    }
    let (has_name, name) = field(m, "name");
    let (has_platform, platform) = text_field(m, "platform_code");
    let (has_description, description) = text_field(m, "description");
    let (has_cluster, cluster) = field(m, "cluster_id");
    let (has_regional, regional) = field(m, "regional_name");
    let (has_hindi, hindi) = field(m, "hindi_name");
    // out of use, or back in use: the stops.txt row stays either way (section 21)
    let unserviceable = m.get("unserviceable").and_then(Value::as_bool);
    if let Some(flag) = unserviceable {
        warnings.extend(unserviceable_findings(conn, g, id, flag, live.unserviceable).await?);
    }
    // a depot's own geofence lives in gtfs_geofence, not here (section 24)
    let is_depot = m.get("is_depot").and_then(Value::as_bool);
    sqlx::query(
        "UPDATE gtfs_stop SET \
            name = CASE WHEN $3 THEN $4 ELSE name END, \
            lat = CASE WHEN $5 THEN $6 ELSE lat END, \
            lon = CASE WHEN $5 THEN $7 ELSE lon END, \
            platform_code = CASE WHEN $8 THEN $9 ELSE platform_code END, \
            cluster_id = CASE WHEN $10 THEN $11 ELSE cluster_id END, \
            info_json = CASE WHEN NOT $10 THEN info_json \
                             WHEN $11::text IS NULL THEN coalesce(info_json, '{}'::jsonb) - 'clusterId' \
                             ELSE jsonb_set(coalesce(info_json, '{}'::jsonb), '{clusterId}', to_jsonb($11::text)) END, \
            regional_name = CASE WHEN $12 THEN $13 ELSE regional_name END, \
            hindi_name = CASE WHEN $14 THEN $15 ELSE hindi_name END, \
            description = CASE WHEN $17 THEN $18 ELSE description END, \
            unserviceable = CASE WHEN $19 THEN $20 ELSE unserviceable END, \
            is_depot = CASE WHEN $21 THEN $22 ELSE is_depot END, \
            updated_by = $16 \
         WHERE gtfs_id = $1 AND stop_id = $2",
    )
    .bind(g)
    .bind(id)
    .bind(has_name)
    .bind(name.map(str::trim))
    .bind(moved)
    .bind(lat)
    .bind(lon)
    .bind(has_platform)
    .bind(platform)
    .bind(has_cluster)
    .bind(cluster)
    .bind(has_regional)
    .bind(regional)
    .bind(has_hindi)
    .bind(hindi)
    .bind(actor)
    .bind(has_description)
    .bind(description)
    .bind(unserviceable.is_some())
    .bind(unserviceable.unwrap_or(false))
    .bind(is_depot.is_some())
    .bind(is_depot.unwrap_or(false))
    .execute(&mut *conn)
    .await?;
    warnings.extend(stop_gtfs_fields(conn, g, id, m, &before, live.location_type).await?);
    Ok(warnings)
}

/// What making a stop unserviceable does to the routes that call at it (docs
/// section 21). The rows stay and no time is recomputed - the stop is skipped
/// where times are emitted - so what a reviewer needs to see is how much of the
/// feed stops calling there, and whether any route is left with too little to
/// publish.
async fn unserviceable_findings(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    flag: bool,
    was: bool,
) -> Result<Vec<Finding>, ApplyError> {
    if flag == was {
        return Ok(vec![Finding::warning(
            "unserviceable_unchanged",
            id,
            format!(
                "stop {id} is already {}",
                if flag { "out of use" } else { "in use" }
            ),
        )]);
    }
    if !flag {
        return Ok(vec![Finding::warning(
            "stop_serviceable_again",
            id,
            format!("stop {id} is served again from the next build, with the times it had before"),
        )]);
    }
    // every stop order of every route that calls there - the ones that do not
    // call at it too, since a route publishes nothing only when all of its stop
    // orders are left with fewer than two calls
    let rows = sqlx::query(
        "SELECT rs.route_id, rs.pattern_key, \
                count(*) FILTER (WHERE rs.stop_id <> $2) AS others, \
                count(*) FILTER (WHERE rs.stop_id = $2) AS calls, \
                count(*) FILTER (WHERE rs.stop_id = $2 AND rs.stop_type = 'NEW STOP') AS boundaries \
         FROM gtfs_route_stop_effective rs \
         JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id AND NOT r.deleted \
         WHERE rs.gtfs_id = $1 AND rs.stop_type = ANY($3) \
           AND rs.route_id = ANY(ARRAY( \
             SELECT route_id FROM gtfs_route_stop_effective \
              WHERE gtfs_id = $1 AND stop_id = $2 AND stop_type = ANY($3))) \
         GROUP BY rs.route_id, rs.pattern_key ORDER BY rs.route_id, rs.pattern_key",
    )
    .bind(g)
    .bind(id)
    .bind(&super::validation::SERVED_STOP_TYPES[..])
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(vec![Finding::warning(
            "stop_unserviceable",
            id,
            format!("stop {id} is out of use from the next build; no route calls there"),
        )]);
    }
    // per route: its stop orders, and the ones left with too little to publish
    let mut per_route: std::collections::BTreeMap<String, (usize, Vec<String>)> =
        std::collections::BTreeMap::new();
    let mut calling: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut boundary_of = 0;
    for r in &rows {
        let route: String = r.try_get("route_id")?;
        let pattern: i16 = r.try_get("pattern_key")?;
        let calls = r.try_get::<i64, _>("calls")? > 0;
        if calls {
            calling.insert(route.clone());
        }
        if r.try_get::<i64, _>("boundaries")? > 0 {
            boundary_of += 1;
        }
        let entry = per_route.entry(route.clone()).or_insert((0, Vec::new()));
        entry.0 += 1;
        if r.try_get::<i64, _>("others")? < 2 {
            entry.1.push(if pattern == 1 {
                format!("route {route}")
            } else {
                format!("route {route} stop order {pattern}")
            });
        }
    }
    let mut out = vec![Finding::warning(
        "stop_unserviceable",
        id,
        format!(
            "stop {id} is out of use from the next build: {} route(s) stop calling there, and \
             their trips skip it until it is in use again",
            calling.len()
        ),
    )];
    if boundary_of > 0 {
        out.push(Finding::warning(
            "stage_boundary_moves",
            id,
            format!(
                "stop {id} begins its fare stage on {boundary_of} stop order(s); while it is out \
                 of use the stage's next stop carries the stage"
            ),
        ));
    }
    // a route whose every stop order is left too short would publish no trips at
    // all: that is a mistake, not a stop out of use. One stop order of several
    // going quiet is the operator's call, and is said.
    let dead: Vec<&String> = per_route
        .iter()
        .filter(|(_, (total, short))| short.len() == *total)
        .map(|(route, _)| route)
        .collect();
    let quiet: Vec<String> = per_route
        .values()
        .filter(|(total, short)| !short.is_empty() && short.len() < *total)
        .flat_map(|(_, short)| short.clone())
        .collect();
    if !dead.is_empty() {
        out.push(Finding::error(
            "route_too_short",
            id,
            format!(
                "route(s) {} would have no stop order left with two stops a passenger can board, \
                 so they could publish no trips at all; take {id} out of those routes instead",
                dead.iter()
                    .map(|r| r.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    if !quiet.is_empty() {
        out.push(Finding::warning(
            "pattern_too_short",
            id,
            format!(
                "{} would be left with fewer than two stops a passenger can board, so those \
                 trips are not published while {id} is out of use",
                quiet.join(", ")
            ),
        ));
    }
    Ok(out)
}

/// The GTFS fields of stops.txt a stop change sets by name (section 18): what
/// they are written as, and what the stop is then - graded against what it
/// was, refused when the change breaks a rule of the reference. A stop that
/// routes call at stays a stop, a station is made and unmade by station
/// changes, and so is the station above a platform.
async fn stop_gtfs_fields(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    m: &serde_json::Map<String, Value>,
    before: &crate::gtfs::model::Row,
    was_type: i16,
) -> Result<Vec<Finding>, ApplyError> {
    let sets = |f: &str| m.contains_key(f);
    if !super::records::STOP_GTFS_FIELDS.iter().any(|f| sets(f)) {
        return Ok(vec![]);
    }
    let new_type = match m.get("location_type") {
        Some(v) => v.as_i64().unwrap_or(0) as i16,
        None => was_type,
    };
    if new_type == 1 && was_type != 1 {
        return Err(fail(
            "use_station_change",
            format!("{id} becomes a station through station/create, which groups its platforms"),
        ));
    }
    if new_type != 0 && was_type == 0 {
        let routes: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT rs.route_id) FROM gtfs_route_stop_effective rs \
             JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id AND NOT r.deleted \
             WHERE rs.gtfs_id = $1 AND rs.stop_id = $2",
        )
        .bind(g)
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        if routes > 0 {
            return Err(fail(
                "stop_in_use",
                format!("stop {id} is on {routes} route(s); a place a route calls at stays a stop (location_type 0)"),
            ));
        }
    }
    if sets("parent_station") && new_type == 0 {
        return Err(fail(
            "use_station_change",
            format!("the station above platform {id} is set by a station change"),
        ));
    }
    super::records::write_fields(
        conn,
        g,
        "gtfs_stop",
        "stop_id",
        id,
        "stops.txt",
        m,
        super::records::STOP_GTFS_FIELDS,
    )
    .await?;
    let after = super::records::gtfs_row(conn, g, "stops.txt", id)
        .await?
        .unwrap_or_default();
    let found = super::records::stop_findings(conn, g, id, before, &after).await?;
    if found.iter().any(|f| f.level == Level::Error) {
        return Err(ApplyError::Findings(found));
    }
    Ok(found)
}

async fn stop_create(
    conn: &mut PgConnection,
    g: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let m = after.as_object().expect("payload checked");
    let s = |k: &str| m.get(k).and_then(Value::as_str);
    let created = sqlx::query(
        "INSERT INTO gtfs_stop (gtfs_id, stop_id, stop_code, name, lat, lon, platform_code, cluster_id, \
                                info_json, regional_name, hindi_name, position_source, updated_by, \
                                description, provenance) \
         VALUES ($1, $2, coalesce($3, $2), $4, $5, $6, $7, $8, \
                 CASE WHEN $8::text IS NULL THEN NULL ELSE jsonb_build_object('clusterId', $8::text) END, \
                 $9, $10, 'REVIEW', $11, $12, \
                 CASE WHEN $13::text IS NULL THEN NULL ELSE jsonb_build_object('cloned_from', $13::text) END) \
         ON CONFLICT DO NOTHING RETURNING stop_id",
    )
    .bind(g)
    .bind(s("stop_id"))
    .bind(s("stop_code"))
    .bind(s("name").map(str::trim))
    .bind(m.get("lat").and_then(Value::as_f64))
    .bind(m.get("lon").and_then(Value::as_f64))
    .bind(text_field(m, "platform_code").1)
    .bind(s("cluster_id"))
    .bind(s("regional_name"))
    .bind(s("hindi_name"))
    .bind(actor)
    .bind(text_field(m, "description").1)
    // a duplicate says what it was made from (section 36)
    .bind(s("cloned_from").map(str::trim))
    .fetch_optional(&mut *conn)
    .await?;
    if created.is_none() {
        return Err(fail(
            "stop_exists",
            format!("stop {} already exists", s("stop_id").unwrap_or("")),
        ));
    }
    let id = s("stop_id").unwrap_or("");
    stop_gtfs_fields(conn, g, id, m, &crate::gtfs::model::Row::new(), 0).await
}

async fn stop_delete(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let live = live_stop(conn, g, id)
        .await?
        .ok_or_else(|| fail("stop_not_found", format!("no stop {id}")))?;
    if live.deleted {
        return Err(fail(
            "stop_deleted",
            format!("stop {id} is already deleted"),
        ));
    }
    if live.location_type == 1 {
        return Err(fail(
            "use_station_change",
            format!("{id} is a station; delete it as a station"),
        ));
    }
    let used: Vec<String> = sqlx::query(
        // a deleted route's rows stay, but nothing serves them
        "SELECT DISTINCT rs.route_id FROM gtfs_route_stop_effective rs \
         JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id AND NOT r.deleted \
         WHERE rs.gtfs_id = $1 AND rs.stop_id = $2 ORDER BY rs.route_id",
    )
    .bind(g)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| r.try_get("route_id"))
    .collect::<Result<_, _>>()?;
    if !used.is_empty() {
        let sample: Vec<&str> = used.iter().take(5).map(String::as_str).collect();
        return Err(fail(
            "stop_in_use",
            format!(
                "stop {id} is on {} route(s) ({}{}); take it off them first",
                used.len(),
                sample.join(", "),
                if used.len() > 5 { ", ..." } else { "" }
            ),
        ));
    }
    // what else names the stop (section 18): pathways, transfers, areas,
    // location groups, fare join rules, and a boarding area standing on it
    let users: Vec<_> = super::records::used_by(conn, g, "stops.txt", "stop_id", id)
        .await?
        .into_iter()
        .filter(|(file, _, _)| file != "stop_times.txt")
        .collect();
    if !users.is_empty() {
        return Err(fail(
            "stop_in_use",
            format!(
                "stop {id} is named by {}; change or remove those first",
                super::records::say_users(&users)
            ),
        ));
    }
    // a stage no route uses yet is still one a route may be given
    let stages = super::stages::stages_with_stop(conn, g, id).await?;
    if !stages.is_empty() {
        let sample: Vec<String> = stages
            .iter()
            .take(5)
            .map(|(sid, name)| format!("{name} ({sid})"))
            .collect();
        return Err(fail(
            "stop_in_stage",
            format!(
                "stop {id} is in {} stage(s) ({}{}); take it out of them first",
                stages.len(),
                sample.join(", "),
                if stages.len() > 5 { ", ..." } else { "" }
            ),
        ));
    }
    sqlx::query(
        "UPDATE gtfs_stop SET deleted = true, parent_station = NULL, updated_by = $3 \
         WHERE gtfs_id = $1 AND stop_id = $2",
    )
    .bind(g)
    .bind(id)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    Ok(vec![])
}

async fn route_update(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let deleted: bool = sqlx::query(
        "SELECT deleted FROM gtfs_route WHERE gtfs_id = $1 AND route_id = $2 FOR UPDATE",
    )
    .bind(g)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| fail("route_not_found", format!("no route {id}")))?
    .try_get("deleted")?;
    if deleted {
        return Err(fail("route_deleted", format!("route {id} is deleted")));
    }
    let m = after.as_object().expect("payload checked");
    let before = super::records::gtfs_row(conn, g, "routes.txt", id)
        .await?
        .unwrap_or_default();
    let (has_short, short) = field(m, "short_name");
    let (has_long, long) = field(m, "long_name");
    let (has_color, color) = field(m, "color");
    let (has_text, text) = field(m, "text_color");
    let (has_poly, poly) = field(m, "encoded_polyline");
    let (has_src, src) = field(m, "polyline_source");
    let (has_schedule, schedule) = field(m, "schedule_source");
    // in GIMS's lists or out of them (section 18.17); never null
    let active = m.get("active").and_then(Value::as_bool);
    // the fare classification (section 18.18): a blank tag clears it, same as
    // a merged route silently losing its tag would -- see the "unconditional"
    // comment on enrich_routes_from_route_internal.
    let (has_tag, tag) = text_field(m, "route_tag");
    sqlx::query(
        "UPDATE gtfs_route SET \
            schedule_source = CASE WHEN $16 THEN $17 ELSE schedule_source END, \
            active = COALESCE($18, active), \
            route_tag = CASE WHEN $19 THEN $20 ELSE route_tag END, \
            short_name = CASE WHEN $3 THEN $4 ELSE short_name END, \
            long_name = CASE WHEN $5 THEN $6 ELSE long_name END, \
            color = CASE WHEN $7 THEN upper($8) ELSE color END, \
            text_color = CASE WHEN $9 THEN upper($10) ELSE text_color END, \
            encoded_polyline = CASE WHEN $11 THEN $12 ELSE encoded_polyline END, \
            polyline_source = CASE WHEN $13 THEN $14 \
                                   WHEN $11 AND $12::text IS NULL THEN NULL \
                                   WHEN $11 THEN 'manual' ELSE polyline_source END, \
            updated_by = $15 \
         WHERE gtfs_id = $1 AND route_id = $2",
    )
    .bind(g)
    .bind(id)
    .bind(has_short)
    .bind(short)
    .bind(has_long)
    .bind(long)
    .bind(has_color)
    .bind(color)
    .bind(has_text)
    .bind(text)
    .bind(has_poly)
    .bind(poly)
    .bind(has_src)
    .bind(src)
    .bind(actor)
    .bind(has_schedule)
    .bind(schedule)
    .bind(active)
    .bind(has_tag)
    .bind(tag)
    .execute(&mut *conn)
    .await?;
    route_gtfs_fields(conn, g, id, m, &before).await
}

/// The fields of routes.txt a route change sets by their GTFS names (section
/// 18), and what the route is then: graded against what it was, refused when
/// the change breaks a rule of the reference or names an agency the feed does
/// not have.
async fn route_gtfs_fields(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    m: &serde_json::Map<String, Value>,
    before: &crate::gtfs::model::Row,
) -> Result<Vec<Finding>, ApplyError> {
    let mut fields: Vec<&str> = super::records::ROUTE_GTFS_FIELDS.to_vec();
    fields.extend(["agency_id", "route_type"]);
    super::records::write_fields(
        conn,
        g,
        "gtfs_route",
        "route_id",
        id,
        "routes.txt",
        m,
        &fields,
    )
    .await?;
    let after = super::records::gtfs_row(conn, g, "routes.txt", id)
        .await?
        .unwrap_or_default();
    let found = super::records::route_findings(conn, g, before, &after).await?;
    if found.iter().any(|f| f.level == Level::Error) {
        return Err(ApplyError::Findings(found));
    }
    Ok(found)
}

async fn route_create(
    conn: &mut PgConnection,
    g: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let m = after.as_object().expect("payload checked");
    let s = |k: &str| {
        m.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let id = s("route_id").unwrap_or("");
    let created = sqlx::query(
        "INSERT INTO gtfs_route (gtfs_id, route_id, short_name, long_name, route_type, agency_id, color, updated_by) \
         VALUES ($1, $2, $3, $4, coalesce($5, 3), \
                 coalesce($6, (SELECT agency_id FROM gtfs_route WHERE gtfs_id = $1 AND agency_id IS NOT NULL \
                               GROUP BY agency_id ORDER BY count(*) DESC, agency_id LIMIT 1)), \
                 upper($7), $8) \
         ON CONFLICT DO NOTHING RETURNING route_id",
    )
    .bind(g)
    .bind(id)
    .bind(s("short_name"))
    .bind(s("long_name"))
    .bind(m.get("route_type").and_then(Value::as_i64).map(|t| t as i16))
    .bind(s("agency_id"))
    .bind(s("color"))
    .bind(actor)
    .fetch_optional(&mut *conn)
    .await?;
    if created.is_none() {
        return Err(fail("route_exists", format!("route {id} already exists")));
    }
    if let Some(text_color) = s("text_color") {
        sqlx::query(
            "UPDATE gtfs_route SET text_color = upper($3) WHERE gtfs_id = $1 AND route_id = $2",
        )
        .bind(g)
        .bind(id)
        .bind(text_color)
        .execute(&mut *conn)
        .await?;
    }
    route_gtfs_fields(conn, g, id, m, &crate::gtfs::model::Row::new()).await
}

/// Soft delete: the route and its rows stay, marked deleted, and GIMS stops
/// serving it. Refused while another change in the set edits the route.
async fn route_delete(
    conn: &mut PgConnection,
    g: &str,
    c: &ChangeRow,
    actor: &str,
    changes: &[ChangeRow],
) -> Result<Vec<Finding>, ApplyError> {
    let id = c.entity_key.as_str();
    let deleted: bool = sqlx::query(
        "SELECT deleted FROM gtfs_route WHERE gtfs_id = $1 AND route_id = $2 FOR UPDATE",
    )
    .bind(g)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| fail("route_not_found", format!("no route {id}")))?
    .try_get("deleted")?;
    if deleted {
        return Err(fail(
            "route_deleted",
            format!("route {id} is already deleted"),
        ));
    }
    let others = other_route_changes(changes, id, c.change_id);
    if !others.is_empty() {
        return Err(fail(
            "route_has_pending_changes",
            format!(
                "route {id} is also edited by change(s) {} in this set; remove those or the delete",
                others
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    // what else names the route: transfers, fare rules, attributions, its
    // network (its own trips go with it)
    let users: Vec<_> = super::records::used_by(conn, g, "routes.txt", "route_id", id)
        .await?
        .into_iter()
        .filter(|(file, _, _)| file != "trips.txt")
        .collect();
    if !users.is_empty() {
        return Err(fail(
            "route_in_use",
            format!(
                "route {id} is named by {}; change or remove those first",
                super::records::say_users(&users)
            ),
        ));
    }
    sqlx::query(
        "UPDATE gtfs_route SET deleted = true, updated_by = $3 WHERE gtfs_id = $1 AND route_id = $2",
    )
    .bind(g)
    .bind(id)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    Ok(vec![])
}

/// Changes in a set, other than `except`, that create or edit a route, its stop
/// lists, or its timetable (section 16).
fn other_route_changes(changes: &[ChangeRow], route_id: &str, except: i64) -> Vec<i64> {
    changes
        .iter()
        .filter(|o| o.change_id != except && o.entity_key == route_id)
        .filter(|o| {
            matches!(
                o.entity.as_str(),
                "route"
                    | "route_stops"
                    | "pattern"
                    | "timing_profile"
                    | "route_trips"
                    | "route_stages"
                    | "route_variant"
            )
        })
        .map(|o| o.change_id)
        .collect()
}

struct MergeStop {
    name: String,
    lat: f64,
    lon: f64,
    location_type: i16,
    deleted: bool,
    parent_station: Option<String>,
    platform_code: Option<String>,
}

/// Merge a duplicate stop (`entity_key`) into the stop that stays: every route
/// row moves to the kept id, the kept stop optionally takes the other's name or
/// position and its station, and the duplicate is soft-deleted.
async fn stop_merge(
    conn: &mut PgConnection,
    g: &str,
    c: &ChangeRow,
    actor: &str,
    state: &mut ApplyState<'_>,
) -> Result<Vec<Finding>, ApplyError> {
    let from = c.entity_key.as_str();
    let m = c.after.as_object().expect("payload checked");
    let into = m["into_stop_id"].as_str().expect("payload checked").trim();
    let keep_name_from = m.get("keep_name").and_then(Value::as_str) == Some("from");
    let keep_position_from = m.get("keep_position").and_then(Value::as_str) == Some("from");

    // both rows, locked in id order
    let found: HashMap<String, MergeStop> = sqlx::query(
        "SELECT stop_id, name, lat, lon, location_type, deleted, parent_station, platform_code \
         FROM gtfs_stop WHERE gtfs_id = $1 AND stop_id = ANY($2) ORDER BY stop_id FOR UPDATE",
    )
    .bind(g)
    .bind(vec![from.to_string(), into.to_string()])
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<(String, MergeStop), sqlx::Error> {
        Ok((
            r.try_get("stop_id")?,
            MergeStop {
                name: r.try_get("name")?,
                lat: r.try_get("lat")?,
                lon: r.try_get("lon")?,
                location_type: r.try_get("location_type")?,
                deleted: r.try_get("deleted")?,
                parent_station: r.try_get("parent_station")?,
                platform_code: r.try_get("platform_code")?,
            },
        ))
    })
    .collect::<Result<_, _>>()?;
    let mut errors = Vec::new();
    for id in [from, into] {
        match found.get(id) {
            None => errors.push(Finding::error(
                "stop_not_found",
                id,
                format!("no stop {id}"),
            )),
            Some(s) if s.deleted => errors.push(Finding::error(
                "stop_deleted",
                id,
                format!("stop {id} is deleted"),
            )),
            Some(s) if s.location_type == 1 => errors.push(Finding::error(
                "stop_is_station",
                id,
                format!("{id} is a station; only stops are merged"),
            )),
            Some(s) if s.location_type != 0 => errors.push(Finding::error(
                "not_a_stop",
                id,
                format!(
                    "{id} is {}; only stops are merged",
                    stop_kind(s.location_type)
                ),
            )),
            _ => {}
        }
    }
    if !errors.is_empty() {
        return Err(ApplyError::Findings(errors));
    }
    let (f, i) = (&found[from], &found[into]);

    // Every row of each live route that calls the stop going away, in order -
    // on each of its stop orders, which the merge switches alike (section 16):
    // switching the id must not make a route call one stop twice in a row.
    let mut by_route: Vec<((String, i16), Vec<SequencedStop>)> = Vec::new();
    // the routes are named as an array as well as by the IN below: an array is
    // a filter the view can apply before it flattens anything, where a
    // sub-select alone makes it flatten every route of the feed first
    for r in sqlx::query(
        "SELECT rs.route_id, rs.pattern_key, rs.sequence, rs.stop_id, rs.stop_type FROM gtfs_route_stop_effective rs \
         JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id AND NOT r.deleted \
         WHERE rs.gtfs_id = $1 \
           AND rs.route_id = ANY(ARRAY( \
               SELECT route_id FROM gtfs_route_stop_effective WHERE gtfs_id = $1 AND stop_id = $2)) \
           AND (rs.route_id, rs.pattern_key) IN \
               (SELECT route_id, pattern_key FROM gtfs_route_stop_effective WHERE gtfs_id = $1 AND stop_id = $2) \
         ORDER BY rs.route_id, rs.pattern_key, rs.sequence",
    )
    .bind(g)
    .bind(from)
    .fetch_all(&mut *conn)
    .await?
    {
        let key: (String, i16) = (r.try_get("route_id")?, r.try_get("pattern_key")?);
        let row = (
            r.try_get("sequence")?,
            r.try_get("stop_id")?,
            r.try_get("stop_type")?,
        );
        match by_route.last_mut() {
            Some((k, rows)) if *k == key => rows.push(row),
            _ => by_route.push((key, vec![row])),
        }
    }
    let mut warnings = Vec::new();
    for ((route, pattern), rows) in &by_route {
        // a stop order past the first names itself; pattern 1 is the route's
        // stop list and reads exactly as it did before patterns existed
        let route = if *pattern == FIRST_PATTERN {
            route.clone()
        } else {
            format!("{route} (pattern {pattern})")
        };
        let effect = merge_effect(rows, from, into);
        for (a, b) in &effect.repeats {
            errors.push(Finding::error(
                "merge_would_repeat_stop",
                format!("{route}|{a}|{b}"),
                format!(
                    "route {route} would call {into} twice in a row (sequences {a} and {b}); fix that route's stop list first"
                ),
            ));
        }
        if effect.repeats.is_empty() && !effect.from_seqs.is_empty() && !effect.into_seqs.is_empty()
        {
            let seqs = |v: &[i32]| v.iter().map(i32::to_string).collect::<Vec<_>>().join(", ");
            warnings.push(Finding::warning(
                "merge_same_route_twice",
                route.as_str(),
                format!(
                    "route {route} calls both {from} (sequence {}) and {into} (sequence {}); after the merge it calls {into} at each",
                    seqs(&effect.from_seqs),
                    seqs(&effect.into_seqs)
                ),
            ));
        }
    }
    if !errors.is_empty() {
        return Err(ApplyError::Findings(errors));
    }
    let apart = haversine_m(f.lat, f.lon, i.lat, i.lon);
    if apart > MERGE_FAR_METRES {
        warnings.push(Finding::warning(
            "merge_far_apart",
            format!("{from}|{into}"),
            format!("{from} and {into} are {apart:.0} m apart"),
        ));
    }
    if f.name != i.name {
        let kept = if keep_name_from { &f.name } else { &i.name };
        warnings.push(Finding::warning(
            "merge_names_differ",
            format!("{from}|{into}"),
            format!(
                "{from} is named {:?} and {into} {:?}; the kept stop is named {kept:?}",
                f.name, i.name
            ),
        ));
    }
    // a prm_ (premium) stop was refused outright until 2026-12-09; it merges
    // now, and the reviewer is told one of the hand-curated stops is in it
    let premium: Vec<&str> = [from, into]
        .into_iter()
        .filter(|id| id.starts_with("prm_"))
        .collect();
    if !premium.is_empty() {
        warnings.push(Finding::warning(
            "merge_prm_stop",
            format!("{from}|{into}"),
            format!(
                "{} {} a premium (prm_) stop, curated by hand; check the merge is meant",
                premium.join(" and "),
                if premium.len() == 1 { "is" } else { "are" }
            ),
        ));
    }

    // 1. the routes: moved rows keep the route's own spelling
    let moved: Vec<String> = sqlx::query(
        "UPDATE gtfs_route_stop SET stop_id = $3, \
            stop_name_override = CASE WHEN stop_name_override IS NOT NULL THEN stop_name_override \
                                      WHEN $4 THEN $5 ELSE NULL END, \
            provenance = coalesce(provenance, '{}'::jsonb) || jsonb_build_object('merged_from', $2::text), \
            updated_by = $6 \
         WHERE gtfs_id = $1 AND stop_id = $2 RETURNING route_id",
    )
    .bind(g)
    .bind(from)
    .bind(into)
    .bind(!keep_name_from && f.name != i.name)
    .bind(&f.name)
    .bind(actor)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| r.try_get("route_id"))
    .collect::<Result<_, _>>()?;
    super::stages::merge_stop_into(
        conn,
        g,
        from,
        into,
        (!keep_name_from && f.name != i.name).then_some(f.name.as_str()),
        actor,
    )
    .await?;
    // 2 and 3. the kept stop: name / position if asked, and the station the
    // duplicate was in when it has none
    let takes_station = i.parent_station.is_none() && f.parent_station.is_some();
    if keep_name_from || keep_position_from || takes_station {
        sqlx::query(
            "UPDATE gtfs_stop SET \
                name = CASE WHEN $3 THEN $4 ELSE name END, \
                lat = CASE WHEN $5 THEN $6 ELSE lat END, \
                lon = CASE WHEN $5 THEN $7 ELSE lon END, \
                parent_station = CASE WHEN $8 THEN $9 ELSE parent_station END, \
                platform_code = CASE WHEN $8 THEN coalesce($10, platform_code) ELSE platform_code END, \
                updated_by = $11 \
             WHERE gtfs_id = $1 AND stop_id = $2",
        )
        .bind(g)
        .bind(into)
        .bind(keep_name_from)
        .bind(&f.name)
        .bind(keep_position_from)
        .bind(f.lat)
        .bind(f.lon)
        .bind(takes_station)
        .bind(f.parent_station.as_deref())
        .bind(f.platform_code.as_deref())
        .bind(actor)
        .execute(&mut *conn)
        .await?;
    }
    // 4. what else names the duplicate names the kept stop (section 18):
    // pathways, transfers, areas, location groups, and its boarding areas
    let records = super::records::repoint_stop(conn, g, from, into, true).await?;
    // 5. the duplicate
    sqlx::query(
        "UPDATE gtfs_stop SET deleted = true, parent_station = NULL, \
            provenance = coalesce(provenance, '{}'::jsonb) || jsonb_build_object('merged_into', $3::text), \
            updated_by = $4 \
         WHERE gtfs_id = $1 AND stop_id = $2",
    )
    .bind(g)
    .bind(from)
    .bind(into)
    .bind(actor)
    .execute(&mut *conn)
    .await?;

    let routes = moved.iter().collect::<HashSet<_>>().len();
    state
        .merged_away
        .insert(from.to_string(), (into.to_string(), c.change_id, false));
    state.merges.push(json!({
        "change_id": c.change_id, "from": from, "into": into, "routes": routes, "rows": moved.len(),
        "records": records,
        "keep_name": if keep_name_from { "from" } else { "into" },
        "keep_position": if keep_position_from { "from" } else { "into" },
    }));
    Ok(warnings)
}

#[derive(Deserialize)]
struct RouteStopsPayload {
    rows: Vec<RouteRow>,
    /// Set when the stop list was split off a reviewed stop (section 8.1).
    #[serde(default)]
    position_review_id: Option<i64>,
}

/// Whether a feed has MTC's fare stages (`headsign_source = 'fare_stage'`): only
/// then is a stop list held to the stage rules (section 16).
pub async fn has_fare_stages(conn: &mut PgConnection, g: &str) -> Result<bool, sqlx::Error> {
    Ok(
        sqlx::query("SELECT headsign_source FROM gtfs_feed WHERE gtfs_id = $1")
            .bind(g)
            .fetch_optional(&mut *conn)
            .await?
            .map(|r| r.try_get::<String, _>("headsign_source"))
            .transpose()?
            .as_deref()
            == Some("fare_stage"),
    )
}

async fn route_stops_replace(
    conn: &mut PgConnection,
    g: &str,
    route_id: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let payload: RouteStopsPayload = serde_json::from_value(after.clone())
        .map_err(|e| fail("invalid_payload", format!("rows are not valid: {e}")))?;
    let pattern_key = pattern_of(after);
    let deleted: bool = sqlx::query(
        "SELECT deleted FROM gtfs_route WHERE gtfs_id = $1 AND route_id = $2 FOR UPDATE",
    )
    .bind(g)
    .bind(route_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| fail("route_not_found", format!("no route {route_id}")))?
    .try_get("deleted")?;
    if deleted {
        return Err(fail(
            "route_deleted",
            format!("route {route_id} is deleted"),
        ));
    }

    let mut rows = payload.rows;
    for r in rows.iter_mut() {
        r.stop_id = r
            .stop_id
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    let ids: Vec<String> = rows
        .iter()
        .filter(|r| !r.is_marker())
        .filter_map(|r| r.stop_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if super::stages::has_stages(conn, g, route_id).await? {
        return Err(fail(
            "route_has_stages",
            format!(
                "route {route_id} is built from stages: change its stages, or the stage \
                 itself, instead of its stop list"
            ),
        ));
    }
    // A feed served from its stages reads nothing else (migration 0027), so a
    // stop list written for a route without stages would be written and never
    // seen. The route gets its stops by being given stages.
    if super::stages::feed_uses_stages(conn, g).await? {
        return Err(fail(
            "route_needs_stages",
            format!(
                "feed {g} builds its routes from stages, so route {route_id} has no stop \
                 list to set: give it stages (Build from stages on the route, or the \
                 Route stages upload)"
            ),
        ));
    }
    let mut findings = check_stops_usable(conn, g, &ids).await?;
    let live = load_pattern_rows(conn, g, route_id, pattern_key).await?;
    let fare_stages = has_fare_stages(conn, g).await?;
    if payload.position_review_id.is_some() {
        // a split points the reviewed stop's rows at a new stop: what those rows
        // already had wrong under the old stop is not the split's doing
        findings.extend(grade_repointed(&rows, &live, fare_stages));
    } else {
        findings.extend(grade_against_live(
            check_route_rows_for(&rows, fare_stages),
            &check_route_rows_for(&live, fare_stages),
        ));
    }
    // A stop that cannot be used, or a row the table refuses, stops the change
    // here. A broken fare or stop-order rule does not: the rows are written, so
    // the draft's preview (and every later change in it) sees the stop list as
    // drafted, while the error still blocks submit and commit.
    if blocks_apply(&findings) {
        return Err(ApplyError::Findings(findings));
    }

    findings.extend(write_pattern_rows(conn, g, route_id, pattern_key, &rows, &live, actor).await?);
    Ok(findings)
}

/// Whether findings stop a change from applying at all: an error that is not
/// one of the fare and stop-order rules a draft may hold while it is fixed.
pub(super) fn blocks_apply(findings: &[Finding]) -> bool {
    findings
        .iter()
        .any(|f| f.level == Level::Error && !ROUTE_RULE_CODES.contains(&f.code.as_str()))
}

/// Errors for stop ids a route row cannot use: unknown, deleted, a station or
/// some other kind of place. Stages check the same of a stage's stops (docs
/// section 19).
pub(super) async fn check_stops_usable(
    conn: &mut PgConnection,
    g: &str,
    ids: &[String],
) -> Result<Vec<Finding>, sqlx::Error> {
    let mut findings = Vec::new();
    let known: HashMap<String, (i16, bool)> = sqlx::query(
        "SELECT stop_id, location_type, deleted FROM gtfs_stop WHERE gtfs_id = $1 AND stop_id = ANY($2)",
    )
    .bind(g)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<(String, (i16, bool)), sqlx::Error> {
        Ok((r.try_get("stop_id")?, (r.try_get("location_type")?, r.try_get("deleted")?)))
    })
    .collect::<Result<_, _>>()?;
    let mut ids_sorted = ids.to_vec();
    ids_sorted.sort();
    for id in &ids_sorted {
        match known.get(id) {
            None => findings.push(Finding::error(
                "unknown_stop",
                id.as_str(),
                format!("stop {id} does not exist"),
            )),
            Some((_, true)) => findings.push(Finding::error(
                "stop_deleted",
                id.as_str(),
                format!("stop {id} is deleted"),
            )),
            Some((1, _)) => findings.push(Finding::error(
                "stop_is_station",
                id.as_str(),
                format!("{id} is a station; a route calls at one of its platforms"),
            )),
            Some((t, _)) if *t != 0 => findings.push(Finding::error(
                "not_a_stop",
                id.as_str(),
                format!(
                    "{id} is {} (location_type {t}); a route calls at a stop or platform",
                    stop_kind(*t)
                ),
            )),
            _ => {}
        }
    }
    Ok(findings)
}

/// Replace one pattern's `gtfs_route_stop` rows with `rows`, in order. `live` is
/// what that pattern has now; its stored timings follow the new stops.
pub(super) async fn write_pattern_rows(
    conn: &mut PgConnection,
    g: &str,
    route_id: &str,
    pattern_key: i16,
    rows: &[RouteRow],
    live: &[RouteRow],
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let mut findings = Vec::new();
    // What the live rows carry that an edit does not send: the cleanup's
    // per-row provenance (kept where the same stop or marker stays at the same
    // position) and the provider id (a new row takes the route's usual one).
    let live_meta: HashMap<i32, (Option<String>, Option<String>, Option<String>)> = sqlx::query(
        "SELECT sequence, stop_id, marker_id, provenance::text AS provenance \
         FROM gtfs_route_stop WHERE gtfs_id = $1 AND route_id = $2 AND pattern_key = $3",
    )
    .bind(g)
    .bind(route_id)
    .bind(pattern_key)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(
        |r| -> Result<(i32, (Option<String>, Option<String>, Option<String>)), sqlx::Error> {
            Ok((
                r.try_get("sequence")?,
                (
                    r.try_get("stop_id")?,
                    r.try_get("marker_id")?,
                    r.try_get("provenance")?,
                ),
            ))
        },
    )
    .collect::<Result<_, _>>()?;
    let usual_provider = {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for r in live {
            if let Some(p) = r.provider_id.as_deref() {
                *counts.entry(p).or_default() += 1;
            }
        }
        let mut v: Vec<_> = counts.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.first().map(|(p, _)| p.to_string())
    };

    let n = rows.len();
    let mut seq = Vec::with_capacity(n);
    let (mut stop, mut typ, mut stage_no, mut stage_name) = (vec![], vec![], vec![], vec![]);
    let (mut mid, mut mname, mut mlat, mut mlon, mut over, mut prov) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    let mut provenance: Vec<Option<String>> = Vec::with_capacity(n);
    let (mut pickup, mut dropoff, mut timepoint, mut headsign) = (vec![], vec![], vec![], vec![]);
    let (
        mut gtfs_seq,
        mut cont_pickup,
        mut cont_dropoff,
        mut dist,
        mut pickup_rule,
        mut dropoff_rule,
    ) = (vec![], vec![], vec![], vec![], vec![], vec![]);
    for (i, r) in rows.iter().enumerate() {
        let s = i as i32 + 1;
        seq.push(s);
        // a marker is not a place anyone boards
        let served = |v: Option<i16>| if r.is_marker() { None } else { v };
        pickup.push(served(r.pickup_type));
        dropoff.push(served(r.drop_off_type));
        timepoint.push(served(r.timepoint));
        cont_pickup.push(served(r.continuous_pickup));
        cont_dropoff.push(served(r.continuous_drop_off));
        let marker = r.is_marker();
        gtfs_seq.push(if marker { None } else { r.stop_sequence });
        dist.push(if marker { None } else { r.shape_dist_traveled });
        pickup_rule.push(if marker {
            None
        } else {
            r.pickup_booking_rule_id.clone()
        });
        dropoff_rule.push(if marker {
            None
        } else {
            r.drop_off_booking_rule_id.clone()
        });
        headsign.push(if r.is_marker() {
            None
        } else {
            r.stop_headsign
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .map(str::to_string)
        });
        stop.push(if r.is_marker() {
            None
        } else {
            r.stop_id.clone()
        });
        typ.push(r.stop_type.clone());
        stage_no.push(r.stage_no);
        stage_name.push(r.stage_name.clone());
        mid.push(if r.is_marker() {
            Some(
                r.marker_id
                    .clone()
                    .unwrap_or_else(|| format!("rc_{route_id}_{s}")),
            )
        } else {
            None
        });
        mname.push(if r.is_marker() {
            r.marker_name.clone()
        } else {
            None
        });
        mlat.push(if r.is_marker() { r.marker_lat } else { None });
        mlon.push(if r.is_marker() { r.marker_lon } else { None });
        over.push(if r.is_marker() {
            None
        } else {
            r.stop_name_override.clone()
        });
        prov.push(r.provider_id.clone().or_else(|| usual_provider.clone()));
        provenance.push(live_meta.get(&s).and_then(|(sid, mk, pv)| {
            let same = if r.is_marker() {
                mk.is_some() && mk == &r.marker_id
            } else {
                sid.is_some() && sid == &r.stop_id
            };
            if same {
                pv.clone()
            } else {
                None
            }
        }));
    }
    // replacing a stop order the route does not have yet creates it (16.4)
    sqlx::query(
        "INSERT INTO gtfs_pattern (gtfs_id, route_id, pattern_key, updated_by) VALUES ($1, $2, $3, $4) \
         ON CONFLICT DO NOTHING",
    )
    .bind(g)
    .bind(route_id)
    .bind(pattern_key)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM gtfs_route_stop WHERE gtfs_id = $1 AND route_id = $2 AND pattern_key = $3",
    )
    .bind(g)
    .bind(route_id)
    .bind(pattern_key)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO gtfs_route_stop (gtfs_id, route_id, pattern_key, sequence, stop_id, stop_type, stage_no, \
                                      stage_name, marker_id, marker_name, marker_lat, marker_lon, \
                                      stop_name_override, provider_id, provenance, updated_by, \
                                      pickup_type, drop_off_type, timepoint, stop_headsign, stop_sequence, \
                                      continuous_pickup, continuous_drop_off, shape_dist_traveled, \
                                      pickup_booking_rule_id, drop_off_booking_rule_id) \
         SELECT $1, $2, $16, u.seq, u.stop, u.typ, u.no, u.name, u.mid, u.mname, u.mlat, u.mlon, u.over, \
                u.prov, u.provenance::jsonb, $14, u.pickup, u.dropoff, u.timepoint, u.headsign, u.gseq, \
                u.cpickup, u.cdropoff, u.dist, u.prule, u.drule \
         FROM UNNEST($3::int4[], $4::text[], $5::text[], $6::int4[], $7::text[], $8::text[], $9::text[], \
                     $10::float8[], $11::float8[], $12::text[], $13::text[], $15::text[], \
                     $17::int2[], $18::int2[], $19::int2[], $20::text[], $21::int4[], $22::int2[], \
                     $23::int2[], $24::float8[], $25::text[], $26::text[]) \
              AS u(seq, stop, typ, no, name, mid, mname, mlat, mlon, over, prov, provenance, \
                   pickup, dropoff, timepoint, headsign, gseq, cpickup, cdropoff, dist, prule, drule)",
    )
    .bind(g)
    .bind(route_id)
    .bind(&seq)
    .bind(&stop)
    .bind(&typ)
    .bind(&stage_no)
    .bind(&stage_name)
    .bind(&mid)
    .bind(&mname)
    .bind(&mlat)
    .bind(&mlon)
    .bind(&over)
    .bind(&prov)
    .bind(actor)
    .bind(&provenance)
    .bind(pattern_key)
    .bind(&pickup)
    .bind(&dropoff)
    .bind(&timepoint)
    .bind(&headsign)
    .bind(&gtfs_seq)
    .bind(&cont_pickup)
    .bind(&cont_dropoff)
    .bind(&dist)
    .bind(&pickup_rule)
    .bind(&dropoff_rule)
    .execute(&mut *conn)
    .await?;
    // the pattern's stored timings follow its new stops, in this same change
    let old_ids = super::trips::served_ids(live);
    findings.extend(
        super::trips::carry_over_profiles(conn, g, route_id, pattern_key, &old_ids, actor).await?,
    );
    Ok(findings)
}

/// The rows of a route's first pattern: the stop list every screen that is not
/// the timetable means. Stages and temporary routes write through this.
pub(super) async fn write_route_rows(
    conn: &mut PgConnection,
    g: &str,
    route_id: &str,
    rows: &[RouteRow],
    live: &[RouteRow],
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    write_routes_rows(conn, g, &[(route_id, rows, live)], actor).await
}

/// [`write_route_rows`] for every route a stage change reaches, as
/// `(route, rows, live)`, in one go.
pub(super) async fn write_routes_rows(
    conn: &mut PgConnection,
    g: &str,
    routes: &[(&str, &[RouteRow], &[RouteRow])],
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    // On a feed served from its stages there is nothing to write: the route's
    // stops are read from its stages (gtfs_route_stop_effective), so the stage
    // change that brought us here has already changed the route. Writing a copy
    // into gtfs_route_stop is what made the two able to disagree, and for
    // chennai_bus that table is MTC's own data and is not ours to overwrite.
    // The stored timings still follow the routes' new stops, for every route in
    // a handful of queries.
    if super::stages::feed_uses_stages(conn, g).await? {
        let old: Vec<(String, Vec<String>)> = routes
            .iter()
            .map(|(route_id, _, live)| (route_id.to_string(), super::trips::served_ids(live)))
            .collect();
        return super::trips::carry_over_profiles_many(conn, g, FIRST_PATTERN, &old, actor).await;
    }
    // A feed not served from its stages serves each route's own stop list, and
    // stages built on it (a migration from master, section 23) leave that list
    // and its timings alone: they take over when use_stages is turned on, not
    // stage by stage before it. Temporary routes, the other writer, exist only
    // on a feed served from its stages.
    let _ = (routes, actor);
    Ok(Vec::new())
}

/// Put `members` under `station`, setting the platform label of each member
/// that sends one. Rows already in that state are left alone (no version bump).
async fn join_station(
    conn: &mut PgConnection,
    g: &str,
    station: &str,
    members: &[MemberSpec],
    actor: &str,
) -> Result<(), sqlx::Error> {
    if members.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = members.iter().map(|m| m.stop_id.as_str()).collect();
    let has: Vec<bool> = members.iter().map(|m| m.platform_code.is_some()).collect();
    let codes: Vec<Option<&str>> = members
        .iter()
        .map(|m| m.platform_code.as_ref().and_then(|p| p.as_deref()))
        .collect();
    sqlx::query(
        "UPDATE gtfs_stop s SET parent_station = $2, \
            platform_code = CASE WHEN u.has THEN u.code ELSE s.platform_code END, \
            updated_by = $6 \
         FROM UNNEST($3::text[], $4::bool[], $5::text[]) AS u(id, has, code) \
         WHERE s.gtfs_id = $1 AND s.stop_id = u.id \
           AND (s.parent_station IS DISTINCT FROM $2 \
                OR (u.has AND s.platform_code IS DISTINCT FROM u.code))",
    )
    .bind(g)
    .bind(station)
    .bind(&ids)
    .bind(&has)
    .bind(&codes)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Every proposed member exists, is a live stop (not a station), and has no
/// other parent.
async fn check_members(
    conn: &mut PgConnection,
    g: &str,
    station_id: &str,
    members: &[String],
) -> Result<(), ApplyError> {
    let found: HashMap<String, LiveStop> = sqlx::query(
        "SELECT stop_id, lat, lon, location_type, deleted, parent_station FROM gtfs_stop \
         WHERE gtfs_id = $1 AND stop_id = ANY($2) FOR UPDATE",
    )
    .bind(g)
    .bind(members)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<(String, LiveStop), sqlx::Error> {
        Ok((
            r.try_get("stop_id")?,
            LiveStop {
                lat: r.try_get("lat")?,
                lon: r.try_get("lon")?,
                location_type: r.try_get("location_type")?,
                deleted: r.try_get("deleted")?,
                parent_station: r.try_get("parent_station")?,
                // this read is a station's members; whether one is out of use
                // does not bear on joining it to a station
                unserviceable: false,
            },
        ))
    })
    .collect::<Result<_, _>>()?;
    let mut findings = Vec::new();
    for id in members {
        match found.get(id) {
            None => findings.push(Finding::error(
                "unknown_stop",
                id.as_str(),
                format!("stop {id} does not exist"),
            )),
            Some(s) if s.deleted => findings.push(Finding::error(
                "stop_deleted",
                id.as_str(),
                format!("stop {id} is deleted"),
            )),
            Some(s) if s.location_type == 1 => findings.push(Finding::error(
                "member_is_station",
                id.as_str(),
                format!("{id} is itself a station"),
            )),
            Some(s) if s.location_type != 0 => findings.push(Finding::error(
                "not_a_stop",
                id.as_str(),
                format!(
                    "{id} is {}; a station's members are its platforms",
                    stop_kind(s.location_type)
                ),
            )),
            Some(s) if s.parent_station.as_deref().is_some_and(|p| p != station_id) => findings
                .push(Finding::error(
                    "member_has_parent",
                    id.as_str(),
                    format!(
                        "{id} already belongs to station {}",
                        s.parent_station.as_deref().unwrap_or("")
                    ),
                )),
            _ => {}
        }
    }
    if findings.is_empty() {
        Ok(())
    } else {
        Err(ApplyError::Findings(findings))
    }
}

async fn station_create(
    conn: &mut PgConnection,
    g: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let m = after.as_object().expect("payload checked");
    let id = m["station_id"].as_str().expect("payload checked").trim();
    let specs = station_members(m).unwrap_or_default();
    let members: Vec<String> = specs.iter().map(|s| s.stop_id.clone()).collect();
    check_members(conn, g, id, &members).await?;
    let created = sqlx::query(
        "INSERT INTO gtfs_stop (gtfs_id, stop_id, stop_code, name, lat, lon, location_type, position_source, updated_by, \
                                description) \
         VALUES ($1, $2, $2, $3, $4, $5, 1, 'REVIEW', $6, $7) ON CONFLICT DO NOTHING RETURNING stop_id",
    )
    .bind(g)
    .bind(id)
    .bind(m.get("name").and_then(Value::as_str).map(str::trim))
    .bind(m.get("lat").and_then(Value::as_f64))
    .bind(m.get("lon").and_then(Value::as_f64))
    .bind(actor)
    .bind(text_field(m, "description").1)
    .fetch_optional(&mut *conn)
    .await?;
    if created.is_none() {
        return Err(fail(
            "station_exists",
            format!("a stop or station {id} already exists"),
        ));
    }
    // check_payload has made sure there are at least two members
    join_station(conn, g, id, &specs, actor).await?;
    Ok(vec![])
}

async fn live_station(conn: &mut PgConnection, g: &str, id: &str) -> Result<LiveStop, ApplyError> {
    let s = live_stop(conn, g, id)
        .await?
        .ok_or_else(|| fail("station_not_found", format!("no station {id}")))?;
    if s.location_type != 1 {
        return Err(fail(
            "not_a_station",
            format!("{id} is a stop, not a station"),
        ));
    }
    if s.deleted {
        return Err(fail("station_deleted", format!("station {id} is deleted")));
    }
    Ok(s)
}

async fn station_update(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    after: &Value,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    let live = live_station(conn, g, id).await?;
    let m = after.as_object().expect("payload checked");
    let (has_name, name) = field(m, "name");
    let (has_description, description) = text_field(m, "description");
    let moved = m.contains_key("lat");
    sqlx::query(
        "UPDATE gtfs_stop SET name = CASE WHEN $3 THEN $4 ELSE name END, \
            lat = CASE WHEN $5 THEN $6 ELSE lat END, lon = CASE WHEN $5 THEN $7 ELSE lon END, \
            description = CASE WHEN $9 THEN $10 ELSE description END, \
            updated_by = $8 \
         WHERE gtfs_id = $1 AND stop_id = $2 AND ($3 OR $5 OR $9)",
    )
    .bind(g)
    .bind(id)
    .bind(has_name)
    .bind(name.map(str::trim))
    .bind(moved)
    .bind(m.get("lat").and_then(Value::as_f64).unwrap_or(live.lat))
    .bind(m.get("lon").and_then(Value::as_f64).unwrap_or(live.lon))
    .bind(actor)
    .bind(has_description)
    .bind(description)
    .execute(&mut *conn)
    .await?;
    // members, when sent, are at least two (check_payload)
    if let Some(specs) = station_members(m) {
        let members: Vec<String> = specs.iter().map(|s| s.stop_id.clone()).collect();
        check_members(conn, g, id, &members).await?;
        sqlx::query(
            "UPDATE gtfs_stop SET parent_station = NULL, updated_by = $4 \
             WHERE gtfs_id = $1 AND parent_station = $2 AND NOT (stop_id = ANY($3)) \
               AND location_type = 0",
        )
        .bind(g)
        .bind(id)
        .bind(&members)
        .bind(actor)
        .execute(&mut *conn)
        .await?;
        join_station(conn, g, id, &specs, actor).await?;
    }
    Ok(vec![])
}

async fn station_delete(
    conn: &mut PgConnection,
    g: &str,
    id: &str,
    actor: &str,
) -> Result<Vec<Finding>, ApplyError> {
    live_station(conn, g, id).await?;
    let inside: Vec<(String, i16)> = sqlx::query_as(
        "SELECT stop_id, location_type FROM gtfs_stop \
         WHERE gtfs_id = $1 AND parent_station = $2 AND location_type IN (2, 3) AND NOT deleted \
         ORDER BY stop_id",
    )
    .bind(g)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    if !inside.is_empty() {
        let list: Vec<String> = inside
            .iter()
            .take(5)
            .map(|(s, t)| format!("{s} ({})", stop_kind(*t)))
            .collect();
        return Err(fail(
            "station_has_entrances",
            format!(
                "station {id} has {} entrance(s) and node(s) ({}{}); delete them or move them to another station first",
                inside.len(),
                list.join(", "),
                if inside.len() > 5 { ", ..." } else { "" }
            ),
        ));
    }
    sqlx::query(
        "UPDATE gtfs_stop SET parent_station = NULL, updated_by = $3 \
         WHERE gtfs_id = $1 AND parent_station = $2 AND location_type = 0",
    )
    .bind(g)
    .bind(id)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE gtfs_stop SET deleted = true, updated_by = $3 WHERE gtfs_id = $1 AND stop_id = $2",
    )
    .bind(g)
    .bind(id)
    .bind(actor)
    .execute(&mut *conn)
    .await?;
    Ok(vec![])
}

/// The platforms a station merge would re-parent, in id order: the live stops
/// whose `parent_station` is the station that goes away.
async fn moving_platforms(
    conn: &mut PgConnection,
    g: &str,
    station: &str,
) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query(
        "SELECT s.stop_id, s.name, s.platform_code, \
            (SELECT count(DISTINCT rs.route_id) FROM gtfs_route_stop_effective rs \
              JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id \
                                AND NOT r.deleted \
              WHERE rs.gtfs_id = s.gtfs_id AND rs.stop_id = s.stop_id) AS route_count \
         FROM gtfs_stop s \
         WHERE s.gtfs_id = $1 AND s.parent_station = $2 AND NOT s.deleted ORDER BY s.stop_id",
    )
    .bind(g)
    .bind(station)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<Value, sqlx::Error> {
        Ok(json!({
            "stop_id": r.try_get::<String, _>("stop_id")?,
            "name": r.try_get::<String, _>("name")?,
            "platform_code": r.try_get::<Option<String>, _>("platform_code")?,
            "route_count": r.try_get::<i64, _>("route_count")?,
        }))
    })
    .collect()
}

/// Merge one station (`entity_key`) into another: every live platform of the
/// station going away is re-parented onto the station that stays, keeping its
/// own platform label, the kept station optionally takes the other's name or
/// position, and the station going away is soft-deleted with `merged_into`
/// provenance - the key the loader's alias map reads (section 1), so the retired
/// station code keeps answering, and keeps expanding to the survivor's
/// platforms.
///
/// Route rows are never touched: `gtfs_route_stop` only ever names platforms,
/// and a platform's id does not change here.
async fn station_merge(
    conn: &mut PgConnection,
    g: &str,
    c: &ChangeRow,
    actor: &str,
    state: &mut ApplyState<'_>,
) -> Result<Vec<Finding>, ApplyError> {
    let from = c.entity_key.as_str();
    let m = c.after.as_object().expect("payload checked");
    let into = m["into_station_id"]
        .as_str()
        .expect("payload checked")
        .trim();
    let keep_name_from = m.get("keep_name").and_then(Value::as_str) == Some("from");
    let keep_position_from = m.get("keep_position").and_then(Value::as_str) == Some("from");

    // both rows, locked in id order
    let found: HashMap<String, MergeStop> = sqlx::query(
        "SELECT stop_id, name, lat, lon, location_type, deleted, parent_station, platform_code \
         FROM gtfs_stop WHERE gtfs_id = $1 AND stop_id = ANY($2) ORDER BY stop_id FOR UPDATE",
    )
    .bind(g)
    .bind(vec![from.to_string(), into.to_string()])
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| -> Result<(String, MergeStop), sqlx::Error> {
        Ok((
            r.try_get("stop_id")?,
            MergeStop {
                name: r.try_get("name")?,
                lat: r.try_get("lat")?,
                lon: r.try_get("lon")?,
                location_type: r.try_get("location_type")?,
                deleted: r.try_get("deleted")?,
                parent_station: r.try_get("parent_station")?,
                platform_code: r.try_get("platform_code")?,
            },
        ))
    })
    .collect::<Result<_, _>>()?;
    let mut errors = Vec::new();
    for id in [from, into] {
        match found.get(id) {
            None => errors.push(Finding::error(
                "station_not_found",
                id,
                format!("no station {id}"),
            )),
            Some(s) if s.deleted => errors.push(Finding::error(
                "station_deleted",
                id,
                format!("station {id} is deleted"),
            )),
            Some(s) if s.location_type != 1 => errors.push(Finding::error(
                "not_a_station",
                id,
                format!("{id} is a stop, not a station; only stations are merged this way"),
            )),
            _ => {}
        }
    }
    if !errors.is_empty() {
        return Err(ApplyError::Findings(errors));
    }
    let (f, i) = (&found[from], &found[into]);
    // A station under another station is a shape nothing here understands: the
    // platforms would land on a station that is itself somebody's platform.
    if let Some(parent) = &i.parent_station {
        return Err(ApplyError::Findings(vec![Finding::error(
            "into_station_has_parent",
            into,
            format!(
                "station {into} is itself inside {parent}; a station that stays cannot have a parent"
            ),
        )]));
    }

    let platforms = moving_platforms(&mut *conn, g, from).await?;
    let mut warnings = Vec::new();
    if platforms.is_empty() {
        warnings.push(Finding::warning(
            "station_merge_no_platforms",
            from,
            format!(
                "station {from} has no live platforms; this merge only removes it, nothing moves"
            ),
        ));
    }
    let apart = haversine_m(f.lat, f.lon, i.lat, i.lon);
    if apart > STATION_MERGE_FAR_METRES {
        warnings.push(Finding::warning(
            "station_merge_far_apart",
            format!("{from}|{into}"),
            format!(
                "{from} and {into} are {apart:.0} m apart, more than the {STATION_MERGE_FAR_METRES:.0} m a station is grouped within; check they are one place"
            ),
        ));
    }
    if f.name != i.name {
        let kept = if keep_name_from { &f.name } else { &i.name };
        warnings.push(Finding::warning(
            "station_merge_names_differ",
            format!("{from}|{into}"),
            format!(
                "{from} is named {:?} and {into} {:?}; the kept station is named {kept:?}",
                f.name, i.name
            ),
        ));
    }
    // A suggestion still waiting for review that names either station would be
    // reviewed against a world this merge has changed.
    let pending: Vec<i64> = sqlx::query(
        "SELECT proposal_id FROM gtfs_station_proposal \
         WHERE gtfs_id = $1 AND status = 'pending' \
           AND (station_id = ANY($2) OR members @> $3::jsonb OR members @> $4::jsonb) \
         ORDER BY proposal_id LIMIT 20",
    )
    .bind(g)
    .bind(vec![from.to_string(), into.to_string()])
    .bind(json!([{"stop_id": from}]).to_string())
    .bind(json!([{"stop_id": into}]).to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| r.try_get("proposal_id"))
    .collect::<Result<_, _>>()?;
    if !pending.is_empty() {
        warnings.push(Finding::warning(
            "station_merge_pending_proposal",
            format!("{from}|{into}"),
            format!(
                "{} still waiting for review name{} one of these stations ({}); review or reject {} first",
                plural_count(pending.len(), "suggested station"),
                if pending.len() == 1 { "s" } else { "" },
                pending
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                if pending.len() == 1 { "it" } else { "them" }
            ),
        ));
    }

    // 1. the platforms: a new parent, their own labels
    let moved: i64 = sqlx::query(
        "UPDATE gtfs_stop SET parent_station = $3, updated_by = $4 \
         WHERE gtfs_id = $1 AND parent_station = $2 AND NOT deleted",
    )
    .bind(g)
    .bind(from)
    .bind(into)
    .bind(actor)
    .execute(&mut *conn)
    .await?
    .rows_affected() as i64;
    // 2. the kept station: name / position if asked
    if keep_name_from || keep_position_from {
        sqlx::query(
            "UPDATE gtfs_stop SET \
                name = CASE WHEN $3 THEN $4 ELSE name END, \
                lat = CASE WHEN $5 THEN $6 ELSE lat END, \
                lon = CASE WHEN $5 THEN $7 ELSE lon END, \
                updated_by = $8 \
             WHERE gtfs_id = $1 AND stop_id = $2",
        )
        .bind(g)
        .bind(into)
        .bind(keep_name_from)
        .bind(&f.name)
        .bind(keep_position_from)
        .bind(f.lat)
        .bind(f.lon)
        .bind(actor)
        .execute(&mut *conn)
        .await?;
    }
    // what names the station that goes names the one that stays (section 18);
    // its platforms, entrances and nodes moved with the parent above
    let records = super::records::repoint_stop(conn, g, from, into, false).await?;
    // 3. the station that goes: the same `merged_into` key a stop merge writes,
    // which is what the loader turns into an alias
    sqlx::query(
        "UPDATE gtfs_stop SET deleted = true, parent_station = NULL, \
            provenance = coalesce(provenance, '{}'::jsonb) || jsonb_build_object('merged_into', $3::text), \
            updated_by = $4 \
         WHERE gtfs_id = $1 AND stop_id = $2",
    )
    .bind(g)
    .bind(from)
    .bind(into)
    .bind(actor)
    .execute(&mut *conn)
    .await?;

    state
        .merged_away
        .insert(from.to_string(), (into.to_string(), c.change_id, true));
    state.station_merges.push(json!({
        "change_id": c.change_id, "from": from, "into": into, "platforms_moved": moved,
        "records": records,
        "keep_name": if keep_name_from { "from" } else { "into" },
        "keep_position": if keep_position_from { "from" } else { "into" },
    }));
    Ok(warnings)
}

/// "1 thing" / "3 things", for a finding's message.
fn plural_count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Switch the data source GIMS serves the feed from, and - since section 16 -
/// where it takes the feed's trips from and how it times them. The feed's
/// version is not touched here: the commit's own bump is what every pod's poll
/// notices. A setting the feed already has - earlier changes of the set taken as
/// applied - switches nothing and says so. `trips_source = 'db'` needs
/// `data_source = 'db'` once the change applies (`trips_need_db`).
async fn feed_config_update(
    conn: &mut PgConnection,
    g: &str,
    c: &ChangeRow,
    state: &mut ApplyState<'_>,
) -> Result<Vec<Finding>, ApplyError> {
    if c.entity_key != g {
        return Err(fail(
            "feed_mismatch",
            format!(
                "the change is for feed {} and the change set for feed {g}",
                c.entity_key
            ),
        ));
    }
    sqlx::query("SELECT 1 FROM gtfs_feed WHERE gtfs_id = $1 FOR UPDATE")
        .bind(g)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| fail("feed_not_found", format!("no feed {g}")))?;
    let live = feed_config_row(conn, g).await?;
    let m = c.after.as_object().expect("payload checked");
    let after = |f: &str| m.get(f).unwrap_or(&live[f]).clone();
    if after("trips_source") == "db" && after("data_source") != "db" {
        return Err(fail(
            "trips_need_db",
            format!("feed {g}'s trips can be served from the database only while its data source is 'db'"),
        ));
    }
    let mut warnings = Vec::new();
    let mut switched = Vec::new();
    for f in super::validation::FEED_CONFIG_FIELDS {
        let Some(to) = m.get(f) else { continue };
        if live[f] == *to {
            warnings.push(if f == "data_source" {
                Finding::warning(
                    "data_source_unchanged",
                    g,
                    format!(
                        "feed {g} is already served from '{}'; this change switches nothing",
                        to.as_str().unwrap_or("")
                    ),
                )
            } else {
                Finding::warning(
                    "feed_config_unchanged",
                    format!("{g}|{f}"),
                    format!("feed {g}'s {f} is already {to}; this sets nothing"),
                )
            });
        } else {
            switched.push((f, live[f].clone(), to.clone()));
        }
    }
    if switched.is_empty() {
        return Ok(warnings);
    }
    let set = |f: &str| {
        switched
            .iter()
            .find(|(k, _, _)| *k == f)
            .map(|(_, _, to)| to)
    };
    // turning stages on: every active route must have some first, or it would
    // serve no stops from this commit (section 23)
    if set("use_stages").and_then(Value::as_bool) == Some(true) {
        let found = super::stages::switch_findings(conn, g).await?;
        if found.iter().any(|f| f.level == Level::Error) {
            return Err(ApplyError::Findings(found));
        }
        warnings.extend(found);
    }
    sqlx::query(
        "UPDATE gtfs_feed SET data_source = coalesce($2, data_source), \
            trips_source = coalesce($3, trips_source), default_run_s = coalesce($4, default_run_s), \
            default_dwell_s = coalesce($5, default_dwell_s), schedule_sync = coalesce($6, schedule_sync), \
            sync_running_times = coalesce($7, sync_running_times), \
            use_stages = coalesce($8, use_stages) \
         WHERE gtfs_id = $1",
    )
    .bind(g)
    .bind(set("data_source").and_then(Value::as_str))
    .bind(set("trips_source").and_then(Value::as_str))
    .bind(set("default_run_s").and_then(Value::as_i64).map(|n| n as i32))
    .bind(set("default_dwell_s").and_then(Value::as_i64).map(|n| n as i32))
    .bind(set("schedule_sync").and_then(Value::as_str))
    .bind(set("sync_running_times").and_then(Value::as_bool))
    .bind(set("use_stages").and_then(Value::as_bool))
    .execute(&mut *conn)
    .await?;
    for (f, from, to) in switched {
        if f == "data_source" {
            state.feed_configs.push(json!({
                "gtfs_id": g, "from": from, "to": to, "change_id": c.change_id,
            }));
        } else {
            state.feed_settings.push(json!({
                "gtfs_id": g, "setting": f, "from": from, "to": to, "change_id": c.change_id,
            }));
        }
    }
    Ok(warnings)
}

// ---------------------------------------------------------------- set detail

/// How many changes a change set's detail carries at once unless asked
/// (section 16.5, "Big drafts").
pub const CHANGES_PAGE: i64 = 200;

/// The set, the first page of its changes, and - unless it is finished - what
/// applying it now would find. Runs the changes in a transaction that is rolled
/// back.
pub async fn set_detail(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<Value> {
    let first = Page {
        limit: CHANGES_PAGE,
        offset: 0,
    };
    set_detail_page(state, ctx, id, &first, true).await
}

/// [`set_detail`] for one page of the changes (`limit`, `cursor`). Every page
/// carries the set's fields, `change_count` and `next_cursor`. Only the first
/// (`replay`) runs the draft: its `validation`, `validation_summary`,
/// `conflicts` and `can_submit` are the whole set's, so paging through a draft
/// of thousands of changes replays it once.
pub async fn set_detail_page(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    page: &Page,
    replay: bool,
) -> EditorResult<Value> {
    retry_transient(|| set_detail_once(state, ctx, id, page, replay)).await
}

async fn set_detail_once(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    page: &Page,
    replay: bool,
) -> EditorResult<Value> {
    let mut tx = state.pool.begin().await?;
    let set = load_set(&mut tx, id, false).await?;
    let mut changes = load_changes_page(&mut tx, id, page).await?;
    let more = changes.len() as i64 > page.limit;
    changes.truncate(page.limit as usize);
    let ev = if !replay {
        None
    } else if matches!(set.status.as_str(), "committed" | "discarded") {
        Some(Evaluation::default())
    } else {
        let all = load_changes_to_apply(&mut tx, id).await?;
        lock_feed(&mut tx, &set.gtfs_id).await?;
        Some(evaluate(&mut tx, &set.gtfs_id, &all, &ctx.user.email).await?)
    };
    tx.rollback().await?;
    // Stop-order changes carry ids only; give the diff the names of every stop
    // the page's changes reference (live names, so a stop added to a route
    // reads as itself).
    let referenced: Vec<String> = changes
        .iter()
        .filter(|c| matches!(c.entity.as_str(), "route_stops" | "stage"))
        .flat_map(|c| c.after["rows"].as_array().cloned().unwrap_or_default())
        .filter_map(|r| r["stop_id"].as_str().map(str::to_string))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut conn = state.pool.acquire().await?;
    let mut stop_names: Map<String, Value> = if referenced.is_empty() {
        Map::new()
    } else {
        sqlx::query("SELECT stop_id, name FROM gtfs_stop WHERE gtfs_id = $1 AND stop_id = ANY($2)")
            .bind(&set.gtfs_id)
            .bind(&referenced)
            .fetch_all(&mut *conn)
            .await?
            .iter()
            .map(|r| -> Result<(String, Value), sqlx::Error> {
                Ok((
                    r.try_get("stop_id")?,
                    json!(r.try_get::<String, _>("name")?),
                ))
            })
            .collect::<Result<_, _>>()?
    };
    // a stop created in this draft has no live name yet: use the one it is given
    let unnamed: Vec<String> = referenced
        .iter()
        .filter(|id| !stop_names.contains_key(*id))
        .cloned()
        .collect();
    for (key, (entity, after)) in stops_created_in_set(&mut conn, id, &unnamed).await? {
        if let (true, Some(name)) = (entity == "stop", after["name"].as_str()) {
            stop_names.insert(key, json!(name.trim()));
        }
    }
    let mut out = set.json;
    out["stop_names"] = Value::Object(stop_names);
    out["changes"] = json!(changes.iter().map(ChangeRow::json).collect::<Vec<_>>());
    out["next_cursor"] = json!(page.next_cursor(more));
    if let Some(ev) = ev {
        let count = |level: &str| ev.validation.iter().filter(|v| v["level"] == level).count();
        out["validation_summary"] = json!({"errors": count("error"), "warnings": count("warning")});
        out["can_submit"] = json!(
            set.status == "draft"
                && out["change_count"].as_i64().unwrap_or(0) > 0
                && !ev.has_errors()
                && ev.conflicts.is_empty()
        );
        out["validation"] = json!(ev.validation);
        out["conflicts"] = json!(ev.conflicts);
    }
    Ok(out)
}

pub async fn preview_route(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    route_id: &str,
) -> EditorResult<Value> {
    retry_transient(|| preview_route_once(state, ctx, id, route_id)).await
}

async fn preview_route_once(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    route_id: &str,
) -> EditorResult<Value> {
    preview_once(
        state,
        ctx,
        id,
        route_id,
        RoutePreview::Pattern(FIRST_PATTERN),
    )
    .await
}

/// What a route preview shows (section 16): the route detail with the rows of
/// one of its stop orders, or its trips.
#[derive(Clone, Copy)]
pub enum RoutePreview {
    Pattern(i16),
    Trips,
}

/// [`preview_route`] for another stop order of the route, or for its trips:
/// the draft applied, then read, then rolled back.
pub async fn preview_route_as(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    route_id: &str,
    what: RoutePreview,
) -> EditorResult<Value> {
    retry_transient(|| preview_once(state, ctx, id, route_id, what)).await
}

async fn preview_once(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    route_id: &str,
    what: RoutePreview,
) -> EditorResult<Value> {
    let mut tx = state.pool.begin().await?;
    let set = load_set(&mut tx, id, false).await?;
    let changes = load_changes_to_apply(&mut tx, id).await?;
    lock_feed(&mut tx, &set.gtfs_id).await?;
    let ev = evaluate(&mut tx, &set.gtfs_id, &changes, &ctx.user.email).await?;
    let route = match what {
        RoutePreview::Pattern(k) => route_pattern_detail(&mut tx, &set.gtfs_id, route_id, k).await,
        RoutePreview::Trips => {
            super::trips::route_trips_detail(&mut tx, &set.gtfs_id, route_id).await
        }
    };
    tx.rollback().await?;
    // the route in read shape, with the draft applied, plus what applying found
    let mut route = route?;
    route["validation"] = json!(ev.validation);
    route["conflicts"] = json!(ev.conflicts);
    Ok(route)
}

/// The stop rows of many routes with a draft applied: applied once, read, rolled
/// back, like a route preview.
pub async fn preview_stop_rows(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    routes: &[String],
) -> EditorResult<HashMap<String, Vec<Value>>> {
    retry_transient(|| async {
        let mut tx = state.pool.begin().await?;
        let set = load_set(&mut tx, id, false).await?;
        let changes = load_changes_to_apply(&mut tx, id).await?;
        lock_feed(&mut tx, &set.gtfs_id).await?;
        evaluate(&mut tx, &set.gtfs_id, &changes, &ctx.user.email).await?;
        let rows = load_routes_read_rows(&mut tx, &set.gtfs_id, routes).await;
        tx.rollback().await?;
        rows
    })
    .await
}

/// A record file's rows (section 18) with a draft applied: applied, read,
/// rolled back, like a route preview.
pub async fn preview_records(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    fspec: &'static crate::gtfs::spec::FileSpec,
    q: Option<&str>,
    page: &Page,
) -> EditorResult<Value> {
    retry_transient(|| async {
        let mut tx = state.pool.begin().await?;
        let set = load_set(&mut tx, id, false).await?;
        let changes = load_changes_to_apply(&mut tx, id).await?;
        lock_feed(&mut tx, &set.gtfs_id).await?;
        let ev = evaluate(&mut tx, &set.gtfs_id, &changes, &ctx.user.email).await?;
        let rows = super::records::list_records(&mut tx, &set.gtfs_id, fspec, q, page).await;
        tx.rollback().await?;
        let mut rows = rows?;
        rows["validation"] = json!(ev.validation);
        rows["conflicts"] = json!(ev.conflicts);
        Ok(rows)
    })
    .await
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewChange {
    pub entity: String,
    pub op: String,
    /// May be left out for a create - or sent as `""` or `null`, which mean the
    /// same: it is taken from `after`, and a new stop without an id gets one
    /// minted.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub entity_key: String,
    #[serde(default)]
    pub after: Value,
    #[serde(default)]
    pub base_row_version: Option<i32>,
}

fn null_as_empty<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

pub fn editable(set: &ChangeSet) -> EditorResult<()> {
    if set.status == "draft" {
        Ok(())
    } else {
        Err(EditorError::conflict(
            "change_set_not_draft",
            format!("the change set is {}; reopen it to edit", set.status),
        ))
    }
}

/// The `after` of the create, earlier in the set, that makes row `key` (a stop
/// or station for kind `stop`, a route or a stage otherwise).
async fn created_in_set(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    kind: &str,
    key: &str,
) -> EditorResult<Option<(String, Value)>> {
    let entities: &[&str] = match kind {
        "route" => &["route"],
        "stage" => return stage_created_in_set(conn, change_set_id, key).await,
        _ => &["stop", "station"],
    };
    let row = sqlx::query(
        "SELECT entity, after::text AS after FROM gtfs_change \
         WHERE change_set_id = $1 AND op = 'create' AND entity = ANY($2) AND entity_key = $3 \
         ORDER BY position LIMIT 1",
    )
    .bind(change_set_id)
    .bind(entities)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        Some(r) => Some((r.try_get("entity")?, json_col(&r, "after")?)),
        None => None,
    })
}

/// The stage `key` (`id|direction`, or a bare id) as a create or a split
/// earlier in the set makes it. Both name the stage by its id alone and carry
/// the direction in `after`; a split's routes are not part of the stage.
async fn stage_created_in_set(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    key: &str,
) -> EditorResult<Option<(String, Value)>> {
    let id = super::stages::StageKey::parse(key).stage_id;
    let rows = sqlx::query(
        "SELECT after::text AS after FROM gtfs_change \
         WHERE change_set_id = $1 AND entity = 'stage' AND op IN ('create', 'split') \
           AND entity_key = $2 \
         ORDER BY position",
    )
    .bind(change_set_id)
    .bind(&id)
    .fetch_all(&mut *conn)
    .await?;
    for r in rows {
        let mut after = json_col(&r, "after")?;
        let made = super::stages::StageKey::new(&id, after["direction"].as_str()).entity_key();
        if same_stage(key, &made) {
            if let Some(m) = after.as_object_mut() {
                m.remove("from_stage_id");
                m.remove("routes");
            }
            return Ok(Some(("stage".to_string(), after)));
        }
    }
    Ok(None)
}

/// The `after` of the create, earlier in the set, that makes service `key`.
async fn service_created_in_set(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    key: &str,
) -> EditorResult<Option<Value>> {
    let row = sqlx::query(
        "SELECT after::text AS after FROM gtfs_change \
         WHERE change_set_id = $1 AND entity = 'service' AND op = 'create' AND entity_key = $2 \
         ORDER BY position LIMIT 1",
    )
    .bind(change_set_id)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| json_col(&r, "after")).transpose()?)
}

/// Whether an earlier change of the set makes pattern `pattern_key` of
/// `route_id`: a stop list replace of a stop order the route does not have, or -
/// for pattern 1 - the route's create.
async fn pattern_created_in_set(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    route_id: &str,
    pattern_key: i16,
) -> EditorResult<bool> {
    Ok(sqlx::query(
        "SELECT 1 FROM gtfs_change WHERE change_set_id = $1 AND entity_key = $2 \
           AND ((entity = 'route_stops' AND op = 'replace' \
                 AND coalesce((after->>'pattern_key')::int, 1) = $3) \
                OR (entity = 'route' AND op = 'create' AND $3 = 1)) \
         LIMIT 1",
    )
    .bind(change_set_id)
    .bind(route_id)
    .bind(pattern_key as i32)
    .fetch_optional(&mut *conn)
    .await?
    .is_some())
}

/// A route that exists live or is created earlier in the set: `Some(true)` for
/// a live one, `Some(false)` for one the set creates.
async fn route_in_set(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    g: &str,
    key: &str,
) -> EditorResult<bool> {
    if route_row(conn, g, key).await?.is_some() {
        return Ok(true);
    }
    if created_in_set(conn, change_set_id, "route", key)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    Err(EditorError::not_found(
        "entity_not_found",
        format!("no route {key}"),
    ))
}

/// The `after` of the creates in the set that make the stops or stations
/// `keys`, as `(entity, after)` by id: [`created_in_set`] for a whole upload.
pub async fn stops_created_in_set(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    keys: &[String],
) -> EditorResult<HashMap<String, (String, Value)>> {
    let mut out = HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    for r in sqlx::query(
        "SELECT entity, entity_key, after::text AS after FROM gtfs_change \
         WHERE change_set_id = $1 AND op = 'create' AND entity IN ('stop', 'station') \
           AND entity_key = ANY($2) ORDER BY position DESC",
    )
    .bind(change_set_id)
    .bind(keys)
    .fetch_all(&mut *conn)
    .await?
    {
        // position DESC: the earliest create of an id is the one that stays
        out.insert(
            r.try_get("entity_key")?,
            (r.try_get("entity")?, json_col(&r, "after")?),
        );
    }
    Ok(out)
}

/// A stop row in read shape, or - for a stop created earlier in the set - what
/// its create gives it. The bool says whether it is a station.
async fn stop_or_created(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    g: &str,
    key: &str,
) -> EditorResult<Option<(Value, bool, Option<i32>)>> {
    if let Some(row) = stop_row(conn, g, key).await? {
        let station = row["location_type"] == 1;
        let version = row["row_version"].as_i64().map(|v| v as i32);
        return Ok(Some((row, station, version)));
    }
    Ok(created_in_set(conn, change_set_id, "stop", key)
        .await?
        .map(|(entity, after)| (after, entity == "station", None)))
}

/// Snapshot of what a change replaces, and the version it is based on. Rows an
/// earlier change in the same set creates count as existing (with no version).
/// May fill in `after` what the change leaves to the live data (a merge's
/// `into_row_version`). A migration from master reads prod's side with it, to
/// set beside the `before` master took the same way (section 23).
pub(super) async fn snapshot(
    conn: &mut PgConnection,
    change_set_id: Uuid,
    g: &str,
    entity: &str,
    op: &str,
    key: &str,
    after: &mut Value,
) -> EditorResult<(Value, Option<i32>)> {
    if let Some(fspec) = super::records::spec_for(entity) {
        return super::records::snapshot(conn, change_set_id, g, fspec, op, key).await;
    }
    let station_mismatch = |is_station: bool| {
        EditorError::bad_request(
            if is_station {
                "use_station_change"
            } else {
                "not_a_station"
            },
            format!(
                "{key} is {}",
                if is_station {
                    "a station"
                } else {
                    "a stop, not a station"
                }
            ),
        )
    };
    match (entity, op) {
        ("stop", "update" | "delete") | ("station", "update" | "delete") => {
            let (mut row, is_station, version) = stop_or_created(conn, change_set_id, g, key)
                .await?
                .ok_or_else(|| {
                    EditorError::not_found("entity_not_found", format!("no {entity} {key}"))
                })?;
            if (entity == "station") != is_station {
                return Err(station_mismatch(is_station));
            }
            if is_station && version.is_some() {
                let members = stations_members(conn, g, &[key.to_string()])
                    .await?
                    .remove(key)
                    .unwrap_or_default();
                with_members(&mut row, &members);
            }
            // the rest of its stops.txt fields, as the detail read carries them,
            // so a review shows what a change to them was (section 18)
            if !is_station && version.is_some() {
                row["gtfs"] = super::records::gtfs_fields(
                    conn,
                    g,
                    "stops.txt",
                    key,
                    super::records::STOP_GTFS_FIELDS,
                )
                .await?;
            }
            Ok((row, version))
        }
        ("stop", "merge") => {
            let into = after["into_stop_id"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            let side = |row: Option<(Value, bool, Option<i32>)>, id: &str| {
                let (row, is_station, version) = row.ok_or_else(|| {
                    EditorError::not_found("entity_not_found", format!("no stop {id}"))
                })?;
                if is_station {
                    return Err(EditorError::bad_request(
                        "stop_is_station",
                        format!("{id} is a station; only stops are merged"),
                    ));
                }
                Ok::<_, EditorError>((row, version))
            };
            let (from_row, from_version) =
                side(stop_or_created(conn, change_set_id, g, key).await?, key)?;
            let (into_row, into_version) =
                side(stop_or_created(conn, change_set_id, g, &into).await?, &into)?;
            if after["into_row_version"].is_null() {
                if let (Some(m), Some(v)) = (after.as_object_mut(), into_version) {
                    m.insert("into_row_version".into(), json!(v));
                }
            }
            // one entry per route, whichever of its stop orders call the stop:
            // `sequences` are its stop list's (pattern 1), and a route that also
            // calls it on another stop order says which ones in `pattern_keys` -
            // a route with only a stop list reads exactly as it always did
            let affected = sqlx::query(
                "SELECT rs.route_id, r.short_name, \
                        coalesce(array_agg(rs.sequence ORDER BY rs.sequence) \
                                 FILTER (WHERE rs.pattern_key = 1), '{}') AS sequences, \
                        array_agg(DISTINCT rs.pattern_key) AS pattern_keys \
                 FROM gtfs_route_stop_effective rs \
                 JOIN gtfs_route r ON r.gtfs_id = rs.gtfs_id AND r.route_id = rs.route_id AND NOT r.deleted \
                 WHERE rs.gtfs_id = $1 AND rs.stop_id = $2 \
                 GROUP BY rs.route_id, r.short_name ORDER BY rs.route_id",
            )
            .bind(g)
            .bind(key)
            .fetch_all(&mut *conn)
            .await?
            .iter()
            .map(|r| -> Result<Value, sqlx::Error> {
                let mut v = json!({
                    "route_id": r.try_get::<String, _>("route_id")?,
                    "short_name": r.try_get::<Option<String>, _>("short_name")?,
                    "sequences": r.try_get::<Vec<i32>, _>("sequences")?,
                });
                let patterns: Vec<i16> = r.try_get("pattern_keys")?;
                if patterns != [FIRST_PATTERN] {
                    v["pattern_keys"] = json!(patterns);
                }
                Ok(v)
            })
            .collect::<Result<Vec<_>, _>>()?;
            Ok((
                json!({"from": from_row, "into": into_row, "affected": affected}),
                from_version,
            ))
        }
        ("station", "merge") => {
            let into = after["into_station_id"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            let side = |row: Option<(Value, bool, Option<i32>)>, id: &str| {
                let (row, is_station, version) = row.ok_or_else(|| {
                    EditorError::not_found("entity_not_found", format!("no station {id}"))
                })?;
                if !is_station {
                    return Err(EditorError::bad_request(
                        "not_a_station",
                        format!("{id} is a stop, not a station; only stations are merged this way"),
                    ));
                }
                Ok::<_, EditorError>((row, version))
            };
            let (from_row, from_version) =
                side(stop_or_created(conn, change_set_id, g, key).await?, key)?;
            let (into_row, into_version) =
                side(stop_or_created(conn, change_set_id, g, &into).await?, &into)?;
            if after["into_row_version"].is_null() {
                if let (Some(m), Some(v)) = (after.as_object_mut(), into_version) {
                    m.insert("into_row_version".into(), json!(v));
                }
            }
            let platforms = moving_platforms(conn, g, key).await?;
            Ok((
                json!({"from": from_row, "into": into_row, "moving_platforms": platforms}),
                from_version,
            ))
        }
        ("route", "update" | "delete") => {
            if let Some(mut row) = route_row(conn, g, key).await? {
                let v = row["row_version"].as_i64().map(|v| v as i32);
                let fields: Vec<&str> = super::records::ROUTE_GTFS_FIELDS
                    .iter()
                    .copied()
                    .chain(["agency_id", "route_type"])
                    .collect();
                row["gtfs"] =
                    super::records::gtfs_fields(conn, g, "routes.txt", key, &fields).await?;
                return Ok((row, v));
            }
            let (_, created) = created_in_set(conn, change_set_id, "route", key)
                .await?
                .ok_or_else(|| {
                    EditorError::not_found("entity_not_found", format!("no route {key}"))
                })?;
            Ok((created, None))
        }
        ("feed_config", "update") => Ok((feed_config_row(conn, g).await?, None)),
        ("stage", "update" | "delete" | "merge") => {
            let sk = super::stages::key_of_change(conn, g, key).await;
            if let Some((row, version)) = super::stages::stage_snapshot(conn, g, &sk).await? {
                return Ok((row, Some(version)));
            }
            let (_, created) = created_in_set(conn, change_set_id, "stage", key)
                .await?
                .ok_or_else(|| {
                    EditorError::not_found("entity_not_found", format!("no stage {key}"))
                })?;
            Ok((created, None))
        }
        ("route_stages", "replace") => {
            if route_row(conn, g, key).await?.is_none() {
                if created_in_set(conn, change_set_id, "route", key)
                    .await?
                    .is_some()
                {
                    return Ok((json!([]), None));
                }
                return Err(EditorError::not_found(
                    "entity_not_found",
                    format!("no route {key}"),
                ));
            }
            Ok((
                super::stages::route_stages_snapshot(conn, g, key).await?,
                None,
            ))
        }
        ("route_stops", "replace") => {
            if !route_in_set(conn, change_set_id, g, key).await? {
                // a route this set creates starts with no rows
                return Ok((json!([]), None));
            }
            // the rows in read shape (names and positions), as the diff shows
            // them; a stop order the route does not have yet has none
            let key = (key.to_string(), pattern_of(after));
            let rows = load_patterns_read_rows(conn, g, std::slice::from_ref(&key))
                .await?
                .remove(&key)
                .unwrap_or_default();
            Ok((json!(rows), None))
        }
        ("pattern", "update" | "delete") => {
            let pattern = pattern_of(after);
            if route_in_set(conn, change_set_id, g, key).await? {
                if let Some((row, version)) =
                    super::trips::pattern_json(conn, g, key, pattern).await?
                {
                    return Ok((row, Some(version)));
                }
            }
            if pattern_created_in_set(conn, change_set_id, key, pattern).await? {
                return Ok((json!({"pattern_key": pattern}), None));
            }
            Err(EditorError::not_found(
                "entity_not_found",
                format!("route {key} has no pattern {pattern}"),
            ))
        }
        ("timing_profile", "replace" | "delete") => {
            let (pattern, profile) = (pattern_of(after), after["profile_key"].as_i64());
            if !route_in_set(conn, change_set_id, g, key).await? {
                return Ok((Value::Null, None));
            }
            let live = match profile {
                Some(p) => super::trips::profile_read(conn, g, key, pattern, p as i32).await?,
                None => None,
            };
            match live {
                Some((row, version)) if op == "delete" => Ok((row, Some(version))),
                Some((row, _)) => Ok((row, None)),
                // a profile the set creates earlier is deleted with no base
                None => Ok((Value::Null, None)),
            }
        }
        ("route_trips", "replace") => {
            if !route_in_set(conn, change_set_id, g, key).await? {
                return Ok((json!([]), None));
            }
            Ok((
                json!(super::trips::route_trips_json(conn, g, key).await?),
                None,
            ))
        }
        ("service", "update" | "delete") => {
            if let Some(row) = super::trips::service_json(conn, g, key).await? {
                let version = row["row_version"].as_i64().map(|v| v as i32);
                return Ok((row, version));
            }
            let created = service_created_in_set(conn, change_set_id, key)
                .await?
                .ok_or_else(|| {
                    EditorError::not_found("entity_not_found", format!("no service {key}"))
                })?;
            Ok((created, None))
        }
        ("geofence", "update" | "delete") => {
            if let Some(row) = super::geofence::geofence_json(conn, g, key).await? {
                let version = row["row_version"].as_i64().map(|v| v as i32);
                return Ok((row, version));
            }
            let created = super::geofence::geofence_created_in_set(conn, change_set_id, key)
                .await?
                .ok_or_else(|| {
                    EditorError::not_found(
                        "entity_not_found",
                        format!("stop {key} has no geofence"),
                    )
                })?;
            Ok((created, None))
        }
        _ => Ok((Value::Null, None)),
    }
}

pub async fn add_change(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    change: NewChange,
) -> EditorResult<i64> {
    retry_transient(|| add_change_once(state, ctx, id, change.clone())).await
}

async fn add_change_once(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    change: NewChange,
) -> EditorResult<i64> {
    let mut tx = state.pool.begin().await?;
    lock_feed_of_set(&mut tx, id).await?;
    let set = load_set(&mut tx, id, true).await?;
    let change_id = add_change_to(&mut tx, ctx, &set, change).await?;
    tx.commit().await?;
    Ok(change_id)
}

/// Append one change to `set`, which the caller has locked, inside the caller's
/// transaction: the shape checks, a minted id, the defaults, the `before`
/// snapshot and base version, the row and its `change_added` audit. Everything
/// that adds a single change goes through here, so a change made for a review
/// (a merge, section 8.2) is exactly the change `POST /change-sets/{id}/changes`
/// would have stored.
pub async fn add_change_to(
    tx: &mut PgConnection,
    ctx: &Ctx,
    set: &ChangeSet,
    change: NewChange,
) -> EditorResult<i64> {
    let id = set.change_set_id;
    let NewChange {
        entity,
        op,
        entity_key,
        mut after,
        base_row_version,
    } = change;
    // which data source a feed is served from is an admin's call
    if entity == "feed_config" {
        ctx.require_admin()?;
    }
    let mut key = entity_key.trim().to_string();
    settle_create_key(&entity, &op, &mut key, &mut after);
    // a record file with no id of its own gets one; feed_info is the feed's
    if let Some(fspec) = super::records::spec_for(&entity) {
        match fspec.key() {
            Some(crate::gtfs::spec::Key::Feed) if key.is_empty() => key = set.gtfs_id.clone(),
            Some(crate::gtfs::spec::Key::Feed) if key != set.gtfs_id => {
                return Err(EditorError::bad_request(
                    "invalid_change",
                    format!(
                        "{entity}/{op}: entity_key must be the change set's feed, {}",
                        set.gtfs_id
                    ),
                )
                .with_details(json!({"code": "feed_mismatch"})));
            }
            Some(crate::gtfs::spec::Key::Minted { .. }) if op == "create" && key.is_empty() => {
                key = super::records::mint_row_id();
            }
            _ => {}
        }
    }
    // `&&` binds tighter than `||`: the two kinds of minting change go in their
    // own parentheses, or an id given by the caller stops being checked
    let mints = (matches!(entity.as_str(), "stop" | "stage") && op == "create")
        || (entity == "stage" && op == "split");
    let mint = mints && key.is_empty() && after.is_object();
    let invalid = |f: Finding| {
        EditorError::bad_request("invalid_change", f.message.clone())
            .with_details(json!({"code": f.code}))
    };
    if key.is_empty() && !mint {
        if create_id_field(&entity, &op).is_some() {
            // a create without an id anywhere: say what is wrong with `after`
            check_payload(&entity, &op, &key, &after).map_err(invalid)?;
        }
        return Err(EditorError::bad_request(
            "entity_key_required",
            "entity_key is required",
        ));
    }
    if !mint {
        check_payload(&entity, &op, &key, &after).map_err(invalid)?;
    }
    editable(set)?;
    if entity == "feed_config" && key != set.gtfs_id {
        return Err(EditorError::bad_request(
            "invalid_change",
            format!(
                "feed_config/update: entity_key must be the change set's feed, {}",
                set.gtfs_id
            ),
        )
        .with_details(json!({"code": "feed_mismatch"})));
    }
    if mint && entity == "stage" {
        key = super::stages::mint_stage_id(&mut *tx, &set.gtfs_id).await?;
        after["stage_id"] = json!(key);
        check_payload(&entity, &op, &key, &after).map_err(invalid)?;
    } else if mint {
        key = mint_stop_ids(&mut *tx, &set.gtfs_id, 1).await?.remove(0);
        after["stop_id"] = json!(key);
        check_payload(&entity, &op, &key, &after).map_err(invalid)?;
    }
    if entity == "route" && op == "create" {
        // defaults are written into the change, so a reviewer sees them
        if after["route_type"].is_null() {
            after["route_type"] = json!(3);
        }
        if after["agency_id"].is_null() {
            if let Some(agency) = usual_agency(&mut *tx, &set.gtfs_id).await? {
                after["agency_id"] = json!(agency);
            }
        }
    }
    // what a change leaves to the server is written into it, so a reviewer - and
    // every later change of the draft - sees it: new trips' ids, a new profile's
    // key (section 16.4)
    if entity == "route_trips" && op == "replace" {
        mint_missing_trip_ids(&mut *tx, &set.gtfs_id, &key, &mut after).await?;
    }
    if entity == "timing_profile" && op == "replace" && after["profile_key"].is_null() {
        let next =
            super::trips::next_profile_key(&mut *tx, id, &set.gtfs_id, &key, pattern_of(&after))
                .await?;
        after["profile_key"] = json!(next);
        after["base_hash"] = json!(super::trips::empty_hash());
    }
    if entity == "route" && op == "delete" {
        let others = other_route_changes(&load_changes(&mut *tx, id).await?, &key, 0);
        if !others.is_empty() {
            return Err(EditorError::conflict(
                "route_has_pending_changes",
                format!(
                    "change(s) {} in this set edit route {key}; remove them before deleting it",
                    others
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
            .with_details(json!({"change_ids": others})));
        }
    }
    let (before, live_version) =
        snapshot(&mut *tx, id, &set.gtfs_id, &entity, &op, &key, &mut after).await?;
    let base = base_row_version.or(live_version);
    let change_id: i64 = sqlx::query(
        "INSERT INTO gtfs_change (change_set_id, position, entity, entity_key, op, base_row_version, before, after, created_by) \
         VALUES ($1, (SELECT coalesce(max(position), 0) + 1 FROM gtfs_change WHERE change_set_id = $1), \
                 $2, $3, $4, $5, $6::jsonb, $7::jsonb, $8) RETURNING change_id",
    )
    .bind(id)
    .bind(&entity)
    .bind(&key)
    .bind(&op)
    .bind(base)
    .bind((!before.is_null()).then(|| before.to_string()))
    .bind((!after.is_null()).then(|| after.to_string()))
    .bind(ctx.user.user_id)
    .fetch_one(&mut *tx)
    .await?
    .try_get("change_id")?;
    sqlx::query("UPDATE gtfs_change_set SET updated_at = now() WHERE change_set_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_added",
        Some(&set.gtfs_id),
        Some(id),
        json!({"change_id": change_id, "entity": entity, "op": op, "entity_key": key}),
    )
    .await?;
    Ok(change_id)
}

/// Give every trip of a `route_trips` change that has no `trip_id` a new one.
pub(super) async fn mint_missing_trip_ids(
    conn: &mut PgConnection,
    g: &str,
    route_id: &str,
    after: &mut Value,
) -> EditorResult<()> {
    let Some(trips) = after["trips"].as_array_mut() else {
        return Ok(());
    };
    let unnamed: Vec<usize> = trips
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            t["trip_id"]
                .as_str()
                .map(str::trim)
                .is_none_or(str::is_empty)
        })
        .map(|(i, _)| i)
        .collect();
    if unnamed.is_empty() {
        return Ok(());
    }
    let ids = super::trips::mint_trip_ids(conn, g, route_id, unnamed.len()).await?;
    for (i, id) in unnamed.into_iter().zip(ids) {
        trips[i]["trip_id"] = json!(id);
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeUpdate {
    #[serde(default)]
    pub after: Value,
    #[serde(default)]
    pub base_row_version: Option<i32>,
}

pub async fn update_change(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    change_id: i64,
    update: ChangeUpdate,
) -> EditorResult<()> {
    retry_transient(|| update_change_once(state, ctx, id, change_id, update.clone())).await
}

async fn update_change_once(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    change_id: i64,
    update: ChangeUpdate,
) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    lock_feed_of_set(&mut tx, id).await?;
    let set = load_set(&mut tx, id, true).await?;
    editable(&set)?;
    let row = sqlx::query(
        "SELECT entity, op, entity_key, after::text AS after FROM gtfs_change WHERE change_set_id = $1 AND change_id = $2",
    )
    .bind(id)
    .bind(change_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| EditorError::not_found("change_not_found", "no such change in this set"))?;
    let (entity, op, key): (String, String, String) = (
        row.try_get("entity")?,
        row.try_get("op")?,
        row.try_get("entity_key")?,
    );
    if entity == "feed_config" {
        ctx.require_admin()?;
    }
    let mut update = update;
    // a create's id is fixed once the change exists; a merge keeps the kept
    // stop's version it was made against unless it names another stop
    let mut fixed_key = key.clone();
    settle_create_key(&entity, &op, &mut fixed_key, &mut update.after);
    let into_field = if entity == "station" {
        "into_station_id"
    } else {
        "into_stop_id"
    };
    if (entity == "stop" || entity == "station")
        && op == "merge"
        && update.after["into_row_version"].is_null()
    {
        let old: Value = json_col(&row, "after")?;
        let into = update.after[into_field].as_str().map(str::trim);
        let version = if old[into_field].as_str().map(str::trim) == into {
            old["into_row_version"].as_i64()
        } else {
            match into {
                Some(into) => live_row_version(&mut tx, "gtfs_stop", "stop_id", &set.gtfs_id, into)
                    .await?
                    .map(i64::from),
                None => None,
            }
        };
        if let (Some(m), Some(v)) = (update.after.as_object_mut(), version) {
            m.insert("into_row_version".into(), json!(v));
        }
    }
    // new trips get ids; a profile keeps the key it was added under
    if entity == "route_trips" && op == "replace" {
        mint_missing_trip_ids(&mut tx, &set.gtfs_id, &key, &mut update.after).await?;
    }
    if entity == "timing_profile" && op == "replace" && update.after["profile_key"].is_null() {
        let old: Value = json_col(&row, "after")?;
        if let Some(m) = update.after.as_object_mut() {
            m.insert("profile_key".into(), old["profile_key"].clone());
            if !m.contains_key("base_hash") {
                m.insert("base_hash".into(), old["base_hash"].clone());
            }
        }
    }
    // a change made for a coordinate review stays that review's
    super::position_reviews::keep_review_link(&json_col(&row, "after")?, &mut update.after)
        .map_err(|why| {
            EditorError::bad_request("invalid_change", why)
                .with_details(json!({"code": "position_review_mismatch"}))
        })?;
    check_payload(&entity, &op, &key, &update.after).map_err(|f| {
        EditorError::bad_request("invalid_change", f.message.clone())
            .with_details(json!({"code": f.code}))
    })?;
    sqlx::query(
        "UPDATE gtfs_change SET after = $3::jsonb, base_row_version = coalesce($4, base_row_version) \
         WHERE change_set_id = $1 AND change_id = $2",
    )
    .bind(id)
    .bind(change_id)
    .bind((!update.after.is_null()).then(|| update.after.to_string()))
    .bind(update.base_row_version)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE gtfs_change_set SET updated_at = now() WHERE change_set_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_updated",
        Some(&set.gtfs_id),
        Some(id),
        json!({"change_id": change_id}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn delete_change(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    change_id: i64,
) -> EditorResult<()> {
    retry_transient(|| delete_change_once(state, ctx, id, change_id)).await
}

async fn delete_change_once(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    change_id: i64,
) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    lock_feed_of_set(&mut tx, id).await?;
    let set = load_set(&mut tx, id, true).await?;
    editable(&set)?;
    let removed = sqlx::query(
        "DELETE FROM gtfs_change WHERE change_set_id = $1 AND change_id = $2 \
         RETURNING entity, op, entity_key, after->>'position_review_id' AS position_review_id",
    )
    .bind(id)
    .bind(change_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| EditorError::not_found("change_not_found", "no such change in this set"))?;
    let removed = super::position_reviews::RemovedChange {
        change_id,
        entity: removed.try_get("entity")?,
        op: removed.try_get("op")?,
        entity_key: removed.try_get("entity_key")?,
        position_review_id: removed
            .try_get::<Option<String>, _>("position_review_id")?
            .and_then(|v| v.parse().ok()),
    };
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_removed",
        Some(&set.gtfs_id),
        Some(id),
        json!({"change_id": change_id}),
    )
    .await?;
    super::proposals::return_to_pending(
        &mut tx,
        ctx,
        &set.gtfs_id,
        id,
        Some(change_id),
        "change_removed",
    )
    .await?;
    super::position_reviews::change_removed(&mut tx, ctx, &set.gtfs_id, id, &removed).await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------- transitions

pub async fn submit(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<()> {
    retry_transient(|| submit_once(state, ctx, id)).await
}

async fn submit_once(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    lock_feed_of_set(&mut tx, id).await?;
    submit_in(&mut tx, ctx, id).await?;
    tx.commit().await?;
    Ok(())
}

/// Submit one set inside a transaction the caller owns: the whole of a submit
/// but the locking and the commit, so [`submit_many`] can do several in one.
async fn submit_in(tx: &mut PgConnection, ctx: &Ctx, id: Uuid) -> EditorResult<()> {
    let mut tx = tx;
    let set = load_set(&mut tx, id, true).await?;
    editable(&set)?;
    let changes = load_changes_to_apply(&mut tx, id).await?;
    if changes.is_empty() {
        return Err(EditorError::bad_request(
            "change_set_empty",
            "add a change before submitting",
        ));
    }
    sqlx::query("SAVEPOINT editor_submit")
        .execute(&mut *tx)
        .await?;
    let ev = evaluate(&mut tx, &set.gtfs_id, &changes, &ctx.user.email).await?;
    sqlx::query("ROLLBACK TO SAVEPOINT editor_submit")
        .execute(&mut *tx)
        .await?;
    if !ev.conflicts.is_empty() {
        return Err(EditorError::conflict(
            "change_set_conflicts",
            "the live data changed since these edits were made",
        )
        .with_details(json!({"conflicts": ev.conflicts, "validation": ev.validation})));
    }
    if ev.has_errors() {
        return Err(EditorError::bad_request(
            "validation_failed",
            "fix the errors before submitting",
        )
        .with_details(json!({"validation": ev.validation})));
    }
    sqlx::query(
        "UPDATE gtfs_change_set SET status = 'submitted', submitted_by = $2, submitted_at = now(), \
            reviewed_by = NULL, reviewed_at = NULL, review_comment = NULL, self_approved = false \
         WHERE change_set_id = $1 AND status = 'draft'",
    )
    .bind(id)
    .bind(ctx.user.user_id)
    .execute(&mut *tx)
    .await?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_set_submitted",
        Some(&set.gtfs_id),
        Some(id),
        json!({"changes": changes.len(), "warnings": ev.validation.len()}),
    )
    .await?;
    Ok(())
}

/// Submit several drafts of feed `g` in one transaction and one request. The
/// same rules as [`submit`] for each; one that cannot be submitted is reported
/// in `failed`, rolled back to its own savepoint, and the rest are submitted.
///
/// A batch is one call rather than one per draft because the dashboard submits
/// the drafts somebody has ticked, and half of them going through on a dropped
/// connection is worse than none.
pub async fn submit_many(
    state: &EditorState,
    ctx: &Ctx,
    g: &str,
    ids: &[Uuid],
) -> EditorResult<Value> {
    let ids = batch_ids(ids)?;
    retry_transient(|| async {
        let ids = ids.clone();
        let mut tx = state.pool.begin().await?;
        // the same lock order as a single submit, taken once for the feed
        lock_feed(&mut tx, g).await?;
        let (mut submitted, mut failed) = (Vec::new(), Vec::new());
        for &id in &ids {
            begin_set(&mut tx).await?;
            let out = async {
                let found = sqlx::query(
                    "SELECT 1 FROM gtfs_change_set WHERE change_set_id = $1 AND gtfs_id = $2",
                )
                .bind(id)
                .bind(g)
                .fetch_optional(&mut *tx)
                .await?;
                if found.is_none() {
                    return Err(EditorError::not_found(
                        "change_set_not_found",
                        format!("no change set {id} on feed {g}"),
                    ));
                }
                submit_in(&mut tx, ctx, id).await
            }
            .await;
            match settle_set(&mut tx, out).await? {
                None => submitted.push(id),
                Some(e) => failed.push(batch_failure(id, "submit", false, &e)),
            }
        }
        tx.commit().await?;
        Ok(json!({"submitted": submitted, "failed": failed}))
    })
    .await
}

/// Maker-checker, enforced here as well as by the table's CHECK: nobody reviews
/// or commits a set they submitted, whatever their role - except an admin who
/// says so explicitly ([`review`]'s `self_approve`), which marks the set
/// `self_approved` and lets that admin commit it too. `details.can_self_approve`
/// tells the dashboard whether that override is open to the caller.
fn own_change_set(can_self_approve: bool) -> EditorError {
    EditorError::forbidden(
        "own_change_set",
        "a change set must be reviewed by someone other than the person who submitted it",
    )
    .with_details(json!({"can_self_approve": can_self_approve}))
}

pub async fn review(
    state: &EditorState,
    ctx: &Ctx,
    id: Uuid,
    approve: bool,
    comment: Option<&str>,
    self_approve: bool,
) -> EditorResult<()> {
    let comment = comment.map(str::trim).filter(|c| !c.is_empty());
    if !approve && comment.is_none() {
        return Err(EditorError::bad_request(
            "comment_required",
            "say why the change set is rejected",
        ));
    }
    let mut tx = state.pool.begin().await?;
    review_in(&mut tx, ctx, id, approve, comment, self_approve).await?;
    tx.commit().await?;
    Ok(())
}

/// [`review`] inside the caller's transaction; `comment` is already trimmed.
async fn review_in(
    conn: &mut PgConnection,
    ctx: &Ctx,
    id: Uuid,
    approve: bool,
    comment: Option<&str>,
    self_approve: bool,
) -> EditorResult<()> {
    let set = load_set(conn, id, true).await?;
    if set.status != "submitted" {
        return Err(EditorError::conflict(
            "change_set_not_submitted",
            format!("the change set is {}", set.status),
        ));
    }
    // the override is an approval, by an admin, asked for in so many words; on
    // someone else's set the flag means nothing
    let own = set.submitted_by == Some(ctx.user.user_id);
    let may_override = approve && ctx.is_admin();
    if own && !(may_override && self_approve) {
        return Err(own_change_set(may_override));
    }
    sqlx::query(
        "UPDATE gtfs_change_set SET status = $2, reviewed_by = $3, reviewed_at = now(), review_comment = $4, \
            self_approved = $5 \
         WHERE change_set_id = $1",
    )
    .bind(id)
    .bind(if approve { "approved" } else { "rejected" })
    .bind(ctx.user.user_id)
    .bind(comment)
    .bind(own)
    .execute(&mut *conn)
    .await?;
    let (action, detail) = match (approve, own) {
        (true, true) => (
            "change_set_self_approved",
            json!({
                "submitted_by": set.submitted_by,
                "submitted_by_email": set.json["submitted_by_email"],
                "comment": comment,
            }),
        ),
        (true, false) => ("change_set_approved", json!({"comment": comment})),
        (false, _) => ("change_set_rejected", json!({"comment": comment})),
    };
    auth::audit(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        action,
        Some(&set.gtfs_id),
        Some(id),
        detail,
    )
    .await?;
    Ok(())
}

pub async fn reopen(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    let set = load_set(&mut tx, id, true).await?;
    if !matches!(set.status.as_str(), "submitted" | "rejected" | "approved") {
        return Err(EditorError::conflict(
            "cannot_reopen",
            format!("a {} change set cannot be reopened", set.status),
        ));
    }
    let is_author =
        set.created_by == ctx.user.user_id || set.submitted_by == Some(ctx.user.user_id);
    if !is_author && !ctx.is_admin() {
        return Err(EditorError::forbidden(
            "not_author",
            "only its author or an admin can reopen a change set",
        ));
    }
    sqlx::query(
        "UPDATE gtfs_change_set SET status = 'draft', submitted_by = NULL, submitted_at = NULL, \
            reviewed_by = NULL, reviewed_at = NULL, self_approved = false WHERE change_set_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_set_reopened",
        Some(&set.gtfs_id),
        Some(id),
        json!({"from": set.status}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn discard(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    let set = load_set(&mut tx, id, true).await?;
    if matches!(set.status.as_str(), "committed" | "discarded") {
        return Err(EditorError::conflict(
            "cannot_discard",
            format!("a {} change set cannot be discarded", set.status),
        ));
    }
    if set.created_by != ctx.user.user_id && !ctx.is_admin() {
        return Err(EditorError::forbidden(
            "not_author",
            "only its author or an admin can discard a change set",
        ));
    }
    sqlx::query("UPDATE gtfs_change_set SET status = 'discarded' WHERE change_set_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_set_discarded",
        Some(&set.gtfs_id),
        Some(id),
        json!({"from": set.status}),
    )
    .await?;
    super::proposals::return_to_pending(
        &mut tx,
        ctx,
        &set.gtfs_id,
        id,
        None,
        "change_set_discarded",
    )
    .await?;
    super::position_reviews::draft_discarded(&mut tx, ctx, &set.gtfs_id, id).await?;
    tx.commit().await?;
    Ok(())
}

/// Apply an approved set. One transaction: lock the feed, check every change
/// against the live rows, apply, bump the feed version, record it. Any conflict
/// or error rolls everything back - so a retry after a serialization failure
/// starts from nothing.
pub async fn commit(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<Value> {
    retry_transient(|| commit_once(state, ctx, id)).await
}

async fn commit_once(state: &EditorState, ctx: &Ctx, id: Uuid) -> EditorResult<Value> {
    let mut tx = state.pool.begin().await?;
    // the feed's advisory lock first (every replay of the feed queues on it),
    // then its row, then the set: every commit on a feed takes locks in this order
    let gtfs_id = lock_feed_of_set(&mut tx, id).await?;
    let version = next_feed_version(&mut tx, &gtfs_id).await?;
    commit_in(&mut tx, ctx, &gtfs_id, id, version).await?;
    set_feed_version(&mut tx, &gtfs_id, version).await?;
    tx.commit().await?;
    Ok(json!({"change_set_id": id, "status": "committed", "feed_version": version}))
}

/// Lock the feed's row and say which version the next commit goes live as. The
/// caller holds the feed's advisory lock, and moves the version with
/// [`set_feed_version`] only once something is committed.
async fn next_feed_version(conn: &mut PgConnection, gtfs_id: &str) -> EditorResult<i64> {
    let current: i64 = sqlx::query("SELECT version FROM gtfs_feed WHERE gtfs_id = $1 FOR UPDATE")
        .bind(gtfs_id)
        .fetch_one(&mut *conn)
        .await?
        .try_get("version")?;
    Ok(current + 1)
}

/// The feed's one version bump: every pod reloads on it, and every webhook
/// (the Jenkins build among them) fires once for it.
async fn set_feed_version(
    conn: &mut PgConnection,
    gtfs_id: &str,
    version: i64,
) -> EditorResult<()> {
    sqlx::query("UPDATE gtfs_feed SET version = $2 WHERE gtfs_id = $1")
        .bind(gtfs_id)
        .bind(version)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Apply one approved set of feed `gtfs_id` inside the caller's transaction,
/// which holds the feed's lock and row; the set goes live as `version`. A
/// conflict or error leaves the changes applied: the caller rolls back.
async fn commit_in(
    conn: &mut PgConnection,
    ctx: &Ctx,
    gtfs_id: &str,
    id: Uuid,
    version: i64,
) -> EditorResult<()> {
    let set = load_set(conn, id, true).await?;
    if set.gtfs_id != gtfs_id {
        return Err(EditorError::not_found(
            "change_set_not_found",
            "no such change set",
        ));
    }
    if set.status != "approved" {
        return Err(EditorError::conflict(
            "change_set_not_approved",
            format!(
                "the change set is {}; only an approved set can be committed",
                set.status
            ),
        ));
    }
    // maker-checker covers commit too: whoever submitted cannot put it live,
    // unless they are the admin who approved it themselves
    if set.submitted_by == Some(ctx.user.user_id) && !(set.self_approved && ctx.is_admin()) {
        return Err(own_change_set(false));
    }
    let changes = load_changes_to_apply(conn, id).await?;
    let ev = evaluate(conn, gtfs_id, &changes, &ctx.user.email).await?;
    if !ev.conflicts.is_empty() {
        return Err(EditorError::conflict(
            "change_set_conflicts",
            "the live data changed since this set was made; reopen it and rebase the edits",
        )
        .with_details(json!({"conflicts": ev.conflicts})));
    }
    if ev.has_errors() {
        return Err(EditorError::bad_request(
            "validation_failed",
            "the change set no longer applies cleanly",
        )
        .with_details(json!({"validation": ev.validation})));
    }
    sqlx::query(
        "UPDATE gtfs_change_set SET status = 'committed', committed_by = $2, committed_at = now(), \
            committed_version = $3 WHERE change_set_id = $1",
    )
    .bind(id)
    .bind(ctx.user.user_id)
    .bind(version)
    .execute(&mut *conn)
    .await?;
    let summary: Vec<Value> = changes
        .iter()
        .take(200)
        .map(|c| json!([c.entity, c.op, c.entity_key]))
        .collect();
    auth::audit(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "change_set_committed",
        Some(gtfs_id),
        Some(id),
        json!({
            "feed_version": version, "changes": changes.len(), "applied": summary,
            "self_approved": set.self_approved,
        }),
    )
    .await?;
    // a stage merged away or deleted has nothing left to review: its open
    // review closes with the draft that took it away (section 19.1)
    if changes
        .iter()
        .any(|c| c.entity == "stage" && matches!(c.op.as_str(), "merge" | "delete"))
    {
        let closed = super::stage_reviews::close_settled(
            conn,
            gtfs_id,
            id,
            set.json["title"].as_str().unwrap_or("untitled"),
            set.created_by,
        )
        .await?;
        auth::audit_many(
            &mut *conn,
            Some(ctx.user.user_id),
            Some(&ctx.user.email),
            "stage_review_closed",
            Some(gtfs_id),
            Some(id),
            &closed,
        )
        .await?;
    }
    auth::audit_many(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "stop_merged",
        Some(gtfs_id),
        Some(id),
        &ev.merges,
    )
    .await?;
    auth::audit_many(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "station_merged",
        Some(gtfs_id),
        Some(id),
        &ev.station_merges,
    )
    .await?;
    let switched: Vec<Value> = ev
        .feed_configs
        .iter()
        .cloned()
        .map(|mut d| {
            d["change_set_id"] = json!(id);
            d
        })
        .collect();
    auth::audit_many(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "feed_data_source_changed",
        Some(gtfs_id),
        Some(id),
        &switched,
    )
    .await?;
    let settings: Vec<Value> = ev
        .feed_settings
        .iter()
        .cloned()
        .map(|mut d| {
            d["change_set_id"] = json!(id);
            d
        })
        .collect();
    auth::audit_many(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "feed_config_changed",
        Some(gtfs_id),
        Some(id),
        &settings,
    )
    .await?;
    super::proposals::mark_committed(conn, ctx, gtfs_id, id, version).await?;
    super::position_reviews::mark_committed(conn, ctx, gtfs_id, id, version).await?;
    Ok(())
}

// ---------------------------------------------------------------- several sets at once

/// The most sets one batch call takes: a page of the drafts list.
const BATCH_MAX: usize = 100;

/// Several sets of feed `g`, as a batch call names them: in order, each once.
fn batch_ids(ids: &[Uuid]) -> EditorResult<Vec<Uuid>> {
    let mut seen = HashSet::new();
    let ids: Vec<Uuid> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
    if ids.is_empty() {
        return Err(EditorError::bad_request(
            "no_change_sets",
            "name at least one change set",
        ));
    }
    if ids.len() > BATCH_MAX {
        return Err(EditorError::bad_request(
            "too_many_change_sets",
            format!("at most {BATCH_MAX} change sets at once"),
        ));
    }
    Ok(ids)
}

/// Each set's step in a batch runs in a savepoint of the batch's transaction,
/// opened here and closed by [`settle_set`].
async fn begin_set(conn: &mut PgConnection) -> EditorResult<()> {
    sqlx::query("SAVEPOINT batch_set")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Close [`begin_set`]'s savepoint on how the step went: a set that failed is
/// rolled back alone and handed back to report, and the rest carry on. A
/// serialization failure is not the set's fault and fails the whole batch, so
/// [`retry_transient`] runs it again from nothing.
async fn settle_set(
    conn: &mut PgConnection,
    out: EditorResult<()>,
) -> EditorResult<Option<EditorError>> {
    match out {
        Ok(()) => {
            sqlx::query("RELEASE SAVEPOINT batch_set")
                .execute(&mut *conn)
                .await?;
            Ok(None)
        }
        Err(e) if e.code == super::feed_lock::TRY_AGAIN => Err(e),
        Err(e) => {
            sqlx::query("ROLLBACK TO SAVEPOINT batch_set")
                .execute(&mut *conn)
                .await?;
            sqlx::query("RELEASE SAVEPOINT batch_set")
                .execute(&mut *conn)
                .await?;
            Ok(Some(e))
        }
    }
}

fn batch_failure(id: Uuid, stage: &str, approved: bool, e: &EditorError) -> Value {
    json!({
        "change_set_id": id, "stage": stage, "approved": approved,
        "error": {"code": e.code, "message": e.message, "details": e.details},
    })
}

/// Approve several submitted sets of feed `g` in one transaction. The same
/// rules as [`review`] for each; `self_approve` is an admin's override for the
/// ones they submitted and means nothing on the others. A set that cannot be
/// approved is reported in `failed` and the rest are approved.
pub async fn approve_many(
    state: &EditorState,
    ctx: &Ctx,
    g: &str,
    ids: &[Uuid],
    comment: Option<&str>,
    self_approve: bool,
) -> EditorResult<Value> {
    let ids = batch_ids(ids)?;
    let comment = comment.map(str::trim).filter(|c| !c.is_empty());
    retry_transient(|| async {
        let mut tx = state.pool.begin().await?;
        let (mut approved, mut failed) = (Vec::new(), Vec::new());
        for &id in &ids {
            begin_set(&mut tx).await?;
            let out = approve_in(&mut tx, ctx, g, id, comment, self_approve).await;
            let err = settle_set(&mut tx, out).await?;
            match err {
                None => approved.push(id),
                Some(e) => failed.push(batch_failure(id, "approve", false, &e)),
            }
        }
        tx.commit().await?;
        Ok(json!({"approved": approved, "failed": failed}))
    })
    .await
}

/// Commit several sets of feed `g` in one transaction, as **one** feed version:
/// pods reload once and every webhook fires once, however many sets go live.
/// Each is applied on top of the ones before it, in the order given, and checked
/// against the live rows just as [`commit`] does. With `approve`, submitted sets
/// are approved first ([`review`]'s rules, `self_approve` as in
/// [`approve_many`]); one that is approved but then cannot be committed stays
/// approved. A set that fails is reported in `failed` and the rest go live.
/// `feed_version` is null when none did.
pub async fn commit_many(
    state: &EditorState,
    ctx: &Ctx,
    g: &str,
    ids: &[Uuid],
    approve: bool,
    self_approve: bool,
) -> EditorResult<Value> {
    let ids = batch_ids(ids)?;
    retry_transient(|| async {
        let mut tx = state.pool.begin().await?;
        // the same lock order as a single commit: the feed's advisory lock, its
        // row, then each set
        lock_feed(&mut tx, g).await?;
        let version = next_feed_version(&mut tx, g).await?;
        let (mut committed, mut failed) = (Vec::new(), Vec::new());
        for &id in &ids {
            if approve {
                begin_set(&mut tx).await?;
                let out = approve_in(&mut tx, ctx, g, id, None, self_approve).await;
                let err = settle_set(&mut tx, out).await?;
                if let Some(e) = err {
                    failed.push(batch_failure(id, "approve", false, &e));
                    continue;
                }
            }
            begin_set(&mut tx).await?;
            let out = commit_in(&mut tx, ctx, g, id, version).await;
            let err = settle_set(&mut tx, out).await?;
            match err {
                None => committed.push(id),
                Some(e) => failed.push(batch_failure(id, "commit", approve, &e)),
            }
        }
        if !committed.is_empty() {
            set_feed_version(&mut tx, g, version).await?;
        }
        tx.commit().await?;
        Ok(json!({
            "committed": committed, "failed": failed,
            "feed_version": if committed.is_empty() { Value::Null } else { json!(version) },
        }))
    })
    .await
}

/// Approve set `id` of feed `g`, one of a batch authorised on the feed: a set
/// of another feed is 404, as if it did not exist.
async fn approve_in(
    conn: &mut PgConnection,
    ctx: &Ctx,
    g: &str,
    id: Uuid,
    comment: Option<&str>,
    self_approve: bool,
) -> EditorResult<()> {
    let found =
        sqlx::query("SELECT 1 FROM gtfs_change_set WHERE change_set_id = $1 AND gtfs_id = $2")
            .bind(id)
            .bind(g)
            .fetch_optional(&mut *conn)
            .await?;
    if found.is_none() {
        return Err(EditorError::not_found(
            "change_set_not_found",
            "no such change set",
        ));
    }
    review_in(conn, ctx, id, true, comment, self_approve).await
}

// ---------------------------------------------------------------- audit

pub async fn audit_list(
    state: &EditorState,
    gtfs_id: &str,
    change_set: Option<Uuid>,
    page: &Page,
) -> EditorResult<Value> {
    let rows = sqlx::query(
        "SELECT audit_id, at, actor, actor_email, action, gtfs_id, change_set_id, detail::text AS detail \
         FROM gtfs_audit_log WHERE gtfs_id = $1 AND ($2::uuid IS NULL OR change_set_id = $2) \
         ORDER BY at DESC, audit_id DESC LIMIT $3 OFFSET $4",
    )
    .bind(gtfs_id)
    .bind(change_set)
    .bind(page.limit + 1)
    .bind(page.offset)
    .fetch_all(&state.pool)
    .await?;
    let items = rows
        .iter()
        .map(|r| -> Result<Value, sqlx::Error> {
            Ok(json!({
                "audit_id": r.try_get::<i64, _>("audit_id")?,
                "at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("at")?,
                "actor": r.try_get::<Option<Uuid>, _>("actor")?,
                "actor_email": r.try_get::<Option<String>, _>("actor_email")?,
                "action": r.try_get::<String, _>("action")?,
                "gtfs_id": r.try_get::<Option<String>, _>("gtfs_id")?,
                "change_set_id": r.try_get::<Option<Uuid>, _>("change_set_id")?,
                "detail": json_col(r, "detail")?,
            }))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(page.wrap(items))
}

// ---------------------------------------------------------------- users

/// Users as `GET /users` lists them (docs/gtfs-editor.md section 15): the
/// account, its kind, and every grant it holds with who gave it and when.
/// `only` narrows it to one user.
async fn user_items(pool: &sqlx::PgPool, only: Option<Uuid>) -> EditorResult<Vec<Value>> {
    let grants = sqlx::query(
        "SELECT a.user_id, a.gtfs_id::text AS gtfs_id, a.role, g.email AS granted_by_email, a.granted_at \
         FROM gtfs_editor_feed_access a LEFT JOIN gtfs_editor_user g ON g.user_id = a.granted_by \
         WHERE $1::uuid IS NULL OR a.user_id = $1 ORDER BY a.gtfs_id",
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    let mut feeds: HashMap<Uuid, Vec<Value>> = HashMap::new();
    for r in &grants {
        feeds.entry(r.try_get("user_id")?).or_default().push(json!({
            "gtfs_id": r.try_get::<String, _>("gtfs_id")?,
            "role": r.try_get::<String, _>("role")?,
            "granted_by_email": r.try_get::<Option<String>, _>("granted_by_email")?,
            "granted_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("granted_at")?,
        }));
    }
    let rows = sqlx::query(
        "SELECT user_id, email, display_name, role, kind, status, totp_enabled, created_at, last_login_at \
         FROM gtfs_editor_user WHERE $1::uuid IS NULL OR user_id = $1 ORDER BY lower(email)",
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| -> EditorResult<Value> {
            let user_id: Uuid = r.try_get("user_id")?;
            let role: String = r.try_get("role")?;
            Ok(json!({
                "user_id": user_id,
                "email": r.try_get::<String, _>("email")?,
                "display_name": r.try_get::<Option<String>, _>("display_name")?,
                "is_admin": role == "admin",
                "role": role,
                "kind": r.try_get::<String, _>("kind")?,
                "status": r.try_get::<String, _>("status")?,
                "totp_enabled": r.try_get::<bool, _>("totp_enabled")?,
                "created_at": r.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")?,
                "last_login_at": r.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_login_at")?,
                "feeds": feeds.remove(&user_id).unwrap_or_default(),
            }))
        })
        .collect()
}

pub async fn users(state: &EditorState) -> EditorResult<Value> {
    Ok(json!({"items": user_items(&state.pool, None).await?, "next_cursor": null}))
}

/// One user in the `GET /users` shape: what creating a user, changing one and
/// granting or revoking a feed answer with.
pub async fn user_item(state: &EditorState, user_id: Uuid) -> EditorResult<Value> {
    user_items(&state.pool, Some(user_id))
        .await?
        .into_iter()
        .next()
        .ok_or_else(user_not_found)
}

fn user_not_found() -> EditorError {
    EditorError::not_found("user_not_found", "no such user")
}

/// The feeds `GET /auth/me` lists, which the dashboard's feed switcher offers:
/// every feed as `admin` for an admin, else each feed granted, at its role.
pub async fn my_feeds(state: &EditorState, user: &auth::User) -> EditorResult<Value> {
    let rows =
        sqlx::query("SELECT gtfs_id, display_name, use_stages FROM gtfs_feed ORDER BY gtfs_id")
            .fetch_all(&state.pool)
            .await?;
    let mut out = Vec::new();
    for r in &rows {
        let gtfs_id: String = r.try_get("gtfs_id")?;
        let role = if user.is_admin() {
            auth::Role::Admin
        } else {
            match user.grants.get(&gtfs_id) {
                Some(role) => *role,
                None => continue,
            }
        };
        // what the feed's GPS offers (section 17): the days a suggested line
        // looks back over, and how far back a day's trips go; null without
        let gps = state
            .gps_line
            .as_ref()
            .filter(|gps| gps.serves(&gtfs_id))
            .map(|gps| {
                json!({
                    "days": gps.settings.days,
                    "trips_days": super::gps_line::TRIPS_LOOKBACK_DAYS,
                })
            });
        out.push(json!({
            "gtfs_id": gtfs_id,
            "display_name": r.try_get::<String, _>("display_name")?,
            "role": role.as_str(),
            "gps": gps,
            // whether the feed is served from its stages: this is the list
            // the dashboard keeps, so it is what decides which pages it offers
            "use_stages": r.try_get::<bool, _>("use_stages")?,
        }));
    }
    Ok(json!(out))
}

/// `admin`, or the older `role` body it replaces: `role: "admin"` means an
/// admin, any other role a member. Both may be sent, but must agree.
fn admin_flag(admin: Option<bool>, role: Option<&str>) -> EditorResult<Option<bool>> {
    let by_role = match role {
        None => None,
        Some(r) => Some(
            auth::Role::parse(r).ok_or_else(|| {
                EditorError::bad_request(
                    "invalid_role",
                    "role is viewer, editor, approver or admin",
                )
            })? == auth::Role::Admin,
        ),
    };
    match (admin, by_role) {
        (Some(a), Some(r)) if a != r => Err(EditorError::bad_request(
            "invalid_role",
            "admin and role disagree; send admin alone",
        )),
        (a, r) => Ok(a.or(r)),
    }
}

/// A feed a user is let into when they are created.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewGrant {
    pub gtfs_id: String,
    pub role: String,
}

fn invalid_grant_role() -> EditorError {
    EditorError::bad_request(
        "invalid_role",
        "a feed's role is viewer, editor or approver; an admin has every feed",
    )
}

fn admin_has_all_feeds() -> EditorError {
    EditorError::bad_request(
        "admin_has_all_feeds",
        "an admin has every feed at every role; there is nothing to grant",
    )
}

async fn feed_exists(conn: &mut PgConnection, gtfs_id: &str) -> EditorResult<()> {
    feed_version(conn, gtfs_id)
        .await
        .map(|_| ())
        .map_err(|e| e.with_details(json!({"gtfs_id": gtfs_id})))
}

/// `feed_access_granted` / `_changed` / `_revoked`: one row per feed, carrying
/// the feed, so the feed's own history shows who was let in.
async fn audit_access(
    conn: &mut PgConnection,
    ctx: &Ctx,
    user_id: Uuid,
    email: &str,
    gtfs_id: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> EditorResult<()> {
    let action = match (before, after) {
        (None, _) => "feed_access_granted",
        (Some(_), Some(_)) => "feed_access_changed",
        (Some(_), None) => "feed_access_revoked",
    };
    auth::audit(
        &mut *conn,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        action,
        Some(gtfs_id),
        None,
        json!({"user_id": user_id, "email": email, "gtfs_id": gtfs_id,
               "role_before": before, "role_after": after}),
    )
    .await?;
    Ok(())
}

pub async fn create_user(
    state: &EditorState,
    ctx: &Ctx,
    email: &str,
    display_name: Option<&str>,
    admin: Option<bool>,
    role: Option<&str>,
    feeds: &[NewGrant],
) -> EditorResult<Value> {
    let email = email.trim().to_ascii_lowercase();
    if !email.contains('@') || email.len() > 254 {
        return Err(EditorError::bad_request(
            "invalid_email",
            "email is not valid",
        ));
    }
    let admin = admin_flag(admin, role)?.unwrap_or(false);
    if admin && !feeds.is_empty() {
        return Err(admin_has_all_feeds());
    }
    let mut seen = HashSet::new();
    for f in feeds {
        auth::Role::parse_grant(&f.role).ok_or_else(invalid_grant_role)?;
        if !seen.insert(f.gtfs_id.as_str()) {
            return Err(EditorError::bad_request(
                "duplicate_feed",
                format!("feed {} is listed twice", f.gtfs_id),
            ));
        }
    }
    // the column a member keeps is what an older image would read: the role the
    // old body named, else the least of them
    let stored = if admin {
        "admin"
    } else {
        role.filter(|r| auth::Role::parse_grant(r).is_some())
            .unwrap_or("viewer")
    };
    let mut tx = state.pool.begin().await?;
    for f in feeds {
        feed_exists(&mut tx, &f.gtfs_id).await?;
    }
    let row = sqlx::query(
        "INSERT INTO gtfs_editor_user (email, display_name, role) VALUES ($1, $2, $3) \
         ON CONFLICT DO NOTHING RETURNING user_id",
    )
    .bind(&email)
    .bind(display_name.map(str::trim).filter(|d| !d.is_empty()))
    .bind(stored)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        EditorError::conflict("user_exists", format!("{email} already has an account"))
    })?;
    let user_id: Uuid = row.try_get("user_id")?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "user_created",
        None,
        None,
        json!({"user_id": user_id, "email": email, "role": stored, "admin": admin}),
    )
    .await?;
    for f in feeds {
        sqlx::query(
            "INSERT INTO gtfs_editor_feed_access (user_id, gtfs_id, role, granted_by) VALUES ($1, $2, $3, $4)",
        )
        .bind(user_id)
        .bind(&f.gtfs_id)
        .bind(&f.role)
        .bind(ctx.user.user_id)
        .execute(&mut *tx)
        .await?;
        audit_access(
            &mut tx,
            ctx,
            user_id,
            &email,
            &f.gtfs_id,
            None,
            Some(&f.role),
        )
        .await?;
    }
    tx.commit().await?;
    user_item(state, user_id).await
}

pub async fn update_user(
    state: &EditorState,
    ctx: &Ctx,
    user_id: Uuid,
    admin: Option<bool>,
    role: Option<&str>,
    status: Option<&str>,
) -> EditorResult<()> {
    let admin = admin_flag(admin, role)?;
    if admin.is_none() && status.is_none() {
        return Err(EditorError::bad_request(
            "nothing_to_change",
            "send admin or status",
        ));
    }
    if let Some(s) = status {
        if !["active", "disabled"].contains(&s) {
            return Err(EditorError::bad_request(
                "invalid_status",
                "status is active or disabled",
            ));
        }
    }
    if user_id == ctx.user.user_id
        && (admin == Some(false) || status.is_some_and(|s| s != "active"))
    {
        return Err(EditorError::bad_request(
            "cannot_change_self",
            "an admin cannot demote or disable their own account",
        ));
    }
    let mut tx = state.pool.begin().await?;
    // the user's row is the lock every change of their access takes, so a grant
    // and a promotion of the same person never interleave
    let row =
        sqlx::query("SELECT email, role, kind FROM gtfs_editor_user WHERE user_id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(user_not_found)?;
    let email: String = row.try_get("email")?;
    let was_admin = row.try_get::<String, _>("role")? == "admin";
    if admin == Some(true) && row.try_get::<String, _>("kind")? == "system" {
        return Err(EditorError::bad_request(
            "system_account",
            "a system account cannot be an admin; grant it the feeds it works on",
        ));
    }
    let flipped = admin.is_some_and(|a| a != was_admin);
    // the column: admin, or for a member the role the old body named - else the
    // least of them for a demoted admin, and what it was for anyone else
    let column = match admin {
        Some(true) => Some("admin"),
        Some(false) => role
            .filter(|r| auth::Role::parse_grant(r).is_some())
            .or(was_admin.then_some("viewer")),
        None => None,
    };
    sqlx::query(
        "UPDATE gtfs_editor_user SET role = coalesce($2, role), status = coalesce($3, status) WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(column)
    .bind(status)
    .execute(&mut *tx)
    .await?;
    if status == Some("disabled") {
        sqlx::query("DELETE FROM gtfs_editor_session WHERE user_id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
    }
    if flipped {
        // an admin holds no grants: a new admin's are superseded, and a demoted
        // admin has none until an admin gives some
        let dropped = sqlx::query(
            "DELETE FROM gtfs_editor_feed_access WHERE user_id = $1 RETURNING gtfs_id::text AS gtfs_id, role",
        )
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        for r in &dropped {
            let (g, before): (String, String) = (r.try_get("gtfs_id")?, r.try_get("role")?);
            audit_access(&mut tx, ctx, user_id, &email, &g, Some(&before), None).await?;
        }
        auth::audit(
            &mut *tx,
            Some(ctx.user.user_id),
            Some(&ctx.user.email),
            "user_admin_changed",
            None,
            None,
            json!({"user_id": user_id, "email": email, "admin_before": was_admin,
                   "admin_after": admin}),
        )
        .await?;
    }
    if status.is_some() || (role.is_some() && !flipped) {
        auth::audit(
            &mut *tx,
            Some(ctx.user.user_id),
            Some(&ctx.user.email),
            "user_updated",
            None,
            None,
            json!({"user_id": user_id, "email": email,
                   "role": if flipped { None } else { role }, "status": status}),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `PUT /users/{user_id}/feeds/{gtfs_id}`: create or change a member's grant on
/// one feed. Setting the role a grant already has changes and audits nothing.
pub async fn set_feed_access(
    state: &EditorState,
    ctx: &Ctx,
    user_id: Uuid,
    gtfs_id: &str,
    role: &str,
) -> EditorResult<()> {
    auth::Role::parse_grant(role).ok_or_else(invalid_grant_role)?;
    let mut tx = state.pool.begin().await?;
    let user =
        sqlx::query("SELECT email, role FROM gtfs_editor_user WHERE user_id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(user_not_found)?;
    if user.try_get::<String, _>("role")? == "admin" {
        return Err(admin_has_all_feeds());
    }
    let email: String = user.try_get("email")?;
    feed_exists(&mut tx, gtfs_id).await?;
    let before: Option<String> =
        sqlx::query("SELECT role FROM gtfs_editor_feed_access WHERE user_id = $1 AND gtfs_id = $2")
            .bind(user_id)
            .bind(gtfs_id)
            .fetch_optional(&mut *tx)
            .await?
            .map(|r| r.try_get("role"))
            .transpose()?;
    if before.as_deref() == Some(role) {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO gtfs_editor_feed_access (user_id, gtfs_id, role, granted_by) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (user_id, gtfs_id) DO UPDATE SET role = EXCLUDED.role, \
           granted_by = EXCLUDED.granted_by, granted_at = now()",
    )
    .bind(user_id)
    .bind(gtfs_id)
    .bind(role)
    .bind(ctx.user.user_id)
    .execute(&mut *tx)
    .await?;
    audit_access(
        &mut tx,
        ctx,
        user_id,
        &email,
        gtfs_id,
        before.as_deref(),
        Some(role),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// `DELETE /users/{user_id}/feeds/{gtfs_id}`. The user's open drafts on the
/// feed stay, for others to finish or discard; their sessions are not ended -
/// the next request simply has no grant.
pub async fn revoke_feed_access(
    state: &EditorState,
    ctx: &Ctx,
    user_id: Uuid,
    gtfs_id: &str,
) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    let email: String =
        sqlx::query("SELECT email FROM gtfs_editor_user WHERE user_id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(user_not_found)?
            .try_get("email")?;
    let before: String = sqlx::query(
        "DELETE FROM gtfs_editor_feed_access WHERE user_id = $1 AND gtfs_id = $2 RETURNING role",
    )
    .bind(user_id)
    .bind(gtfs_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        EditorError::not_found(
            "grant_not_found",
            format!("{email} has no grant on feed {gtfs_id}"),
        )
    })?
    .try_get("role")?;
    audit_access(&mut tx, ctx, user_id, &email, gtfs_id, Some(&before), None).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn reset_totp(state: &EditorState, ctx: &Ctx, user_id: Uuid) -> EditorResult<()> {
    let mut tx = state.pool.begin().await?;
    let n = sqlx::query(
        "UPDATE gtfs_editor_user SET totp_secret_enc = NULL, totp_enabled = false, totp_last_step = NULL \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(EditorError::not_found("user_not_found", "no such user"));
    }
    sqlx::query("DELETE FROM gtfs_editor_session WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    auth::audit(
        &mut *tx,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        "user_totp_reset",
        None,
        None,
        json!({"user_id": user_id}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip_and_limits() {
        let p = Page::parse(Some(2), None).unwrap();
        let wrapped = p.wrap(vec![json!(1), json!(2), json!(3)]);
        assert_eq!(wrapped["items"].as_array().unwrap().len(), 2);
        let next = wrapped["next_cursor"].as_str().unwrap().to_string();
        let p2 = Page::parse(Some(2), Some(&next)).unwrap();
        assert_eq!(p2.offset, 2);
        assert!(p2.wrap(vec![json!(3)])["next_cursor"].is_null());
        assert!(Page::parse(Some(0), None).is_err());
        assert!(Page::parse(Some(501), None).is_err());
        assert!(Page::parse(None, Some("garbage!")).is_err());
    }

    #[test]
    fn like_patterns_escape_wildcards() {
        assert_eq!(like_pattern("50%_off"), "%50\\%\\_off%");
    }

    /// A deadlock inside a change's savepoint is the transaction's to retry,
    /// never the change's `database_rejected` finding; a constraint still is.
    #[test]
    fn a_deadlock_in_a_savepoint_is_a_retry_not_a_finding() {
        use super::super::feed_lock::{tests::db_error, TRY_AGAIN};
        let e = db_failure(db_error("40P01", "deadlock detected")).unwrap_err();
        assert_eq!((e.status.as_u16(), e.code), (503, TRY_AGAIN));
        let e = db_failure(db_error("40001", "could not serialize access")).unwrap_err();
        assert_eq!((e.status.as_u16(), e.code), (503, TRY_AGAIN));
        let f = db_failure(db_error("23503", "violates foreign key")).unwrap();
        assert_eq!(
            (f.code.as_str(), f.message.as_str()),
            ("foreign_key_violation", "violates foreign key")
        );
        let f = db_failure(db_error("22P02", "invalid input syntax")).unwrap();
        assert_eq!(f.code, "database_rejected");
    }

    #[test]
    fn a_new_routes_base_hash_is_the_hash_of_an_empty_list() {
        // documented in docs/gtfs-editor.md section 5
        assert_eq!(
            rows_hash(&[]),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
    }

    fn change(id: i64, entity: &str, op: &str, key: &str, after: Value) -> ChangeRow {
        ChangeRow {
            change_id: id,
            position: id as i32,
            entity: entity.into(),
            entity_key: key.into(),
            op: op.into(),
            base_row_version: None,
            before: Value::Null,
            after,
            created_by: Uuid::nil(),
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn stops_a_change_uses() {
        let c = change(
            1,
            "route_stops",
            "replace",
            "R1",
            json!({"base_rows_hash": "x", "rows": [
            {"stop_id": " B ", "stop_type": "NEW STOP", "stage_no": 1, "stage_name": "X"},
            {"stop_id": "A", "stop_type": "INTERMEDIATE STOP", "stage_no": 1, "stage_name": "X"},
            {"stop_type": "ROUTE CORRECTION", "stage_no": 1, "stage_name": "X"},
            {"stop_id": "B", "stop_type": "NEW STOP", "stage_no": 2, "stage_name": "Y"}]}),
        );
        assert_eq!(referenced_stops(&c), vec!["A", "B"]);
        let c = change(2, "stop", "merge", "A", json!({"into_stop_id": "B"}));
        assert_eq!(referenced_stops(&c), vec!["A", "B"]);
        let c = change(
            3,
            "station",
            "update",
            "S",
            json!({"members": [{"stop_id": "C"}]}),
        );
        // a station update uses its members and the station it edits, either of
        // which an earlier merge in the same draft may have retired
        assert_eq!(referenced_stops(&c), vec!["C", "S"]);
        let c = change(
            4,
            "station",
            "merge",
            "S1",
            json!({"into_station_id": "S2"}),
        );
        assert_eq!(referenced_stops(&c), vec!["S1", "S2"]);
        assert_eq!(
            referenced_stops(&change(5, "station", "delete", "S", Value::Null)),
            vec!["S"]
        );
        assert!(referenced_stops(&change(6, "stop", "create", "N", json!({}))).is_empty());
    }

    #[test]
    fn route_changes_that_block_a_delete() {
        let changes = vec![
            change(1, "route", "update", "R1", json!({"color": "#000000"})),
            change(2, "route_stops", "replace", "R2", json!({})),
            change(3, "route", "delete", "R1", Value::Null),
            change(4, "stop", "update", "R1", json!({"name": "x"})),
        ];
        assert_eq!(other_route_changes(&changes, "R1", 3), vec![1]);
        assert_eq!(other_route_changes(&changes, "R2", 0), vec![2]);
        assert!(other_route_changes(&changes, "R3", 0).is_empty());
    }

    #[test]
    fn rows_hash_is_order_sensitive() {
        let a = RouteRow {
            stop_id: Some("A".into()),
            stop_type: "NEW STOP".into(),
            stage_no: 1,
            stage_name: "X".into(),
            marker_id: None,
            marker_name: None,
            marker_lat: None,
            marker_lon: None,
            stop_name_override: None,
            provider_id: None,
            pickup_type: None,
            drop_off_type: None,
            timepoint: None,
            stop_headsign: None,
            ..Default::default()
        };
        let mut b = a.clone();
        b.stop_id = Some("B".into());
        assert_ne!(
            rows_hash(&[a.clone(), b.clone()]),
            rows_hash(&[b, a.clone()])
        );
        assert_eq!(rows_hash(std::slice::from_ref(&a)), rows_hash(&[a]));
    }
}
