//! Pure validation of editor changes. No database: the service layer supplies
//! the live state and turns these findings into per-change issues.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// The `gtfs_route_stop.stop_type` vocabulary, as its CHECK constraint spells
/// it (`db/gtfs_editor/0001_create_gtfs_editor.sql`). The operator's
/// `route_point_internal` uses a different vocabulary for the same idea -
/// STAGE STOP where this one says NEW STOP - and that one lives in
/// `services::operator::StopType`. Never mix the two.
pub const NEW_STOP: &str = "NEW STOP";
pub const INTERMEDIATE_STOP: &str = "INTERMEDIATE STOP";
pub const JUMP_STOP: &str = "JUMP STOP";
pub const ROUTE_CORRECTION: &str = "ROUTE CORRECTION";
pub const HIDDEN_STOP: &str = "HIDDEN STOP";

pub const STOP_TYPES: [&str; 5] = [
    NEW_STOP,
    INTERMEDIATE_STOP,
    JUMP_STOP,
    ROUTE_CORRECTION,
    HIDDEN_STOP,
];
/// Rows a passenger never boards at: shaping markers and fare-only jump stops.
pub const UNSERVED_TYPES: [&str; 3] = [ROUTE_CORRECTION, JUMP_STOP, HIDDEN_STOP];
/// Rows a GTFS build turns into stop_times - everything else is fare or
/// shaping data, never a place a bus stops.
pub const SERVED_STOP_TYPES: [&str; 2] = [NEW_STOP, INTERMEDIATE_STOP];

/// Whether a row is where its fare stage begins. This is what `isStageStop`
/// meant in the generator's `stop_headsign`; the column is where it lives.
pub fn is_stage_boundary(stop_type: &str) -> bool {
    stop_type == NEW_STOP
}

pub fn is_served_stop_type(stop_type: &str) -> bool {
    !UNSERVED_TYPES.contains(&stop_type)
}
/// Findings of [`check_route_rows`] about fares and stop order. Rows that break
/// only these can still be stored (no table constraint refuses them), so a draft
/// shows its stop list as drafted while the errors block submit and commit. The
/// other codes are row shapes the table refuses (a marker with a stop, a stop row
/// without one, an unknown stop type).
pub const ROUTE_RULE_CODES: [&str; 8] = [
    "fare_stage_mismatch",
    "first_stop_not_stage",
    "intermediate_before_stage",
    "route_empty",
    "stage_decreases",
    "stage_name_missing",
    "stop_repeated",
    "too_few_stops",
];

pub const MOVE_WARNING_METRES: f64 = 500.0;
/// A merge of stops further apart than this is a warning.
pub const MERGE_FAR_METRES: f64 = 150.0;
/// A merge of **stations** further apart than this is a warning. Looser than
/// [`MERGE_FAR_METRES`] on purpose: that one is about two kerbs, which are the
/// same place or they are not, while a station point is the centroid of its
/// platforms. `build_stations` already groups same-named stops within a 500 m
/// diameter (section 6), so two stations that are really one place have their
/// points inside that same 500 m - anything wider is a grouping the builder
/// deliberately did not make. See the doc's "Settled while implementing" note
/// for the measurement behind the number.
pub const STATION_MERGE_FAR_METRES: f64 = 500.0;
/// Longest platform label a stop may carry.
pub const PLATFORM_CODE_MAX_CHARS: usize = 120;
/// Longest description a stop or station may carry.
pub const DESCRIPTION_MAX_CHARS: usize = 500;
/// A station groups the stops of one place; fewer than this is not a station.
pub const STATION_MIN_MEMBERS: usize = 2;
/// Stop ids the server mints: `ed_` + 10 lower-case hex digits.
pub const MINTED_STOP_PREFIX: &str = "ed_";
/// What a `feed_config` change may set (sections 3 and 16.4).
pub const FEED_CONFIG_FIELDS: [&str; 7] = [
    "data_source",
    "trips_source",
    "default_run_s",
    "default_dwell_s",
    "schedule_sync",
    "sync_running_times",
    // whether the feed is served from its stages (migration 0027)
    "use_stages",
];
/// The two `gtfs_feed.data_source` values a `feed_config` change may set.
pub const DATA_SOURCES: [&str; 2] = ["db", "preprocessed"];
/// Where GIMS takes a feed's trips from (`gtfs_feed.trips_source`, section 16).
pub const TRIPS_SOURCES: [&str; 2] = ["preprocessed", "db"];
/// Which schedule sync proposes a feed's trips (`gtfs_feed.schedule_sync`).
pub const SCHEDULE_SYNCS: [&str; 2] = ["none", "mtc"];
/// Who owns a route's trips (`gtfs_route.schedule_source`).
pub const SCHEDULE_SOURCES: [&str; 2] = ["sync", "editor"];
/// The feed's default timing, bounded to what a stop could take: a run of a
/// second to an hour, a dwell of none to an hour.
pub const DEFAULT_RUN_RANGE: std::ops::RangeInclusive<i64> = 1..=3600;
pub const DEFAULT_DWELL_RANGE: std::ops::RangeInclusive<i64> = 0..=3600;

/// Why a station of `members` stops is too small to be one, if it is.
pub fn too_few_members(station_id: &str, members: usize) -> Option<String> {
    (members < STATION_MIN_MEMBERS).then(|| {
        format!(
            "a station groups at least two stops, and {station_id} would have {}",
            if members == 0 { "none" } else { "only one" }
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub level: Level,
    pub code: String,
    pub message: String,
    /// Identifies the finding independently of row positions, so a finding
    /// that already existed before an edit can be told apart from a new one.
    #[serde(skip)]
    pub key: String,
    /// The row a route-order finding is about (index into the rows checked).
    #[serde(skip)]
    pub row: Option<usize>,
}

impl Finding {
    pub fn error(code: &str, key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            level: Level::Error,
            code: code.to_string(),
            message: message.into(),
            key: key.into(),
            row: None,
        }
    }

    pub fn warning(code: &str, key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            level: Level::Warning,
            code: code.to_string(),
            message: message.into(),
            key: key.into(),
            row: None,
        }
    }

    pub fn at(mut self, row: usize) -> Self {
        self.row = Some(row);
        self
    }
}

/// One row of a route's stop order, as sent in a `route_stops` replace and as
/// stored in `gtfs_route_stop`.
///
/// The GTFS fields (section 16: boarding, and the row's own headsign) are left
/// out of the serialised row when unset, so the rows hash of every stop list
/// stored before they were read - the `base_rows_hash` a draft already carries -
/// is unchanged.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRow {
    #[serde(default)]
    pub stop_id: Option<String>,
    pub stop_type: String,
    pub stage_no: i32,
    pub stage_name: String,
    #[serde(default)]
    pub marker_id: Option<String>,
    #[serde(default)]
    pub marker_name: Option<String>,
    #[serde(default)]
    pub marker_lat: Option<f64>,
    #[serde(default)]
    pub marker_lon: Option<f64>,
    #[serde(default)]
    pub stop_name_override: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pickup_type: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_off_type: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timepoint: Option<i16>,
    /// GTFS `stop_headsign`, the row's own (section 1, "The headsign").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_headsign: Option<String>,
    /// The rest of a stop time besides its time (section 18): the feed's own
    /// `stop_sequence` (only when it numbers its stops otherwise than 1 to n),
    /// continuous stopping, the distance along the shape and the booking rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuous_pickup: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuous_drop_off: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_dist_traveled: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pickup_booking_rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_off_booking_rule_id: Option<String>,
}

impl RouteRow {
    pub fn is_marker(&self) -> bool {
        self.stop_type == ROUTE_CORRECTION
    }

    pub fn is_served(&self) -> bool {
        is_served_stop_type(&self.stop_type)
    }
}

/// Findings of [`check_route_rows`] about MTC's fare stages. A feed with no
/// fare stages (`gtfs_feed.headsign_source` other than `fare_stage`, section 16)
/// sends `stage_no` 0 and `stage_name` "" on every row, and is not held to them.
pub const FARE_STAGE_CODES: [&str; 5] = [
    "fare_stage_mismatch",
    "first_stop_not_stage",
    "intermediate_before_stage",
    "stage_decreases",
    "stage_name_missing",
];

/// Structure and fare rules of a route's full stop order, for a feed with fare
/// stages.
///
/// The fare invariant: an INTERMEDIATE STOP carries the stage number and name
/// of the stage it is in - opened by the NEW STOP before it, or by a JUMP STOP
/// with a stage of its own. A JUMP STOP (a stage the bus passes without
/// stopping) need not have a stage of its own: one carrying the stage it is in
/// opens nothing. A stop on the wrong side of a stage boundary changes what a
/// passenger is charged.
pub fn check_route_rows(rows: &[RouteRow]) -> Vec<Finding> {
    check_route_rows_for(rows, true)
}

/// [`check_route_rows`] for a feed that has fare stages or does not: without
/// them the [`FARE_STAGE_CODES`] rules do not apply, and a stop list is held
/// to its stops existing, not repeating, and being at least two.
pub fn check_route_rows_for(rows: &[RouteRow], fare_stages: bool) -> Vec<Finding> {
    check_route_rows_labelled(rows, fare_stages, &|i| format!("row {}", i + 1))
}

/// [`check_route_rows_for`], naming row `i` with `label(i)` in messages (a bulk
/// import names rows by their uploaded sequence). Every finding about one row
/// carries its index in [`Finding::row`]; keys never depend on the label.
pub fn check_route_rows_labelled(
    rows: &[RouteRow],
    fare_stages: bool,
    label: &dyn Fn(usize) -> String,
) -> Vec<Finding> {
    let mut out = stop_list_rules(rows, label);
    if !fare_stages {
        out.retain(|f| !FARE_STAGE_CODES.contains(&f.code.as_str()));
    }
    out
}

fn stop_list_rules(rows: &[RouteRow], label: &dyn Fn(usize) -> String) -> Vec<Finding> {
    let mut out = Vec::new();
    if rows.is_empty() {
        out.push(Finding::error(
            "route_empty",
            "",
            "a route needs at least one row",
        ));
        return out;
    }
    // the stage open: the most recent NEW STOP, or JUMP STOP with a stage of its own
    let mut last_stage: Option<(i32, &str)> = None;
    let mut max_stage: Option<i32> = None;
    let mut prev_served: Option<&str> = None;
    let mut first_served_seen = false;
    let mut served = 0;

    for (i, r) in rows.iter().enumerate() {
        let n = i + 1;
        let pos = label(i);
        if !STOP_TYPES.contains(&r.stop_type.as_str()) {
            out.push(
                Finding::error(
                    "unknown_stop_type",
                    format!("{}|{}", r.stop_type, n),
                    format!("{pos}: unknown stop type {:?}", r.stop_type),
                )
                .at(i),
            );
            continue;
        }
        if r.stage_name.trim().is_empty() {
            out.push(
                Finding::error(
                    "stage_name_missing",
                    format!("{:?}|{}", r.stop_id, r.stage_no),
                    format!("{pos}: stage name is empty"),
                )
                .at(i),
            );
        }
        if r.is_marker() {
            if r.stop_id.is_some() {
                out.push(Finding::error(
                    "marker_has_stop",
                    format!("{:?}", r.marker_id),
                    format!("{pos}: a ROUTE CORRECTION row is a shaping point and cannot carry a stop id"),
                ).at(i));
            }
            match (r.marker_lat, r.marker_lon) {
                (Some(lat), Some(lon)) if valid_lat_lon(lat, lon) => {}
                _ => out.push(
                    Finding::error(
                        "marker_position",
                        format!("{:?}", r.marker_id),
                        format!("{pos}: a ROUTE CORRECTION row needs a valid marker position"),
                    )
                    .at(i),
                ),
            }
            if r.stop_name_override.is_some() {
                out.push(
                    Finding::error(
                        "marker_name_override",
                        format!("{:?}", r.marker_id),
                        format!("{pos}: use marker_name on a ROUTE CORRECTION row"),
                    )
                    .at(i),
                );
            }
        } else if r.stop_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
            out.push(
                Finding::error(
                    "stop_missing",
                    format!("{n}"),
                    format!("{pos}: {} needs a stop id", r.stop_type),
                )
                .at(i),
            );
            continue;
        }

        let sid = r.stop_id.as_deref().unwrap_or("");
        if !r.is_marker() {
            if let Some(max) = max_stage {
                if r.stage_no < max {
                    out.push(
                        Finding::error(
                            "stage_decreases",
                            format!("{sid}|{max}->{}", r.stage_no),
                            format!(
                                "{pos} ({sid}): stage {} comes after stage {max}",
                                r.stage_no
                            ),
                        )
                        .at(i),
                    );
                }
            }
            max_stage = Some(max_stage.map_or(r.stage_no, |m| m.max(r.stage_no)));
        }

        match r.stop_type.as_str() {
            "NEW STOP" => {
                last_stage = Some((r.stage_no, r.stage_name.as_str()));
            }
            // in the stage before it, or the first stop of a stage of its own
            "JUMP STOP" => match last_stage {
                Some((no, name)) if no == r.stage_no && name != r.stage_name => out.push(
                    Finding::error(
                        "fare_stage_mismatch",
                        format!("{sid}|{}|{}", r.stage_no, r.stage_name),
                        format!(
                            "{pos} ({sid}): a JUMP STOP in stage {no} carries its name {name:?}, not {:?}; or give it a stage number of its own",
                            r.stage_name
                        ),
                    )
                    .at(i),
                ),
                _ => last_stage = Some((r.stage_no, r.stage_name.as_str())),
            },
            "INTERMEDIATE STOP" => match last_stage {
                None => out.push(
                    Finding::error(
                        "intermediate_before_stage",
                        format!("{sid}|{}|{}", r.stage_no, r.stage_name),
                        format!("{pos} ({sid}): an INTERMEDIATE STOP must follow a NEW STOP"),
                    )
                    .at(i),
                ),
                Some((no, name)) if no != r.stage_no || name != r.stage_name => out.push(
                    Finding::error(
                        "fare_stage_mismatch",
                        format!("{sid}|{}|{}", r.stage_no, r.stage_name),
                        format!(
                            "{pos} ({sid}): an INTERMEDIATE STOP must carry the stage it is in, {no} {name:?} (from the NEW STOP or JUMP STOP before it), not {} {:?}",
                            r.stage_no, r.stage_name
                        ),
                    )
                    .at(i),
                ),
                _ => {}
            },
            _ => {}
        }

        if r.is_served() {
            served += 1;
            if !first_served_seen {
                first_served_seen = true;
                if r.stop_type != "NEW STOP" {
                    out.push(
                        Finding::error(
                            "first_stop_not_stage",
                            sid.to_string(),
                            format!("{pos} ({sid}): the first stop a passenger can board must be a NEW STOP"),
                        )
                        .at(i),
                    );
                }
            }
            if prev_served == Some(sid) {
                out.push(
                    Finding::error(
                        "stop_repeated",
                        sid.to_string(),
                        format!("{pos} ({sid}): the same stop appears twice in a row"),
                    )
                    .at(i),
                );
            }
            prev_served = Some(sid);
        }
    }
    if served < 2 {
        out.push(Finding::error(
            "too_few_stops",
            "",
            "a route needs at least two stops a passenger can board",
        ));
    }
    out
}

/// A finding that the live route already had is reported as a warning: an edit
/// must not make a route worse, but it should not be blocked by old problems it
/// did not introduce. Matching is by (code, key), counted, so adding a second
/// copy of an old problem is still an error.
pub fn grade_against_live(new: Vec<Finding>, live: &[Finding]) -> Vec<Finding> {
    let mut remaining: Vec<(String, String)> = live
        .iter()
        .filter(|f| f.level == Level::Error)
        .map(|f| (f.code.clone(), f.key.clone()))
        .collect();
    new.into_iter()
        .map(|mut f| {
            if f.level == Level::Error {
                if let Some(i) = remaining
                    .iter()
                    .position(|(c, k)| *c == f.code && *k == f.key)
                {
                    remaining.swap_remove(i);
                    f.level = Level::Warning;
                    f.message = format!("{} (already present before this edit)", f.message);
                }
            }
            f
        })
        .collect()
}

/// Stops an edit re-points and nothing else: new stop id -> the stop the live
/// row had, for rows that differ from the live row at the same place only in
/// their stop. Empty unless both lists are the same length; a new id the live
/// list already calls at, or one standing for two live stops, is left out.
pub fn repointed_stops(live: &[RouteRow], rows: &[RouteRow]) -> HashMap<String, String> {
    if live.len() != rows.len() {
        return HashMap::new();
    }
    let called: HashSet<&str> = live.iter().filter_map(|l| l.stop_id.as_deref()).collect();
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    for (l, r) in live.iter().zip(rows) {
        let (Some(old), Some(new)) = (l.stop_id.as_deref(), r.stop_id.as_deref()) else {
            continue;
        };
        if called.contains(new) {
            continue;
        }
        let same_row = RouteRow {
            stop_id: None,
            ..l.clone()
        } == RouteRow {
            stop_id: None,
            ..r.clone()
        };
        if old == new || !same_row {
            continue;
        }
        let entry = seen.entry(new.to_string()).or_insert(Some(old.to_string()));
        if entry.as_deref() != Some(old) {
            *entry = None;
        }
    }
    seen.into_iter()
        .filter_map(|(new, old)| Some((new, old?)))
        .collect()
}

/// [`grade_against_live`] for a stop list whose re-pointed rows (see
/// [`repointed_stops`]) are the same rows as before: a problem such a row
/// already had under its old stop counts as already present, as a split of a
/// stop's routes onto a new stop needs. Keys name the row's stop first, as
/// `id`, `id|...` or `Some("id")|...`.
pub fn grade_repointed(rows: &[RouteRow], live: &[RouteRow], fare_stages: bool) -> Vec<Finding> {
    let renames = repointed_stops(live, rows);
    let rekey = |key: &str| -> Option<String> {
        let (head, tail) = match key.split_once('|') {
            Some((h, t)) => (h, Some(t)),
            None => (key, None),
        };
        let old = match renames.get(head) {
            Some(old) => old.clone(),
            None => {
                let id = head.strip_prefix("Some(\"")?.strip_suffix("\")")?;
                format!("Some({:?})", renames.get(id)?)
            }
        };
        Some(match tail {
            Some(t) => format!("{old}|{t}"),
            None => old,
        })
    };
    let mut new = check_route_rows_for(rows, fare_stages);
    for f in new.iter_mut() {
        if let Some(key) = rekey(&f.key) {
            f.key = key;
        }
    }
    grade_against_live(new, &check_route_rows_for(live, fare_stages))
}

pub fn valid_lat_lon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = (lat2 - lat1).to_radians();
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * a.sqrt().asin()
}

/// GIMS splits ids on ':' (`gtfs_id:code`), so an id must not contain one.
pub fn check_entity_id(field: &str, id: &str) -> Result<(), Finding> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if ok {
        Ok(())
    } else {
        Err(Finding::error(
            "invalid_id",
            id,
            format!("{field} must be 1-64 characters of letters, digits, '_', '-' or '.'"),
        ))
    }
}

/// A fresh stop id: `ed_` + 10 lower-case hex digits (40 random bits). The
/// caller checks it is unused.
pub fn mint_stop_id() -> String {
    format!(
        "{MINTED_STOP_PREFIX}{}",
        hex::encode(super::crypto::random_bytes(5))
    )
}

/// At most this many routes move in one `stage/split`. A stage 47 routes run is
/// ordinary; a payload naming thousands is a mistake, not a review decision.
pub const MAX_SPLIT_ROUTES: usize = 500;

/// Stage ids the server mints: `stg_` + 10 lower-case hex digits.
pub const MINTED_STAGE_PREFIX: &str = "stg_";

/// A fresh stage id; the caller checks it is unused.
pub fn mint_stage_id() -> String {
    format!(
        "{MINTED_STAGE_PREFIX}{}",
        hex::encode(super::crypto::random_bytes(5))
    )
}

/// One row of a stage's stop order, as sent in a `stage` change and as stored
/// in `gtfs_stage_stop`: a route row without what belongs to the route (its
/// fare stage number, the stage's name and the provider id).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageRow {
    #[serde(default)]
    pub stop_id: Option<String>,
    pub stop_type: String,
    #[serde(default)]
    pub marker_id: Option<String>,
    #[serde(default)]
    pub marker_name: Option<String>,
    #[serde(default)]
    pub marker_lat: Option<f64>,
    #[serde(default)]
    pub marker_lon: Option<f64>,
    #[serde(default)]
    pub stop_name_override: Option<String>,
}

impl StageRow {
    pub fn is_marker(&self) -> bool {
        self.stop_type == "ROUTE CORRECTION"
    }
}

/// One stage of a route, as sent in a `route_stages` replace. A missing
/// `stage_no` is the previous stage's plus one (1 for the first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageLink {
    /// The stage's id. A stage is named by its id AND its direction, so this
    /// may carry both as `<stage_id>|<direction>`, which is how a draft's
    /// `entity_key` writes the pair; `direction` below says it separately.
    pub stage_id: String,
    /// "up", "down", or none for a stage that runs the same either way. Left
    /// out when `stage_id` already carries it.
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub stage_no: Option<i32>,
}

/// The fare stage number of each link: its own, or one more than the one before.
pub fn stage_numbers(links: &[StageLink]) -> Vec<i32> {
    let mut out = Vec::with_capacity(links.len());
    for l in links {
        let n = l
            .stage_no
            .unwrap_or_else(|| out.last().map_or(1, |p: &i32| p + 1));
        out.push(n);
    }
    out
}

/// A stage's rows as the apply stores them: trimmed stop ids, markers without
/// a stop and with an id, stops without marker fields.
pub fn stored_stage_rows(stage_id: &str, rows: &[StageRow]) -> Vec<StageRow> {
    rows.iter()
        .enumerate()
        .map(|(i, r)| {
            let mut r = r.clone();
            r.stop_id = r
                .stop_id
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if r.is_marker() {
                r.stop_id = None;
                r.stop_name_override = None;
                if r.marker_id.is_none() {
                    r.marker_id = Some(format!("rc_{stage_id}_{}", i + 1));
                }
            } else {
                r.marker_id = None;
                r.marker_name = None;
                r.marker_lat = None;
                r.marker_lon = None;
            }
            r
        })
        .collect()
}

/// How many rows of its last stage a route of two or more stages keeps: those up
/// to and including the stage's stage stop (its NEW STOP, or a JUMP STOP that
/// opens it). A route ends where its last fare stage starts. A stage is shared by
/// every route running it, and the stops it lists after its stage stop are for the
/// routes that carry on through it: route 545 ending at ADYAR DEPOT took
/// THIRUVANMIYUR JAYANTHI THEATRE and L.B ROAD from the routes going on. A stage
/// with no stage stop is kept whole.
pub fn last_stage_len<'a>(stop_types: impl IntoIterator<Item = &'a str>) -> usize {
    let mut n = 0;
    for t in stop_types {
        n += 1;
        if t == NEW_STOP || t == JUMP_STOP {
            return n;
        }
    }
    n
}

/// A route's rows from its stages, in order: every row of each stage, carrying
/// the route's number for that stage and the stage's name - of the last stage
/// only the rows up to its stage stop ([`last_stage_len`]), when there are two
/// or more. The provider id is the route's, filled in when the rows are written.
pub fn flatten_stages<'a>(
    stages: impl IntoIterator<Item = (i32, &'a str, &'a [StageRow])>,
) -> Vec<RouteRow> {
    let stages: Vec<(i32, &str, &[StageRow])> = stages.into_iter().collect();
    let last = stages.len().saturating_sub(1);
    let mut out = Vec::new();
    for (k, (stage_no, name, rows)) in stages.into_iter().enumerate() {
        let rows = if k == last && k > 0 {
            &rows[..last_stage_len(rows.iter().map(|r| r.stop_type.as_str()))]
        } else {
            rows
        };
        for r in rows {
            out.push(RouteRow {
                stop_id: r.stop_id.clone(),
                stop_type: r.stop_type.clone(),
                stage_no,
                stage_name: name.to_string(),
                marker_id: r.marker_id.clone(),
                marker_name: r.marker_name.clone(),
                marker_lat: r.marker_lat,
                marker_lon: r.marker_lon,
                stop_name_override: r.stop_name_override.clone(),
                provider_id: None,
                // the per-row GTFS fields (section 18) are not a stage's to give
                ..Default::default()
            });
        }
    }
    out
}

/// Shape of one stage's rows. A stage's fare rules only mean something on a
/// route, so they are checked on every route the stage is part of; what is
/// checked here is what no route could make right: an empty stage, a row the
/// table refuses, and two stage stops in one stage.
pub fn check_stage_rows(rows: &[StageRow]) -> Vec<Finding> {
    let mut out = Vec::new();
    if rows.is_empty() {
        out.push(Finding::error(
            "stage_empty",
            "",
            "a stage needs at least one stop",
        ));
        return out;
    }
    for (i, r) in rows.iter().enumerate() {
        let pos = format!("stop {}", i + 1);
        if !STOP_TYPES.contains(&r.stop_type.as_str()) {
            out.push(Finding::error(
                "unknown_stop_type",
                format!("{}|{}", r.stop_type, i + 1),
                format!("{pos}: unknown stop type {:?}", r.stop_type),
            ));
        } else if r.is_marker() {
            if r.stop_id.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                out.push(Finding::error(
                    "marker_has_stop",
                    format!("{:?}", r.marker_id),
                    format!("{pos}: a ROUTE CORRECTION row is a shaping point and cannot carry a stop id"),
                ));
            }
            match (r.marker_lat, r.marker_lon) {
                (Some(lat), Some(lon)) if valid_lat_lon(lat, lon) => {}
                _ => out.push(Finding::error(
                    "marker_position",
                    format!("{:?}", r.marker_id),
                    format!("{pos}: a ROUTE CORRECTION row needs a valid marker position"),
                )),
            }
            if r.stop_name_override.is_some() {
                out.push(Finding::error(
                    "marker_name_override",
                    format!("{:?}", r.marker_id),
                    format!("{pos}: use marker_name on a ROUTE CORRECTION row"),
                ));
            }
        } else if r.stop_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
            out.push(Finding::error(
                "stop_missing",
                format!("{}", i + 1),
                format!("{pos}: {} needs a stop id", r.stop_type),
            ));
        }
    }
    let heads = rows.iter().filter(|r| r.stop_type == "NEW STOP").count();
    if heads > 1 {
        out.push(Finding::error(
            "stage_two_heads",
            "",
            format!("a stage starts with one NEW STOP, and this one has {heads}; split it into two stages"),
        ));
    }
    out
}

/// GTFS route_type: the basic types and Google's extended range.
pub fn valid_route_type(t: i64) -> bool {
    matches!(t, 0..=7 | 11 | 12 | 100..=1702)
}

/// One member of a station change. `platform_code` is `None` when the change
/// leaves the stop's label alone, `Some(None)` when it clears it.
#[derive(Debug, Clone, PartialEq)]
pub struct MemberSpec {
    pub stop_id: String,
    pub platform_code: Option<Option<String>>,
}

/// A station change's members, from `members: [{stop_id, platform_code?}]` or
/// the older `member_stop_ids: [...]`. `None` when it sends neither.
pub fn station_members(m: &Map<String, Value>) -> Option<Vec<MemberSpec>> {
    if let Some(list) = m.get("members").and_then(Value::as_array) {
        return Some(
            list.iter()
                .filter_map(|v| {
                    let o = v.as_object()?;
                    Some(MemberSpec {
                        stop_id: o.get("stop_id")?.as_str()?.trim().to_string(),
                        platform_code: o.get("platform_code").map(|p| {
                            p.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        }),
                    })
                })
                .collect(),
        );
    }
    m.get("member_stop_ids")?.as_array().map(|a| {
        a.iter()
            .filter_map(|v| v.as_str())
            .map(|s| MemberSpec {
                stop_id: s.to_string(),
                platform_code: None,
            })
            .collect()
    })
}

/// What merging stop `from` into `into` does to one route, given its rows in
/// sequence order as `(sequence, stop_id, stop_type)`.
#[derive(Debug, Default, PartialEq)]
pub struct MergeEffect {
    /// Consecutive served rows that would both call `into` because of the
    /// merge (one was `from`, the other `into`), as sequence pairs.
    pub repeats: Vec<(i32, i32)>,
    /// Sequences of the rows calling `from` and `into` (markers excluded).
    pub from_seqs: Vec<i32>,
    pub into_seqs: Vec<i32>,
}

/// A route row as `(sequence, stop_id, stop_type)`.
pub type SequencedStop = (i32, Option<String>, String);

pub fn merge_effect(rows: &[SequencedStop], from: &str, into: &str) -> MergeEffect {
    let served: Vec<(i32, &str)> = rows
        .iter()
        .filter(|(_, s, t)| s.is_some() && !UNSERVED_TYPES.contains(&t.as_str()))
        .map(|(q, s, _)| (*q, s.as_deref().unwrap_or("")))
        .collect();
    let after = |s: &str| {
        if s == from {
            into.to_string()
        } else {
            s.to_string()
        }
    };
    let mut out = MergeEffect::default();
    for w in served.windows(2) {
        let ((qa, a), (qb, b)) = (w[0], w[1]);
        // a pair that was already the same stop is not the merge's doing
        if a != b && after(a) == after(b) {
            out.repeats.push((qa, qb));
        }
    }
    for (q, s, t) in rows {
        if t == "ROUTE CORRECTION" {
            continue;
        }
        match s.as_deref() {
            Some(x) if x == from => out.from_seqs.push(*q),
            Some(x) if x == into => out.into_seqs.push(*q),
            _ => {}
        }
    }
    out
}

fn is_hex_color(v: &str) -> bool {
    v.len() == 7 && v.starts_with('#') && v[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Decode a Google encoded polyline (precision 5). None if it is malformed or
/// any point is out of range.
pub fn decode_polyline(encoded: &str) -> Option<Vec<(f64, f64)>> {
    let bytes = encoded.as_bytes();
    let (mut i, mut lat, mut lon) = (0usize, 0i64, 0i64);
    let mut points = Vec::new();
    while i < bytes.len() {
        let mut coord = [0i64; 2];
        for c in coord.iter_mut() {
            let (mut shift, mut result) = (0u32, 0i64);
            loop {
                let b = *bytes.get(i)? as i64 - 63;
                if !(0..64).contains(&b) || shift > 60 {
                    return None;
                }
                i += 1;
                result |= (b & 0x1f) << shift;
                shift += 5;
                if b < 0x20 {
                    break;
                }
            }
            *c = if result & 1 != 0 {
                !(result >> 1)
            } else {
                result >> 1
            };
        }
        lat += coord[0];
        lon += coord[1];
        let (plat, plon) = (lat as f64 / 1e5, lon as f64 / 1e5);
        if !valid_lat_lon(plat, plon) {
            return None;
        }
        points.push((plat, plon));
    }
    Some(points)
}

fn obj<'a>(after: &'a Value, what: &str) -> Result<&'a Map<String, Value>, Finding> {
    after.as_object().ok_or_else(|| {
        Finding::error(
            "invalid_payload",
            what,
            format!("{what}: `after` must be an object"),
        )
    })
}

fn allow_only(map: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<(), Finding> {
    for k in map.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(Finding::error(
                "invalid_payload",
                k.as_str(),
                format!(
                    "{what}: field {k:?} cannot be set (allowed: {})",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

fn opt_string(map: &Map<String, Value>, key: &str, what: &str) -> Result<(), Finding> {
    match map.get(key) {
        None | Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        _ => Err(Finding::error(
            "invalid_payload",
            key,
            format!("{what}: {key} must be a string or null"),
        )),
    }
}

fn req_string<'a>(map: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a str, Finding> {
    match map.get(key).and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(Finding::error(
            "invalid_payload",
            key,
            format!("{what}: {key} is required"),
        )),
    }
}

/// A stop's own text fields that have a length: the platform label and the
/// description, each a string or null, counted in characters once trimmed.
fn stop_texts(map: &Map<String, Value>, id: &str, what: &str) -> Result<(), Finding> {
    for (key, code, max, noun) in [
        (
            "platform_code",
            "invalid_platform_code",
            PLATFORM_CODE_MAX_CHARS,
            "platform label",
        ),
        (
            "description",
            "description_too_long",
            DESCRIPTION_MAX_CHARS,
            "description",
        ),
    ] {
        opt_string(map, key, what)?;
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            if text.trim().chars().count() > max {
                return Err(Finding::error(
                    code,
                    id,
                    format!("{what}: the {noun} of {id} is longer than {max} characters"),
                ));
            }
        }
    }
    Ok(())
}

/// The coordinate review a change was made for (docs/gtfs-editor.md section 8):
/// absent or null, or a positive whole number. The apply ignores it.
fn position_review_id(map: &Map<String, Value>, what: &str) -> Result<Option<i64>, Finding> {
    match map.get("position_review_id") {
        None | Some(Value::Null) => Ok(None),
        Some(v) if v.as_i64().is_some_and(|n| n > 0) => Ok(v.as_i64()),
        _ => Err(Finding::error(
            "invalid_payload",
            "position_review_id",
            format!("{what}: position_review_id must be a positive whole number"),
        )),
    }
}

fn lat_lon(map: &Map<String, Value>, required: bool, what: &str) -> Result<(), Finding> {
    let lat = map.get("lat");
    let lon = map.get("lon");
    if !required && lat.is_none() && lon.is_none() {
        return Ok(());
    }
    for (k, v) in [("lat", lat), ("lon", lon)] {
        match v {
            Some(Value::Number(_)) => {}
            None if !required => {}
            _ => {
                return Err(Finding::error(
                    "invalid_payload",
                    k,
                    format!("{what}: {k} must be a number"),
                ))
            }
        }
    }
    let la = lat.and_then(Value::as_f64).unwrap_or(0.0);
    let lo = lon.and_then(Value::as_f64).unwrap_or(0.0);
    if !valid_lat_lon(la, lo) || (lat.is_some() && lon.is_some() && la == 0.0 && lo == 0.0) {
        return Err(Finding::error(
            "invalid_position",
            format!("{la},{lo}"),
            format!("{what}: position {la}, {lo} is out of range"),
        ));
    }
    Ok(())
}

/// The field of `after` that names the row a create makes.
pub fn create_id_field(entity: &str, op: &str) -> Option<&'static str> {
    match (entity, op) {
        ("stop", "create") => Some("stop_id"),
        ("route", "create") => Some("route_id"),
        ("station", "create") => Some("station_id"),
        ("service", "create") => Some("service_id"),
        ("stage", "create") => Some("stage_id"),
        ("geofence", "create") => Some("stop_id"),
        // a record file keyed by an id field of its own (section 18)
        _ => super::records::create_key_field(entity, op),
    }
}

/// A create names its row twice, as `entity_key` and in `after`; either may be
/// left out and is filled from the other. Both empty (a stop whose id the server
/// mints) leaves both empty. A mismatch is left for [`check_payload`] to refuse.
pub fn settle_create_key(entity: &str, op: &str, key: &mut String, after: &mut Value) {
    let Some(field) = create_id_field(entity, op) else {
        return;
    };
    let Some(m) = after.as_object_mut() else {
        return;
    };
    let given = m
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match given {
        Some(id) => {
            if key.is_empty() {
                *key = id.clone();
            }
            m.insert(field.to_string(), Value::String(id));
        }
        None if !key.is_empty() => {
            m.insert(field.to_string(), Value::String(key.clone()));
        }
        None => {
            m.remove(field);
        }
    }
}

/// Shape checks run when a change is added. Anything that needs live data
/// (does the stop exist, is it in use) is checked by the service.
pub fn check_payload(
    entity: &str,
    op: &str,
    entity_key: &str,
    after: &Value,
) -> Result<(), Finding> {
    // every file the editor keeps as records has one shape check, the spec's
    if let Some(fspec) = super::records::spec_for(entity) {
        return super::records::check_payload(fspec, op, entity_key, after);
    }
    let what = format!("{entity}/{op}");
    let what = what.as_str();
    match (entity, op) {
        ("stop", "update") => {
            let m = obj(after, what)?;
            let mut allowed = vec![
                "name",
                "lat",
                "lon",
                "platform_code",
                "description",
                "cluster_id",
                "regional_name",
                "hindi_name",
                "position_review_id",
                // out of use for a while, the stops.txt row staying (section 21)
                "unserviceable",
                // a depot's own geofence lives in gtfs_geofence (section 24)
                "is_depot",
            ];
            // the rest of stops.txt, by its GTFS names (section 18)
            allowed.extend(super::records::STOP_GTFS_FIELDS);
            allow_only(m, &allowed, what)?;
            super::records::check_fields("stops.txt", m, super::records::STOP_GTFS_FIELDS, what)?;
            if m.keys().all(|k| k == "position_review_id") {
                return Err(Finding::error(
                    "invalid_payload",
                    "",
                    format!("{what}: nothing to change"),
                ));
            }
            if m.contains_key("name") {
                req_string(m, "name", what)?;
            }
            if m.get("unserviceable").is_some_and(|v| !v.is_boolean()) {
                return Err(Finding::error(
                    "invalid_payload",
                    "unserviceable",
                    format!("{what}: unserviceable is true or false"),
                ));
            }
            if m.get("is_depot").is_some_and(|v| !v.is_boolean()) {
                return Err(Finding::error(
                    "invalid_payload",
                    "is_depot",
                    format!("{what}: is_depot is true or false"),
                ));
            }
            if m.contains_key("lat") != m.contains_key("lon") {
                return Err(Finding::error(
                    "invalid_payload",
                    "lat/lon",
                    format!("{what}: lat and lon are changed together"),
                ));
            }
            lat_lon(m, false, what)?;
            stop_texts(m, entity_key, what)?;
            for k in ["cluster_id", "regional_name", "hindi_name"] {
                opt_string(m, k, what)?;
            }
            // a coordinate review's stop update is its move, never anything else
            if position_review_id(m, what)?.is_some() && !m.contains_key("lat") {
                return Err(Finding::error(
                    "invalid_payload",
                    "position_review_id",
                    format!("{what}: a change for a position review moves the stop (lat and lon)"),
                ));
            }
            Ok(())
        }
        ("stop", "create") => {
            let m = obj(after, what)?;
            let mut allowed = vec![
                "stop_id",
                "name",
                "lat",
                "lon",
                "stop_code",
                "platform_code",
                "description",
                "cluster_id",
                "regional_name",
                "hindi_name",
                "position_review_id",
                // the stop this one was duplicated from, kept in its provenance (section 36)
                "cloned_from",
            ];
            allowed.extend(super::records::STOP_GTFS_FIELDS);
            allow_only(m, &allowed, what)?;
            super::records::check_fields("stops.txt", m, super::records::STOP_GTFS_FIELDS, what)?;
            if m.get("location_type").and_then(Value::as_i64) == Some(1) {
                return Err(Finding::error(
                    "use_station_change",
                    "location_type",
                    format!("{what}: a station is made with station/create"),
                ));
            }
            position_review_id(m, what)?;
            let id = req_string(m, "stop_id", what)?;
            check_entity_id("stop_id", id)?;
            if id != entity_key {
                return Err(Finding::error(
                    "invalid_payload",
                    id,
                    format!("{what}: entity_key must equal stop_id"),
                ));
            }
            req_string(m, "name", what)?;
            lat_lon(m, true, what)?;
            stop_texts(m, id, what)?;
            for k in ["stop_code", "cluster_id", "regional_name", "hindi_name"] {
                opt_string(m, k, what)?;
            }
            match m.get("cloned_from") {
                None | Some(Value::Null) => {}
                Some(Value::String(from)) => {
                    check_entity_id("cloned_from", from.trim())?;
                    if from.trim() == id {
                        return Err(Finding::error(
                            "invalid_payload",
                            "cloned_from",
                            format!("{what}: a stop is not a copy of itself"),
                        ));
                    }
                }
                Some(_) => {
                    return Err(Finding::error(
                        "invalid_payload",
                        "cloned_from",
                        format!("{what}: cloned_from is a stop id"),
                    ))
                }
            }
            Ok(())
        }
        ("stage", "create") | ("stage", "update") => {
            let m = obj(after, what)?;
            let create = op == "create";
            let allowed: &[&str] = if create {
                &["stage_id", "name", "direction", "description", "rows"]
            } else {
                &["name", "direction", "description", "rows"]
            };
            allow_only(m, allowed, what)?;
            // two stages of one corridor share a name and differ by direction
            match m.get("direction") {
                None | Some(Value::Null) => {}
                Some(Value::String(d))
                    if matches!(d.trim().to_lowercase().as_str(), "up" | "down") => {}
                Some(_) => {
                    return Err(Finding::error(
                        "invalid_payload",
                        "direction",
                        format!("{what}: direction is \"up\", \"down\", or null"),
                    ))
                }
            }
            if create {
                let id = req_string(m, "stage_id", what)?;
                check_entity_id("stage_id", id)?;
                if id != entity_key {
                    return Err(Finding::error(
                        "invalid_payload",
                        id,
                        format!("{what}: entity_key must equal stage_id"),
                    ));
                }
            } else if m.is_empty() {
                return Err(Finding::error(
                    "invalid_payload",
                    "",
                    format!("{what}: nothing to change"),
                ));
            }
            if create || m.contains_key("name") {
                req_string(m, "name", what)?;
            }
            opt_string(m, "description", what)?;
            if let Some(d) = m.get("description").and_then(Value::as_str) {
                if d.trim().chars().count() > DESCRIPTION_MAX_CHARS {
                    return Err(Finding::error(
                        "description_too_long",
                        entity_key,
                        format!("{what}: the description is longer than {DESCRIPTION_MAX_CHARS} characters"),
                    ));
                }
            }
            match m.get("rows") {
                None if create => Err(Finding::error(
                    "invalid_payload",
                    "rows",
                    format!("{what}: rows is required"),
                )),
                None => Ok(()),
                Some(rows) => serde_json::from_value::<Vec<StageRow>>(rows.clone())
                    .map(|_| ())
                    .map_err(|e| {
                        Finding::error(
                            "invalid_payload",
                            "rows",
                            format!("{what}: rows are not valid: {e}"),
                        )
                    }),
            }
        }
        ("route_stages", "replace") => {
            let m = obj(after, what)?;
            allow_only(m, &["stages", "base_stages_hash"], what)?;
            req_string(m, "base_stages_hash", what)?;
            let stages = m.get("stages").ok_or_else(|| {
                Finding::error(
                    "invalid_payload",
                    "stages",
                    format!("{what}: stages is required"),
                )
            })?;
            let links = serde_json::from_value::<Vec<StageLink>>(stages.clone()).map_err(|e| {
                Finding::error(
                    "invalid_payload",
                    "stages",
                    format!("{what}: stages are not valid: {e}"),
                )
            })?;
            if let Some(l) = links.iter().find(|l| l.stage_id.trim().is_empty()) {
                return Err(Finding::error(
                    "invalid_payload",
                    l.stage_id.as_str(),
                    format!("{what}: every stage needs a stage_id"),
                ));
            }
            // a route runs through a stage once
            let mut seen = HashSet::new();
            if let Some((i, l)) = links
                .iter()
                .enumerate()
                .find(|(_, l)| !seen.insert(l.stage_id.trim()))
            {
                let id = l.stage_id.trim();
                return Err(Finding::error(
                    "stage_repeated",
                    id,
                    format!(
                        "{what}: stage {id} is on the route twice (stage {} of the list is its second time); a route uses a stage once",
                        i + 1
                    ),
                ));
            }
            Ok(())
        }
        // a temporary route (section 19): the change is the route's, and the
        // list it names lives in the payload
        // a temporary route (section 20): the change is the route's, and the
        // list it names lives in the payload. Its id is all it has besides its
        // stages, so those two are the whole payload.
        ("route_variant", "create") | ("route_variant", "update") => {
            let m = obj(after, what)?;
            allow_only(m, &["variant_id", "stages"], what)?;
            let id = req_string(m, "variant_id", what)?;
            check_entity_id("variant_id", id)?;
            let Some(stages) = m.get("stages") else {
                return Err(Finding::error(
                    "invalid_payload",
                    "stages",
                    format!("{what}: stages is required"),
                ));
            };
            let links = serde_json::from_value::<Vec<StageLink>>(stages.clone()).map_err(|e| {
                Finding::error(
                    "invalid_payload",
                    "stages",
                    format!("{what}: stages are not valid: {e}"),
                )
            })?;
            if links.is_empty() {
                return Err(Finding::error(
                    "invalid_payload",
                    "stages",
                    format!("{what}: a temporary route needs at least one stage"),
                ));
            }
            if let Some(l) = links.iter().find(|l| l.stage_id.trim().is_empty()) {
                return Err(Finding::error(
                    "invalid_payload",
                    l.stage_id.as_str(),
                    format!("{what}: every stage needs a stage_id"),
                ));
            }
            let mut seen = HashSet::new();
            if let Some(l) = links.iter().find(|l| !seen.insert(l.stage_id.trim())) {
                let id = l.stage_id.trim();
                return Err(Finding::error(
                    "stage_repeated",
                    id,
                    format!("{what}: stage {id} is on the temporary route twice; a route uses a stage once"),
                ));
            }
            Ok(())
        }
        ("route_variant", "activate") => {
            let m = obj(after, what)?;
            allow_only(m, &["variant_id", "base_stages_hash"], what)?;
            req_string(m, "base_stages_hash", what)?;
            // no variant_id (or null) is the route's normal list: how a
            // diversion ends
            match m.get("variant_id") {
                None | Some(Value::Null) => Ok(()),
                Some(Value::String(id)) if check_entity_id("variant_id", id.trim()).is_ok() => Ok(()),
                Some(_) => Err(Finding::error(
                    "invalid_payload",
                    "variant_id",
                    format!("{what}: variant_id must be a temporary route's id, or null to go back to normal"),
                )),
            }
        }
        ("route_variant", "delete") => {
            let m = obj(after, what)?;
            allow_only(m, &["variant_id"], what)?;
            // no id means the route's normal list, which is not a thing that can
            // be deleted: a route always has one to go back to
            let id = match m.get("variant_id").and_then(Value::as_str).map(str::trim) {
                Some(id) if !id.is_empty() => id,
                _ => {
                    return Err(Finding::error(
                        "variant_is_main",
                        "variant_id",
                        format!(
                            "{what}: a route's normal stop list cannot be deleted; name the \
                             temporary route to delete by its own id"
                        ),
                    ))
                }
            };
            check_entity_id("variant_id", id)?;
            Ok(())
        }
        ("stop", "delete") | ("station", "delete") | ("route", "delete") | ("stage", "delete") => {
            if after.is_null() {
                Ok(())
            } else {
                Err(Finding::error(
                    "invalid_payload",
                    "",
                    format!("{what}: `after` must be null"),
                ))
            }
        }
        ("stage", "split") => {
            // A new stage, and the routes that come off `from_stage_id` onto
            // it. One change, however many routes: see stages::stage_split.
            let m = obj(after, what)?;
            allow_only(
                m,
                &[
                    "stage_id",
                    "name",
                    "direction",
                    "description",
                    "rows",
                    "from_stage_id",
                    "routes",
                ],
                what,
            )?;
            let id = req_string(m, "stage_id", what)?;
            check_entity_id("stage_id", id)?;
            if id != entity_key {
                return Err(Finding::error(
                    "invalid_payload",
                    id,
                    format!("{what}: entity_key must equal stage_id"),
                ));
            }
            req_string(m, "name", what)?;
            let from = req_string(m, "from_stage_id", what)?;
            if from == entity_key.trim() {
                return Err(Finding::error(
                    "invalid_payload",
                    from,
                    format!("{what}: a stage cannot be split off itself"),
                ));
            }
            match m.get("direction") {
                None | Some(Value::Null) => {}
                Some(Value::String(d))
                    if matches!(d.trim().to_lowercase().as_str(), "up" | "down") => {}
                Some(_) => {
                    return Err(Finding::error(
                        "invalid_payload",
                        "direction",
                        format!("{what}: direction is \"up\", \"down\", or null"),
                    ))
                }
            }
            let routes = m.get("routes").and_then(Value::as_array).ok_or_else(|| {
                Finding::error(
                    "invalid_payload",
                    "routes",
                    format!("{what}: routes names the routes to move"),
                )
            })?;
            if routes.is_empty() || routes.len() > MAX_SPLIT_ROUTES {
                return Err(Finding::error(
                    "invalid_payload",
                    "routes",
                    format!("{what}: routes is 1 to {MAX_SPLIT_ROUTES} route ids"),
                ));
            }
            if routes
                .iter()
                .any(|r| r.as_str().is_none_or(|s| s.trim().is_empty()))
            {
                return Err(Finding::error(
                    "invalid_payload",
                    "routes",
                    format!("{what}: every route is a non-empty id"),
                ));
            }
            opt_string(m, "description", what)?;
            let rows = m.get("rows").ok_or_else(|| {
                Finding::error(
                    "invalid_payload",
                    "rows",
                    format!("{what}: rows is required"),
                )
            })?;
            serde_json::from_value::<Vec<StageRow>>(rows.clone())
                .map(|_| ())
                .map_err(|e| {
                    Finding::error(
                        "invalid_payload",
                        "rows",
                        format!("{what}: rows are not valid: {e}"),
                    )
                })
        }
        ("stage", "merge") => {
            // The stage named by entity_key goes away; the routes using it are
            // pointed at `into_stage_id`. Both name a stage as
            // `<stage_id>|<direction>`.
            let m = obj(after, what)?;
            allow_only(m, &["into_stage_id", "into_row_version"], what)?;
            let into = req_string(m, "into_stage_id", what)?;
            if into == entity_key.trim() {
                return Err(Finding::error(
                    "merge_same_stage",
                    into,
                    format!("{what}: a stage cannot be merged into itself"),
                ));
            }
            // Direction is half a stage's key, and the two directions of a
            // corridor hold different stops: merging across them would give a
            // route the other way's stops. The apply checks it against the
            // stored rows too; this catches it before anything is read.
            let (_, a) = entity_key
                .trim()
                .split_once('|')
                .unwrap_or((entity_key.trim(), ""));
            let (_, b) = into.split_once('|').unwrap_or((into, ""));
            if a != b {
                return Err(Finding::error(
                    "merge_across_directions",
                    format!("{entity_key}->{into}"),
                    format!(
                        "{what}: {} runs {} and {into} runs {}; a stage is only merged \
                         into one going the same way",
                        entity_key.trim(),
                        if a.is_empty() { "either way" } else { a },
                        if b.is_empty() { "either way" } else { b }
                    ),
                ));
            }
            match m.get("into_row_version") {
                None | Some(Value::Null) => {}
                Some(v) if v.is_i64() => {}
                Some(_) => {
                    return Err(Finding::error(
                        "invalid_row_version",
                        into,
                        format!("{what}: into_row_version is a number"),
                    ))
                }
            }
            Ok(())
        }
        ("stop", "merge") => {
            let m = obj(after, what)?;
            allow_only(
                m,
                &[
                    "into_stop_id",
                    "into_row_version",
                    "keep_name",
                    "keep_position",
                    "position_review_id",
                ],
                what,
            )?;
            position_review_id(m, what)?;
            let into = req_string(m, "into_stop_id", what)?;
            if into == entity_key.trim() {
                return Err(Finding::error(
                    "merge_same_stop",
                    into,
                    format!("{what}: a stop cannot be merged into itself"),
                ));
            }
            // a prm_ (premium) stop merges like any other since 2026-12-09:
            // the merge says so as a warning (service::stop_merge), section 36
            match m.get("into_row_version") {
                None | Some(Value::Null) => {}
                Some(v)
                    if v.as_i64()
                        .is_some_and(|n| (1..=i32::MAX as i64).contains(&n)) => {}
                _ => {
                    return Err(Finding::error(
                        "invalid_payload",
                        "into_row_version",
                        format!("{what}: into_row_version must be a positive whole number"),
                    ))
                }
            }
            for k in ["keep_name", "keep_position"] {
                match m.get(k) {
                    None | Some(Value::Null) => {}
                    Some(Value::String(v)) if v == "into" || v == "from" => {}
                    _ => {
                        return Err(Finding::error(
                            "invalid_payload",
                            k,
                            format!("{what}: {k} is \"into\" or \"from\""),
                        ))
                    }
                }
            }
            Ok(())
        }
        ("route", "create") => {
            let m = obj(after, what)?;
            let mut allowed = vec![
                "route_id",
                "short_name",
                "long_name",
                "route_type",
                "color",
                "text_color",
                "agency_id",
            ];
            allowed.extend(super::records::ROUTE_GTFS_FIELDS);
            allow_only(m, &allowed, what)?;
            super::records::check_fields("routes.txt", m, super::records::ROUTE_GTFS_FIELDS, what)?;
            if let Some(c) = m.get("text_color").and_then(Value::as_str) {
                if !is_hex_color(c) {
                    return Err(Finding::error(
                        "invalid_color",
                        c,
                        format!("{what}: text_color must be #RRGGBB"),
                    ));
                }
            }
            let id = req_string(m, "route_id", what)?;
            check_entity_id("route_id", id)?;
            if id != entity_key {
                return Err(Finding::error(
                    "invalid_payload",
                    id,
                    format!("{what}: entity_key must equal route_id"),
                ));
            }
            req_string(m, "short_name", what)?;
            for k in ["long_name", "color", "agency_id"] {
                opt_string(m, k, what)?;
            }
            if let Some(c) = m.get("color").and_then(Value::as_str) {
                if !is_hex_color(c) {
                    return Err(Finding::error(
                        "invalid_color",
                        c,
                        format!("{what}: color must be #RRGGBB"),
                    ));
                }
            }
            match m.get("route_type") {
                None | Some(Value::Null) => {}
                Some(v) if v.as_i64().is_some_and(valid_route_type) => {}
                Some(v) => {
                    return Err(Finding::error(
                        "invalid_route_type",
                        v.to_string(),
                        format!("{what}: route_type {v} is not a GTFS route type"),
                    ))
                }
            }
            Ok(())
        }
        ("route", "update") => {
            let m = obj(after, what)?;
            let mut allowed = vec![
                "short_name",
                "long_name",
                "color",
                "text_color",
                "encoded_polyline",
                "polyline_source",
                "schedule_source",
                "agency_id",
                "route_type",
                "active",
                "route_tag",
            ];
            // the rest of routes.txt, by its GTFS names (section 18)
            allowed.extend(super::records::ROUTE_GTFS_FIELDS);
            allow_only(m, &allowed, what)?;
            super::records::check_fields("routes.txt", m, super::records::ROUTE_GTFS_FIELDS, what)?;
            opt_string(m, "agency_id", what)?;
            match m.get("route_type") {
                None => {}
                Some(v) if v.as_i64().is_some_and(valid_route_type) => {}
                Some(v) => {
                    return Err(Finding::error(
                        "invalid_route_type",
                        v.to_string(),
                        format!("{what}: route_type {v} is not a GTFS route type"),
                    ))
                }
            }
            if m.is_empty() {
                return Err(Finding::error(
                    "invalid_payload",
                    "",
                    format!("{what}: nothing to change"),
                ));
            }
            for k in [
                "short_name",
                "long_name",
                "color",
                "text_color",
                "encoded_polyline",
                "polyline_source",
                "route_tag",
            ] {
                opt_string(m, k, what)?;
            }
            for k in ["color", "text_color"] {
                if let Some(c) = m.get(k).and_then(Value::as_str) {
                    if !is_hex_color(c) {
                        return Err(Finding::error(
                            "invalid_color",
                            c,
                            format!("{what}: {k} must be #RRGGBB"),
                        ));
                    }
                }
            }
            if let Some(p) = m.get("encoded_polyline").and_then(Value::as_str) {
                match decode_polyline(p) {
                    Some(pts) if pts.len() >= 2 => {}
                    _ => {
                        return Err(Finding::error(
                            "invalid_polyline",
                            "",
                            format!(
                            "{what}: encoded_polyline does not decode to at least two valid points"
                        ),
                        ))
                    }
                }
            }
            if let Some(s) = m.get("polyline_source").and_then(Value::as_str) {
                if !["osrm", "gps", "manual", "imported"].contains(&s) {
                    return Err(Finding::error(
                        "invalid_payload",
                        s,
                        format!("{what}: polyline_source is osrm, gps, manual or imported"),
                    ));
                }
            }
            // in GIMS's lists or only answered by its id (section 18.17)
            if let Some(v) = m.get("active") {
                if !v.is_boolean() {
                    return Err(Finding::error(
                        "invalid_payload",
                        "active",
                        format!("{what}: active is true or false"),
                    ));
                }
            }
            // who owns the route's trips (section 16.8): never null
            if let Some(v) = m.get("schedule_source") {
                if !v.as_str().is_some_and(|s| SCHEDULE_SOURCES.contains(&s)) {
                    return Err(Finding::error(
                        "invalid_payload",
                        "schedule_source",
                        format!("{what}: schedule_source is sync or editor"),
                    ));
                }
            }
            Ok(())
        }
        ("route_stops", "replace") => {
            let m = obj(after, what)?;
            allow_only(
                m,
                &[
                    "rows",
                    "base_rows_hash",
                    "position_review_id",
                    "pattern_key",
                ],
                what,
            )?;
            position_review_id(m, what)?;
            req_string(m, "base_rows_hash", what)?;
            // which of the route's stop orders (section 16); absent is pattern 1
            if m.contains_key("pattern_key") {
                super::trips::pattern_key_of(m, what)?;
            }
            let rows = m.get("rows").ok_or_else(|| {
                Finding::error(
                    "invalid_payload",
                    "rows",
                    format!("{what}: rows are required"),
                )
            })?;
            let rows = serde_json::from_value::<Vec<RouteRow>>(rows.clone()).map_err(|e| {
                Finding::error(
                    "invalid_payload",
                    "rows",
                    format!("{what}: rows are not valid: {e}"),
                )
            })?;
            let mut numbered = (0usize, 0usize);
            let mut last_sequence: Option<i32> = None;
            for (i, r) in rows.iter().enumerate() {
                if r.is_served() {
                    numbered.0 += 1;
                    if let Some(s) = r.stop_sequence {
                        numbered.1 += 1;
                        if s < 0 || last_sequence.is_some_and(|l| s < l) {
                            return Err(Finding::error(
                                "invalid_payload",
                                "stop_sequence",
                                format!(
                                    "{what}: row {}: stop_sequence runs up from 0 along the stop list",
                                    i + 1
                                ),
                            ));
                        }
                        last_sequence = Some(s);
                    }
                }
                if r.shape_dist_traveled
                    .is_some_and(|d| !d.is_finite() || d < 0.0)
                {
                    return Err(Finding::error(
                        "invalid_payload",
                        "shape_dist_traveled",
                        format!(
                            "{what}: row {}: shape_dist_traveled is a distance, 0 or more",
                            i + 1
                        ),
                    ));
                }
                for (key, v, max) in [
                    ("pickup_type", r.pickup_type, 3),
                    ("drop_off_type", r.drop_off_type, 3),
                    ("timepoint", r.timepoint, 1),
                    ("continuous_pickup", r.continuous_pickup, 3),
                    ("continuous_drop_off", r.continuous_drop_off, 3),
                ] {
                    if v.is_some_and(|v| !(0..=max).contains(&v)) {
                        return Err(Finding::error(
                            "invalid_payload",
                            key,
                            format!("{what}: row {}: {key} is from 0 to {max}", i + 1),
                        ));
                    }
                }
            }
            // a stop list numbers every served stop its own way, or none
            if numbered.1 > 0 && numbered.1 < numbered.0 {
                return Err(Finding::error(
                    "invalid_payload",
                    "stop_sequence",
                    format!(
                        "{what}: {} of {} served rows have a stop_sequence; give every one of them one, or none",
                        numbered.1, numbered.0
                    ),
                ));
            }
            Ok(())
        }
        ("pattern", "update" | "delete") => super::trips::check_pattern_payload(op, after),
        ("timing_profile", "replace" | "delete") => {
            super::trips::check_timing_profile_payload(op, after)
        }
        ("route_trips", "replace") => super::trips::check_route_trips_payload(after),
        ("service", "create" | "update" | "delete") => {
            super::trips::check_service_payload(op, entity_key, after)
        }
        ("geofence", "create" | "update" | "delete") => {
            super::geofence::check_geofence_payload(op, entity_key, after)
        }
        ("station", "merge") => {
            let m = obj(after, what)?;
            allow_only(
                m,
                &[
                    "into_station_id",
                    "into_row_version",
                    "keep_name",
                    "keep_position",
                ],
                what,
            )?;
            let into = req_string(m, "into_station_id", what)?;
            if into == entity_key.trim() {
                return Err(Finding::error(
                    "merge_same_station",
                    into,
                    format!("{what}: a station cannot be merged into itself"),
                ));
            }
            match m.get("into_row_version") {
                None | Some(Value::Null) => {}
                Some(v)
                    if v.as_i64()
                        .is_some_and(|n| (1..=i32::MAX as i64).contains(&n)) => {}
                _ => {
                    return Err(Finding::error(
                        "invalid_payload",
                        "into_row_version",
                        format!("{what}: into_row_version must be a positive whole number"),
                    ))
                }
            }
            for k in ["keep_name", "keep_position"] {
                match m.get(k) {
                    None | Some(Value::Null) => {}
                    Some(Value::String(v)) if v == "into" || v == "from" => {}
                    _ => {
                        return Err(Finding::error(
                            "invalid_payload",
                            k,
                            format!("{what}: {k} is \"into\" or \"from\""),
                        ))
                    }
                }
            }
            Ok(())
        }
        ("station", "create") | ("station", "update") => {
            let m = obj(after, what)?;
            let create = op == "create";
            let allowed: &[&str] = if create {
                &[
                    "station_id",
                    "name",
                    "lat",
                    "lon",
                    "description",
                    "member_stop_ids",
                    "members",
                    "proposal_id",
                ]
            } else {
                &[
                    "name",
                    "lat",
                    "lon",
                    "description",
                    "member_stop_ids",
                    "members",
                    "proposal_id",
                ]
            };
            allow_only(m, allowed, what)?;
            // a station has a description like any stop, but never a platform label
            stop_texts(m, entity_key, what)?;
            if create {
                let id = req_string(m, "station_id", what)?;
                check_entity_id("station_id", id)?;
                if id != entity_key {
                    return Err(Finding::error(
                        "invalid_payload",
                        id,
                        format!("{what}: entity_key must equal station_id"),
                    ));
                }
                req_string(m, "name", what)?;
                lat_lon(m, true, what)?;
            } else {
                if m.keys().all(|k| k == "proposal_id") {
                    return Err(Finding::error(
                        "invalid_payload",
                        "",
                        format!("{what}: nothing to change"),
                    ));
                }
                if m.contains_key("name") {
                    req_string(m, "name", what)?;
                }
                if m.contains_key("lat") != m.contains_key("lon") {
                    return Err(Finding::error(
                        "invalid_payload",
                        "lat/lon",
                        format!("{what}: lat and lon are changed together"),
                    ));
                }
                lat_lon(m, false, what)?;
            }
            match m.get("proposal_id") {
                None | Some(Value::Null) => {}
                Some(v) if v.as_i64().is_some_and(|n| n > 0) => {}
                _ => {
                    return Err(Finding::error(
                        "invalid_payload",
                        "proposal_id",
                        format!("{what}: proposal_id must be a positive whole number"),
                    ))
                }
            }
            if m.contains_key("member_stop_ids") && m.contains_key("members") {
                return Err(Finding::error(
                    "invalid_payload",
                    "members",
                    format!("{what}: send members or member_stop_ids, not both"),
                ));
            }
            let mut seen = HashSet::new();
            let mut member = |s: &str| -> Result<(), Finding> {
                if s == entity_key {
                    return Err(Finding::error(
                        "invalid_payload",
                        s,
                        format!("{what}: a station cannot contain itself"),
                    ));
                }
                if !seen.insert(s.to_string()) {
                    return Err(Finding::error(
                        "invalid_payload",
                        s,
                        format!("{what}: {s} is listed twice"),
                    ));
                }
                Ok(())
            };
            let mut count = None;
            if let Some(members) = m.get("member_stop_ids") {
                let list = members.as_array().ok_or_else(|| {
                    Finding::error(
                        "invalid_payload",
                        "member_stop_ids",
                        format!("{what}: member_stop_ids must be a list"),
                    )
                })?;
                for v in list {
                    let s = v.as_str().ok_or_else(|| {
                        Finding::error(
                            "invalid_payload",
                            "member_stop_ids",
                            format!("{what}: member ids are strings"),
                        )
                    })?;
                    member(s)?;
                }
                count = Some(list.len());
            } else if let Some(members) = m.get("members") {
                let list = members.as_array().ok_or_else(|| {
                    Finding::error(
                        "invalid_payload",
                        "members",
                        format!("{what}: members must be a list of {{stop_id, platform_code?}}"),
                    )
                })?;
                for v in list {
                    let o = v.as_object().ok_or_else(|| {
                        Finding::error(
                            "invalid_payload",
                            "members",
                            format!("{what}: each member is {{stop_id, platform_code?}}"),
                        )
                    })?;
                    allow_only(o, &["stop_id", "platform_code"], what)?;
                    let s = req_string(o, "stop_id", what)?;
                    member(s)?;
                    opt_string(o, "platform_code", what)?;
                    if let Some(p) = o.get("platform_code").and_then(Value::as_str) {
                        if p.trim().chars().count() > PLATFORM_CODE_MAX_CHARS {
                            return Err(Finding::error(
                                "invalid_platform_code",
                                s,
                                format!(
                                    "{what}: the platform label of {s} is longer than {PLATFORM_CODE_MAX_CHARS} characters"
                                ),
                            ));
                        }
                    }
                }
                count = Some(list.len());
            } else if create {
                return Err(Finding::error(
                    "invalid_payload",
                    "members",
                    format!("{what}: members (or member_stop_ids) is required"),
                ));
            }
            // to empty or shrink a station below two stops, dissolve it instead
            if let Some(why) = count.and_then(|n| too_few_members(entity_key, n)) {
                return Err(Finding::error(
                    "too_few_members",
                    entity_key,
                    format!("{what}: {why}"),
                ));
            }
            Ok(())
        }
        ("feed_config", "update") => {
            let m = obj(after, what)?;
            allow_only(m, &FEED_CONFIG_FIELDS, what)?;
            // an empty change is refused as it always was, by the one field
            // every feed_config change used to carry
            if m.is_empty() {
                return Err(Finding::error(
                    "invalid_data_source",
                    "data_source",
                    format!("{what}: nothing to change (data_source is 'db' or 'preprocessed')"),
                ));
            }
            let text_in = |key: &str, allowed: &[&str], code: &str| match m.get(key) {
                None => Ok(()),
                Some(v) if v.as_str().is_some_and(|s| allowed.contains(&s)) => Ok(()),
                Some(_) => Err(Finding::error(
                    code,
                    key,
                    format!(
                        "{what}: {key} is {}",
                        allowed
                            .iter()
                            .map(|a| format!("'{a}'"))
                            .collect::<Vec<_>>()
                            .join(" or ")
                    ),
                )),
            };
            text_in("data_source", &DATA_SOURCES, "invalid_data_source")?;
            text_in("trips_source", &TRIPS_SOURCES, "invalid_trips_source")?;
            text_in("schedule_sync", &SCHEDULE_SYNCS, "invalid_payload")?;
            for (key, range) in [
                ("default_run_s", DEFAULT_RUN_RANGE),
                ("default_dwell_s", DEFAULT_DWELL_RANGE),
            ] {
                if let Some(v) = m.get(key) {
                    if !v.as_i64().is_some_and(|n| range.contains(&n)) {
                        return Err(Finding::error(
                            "invalid_payload",
                            key,
                            format!(
                                "{what}: {key} is whole seconds from {} to {}",
                                range.start(),
                                range.end()
                            ),
                        ));
                    }
                }
            }
            if m.get("sync_running_times").is_some_and(|v| !v.is_boolean()) {
                return Err(Finding::error(
                    "invalid_payload",
                    "sync_running_times",
                    format!("{what}: sync_running_times is true or false"),
                ));
            }
            if m.get("use_stages").is_some_and(|v| !v.is_boolean()) {
                return Err(Finding::error(
                    "invalid_payload",
                    "use_stages",
                    format!("{what}: use_stages is true or false"),
                ));
            }
            Ok(())
        }
        _ => Err(Finding::error(
            "invalid_change",
            format!("{entity}/{op}"),
            format!("unsupported change {entity}/{op}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stage_row(stop: Option<&str>, typ: &str) -> StageRow {
        StageRow {
            stop_id: stop.map(str::to_string),
            stop_type: typ.into(),
            marker_id: None,
            marker_name: None,
            marker_lat: None,
            marker_lon: None,
            stop_name_override: None,
        }
    }

    #[test]
    fn stage_rows_are_checked_for_what_no_route_can_fix() {
        assert_eq!(check_stage_rows(&[])[0].code, "stage_empty");
        let ok = [
            stage_row(Some("A"), "NEW STOP"),
            stage_row(Some("B"), "INTERMEDIATE STOP"),
        ];
        assert!(check_stage_rows(&ok).is_empty());
        let two = [
            stage_row(Some("A"), "NEW STOP"),
            stage_row(Some("B"), "NEW STOP"),
        ];
        assert_eq!(check_stage_rows(&two)[0].code, "stage_two_heads");
        let codes = |rows: &[StageRow]| {
            check_stage_rows(rows)
                .into_iter()
                .map(|f| f.code)
                .collect::<Vec<_>>()
        };
        assert_eq!(codes(&[stage_row(None, "NEW STOP")]), ["stop_missing"]);
        assert_eq!(
            codes(&[stage_row(Some("A"), "BUS STOP")]),
            ["unknown_stop_type"]
        );
        assert_eq!(
            codes(&[stage_row(Some("A"), "ROUTE CORRECTION")]),
            ["marker_has_stop", "marker_position"]
        );
    }

    #[test]
    fn stage_numbers_count_on_from_the_last_one_given() {
        let l = |id: &str, no: Option<i32>| StageLink {
            stage_id: id.into(),
            direction: None,
            stage_no: no,
        };
        assert_eq!(stage_numbers(&[]), Vec::<i32>::new());
        assert_eq!(
            stage_numbers(&[l("a", None), l("b", None), l("c", None)]),
            [1, 2, 3]
        );
        // a fare chart that skips a number keeps counting from it
        assert_eq!(
            stage_numbers(&[l("a", None), l("b", Some(5)), l("c", None)]),
            [1, 5, 6]
        );
    }

    #[test]
    fn a_route_flattens_from_its_stages() {
        let s1 = stored_stage_rows(
            "stg_a",
            &[
                stage_row(Some("A "), "NEW STOP"),
                StageRow {
                    marker_lat: Some(13.0),
                    marker_lon: Some(80.2),
                    ..stage_row(None, "ROUTE CORRECTION")
                },
                stage_row(Some("B"), "INTERMEDIATE STOP"),
            ],
        );
        assert_eq!(s1[0].stop_id.as_deref(), Some("A"));
        assert_eq!(s1[1].marker_id.as_deref(), Some("rc_stg_a_2"));
        let s2 = [stage_row(Some("C"), "NEW STOP")];
        let rows = flatten_stages([(1, "ONE", s1.as_slice()), (2, "TWO", &s2[..])]);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.iter()
                .map(|r| (r.stage_no, r.stage_name.as_str()))
                .collect::<Vec<_>>(),
            [(1, "ONE"), (1, "ONE"), (1, "ONE"), (2, "TWO")]
        );
        // what a stage makes is a route the route rules accept
        assert!(check_route_rows(&rows).is_empty());
    }

    #[test]
    fn a_route_ends_at_its_last_stages_stage_stop() {
        let stops = |rows: &[RouteRow]| {
            rows.iter()
                .map(|r| r.stop_id.clone().unwrap_or_else(|| "rc".into()))
                .collect::<Vec<_>>()
        };
        let marker = StageRow {
            marker_lat: Some(13.0),
            marker_lon: Some(80.2),
            ..stage_row(None, "ROUTE CORRECTION")
        };
        let first = [
            stage_row(Some("A"), "NEW STOP"),
            stage_row(Some("B"), "INTERMEDIATE STOP"),
        ];
        // ADYAR DEPOT as the routes going on through it list it
        let depot = [
            stage_row(Some("D"), "NEW STOP"),
            marker.clone(),
            stage_row(Some("J"), "INTERMEDIATE STOP"),
            stage_row(Some("L"), "INTERMEDIATE STOP"),
        ];
        // a route ending there stops at the depot
        let ends = flatten_stages([(1, "ONE", &first[..]), (2, "DEPOT", &depot[..])]);
        assert_eq!(stops(&ends), ["A", "B", "D"]);
        assert!(check_route_rows(&ends).is_empty());
        // a route going on through it keeps every stop it lists
        let next = [stage_row(Some("T"), "NEW STOP")];
        let through = flatten_stages([
            (1, "ONE", &first[..]),
            (2, "DEPOT", &depot[..]),
            (3, "NEXT", &next[..]),
        ]);
        assert_eq!(stops(&through), ["A", "B", "D", "rc", "J", "L", "T"]);
        // a route of one stage has no last stage apart from its first
        let alone = flatten_stages([(1, "DEPOT", &depot[..])]);
        assert_eq!(stops(&alone), ["D", "rc", "J", "L"]);
        // a marker before the stage stop still draws the way into it
        let shaped = [
            marker.clone(),
            stage_row(Some("D"), "NEW STOP"),
            marker.clone(),
        ];
        let rows = flatten_stages([(1, "ONE", &first[..]), (2, "DEPOT", &shaped[..])]);
        assert_eq!(stops(&rows), ["A", "B", "rc", "D"]);
        // a jump stop opening the last stage is where the route ends
        let jump = [
            stage_row(Some("V"), "JUMP STOP"),
            stage_row(Some("W"), "INTERMEDIATE STOP"),
        ];
        let rows = flatten_stages([(1, "ONE", &first[..]), (2, "JUMP", &jump[..])]);
        assert_eq!(stops(&rows), ["A", "B", "V"]);
        // a last stage with no stage stop is kept whole
        let none = [stage_row(Some("X"), "INTERMEDIATE STOP")];
        let rows = flatten_stages([(1, "ONE", &first[..]), (2, "NONE", &none[..])]);
        assert_eq!(stops(&rows), ["A", "B", "X"]);
        assert_eq!(last_stage_len([]), 0);
    }

    #[test]
    fn stage_payloads() {
        let rows = json!([{"stop_id": "A", "stop_type": "NEW STOP"}]);
        let create = |key: &str, after: Value| check_payload("stage", "create", key, &after);
        assert!(create(
            "stg_1",
            json!({"stage_id": "stg_1", "name": "X", "rows": rows})
        )
        .is_ok());
        assert_eq!(
            create(
                "stg_1",
                json!({"stage_id": "stg_2", "name": "X", "rows": rows})
            )
            .unwrap_err()
            .code,
            "invalid_payload"
        );
        assert!(create("stg_1", json!({"stage_id": "stg_1", "name": "X"})).is_err());
        assert!(create(
            "stg_1",
            json!({"stage_id": "stg_1", "name": " ", "rows": rows})
        )
        .is_err());
        assert!(create(
            "stg_1",
            json!({"stage_id": "stg_1", "name": "X", "rows": [{"stop_id": "A", "stop_type": "NEW STOP", "stage_no": 1}]})
        )
        .is_err());
        let update = |after: Value| check_payload("stage", "update", "stg_1", &after);
        assert!(update(json!({"name": "Y"})).is_ok());
        assert!(update(json!({"description": null})).is_ok());
        assert!(update(json!({})).is_err());
        assert!(update(json!({"stage_id": "stg_2"})).is_err());
        assert!(check_payload("stage", "delete", "stg_1", &Value::Null).is_ok());

        let replace = |after: Value| check_payload("route_stages", "replace", "R1", &after);
        assert!(replace(json!({"stages": [{"stage_id": "a"}, {"stage_id": "b", "stage_no": 3}], "base_stages_hash": "h"})).is_ok());
        assert!(replace(json!({"stages": [], "base_stages_hash": "h"})).is_ok());
        assert!(replace(json!({"stages": [{"stage_id": "a"}]})).is_err());
        assert!(replace(json!({"stages": [{"stage_id": " "}], "base_stages_hash": "h"})).is_err());
        assert!(replace(json!({"stages": [{"id": "a"}], "base_stages_hash": "h"})).is_err());
        assert_eq!(
            replace(json!({"stages": [{"stage_id": "a"}, {"stage_id": "b"}, {"stage_id": " a"}], "base_stages_hash": "h"}))
                .unwrap_err()
                .code,
            "stage_repeated"
        );
    }

    #[test]
    fn feed_config_payloads() {
        let check = |after: Value| check_payload("feed_config", "update", "feed", &after);
        assert!(check(json!({"data_source": "db"})).is_ok());
        assert!(check(json!({"data_source": "preprocessed"})).is_ok());
        for bad in [
            json!({"data_source": "nonsense"}),
            json!({"data_source": null}),
            json!({}),
        ] {
            assert_eq!(check(bad).unwrap_err().code, "invalid_data_source");
        }
        // nothing else about a feed is a change
        let stray = check(json!({"data_source": "db", "version": 9})).unwrap_err();
        assert_eq!(stray.code, "invalid_payload");
        // the trips settings of section 16
        assert!(
            check(json!({"trips_source": "db", "default_run_s": 100, "default_dwell_s": 0}))
                .is_ok()
        );
        assert!(check(json!({"schedule_sync": "mtc", "sync_running_times": true})).is_ok());
        assert_eq!(
            check(json!({"trips_source": "otp"})).unwrap_err().code,
            "invalid_trips_source"
        );
        for bad in [
            json!({"default_run_s": 0}),
            json!({"default_dwell_s": -1}),
            json!({"default_run_s": "120"}),
            json!({"sync_running_times": 1}),
            json!({"schedule_sync": "gtfs"}),
        ] {
            assert_eq!(check(bad).unwrap_err().code, "invalid_payload");
        }
        assert_eq!(
            check_payload("feed_config", "delete", "feed", &Value::Null)
                .unwrap_err()
                .code,
            "invalid_change"
        );
    }

    #[test]
    fn a_merge_may_carry_its_position_review() {
        let merge = |after: Value| check_payload("stop", "merge", "S", &after);
        assert!(merge(json!({"into_stop_id": "C", "position_review_id": 7})).is_ok());
        assert!(merge(json!({"into_stop_id": "C", "position_review_id": null})).is_ok());
        assert_eq!(
            merge(json!({"into_stop_id": "C", "position_review_id": 0}))
                .unwrap_err()
                .code,
            "invalid_payload"
        );
    }

    fn row(stop: &str, t: &str, no: i32, name: &str) -> RouteRow {
        RouteRow {
            stop_id: Some(stop.to_string()),
            stop_type: t.to_string(),
            stage_no: no,
            stage_name: name.to_string(),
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
        }
    }

    fn marker(no: i32, name: &str, pos: Option<(f64, f64)>) -> RouteRow {
        RouteRow {
            stop_id: None,
            stop_type: "ROUTE CORRECTION".into(),
            stage_no: no,
            stage_name: name.into(),
            marker_id: Some("m1".into()),
            marker_name: Some("ROUTE CORRECTION".into()),
            marker_lat: pos.map(|p| p.0),
            marker_lon: pos.map(|p| p.1),
            stop_name_override: None,
            provider_id: None,
            pickup_type: None,
            drop_off_type: None,
            timepoint: None,
            stop_headsign: None,
            ..Default::default()
        }
    }

    fn codes(f: &[Finding]) -> Vec<&str> {
        f.iter()
            .filter(|x| x.level == Level::Error)
            .map(|x| x.code.as_str())
            .collect()
    }

    fn good() -> Vec<RouteRow> {
        vec![
            row("A", "NEW STOP", 1, "ADYAR"),
            row("B", "INTERMEDIATE STOP", 1, "ADYAR"),
            marker(1, "ADYAR", Some((13.0, 80.2))),
            row("J", "JUMP STOP", 1, "ADYAR"),
            row("C", "NEW STOP", 2, "GUINDY"),
            row("D", "INTERMEDIATE STOP", 2, "GUINDY"),
        ]
    }

    #[test]
    fn a_feed_without_fare_stages_is_held_to_its_stops_only() {
        // what a metro stop order looks like: stage 0, no stage name, every
        // row a NEW STOP - and one stop called twice in a row
        let mut rows = vec![
            row("A", "INTERMEDIATE STOP", 0, ""),
            row("B", "NEW STOP", 0, ""),
            row("B", "NEW STOP", 0, ""),
        ];
        rows[1].stage_no = 3;
        assert_eq!(
            codes(&check_route_rows_for(&rows, false)),
            vec!["stop_repeated"]
        );
        // the same rows on a fare-stage feed break every stage rule too
        let checked = check_route_rows_for(&rows, true);
        let fare = codes(&checked);
        for code in [
            "stage_name_missing",
            "intermediate_before_stage",
            "first_stop_not_stage",
        ] {
            assert!(fare.contains(&code), "{code}: {fare:?}");
        }
        assert!(codes(&check_route_rows_for(&rows[..1], false)).contains(&"too_few_stops"));
    }

    #[test]
    fn a_well_formed_route_passes() {
        assert!(codes(&check_route_rows(&good())).is_empty());
    }

    #[test]
    fn intermediate_must_carry_the_preceding_stage() {
        let mut rows = good();
        rows[5].stage_no = 1;
        rows[5].stage_name = "ADYAR".into();
        let f = check_route_rows(&rows);
        assert!(codes(&f).contains(&"fare_stage_mismatch"));
        // stage number right but name wrong is still a mismatch
        let mut rows = good();
        rows[1].stage_name = "ADYAR B.T".into();
        assert_eq!(codes(&check_route_rows(&rows)), vec!["fare_stage_mismatch"]);
    }

    #[test]
    fn a_jump_stop_may_open_a_stage_of_its_own() {
        // what MTC's route 10 does: the bus passes stage 2 without stopping,
        // and the stops after it are in stage 2
        let mut rows = good();
        rows.insert(4, row("K", "JUMP STOP", 2, "KOTTUR"));
        rows.insert(5, row("L", "INTERMEDIATE STOP", 2, "KOTTUR"));
        rows[6].stage_no = 3;
        rows[7].stage_no = 3;
        assert!(codes(&check_route_rows(&rows)).is_empty());
        // a run of jump stops, each its own stage
        let mut run = rows.clone();
        run.insert(5, row("P", "JUMP STOP", 3, "PORUR"));
        for r in &mut run[6..] {
            r.stage_no += 1;
        }
        run[6].stage_name = "PORUR".into();
        assert!(codes(&check_route_rows(&run)).is_empty(), "{run:?}");
        // a stop after the jump stop still in the stage before it
        let mut stale = rows.clone();
        stale[5].stage_no = 1;
        stale[5].stage_name = "ADYAR".into();
        assert_eq!(
            codes(&check_route_rows(&stale)),
            vec!["stage_decreases", "fare_stage_mismatch"]
        );
        // the stage number of the stage it is in, with another name
        let mut named = good();
        named[3].stage_name = "JUMP".into();
        assert_eq!(
            codes(&check_route_rows(&named)),
            vec!["fare_stage_mismatch"]
        );
    }

    #[test]
    fn stage_numbers_never_decrease_and_first_stop_is_a_stage() {
        let mut rows = good();
        rows[4].stage_no = 0;
        rows[5].stage_no = 0;
        assert!(codes(&check_route_rows(&rows)).contains(&"stage_decreases"));
        let rows = vec![
            row("B", "INTERMEDIATE STOP", 1, "X"),
            row("A", "NEW STOP", 1, "X"),
        ];
        let c = check_route_rows(&rows);
        assert!(codes(&c).contains(&"first_stop_not_stage"));
        assert!(codes(&c).contains(&"intermediate_before_stage"));
    }

    #[test]
    fn repeated_stops_markers_and_missing_ids() {
        let mut rows = good();
        rows.insert(1, row("A", "INTERMEDIATE STOP", 1, "ADYAR"));
        assert_eq!(codes(&check_route_rows(&rows)), vec!["stop_repeated"]);
        let mut rows = good();
        rows[2] = marker(1, "ADYAR", None);
        assert_eq!(codes(&check_route_rows(&rows)), vec!["marker_position"]);
        let mut rows = good();
        rows[1].stop_id = None;
        assert_eq!(codes(&check_route_rows(&rows)), vec!["stop_missing"]);
        let mut rows = good();
        rows[2].stop_id = Some("A".into());
        assert!(codes(&check_route_rows(&rows)).contains(&"marker_has_stop"));
        assert!(
            codes(&check_route_rows(&[row("A", "NEW STOP", 1, "X")])).contains(&"too_few_stops")
        );
        let mut rows = good();
        rows[1].stop_type = "BUS STOP".into();
        assert!(codes(&check_route_rows(&rows)).contains(&"unknown_stop_type"));
    }

    #[test]
    fn old_problems_become_warnings_new_ones_stay_errors() {
        let mut live = good();
        live[5].stage_no = 1;
        live[5].stage_name = "ADYAR".into();
        let live_f = check_route_rows(&live);
        // an unrelated edit keeps the old mismatch: warning only
        let mut edited = live.clone();
        edited[0].stage_name = "ADYAR".into();
        let graded = grade_against_live(check_route_rows(&edited), &live_f);
        assert!(codes(&graded).is_empty());
        assert!(graded.iter().any(|f| f.level == Level::Warning));
        // a second, new mismatch is an error
        let mut worse = live.clone();
        worse[1].stage_no = 2;
        worse[1].stage_name = "GUINDY".into();
        let graded = grade_against_live(check_route_rows(&worse), &live_f);
        assert!(codes(&graded).contains(&"fare_stage_mismatch"));
    }

    #[test]
    fn a_split_keeps_old_problems_old() {
        // S is called back to back with the wrong fare stage; C's stage is wrong too
        let live = vec![
            row("A", "NEW STOP", 1, "ADYAR"),
            row("S", "INTERMEDIATE STOP", 1, "WRONG"),
            row("S", "INTERMEDIATE STOP", 1, "WRONG"),
            row("C", "INTERMEDIATE STOP", 2, "ADYAR"),
            row("B", "NEW STOP", 2, "GUINDY"),
        ];
        let point = |rows: &[RouteRow], from: &str, to: &str| -> Vec<RouteRow> {
            rows.iter()
                .map(|r| {
                    let mut r = r.clone();
                    if r.stop_id.as_deref() == Some(from) {
                        r.stop_id = Some(to.into());
                    }
                    r
                })
                .collect()
        };
        let split = point(&live, "S", "ed_new");
        assert_eq!(
            repointed_stops(&live, &split),
            HashMap::from([("ed_new".to_string(), "S".to_string())])
        );
        // graded plainly, S's old problems look new under its new id
        let plain = grade_against_live(check_route_rows(&split), &check_route_rows(&live));
        assert_eq!(
            codes(&plain),
            vec![
                "fare_stage_mismatch",
                "fare_stage_mismatch",
                "stop_repeated"
            ]
        );
        // as a re-pointing, all four are what the route already had
        let graded = grade_repointed(&split, &live, true);
        assert!(codes(&graded).is_empty(), "{graded:?}");
        assert_eq!(graded.len(), 4, "{graded:?}");
        // a row that changes more than its stop brings its own problem
        let mut worse = split.clone();
        worse[3].stage_name = "OTHER".into();
        assert_eq!(
            codes(&grade_repointed(&worse, &live, true)),
            vec!["fare_stage_mismatch"]
        );
        // pointing a row at a stop the route already calls is no re-pointing:
        // the repeat it makes is new
        let onto_a = vec![
            row("A", "NEW STOP", 1, "ADYAR"),
            row("A", "NEW STOP", 2, "GUINDY"),
        ];
        let before = vec![
            row("A", "NEW STOP", 1, "ADYAR"),
            row("B", "NEW STOP", 2, "GUINDY"),
        ];
        assert!(repointed_stops(&before, &onto_a).is_empty());
        assert_eq!(
            codes(&grade_repointed(&onto_a, &before, true)),
            vec!["stop_repeated"]
        );
        // one new id for two live stops is not a re-pointing either
        let mut two = live.clone();
        two[3].stop_id = Some("ed_new".into());
        two[1].stop_id = Some("ed_new".into());
        two[2].stop_id = Some("ed_new".into());
        assert!(repointed_stops(&live, &two).is_empty());
        // nor a list of another length
        assert!(repointed_stops(&live, &split[1..]).is_empty());
        // a stage name missing names the stop as Some("id")
        let mut unnamed = live.clone();
        unnamed[1].stage_name = " ".into();
        let graded = grade_repointed(&point(&unnamed, "S", "ed_new"), &unnamed, true);
        assert!(codes(&graded).is_empty(), "{graded:?}");
    }

    #[test]
    fn payload_shapes() {
        assert!(check_payload("stop", "update", "A", &json!({"name": "ADYAR"})).is_ok());
        assert!(check_payload("stop", "update", "A", &json!({"lat": 13.0, "lon": 80.2})).is_ok());
        assert!(check_payload("stop", "update", "A", &json!({"lat": 13.0})).is_err());
        assert!(check_payload("stop", "update", "A", &json!({"lat": 95.0, "lon": 80.2})).is_err());
        assert!(check_payload("stop", "update", "A", &json!({"stop_type": "x"})).is_err());
        assert!(check_payload("stop", "update", "A", &json!({})).is_err());
        assert!(check_payload("stop", "update", "A", &json!({"name": "  "})).is_err());
        // a move made from a position review names it
        let update = |after: Value| check_payload("stop", "update", "A", &after);
        assert!(update(json!({"lat": 13.0, "lon": 80.2, "position_review_id": 7})).is_ok());
        assert!(update(json!({"lat": 13.0, "lon": 80.2, "position_review_id": null})).is_ok());
        for bad in [
            json!({"position_review_id": 7}),
            json!({"name": "ADYAR", "position_review_id": 7}),
            json!({"lat": 13.0, "lon": 80.2, "position_review_id": "7"}),
            json!({"lat": 13.0, "lon": 80.2, "position_review_id": 0}),
            json!({"lat": 13.0, "lon": 80.2, "position_review_id": 7.5}),
        ] {
            assert!(update(bad.clone()).is_err(), "{bad}");
        }
        // and a split's new stop and stop lists carry it too, stored and ignored
        let create = |review: Value| {
            check_payload(
                "stop",
                "create",
                "ed_0000000001",
                &json!({"stop_id": "ed_0000000001", "name": "New", "lat": 13.0, "lon": 80.0, "position_review_id": review}),
            )
        };
        assert!(create(json!(7)).is_ok() && create(Value::Null).is_ok());
        assert!(create(json!("7")).is_err() && create(json!(-1)).is_err());
        let replace = |review: Value| {
            check_payload(
                "route_stops",
                "replace",
                "R",
                &json!({"base_rows_hash": "abc", "position_review_id": review,
                        "rows": [{"stop_id": "A", "stop_type": "NEW STOP", "stage_no": 1, "stage_name": "X"}]}),
            )
        };
        assert!(replace(json!(7)).is_ok() && replace(Value::Null).is_ok());
        assert!(replace(json!(true)).is_err());
        assert!(check_payload(
            "stop",
            "create",
            "N1",
            &json!({"stop_id": "N1", "name": "New", "lat": 13.0, "lon": 80.0})
        )
        .is_ok());
        assert!(check_payload(
            "stop",
            "create",
            "N1",
            &json!({"stop_id": "N:1", "name": "New", "lat": 13.0, "lon": 80.0})
        )
        .is_err());
        assert!(check_payload(
            "stop",
            "create",
            "N2",
            &json!({"stop_id": "N1", "name": "New", "lat": 13.0, "lon": 80.0})
        )
        .is_err());
        assert!(check_payload("stop", "delete", "A", &Value::Null).is_ok());
        assert!(check_payload("route", "update", "R", &json!({"color": "#00AA11"})).is_ok());
        assert!(check_payload("route", "update", "R", &json!({"color": "green"})).is_err());
        assert!(check_payload(
            "route",
            "update",
            "R",
            &json!({"encoded_polyline": "_p~iF~ps|U_ulLnnqC_mqNvxq`@"})
        )
        .is_ok());
        assert!(
            check_payload("route", "update", "R", &json!({"encoded_polyline": "!!!"})).is_err()
        );
        // in GIMS's lists or not (section 18.17): true or false, never null
        assert!(check_payload("route", "update", "R", &json!({"active": false})).is_ok());
        assert!(check_payload("route", "update", "R", &json!({"active": true})).is_ok());
        for bad in [json!(null), json!("no"), json!(0)] {
            assert!(
                check_payload("route", "update", "R", &json!({ "active": bad })).is_err(),
                "{bad}"
            );
        }
        // the fare classification (section 18.18): a string, null to clear, nothing else
        assert!(check_payload(
            "route",
            "update",
            "R",
            &json!({"route_tag": "METRO_FEEDER"})
        )
        .is_ok());
        assert!(check_payload("route", "update", "R", &json!({"route_tag": null})).is_ok());
        assert!(check_payload("route", "update", "R", &json!({"route_tag": 123})).is_err());
        assert!(check_payload("route", "update", "R", &json!({"route_tag": true})).is_err());
        assert!(check_payload(
            "route_stops",
            "replace",
            "R",
            &json!({"base_rows_hash": "abc", "rows": [{"stop_id": "A", "stop_type": "NEW STOP", "stage_no": 1, "stage_name": "X"}]})
        )
        .is_ok());
        assert!(check_payload("route_stops", "replace", "R", &json!({"rows": []})).is_err());
        assert!(check_payload(
            "route_stops",
            "replace",
            "R",
            &json!({"base_rows_hash": "abc", "rows": [{"stop_id": "A", "stop_type": "NEW STOP", "stage_no": 1, "stage_name": "X", "bogus": 1}]})
        )
        .is_err());
        assert!(check_payload("station", "create", "S", &json!({"station_id": "S", "name": "Adyar", "lat": 13.0, "lon": 80.2, "member_stop_ids": ["A", "B"]})).is_ok());
        assert!(check_payload("station", "create", "S", &json!({"station_id": "S", "name": "Adyar", "lat": 13.0, "lon": 80.2, "member_stop_ids": ["A", "A"]})).is_err());
        assert!(check_payload("station", "create", "S", &json!({"station_id": "S", "name": "Adyar", "lat": 13.0, "lon": 80.2, "member_stop_ids": ["S"]})).is_err());
        assert!(check_payload(
            "station",
            "update",
            "S",
            &json!({"member_stop_ids": ["A", "B"]})
        )
        .is_ok());
        // a station groups at least two stops; dissolving one is station/delete
        for members in [json!(["A"]), json!([])] {
            let err = check_payload(
                "station",
                "update",
                "S",
                &json!({ "member_stop_ids": members }),
            )
            .unwrap_err();
            assert_eq!(err.code, "too_few_members", "{members}");
        }
        assert_eq!(
            check_payload("station", "create", "S", &json!({"station_id": "S", "name": "Adyar", "lat": 13.0, "lon": 80.2, "member_stop_ids": ["A"]}))
                .unwrap_err()
                .message,
            "station/create: a station groups at least two stops, and S would have only one"
        );
        assert!(check_payload("trip", "update", "T", &json!({})).is_err());
    }

    #[test]
    fn findings_carry_their_row_and_a_label() {
        let mut rows = good();
        rows[5].stage_no = 1;
        rows[5].stage_name = "ADYAR".into();
        let f = check_route_rows_labelled(&rows, true, &|i| format!("sequence {}", (i + 1) * 10));
        let mismatch = f.iter().find(|x| x.code == "fare_stage_mismatch").unwrap();
        assert_eq!(mismatch.row, Some(5));
        assert!(
            mismatch.message.starts_with("sequence 60 (D)"),
            "{}",
            mismatch.message
        );
        // the default label is the row number, as before
        let f = check_route_rows(&rows);
        assert!(f[0].message.starts_with("row 6 (D)"), "{}", f[0].message);
        // keys do not depend on the label, so grading matches either way
        let graded = grade_against_live(
            check_route_rows_labelled(&rows, true, &|i| format!("sequence {i}")),
            &check_route_rows(&rows),
        );
        assert!(codes(&graded).is_empty());
        let few = check_route_rows(&[row("A", "NEW STOP", 1, "X")]);
        assert_eq!(
            few.iter().find(|x| x.code == "too_few_stops").unwrap().row,
            None
        );
    }

    #[test]
    fn minted_stop_ids() {
        let ids: HashSet<String> = (0..2000).map(|_| mint_stop_id()).collect();
        assert_eq!(ids.len(), 2000);
        for id in &ids {
            assert_eq!(id.len(), 13, "{id}");
            assert!(id.starts_with("ed_"));
            assert!(id[3..]
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
            assert!(check_entity_id("stop_id", id).is_ok());
            assert!(check_payload(
                "stop",
                "create",
                id,
                &json!({"stop_id": id, "name": "New", "lat": 13.0, "lon": 80.0})
            )
            .is_ok());
        }
    }

    #[test]
    fn create_keys_settle_from_either_side() {
        let settle = |entity: &str, key: &str, after: Value| {
            let (mut k, mut a) = (key.to_string(), after);
            settle_create_key(entity, "create", &mut k, &mut a);
            (k, a)
        };
        assert_eq!(
            settle("stop", "", json!({"stop_id": " N1 ", "name": "x"})),
            ("N1".into(), json!({"stop_id": "N1", "name": "x"}))
        );
        assert_eq!(
            settle("route", "R9", json!({"short_name": "9"})),
            ("R9".into(), json!({"route_id": "R9", "short_name": "9"}))
        );
        // neither side: a stop the server mints an id for
        assert_eq!(
            settle("stop", "", json!({"stop_id": null, "name": "x"})),
            ("".into(), json!({"name": "x"}))
        );
        // a mismatch is left for check_payload to refuse
        let (k, a) = settle("station", "S1", json!({"station_id": "S2"}));
        assert_eq!((k.as_str(), &a["station_id"]), ("S1", &json!("S2")));
        // not a create: untouched
        let (mut k, mut a) = (String::new(), json!({"name": "x"}));
        settle_create_key("stop", "update", &mut k, &mut a);
        assert_eq!((k.as_str(), a), ("", json!({"name": "x"})));
    }

    #[test]
    fn route_create_and_delete_shapes() {
        let ok = |after: Value| check_payload("route", "create", "R9", &after);
        assert!(ok(json!({"route_id": "R9", "short_name": "9"})).is_ok());
        assert!(ok(
            json!({"route_id": "R9", "short_name": "9", "long_name": "A To B",
            "route_type": 3, "color": "#00aa11", "agency_id": "CUMTA"})
        )
        .is_ok());
        assert!(ok(json!({"route_id": "R9", "short_name": "9", "route_type": 715})).is_ok());
        let code = |after: Value| ok(after).unwrap_err().code;
        assert_eq!(code(json!({"route_id": "R9"})), "invalid_payload");
        assert_eq!(
            code(json!({"route_id": "R9", "short_name": " "})),
            "invalid_payload"
        );
        assert_eq!(
            code(json!({"route_id": "R:9", "short_name": "9"})),
            "invalid_id"
        );
        assert_eq!(
            code(json!({"route_id": "R8", "short_name": "9"})),
            "invalid_payload"
        );
        assert_eq!(
            code(json!({"route_id": "R9", "short_name": "9", "color": "red"})),
            "invalid_color"
        );
        assert_eq!(
            code(json!({"route_id": "R9", "short_name": "9", "route_type": 9})),
            "invalid_route_type"
        );
        assert_eq!(
            code(json!({"route_id": "R9", "short_name": "9", "route_type": "3"})),
            "invalid_route_type"
        );
        // routes.txt's own fields, text_color among them (section 18)
        assert!(ok(
            json!({"route_id": "R9", "short_name": "9", "text_color": "#000000",
            "route_url": "https://example.com/9", "route_sort_order": 4})
        )
        .is_ok());
        assert_eq!(
            code(json!({"route_id": "R9", "short_name": "9", "text_color": "black"})),
            "invalid_color"
        );
        assert_eq!(
            code(json!({"route_id": "R9", "short_name": "9", "continuous_pickup": 7})),
            "invalid_value"
        );
        assert!(check_payload("route", "delete", "R9", &Value::Null).is_ok());
        assert!(check_payload("route", "delete", "R9", &json!({})).is_err());
        assert!(valid_route_type(0) && valid_route_type(12) && valid_route_type(1702));
        assert!(!valid_route_type(8) && !valid_route_type(99) && !valid_route_type(-1));
    }

    #[test]
    fn descriptions_and_platform_labels_have_a_length() {
        let update = |after: Value| check_payload("stop", "update", "S1", &after);
        assert!(update(json!({"description": "Opposite the temple tank"})).is_ok());
        // null and blank clear it; on its own it is a change
        assert!(update(json!({"description": null})).is_ok());
        assert!(update(json!({"description": "  "})).is_ok());
        assert_eq!(
            update(json!({"description": 5})).unwrap_err().code,
            "invalid_payload"
        );
        // characters, not bytes, once trimmed
        let fits = format!("  {}  ", "é".repeat(DESCRIPTION_MAX_CHARS));
        assert!(update(json!({"description": fits})).is_ok());
        let long = "x".repeat(DESCRIPTION_MAX_CHARS + 1);
        let f = update(json!({"description": long})).unwrap_err();
        assert_eq!(f.code, "description_too_long");
        assert!(f.message.contains("S1") && f.message.contains("500"));
        let label = "x".repeat(PLATFORM_CODE_MAX_CHARS + 1);
        assert_eq!(
            update(json!({"platform_code": label})).unwrap_err().code,
            "invalid_platform_code"
        );
        let create = |extra: Value| {
            let mut after = json!({"stop_id": "N1", "name": "New", "lat": 13.0, "lon": 80.2});
            after
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            check_payload("stop", "create", "N1", &after)
        };
        assert!(create(json!({"description": "By gate 2", "platform_code": "Towards X"})).is_ok());
        assert_eq!(
            create(json!({"description": long})).unwrap_err().code,
            "description_too_long"
        );
        // a duplicate names the stop it was made from (section 36)
        assert!(create(json!({"cloned_from": "S1"})).is_ok());
        assert!(create(json!({"cloned_from": null})).is_ok());
        for (bad, code) in [
            (json!({"cloned_from": "N1"}), "invalid_payload"),
            (json!({"cloned_from": 7}), "invalid_payload"),
            (json!({"cloned_from": "not an id"}), "invalid_id"),
            (json!({"cloned_from": ""}), "invalid_id"),
        ] {
            assert_eq!(create(bad.clone()).unwrap_err().code, code, "{bad}");
        }
        // a station has a description, never a platform label of its own
        let station = |op: &str, after: Value| check_payload("station", op, "ST", &after);
        assert!(station("update", json!({"description": "Both sides of the road"})).is_ok());
        assert!(station("update", json!({"description": null})).is_ok());
        assert_eq!(
            station("update", json!({"description": long}))
                .unwrap_err()
                .code,
            "description_too_long"
        );
        assert_eq!(
            station("update", json!({"platform_code": "x"}))
                .unwrap_err()
                .code,
            "invalid_payload"
        );
        assert!(station(
            "create",
            json!({"station_id": "ST", "name": "Hub", "lat": 13.0, "lon": 80.2, "description": "The hub",
            "member_stop_ids": ["A", "B"]})
        )
        .is_ok());
    }

    #[test]
    fn station_members_with_platform_codes() {
        let station = |op: &str, after: Value| check_payload("station", op, "S", &after);
        let base = |members: Value| json!({"station_id": "S", "name": "Adyar", "lat": 13.0, "lon": 80.2, "members": members, "proposal_id": 7});
        assert!(station("create", base(json!([{"stop_id": "A", "platform_code": "Towards X"}, {"stop_id": "B"}, {"stop_id": "C", "platform_code": null}]))).is_ok());
        assert!(station(
            "update",
            json!({"members": [{"stop_id": "A"}, {"stop_id": "B"}]})
        )
        .is_ok());
        assert_eq!(
            station("update", json!({"members": [{"stop_id": "A"}]}))
                .unwrap_err()
                .code,
            "too_few_members"
        );
        let long = "x".repeat(PLATFORM_CODE_MAX_CHARS + 1);
        assert_eq!(
            station(
                "create",
                base(json!([{"stop_id": "A", "platform_code": long}, {"stop_id": "B"}]))
            )
            .unwrap_err()
            .code,
            "invalid_platform_code"
        );
        let fits = "é".repeat(PLATFORM_CODE_MAX_CHARS);
        assert!(station(
            "create",
            base(json!([{"stop_id": "A", "platform_code": fits}, {"stop_id": "B"}]))
        )
        .is_ok());
        for bad in [
            json!([{"stop_id": "A"}, {"stop_id": "A"}]),
            json!([{"stop_id": "S"}]),
            json!([{"stop_id": "A", "extra": 1}]),
            json!([{"platform_code": "x"}]),
            json!(["A"]),
            json!([{"stop_id": "A", "platform_code": 5}]),
        ] {
            assert!(station("create", base(bad.clone())).is_err(), "{bad}");
        }
        let mut both = base(json!([{"stop_id": "A"}]));
        both["member_stop_ids"] = json!(["A"]);
        assert!(station("create", both).is_err());
        let mut no_members = base(json!([]));
        no_members.as_object_mut().unwrap().remove("members");
        assert!(station("create", no_members).is_err());
        let mut bad_proposal = base(json!([{"stop_id": "A"}]));
        bad_proposal["proposal_id"] = json!("7");
        assert!(station("create", bad_proposal).is_err());
        assert!(station("update", json!({"proposal_id": 7})).is_err());

        let m = json!({"members": [{"stop_id": " A ", "platform_code": " Towards X "}, {"stop_id": "B"}, {"stop_id": "C", "platform_code": null}]});
        assert_eq!(
            station_members(m.as_object().unwrap()).unwrap(),
            vec![
                MemberSpec {
                    stop_id: "A".into(),
                    platform_code: Some(Some("Towards X".into()))
                },
                MemberSpec {
                    stop_id: "B".into(),
                    platform_code: None
                },
                MemberSpec {
                    stop_id: "C".into(),
                    platform_code: Some(None)
                },
            ]
        );
        let m = json!({"member_stop_ids": ["A"]});
        assert_eq!(
            station_members(m.as_object().unwrap()).unwrap(),
            vec![MemberSpec {
                stop_id: "A".into(),
                platform_code: None
            }]
        );
        assert!(station_members(json!({"name": "x"}).as_object().unwrap()).is_none());
    }

    #[test]
    fn merge_shapes() {
        let merge = |from: &str, after: Value| check_payload("stop", "merge", from, &after);
        assert!(merge("A", json!({"into_stop_id": "B"})).is_ok());
        assert!(merge("A", json!({"into_stop_id": "B", "into_row_version": 3, "keep_name": "from", "keep_position": "into"})).is_ok());
        assert_eq!(
            merge("A", json!({"into_stop_id": "A"})).unwrap_err().code,
            "merge_same_stop"
        );
        // prm_ stops merge too (section 36); the merge warns, the shape is fine
        assert!(merge("prm_A", json!({"into_stop_id": "B"})).is_ok());
        assert!(merge("A", json!({"into_stop_id": "prm_B"})).is_ok());
        for bad in [
            json!({}),
            json!({"into_stop_id": "B", "keep_name": "both"}),
            json!({"into_stop_id": "B", "into_row_version": 0}),
            json!({"into_stop_id": "B", "into_row_version": "3"}),
            json!({"into_stop_id": "B", "name": "x"}),
            Value::Null,
        ] {
            assert!(merge("A", bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn station_merge_shapes() {
        let merge = |from: &str, after: Value| check_payload("station", "merge", from, &after);
        assert!(merge("STN_A", json!({"into_station_id": "STN_B"})).is_ok());
        assert!(merge(
            "STN_A",
            json!({"into_station_id": "STN_B", "into_row_version": 3,
                   "keep_name": "from", "keep_position": "into"})
        )
        .is_ok());
        assert_eq!(
            merge("STN_A", json!({"into_station_id": "STN_A"}))
                .unwrap_err()
                .code,
            "merge_same_station"
        );
        // a station merge is its own change type: the stop merge's field names
        // are not borrowed
        assert!(merge("STN_A", json!({"into_stop_id": "STN_B"})).is_err());
        assert!(merge("prm_A", json!({"into_station_id": "STN_B"})).is_ok());
        for bad in [
            json!({}),
            json!({"into_station_id": ""}),
            json!({"into_station_id": "STN_B", "keep_name": "both"}),
            json!({"into_station_id": "STN_B", "keep_position": true}),
            json!({"into_station_id": "STN_B", "into_row_version": 0}),
            json!({"into_station_id": "STN_B", "into_row_version": "3"}),
            json!({"into_station_id": "STN_B", "name": "x"}),
            json!({"into_station_id": "STN_B", "position_review_id": 7}),
            json!({"into_station_id": 7}),
            Value::Null,
        ] {
            assert!(merge("STN_A", bad.clone()).is_err(), "{bad}");
        }
        // a stop is never merged with the station change type, and the other way
        assert!(check_payload("stop", "merge", "A", &json!({"into_station_id": "B"})).is_err());
    }

    #[test]
    fn merge_effect_on_a_route() {
        let r = |q: i32, s: Option<&str>, t: &str| (q, s.map(str::to_string), t.to_string());
        // MANALI RD.JN on 56D: one id at stage 1, the other at stage 2, back to back
        let rows = vec![
            r(1, Some("FROM"), "NEW STOP"),
            r(2, Some("INTO"), "NEW STOP"),
            r(3, Some("X"), "NEW STOP"),
        ];
        let e = merge_effect(&rows, "FROM", "INTO");
        assert_eq!(e.repeats, vec![(1, 2)]);
        assert_eq!((e.from_seqs, e.into_seqs), (vec![1], vec![2]));
        // markers and unserved rows do not separate two calls
        let rows = vec![
            r(1, Some("INTO"), "NEW STOP"),
            r(2, None, "ROUTE CORRECTION"),
            r(3, Some("J"), "JUMP STOP"),
            r(4, Some("FROM"), "INTERMEDIATE STOP"),
        ];
        assert_eq!(merge_effect(&rows, "FROM", "INTO").repeats, vec![(1, 4)]);
        // apart: no repeat, both called
        let rows = vec![
            r(1, Some("FROM"), "NEW STOP"),
            r(2, Some("X"), "INTERMEDIATE STOP"),
            r(3, Some("INTO"), "NEW STOP"),
        ];
        let e = merge_effect(&rows, "FROM", "INTO");
        assert!(e.repeats.is_empty());
        assert_eq!((e.from_seqs, e.into_seqs), (vec![1], vec![3]));
        // an old repeat of the same id is not the merge's doing
        let rows = vec![
            r(1, Some("FROM"), "NEW STOP"),
            r(2, Some("FROM"), "INTERMEDIATE STOP"),
        ];
        assert!(merge_effect(&rows, "FROM", "INTO").repeats.is_empty());
    }

    #[test]
    fn polyline_decoding() {
        // Google's documented example
        let pts = decode_polyline("_p~iF~ps|U_ulLnnqC_mqNvxq`@").unwrap();
        assert_eq!(pts.len(), 3);
        assert!((pts[0].0 - 38.5).abs() < 1e-9 && (pts[0].1 + 120.2).abs() < 1e-9);
        assert!((pts[2].0 - 43.252).abs() < 1e-9 && (pts[2].1 + 126.453).abs() < 1e-9);
        assert!(decode_polyline("_p~iF~ps|U_").is_none());
    }

    #[test]
    fn distance() {
        let d = haversine_m(13.038743, 80.258956, 13.038566, 80.258869);
        assert!((d - 21.8).abs() < 1.0, "{d}");
    }
}
