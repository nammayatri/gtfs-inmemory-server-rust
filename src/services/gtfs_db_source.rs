//! GTFS feeds whose metadata lives in the internal DB (`gtfs_*` tables, see
//! `docs/gtfs-editor.md` and `db/gtfs_editor/`).
//!
//! A DB feed is the preprocessed feed with its **metadata** replaced: stops,
//! route names, colours, polylines and each route's stop order come from the
//! tables an editor changes, while what the editor does not own - which trips a
//! route runs and when its example trip starts - is carried over from the
//! preprocessed patterns (a [`TripOverlay`] per route).
//!
//! The output is exactly what `gtfs_preprocessor.py` would have produced from a
//! GTFS built out of these tables by `generate_trips_from_db.py`, so everything
//! downstream of `fetch_and_process_data` is unchanged:
//!
//! - **stops**: stops a served route row references, plus each station
//!   (`location_type = 1`) with a platform among them (see
//!   [`listed_stop_ids`]), with `clusterId` carried in `infoJson`.
//! - **patterns**: one per route that has trips. Stops are the route's served
//!   rows (NEW STOP / INTERMEDIATE STOP) in sequence order. Times are the
//!   example trip's own where the DB still spells the route the same way, and
//!   the generator's `start + 135·i` spacing where it does not (see
//!   [`schedule`]). The headsign is the row's own `stop_headsign`, or what the
//!   feed's `headsign_source` falls back to (see [`headsign`]).
//! - **routes**: routes with a pattern.
//!
//! Since section 16 a feed's `trips_source` may say its trips live in these
//! tables too. Then nothing is borrowed from the preprocessed data: every stop
//! order with at least one trip is a pattern, with the public id the
//! preprocessor computes, the trips in `sort_key` order and the first one's
//! times; and `/trip/{id}` is answered from the tables ([`DbTrips`]).

use crate::editor::stages::route_stops_source;
use crate::editor::validation::{is_stage_boundary, SERVED_STOP_TYPES};
use crate::models::{GTFSStop, LatLong, NandiPatternDetails, NandiRoutesRes, NandiStop, NandiTrip};
use crate::services::gtfs_timing::{self, Offsets};
use crate::tools::error::{AppError, AppResult};
use sqlx::postgres::PgPool;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tracing::info;

/// Seconds between consecutive stops in the generator's synthetic schedule.
pub const STOP_INTERVAL_SECONDS: i32 = 135;
/// Dwell at each stop but the last.
pub const DWELL_SECONDS: i32 = 15;

/// What a DB feed borrows from the preprocessed data for one route.
#[derive(Debug, Clone)]
pub struct TripOverlay {
    pub pattern_id: String,
    pub desc: Option<String>,
    /// The route's trips. After a snapshot boot only the example trip is known,
    /// so `trip_count` is authoritative, not `trips.len()`.
    pub trips: Vec<NandiTrip>,
    pub trip_count: i32,
    /// Arrival at the first stop of the example trip, seconds since midnight.
    pub start_seconds: i32,
    /// The example trip's schedule, `(stop code, arrival, departure)` in stop
    /// order - the feed's real timetable, for [`schedule`] to give back when the
    /// DB still spells the route the same way.
    pub schedule: Vec<(String, i32, i32)>,
}

/// Where a DB feed's trips come from (`gtfs_feed.trips_source`, section 16.6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TripsSource {
    /// The preprocessed patterns ([`TripOverlay`]): today's behaviour.
    #[default]
    Preprocessed,
    /// The editor's trip tables.
    Db,
}

impl TripsSource {
    pub fn from_column(value: &str) -> Self {
        match value {
            "db" => Self::Db,
            _ => Self::Preprocessed,
        }
    }
}

/// A stop of a pattern as `/trip/{id}` names it.
#[derive(Debug, Clone)]
pub struct TripStop {
    pub id: String,
    pub code: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    /// The feed's own `stop_sequence` when it numbers its stops otherwise than
    /// 1 to n (0023); None is the stop's position, from 1.
    pub sequence: Option<i32>,
}

#[derive(Debug)]
struct TripPattern {
    /// `{gtfs}:{route}`
    route_id: String,
    stops: Vec<TripStop>,
    /// Per stop: it is out of use, so no trip calls there (section 21). The
    /// stop stays in the pattern because a profile's offsets are positional
    /// over it - dropping it would shift every later stop's time - and is left
    /// out only where a trip's stops are served.
    skip: Vec<bool>,
}

#[derive(Debug)]
struct TripRef {
    pattern: u32,
    /// Index into [`DbTrips::offsets`].
    offsets: u32,
    ref_s: i32,
    direction: Option<i16>,
}

/// A DB-trips feed's trips, for `/trip/{id}`: each trip's stops and times are
/// computed from its pattern, its profile (or the default timing) and its
/// reference time (16.3). Built with the feed, so an edit is served on the poll
/// that loads it.
#[derive(Debug, Default)]
pub struct DbTrips {
    patterns: Vec<TripPattern>,
    offsets: Vec<Arc<Offsets>>,
    trips: HashMap<String, TripRef>,
}

/// One trip of a [`DbTrips`], computed.
#[derive(Debug, Clone)]
pub struct DbTrip {
    /// `{gtfs}:{route}`
    pub route_id: String,
    pub direction: Option<i32>,
    /// The pattern's served stops with `(arrival, departure)`, in order; a
    /// stop's sequence is its own, else its position, from 1.
    pub stops: Vec<(TripStop, i32, i32)>,
}

impl DbTrips {
    pub fn trip(&self, trip_id: &str) -> Option<DbTrip> {
        let t = self.trips.get(trip_id)?;
        let pattern = self.patterns.get(t.pattern as usize)?;
        let offsets = self.offsets.get(t.offsets as usize)?;
        let times = gtfs_timing::stop_times(t.ref_s, offsets);
        Some(DbTrip {
            route_id: pattern.route_id.clone(),
            direction: t.direction.map(i32::from),
            // a stop out of use is not called at, so it is not in the trip
            stops: pattern
                .stops
                .iter()
                .cloned()
                .zip(times)
                .zip(pattern.skip.iter().copied().chain(std::iter::repeat(false)))
                .filter(|(_, skipped)| !skipped)
                .map(|((s, (a, d)), _)| (s, a, d))
                .collect(),
        })
    }

    pub fn len(&self) -> usize {
        self.trips.len()
    }

    pub fn is_empty(&self) -> bool {
        self.trips.is_empty()
    }
}

/// One DB feed, ready for the normal build.
#[derive(Debug, Default)]
pub struct DbFeed {
    pub gtfs_id: String,
    /// `gtfs_feed.version`, read before any row.
    pub version: i64,
    pub routes: Vec<NandiRoutesRes>,
    pub patterns: Vec<NandiPatternDetails>,
    pub stops: Vec<GTFSStop>,
    /// The live stops `stops` leaves out: a stop no served row references,
    /// and a station none of whose platforms is listed (see
    /// [`listed_stop_ids`]). In no list, but a lookup of one by its code still
    /// answers (docs/gtfs-editor.md section 1, "A live stop answers its
    /// code"). Empty for `stops_scope = 'all'`.
    pub unlisted_stops: Vec<GTFSStop>,
    /// The code of an unlisted stop - or of a station none of whose platforms
    /// is listed - pointing at the codes of the listed stops that stand in for
    /// it on the routes that used to call there, best first (see
    /// [`stage_replacements`]; docs/gtfs-editor.md section 1, "An unlisted stop
    /// answers a route lookup with its replacement"). Built only for a feed
    /// served from its stages, whose routes' own lists still name the stops
    /// the stages left out.
    pub replacements: HashMap<String, Vec<String>>,
    /// route code -> polyline (None clears whatever another source set).
    pub polylines: HashMap<String, Option<String>>,
    /// Merged-away stop code -> the code of the stop that survived the merge,
    /// from [`resolve_merge_chains`]. Empty for a feed that has had no merges.
    pub aliases: HashMap<String, String>,
    /// The feed's trips when they come from the tables (`trips_source = 'db'`);
    /// `None` for a feed that takes them from the preprocessed data.
    pub trips: Option<Arc<DbTrips>>,
}

/// A `gtfs_stop` row the editor merged away: deleted, with its provenance
/// naming the stop it was merged into (the merge's step 4, see
/// `docs/gtfs-editor.md` "Merging duplicate stops").
#[derive(Debug, Clone)]
pub struct MergedAwayStop {
    pub stop_id: String,
    /// The feed's public code for it, when the row carries one.
    pub stop_code: Option<String>,
    pub merged_into: String,
}

/// The live stops a merge chain can end at: each live `stop_id` with the public
/// code the feed serves it under, plus every one of those codes, so an alias is
/// never built for a key a live stop already answers to.
#[derive(Debug, Default)]
pub struct LiveStopCodes {
    code_by_id: HashMap<String, String>,
    codes: HashSet<String>,
}

impl LiveStopCodes {
    /// From `(stop_id, public code)` pairs - the loader's non-deleted rows.
    pub fn from_pairs<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Self {
        let code_by_id: HashMap<String, String> = pairs.into_iter().collect();
        let codes = code_by_id.values().cloned().collect();
        Self { code_by_id, codes }
    }

    /// True when a caller holding `key` is holding a live stop, by either
    /// spelling - such a key must never be aliased away.
    fn is_live(&self, key: &str) -> bool {
        self.code_by_id.contains_key(key) || self.codes.contains(key)
    }
}

/// Resolve every merged-away stop to the public code of the live stop at the end
/// of its merge chain: A merged into B and B later into C gives `A -> C`, so a
/// caller holding any id the editor has ever retired lands on what survives
/// today, however many merges ago that was.
///
/// Both spellings of a retired stop are keys - its `stop_id` and its
/// `stop_code` - because a caller holds whichever the feed served it.
///
/// Three chains produce no alias at all, so the ids in them 404 exactly as they
/// do today:
///
/// - a **cycle** (A into B, B back into A - which the editor's own validation
///   refuses, but a hand-written row could not be trusted to),
/// - a **dangling** end: the chain's last target is deleted without a
///   `merged_into` of its own, so nothing survives to answer for it,
/// - a key that is **still live** under either spelling: a live stop always wins
///   over an alias, so a reused id can never be shadowed by a retired one.
pub fn resolve_merge_chains(
    merged: &[MergedAwayStop],
    live: &LiveStopCodes,
) -> HashMap<String, String> {
    let next: HashMap<&str, &str> = merged
        .iter()
        .map(|m| (m.stop_id.as_str(), m.merged_into.as_str()))
        .collect();

    let mut aliases = HashMap::new();
    for m in merged {
        // Walk to the first live stop. `seen` makes a cycle terminate, and a
        // target that is neither live nor itself merged away ends the walk
        // with nothing.
        let mut seen: HashSet<&str> = HashSet::from([m.stop_id.as_str()]);
        let mut target = m.merged_into.as_str();
        let survivor = loop {
            if let Some(code) = live.code_by_id.get(target) {
                break Some(code.clone());
            }
            if !seen.insert(target) {
                break None; // cycle
            }
            match next.get(target) {
                Some(t) => target = t,
                None => break None, // deleted with no merged_into, or no such row
            }
        };
        let Some(survivor) = survivor else { continue };

        for key in [Some(&m.stop_id), m.stop_code.as_ref()]
            .into_iter()
            .flatten()
        {
            if live.is_live(key) || *key == survivor {
                continue;
            }
            aliases.insert(key.clone(), survivor.clone());
        }
    }
    aliases
}

/// The ids of the live `stops` a feed lists. A feed imported whole
/// (`all_stops`, `stops_scope = 'all'`) lists every one. Otherwise a stop is
/// listed when a served row references it (`referenced`), and a station when
/// it is referenced itself or at least one of its platforms is listed.
///
/// A station used to be listed regardless. Since chennai_bus turned stages on
/// (v202, 2026-11-05), 89 of its 2,118 stations (at v209) had every platform
/// left out of the stage lists. Each was still in `/stops/{g}`, the rider app's
/// station list, with nothing under it, and picking one found no route. Such a
/// station is unlisted now, like the stops under it: in no list, search or
/// nearby read, but `/stop/{g}/{code}` still answers for it, and so do its
/// route-stop mappings, through its platforms' stand-ins (see
/// [`stage_replacements`]).
fn listed_stop_ids<'a>(
    stops: &'a HashMap<String, StopRow>,
    referenced: &HashSet<&str>,
    all_stops: bool,
) -> HashSet<&'a str> {
    if all_stops {
        return stops.keys().map(String::as_str).collect();
    }
    let mut listed: HashSet<&'a str> = stops
        .keys()
        .map(String::as_str)
        .filter(|id| referenced.contains(id))
        .collect();
    for s in stops.values() {
        if s.location_type != 0 || !referenced.contains(s.stop_id.as_str()) {
            continue;
        }
        let Some((station_id, station)) = s
            .parent_station
            .as_deref()
            .and_then(|id| stops.get_key_value(id))
        else {
            continue;
        };
        if station.location_type == 1 {
            listed.insert(station_id.as_str());
        }
    }
    listed
}

/// The ids of the live `stops` out of use (docs/gtfs-editor.md section 21): each
/// one flagged, and a station once every platform it is `listed` with is - it
/// would be in the stop list with nothing under it. A station with a platform
/// in use stays in use whatever its own flag says: buses call there.
fn out_of_use_ids<'a>(
    stops: &'a HashMap<String, StopRow>,
    listed: &HashSet<&str>,
) -> HashSet<&'a str> {
    // parent -> whether any of its listed platforms is in use
    let mut in_use_under: HashMap<&str, bool> = HashMap::new();
    for s in stops.values() {
        if s.location_type != 0 || !listed.contains(s.stop_id.as_str()) {
            continue;
        }
        if let Some(parent) = s.parent_station.as_deref() {
            *in_use_under.entry(parent).or_default() |= !s.unserviceable;
        }
    }
    stops
        .values()
        .filter(|s| match in_use_under.get(s.stop_id.as_str()) {
            Some(in_use) if s.location_type == 1 => !in_use,
            _ => s.unserviceable,
        })
        .map(|s| s.stop_id.as_str())
        .collect()
}

/// How far a route's stage-list stop may be from the stop its own list named
/// there and still stand in for it. Measured on prod chennai_bus at v209
/// (2026-11-11): of the 738 unlisted stops a live route's own list still names,
/// 650 have a stage-list stop within 300 m on at least one of those routes, 590
/// of them within 150 m; per (stop, route) the nearest is a median 67 m away.
/// Further than this the route no longer calls anywhere near the old stop, and
/// answering for it would put the rider at the wrong kerb.
pub const REPLACEMENT_RADIUS_M: f64 = 300.0;

/// For every stop a route's **own** list names but its **served** (stage) list
/// does not, the served stops that stand in for it: on each such route, the
/// served stop nearest the old one, within [`REPLACEMENT_RADIUS_M`].
///
/// When chennai_bus turned stages on (v202, 2026-11-05) its stage lists called
/// at other records than its routes' own lists - VELACHERY B.T, not VELACHERY -
/// and the old records stayed live but unlisted. Saved journeys, saved stops and
/// OTP legs built before the switch keep naming them, and every
/// `/route-stop-mapping/{g}/stop/{code}` for one answered 404. The route that
/// used to call at the old stop now calls at its replacement, so the
/// replacement's mapping on that route is the answer the caller wanted.
///
/// - `own_rows`: `(route_id, stop_id)` of the own-list rows naming an unlisted
///   stop, on live routes.
/// - `served_by_route`: each live route's served stop ids.
/// - `position`: `(lat, lon)` of every stop id either names.
///
/// Returns unlisted stop id -> replacement stop ids, ordered by how many of its
/// routes chose each (most first), then by distance, then by id, so the answer
/// is the same on every pod and every reload. A stop no route has a served stop
/// near is left out: it keeps answering 404, as it did.
pub fn stage_replacements(
    own_rows: &[(String, String)],
    served_by_route: &HashMap<String, Vec<String>>,
    position: &HashMap<String, (f64, f64)>,
) -> BTreeMap<String, Vec<String>> {
    // unlisted id -> replacement id -> (routes choosing it, nearest metres)
    let mut chosen: BTreeMap<&str, BTreeMap<&str, (usize, f64)>> = BTreeMap::new();
    let pairs: BTreeSet<(&str, &str)> = own_rows
        .iter()
        .map(|(route, stop)| (route.as_str(), stop.as_str()))
        .collect();
    for (route, stop) in pairs {
        let (Some(&at), Some(served)) = (position.get(stop), served_by_route.get(route)) else {
            continue;
        };
        let nearest = served
            .iter()
            .filter(|s| s.as_str() != stop)
            .filter_map(|s| Some((gtfs_timing::haversine_m(at, *position.get(s)?), s.as_str())))
            .filter(|(m, _)| *m <= REPLACEMENT_RADIUS_M)
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
        if let Some((m, replacement)) = nearest {
            let entry = chosen
                .entry(stop)
                .or_default()
                .entry(replacement)
                .or_insert((0, f64::INFINITY));
            entry.0 += 1;
            entry.1 = entry.1.min(m);
        }
    }
    chosen
        .into_iter()
        .map(|(stop, candidates)| {
            let mut ranked: Vec<(&str, (usize, f64))> = candidates.into_iter().collect();
            ranked.sort_by(|a, b| {
                b.1 .0
                    .cmp(&a.1 .0)
                    .then(a.1 .1.total_cmp(&b.1 .1))
                    .then(a.0.cmp(b.0))
            });
            (
                stop.to_string(),
                ranked.into_iter().map(|(id, _)| id.to_string()).collect(),
            )
        })
        .collect()
}

/// Trip overlays for `gtfs_id`, from preprocessed patterns (JSON boot).
/// A route with several patterns keeps its longest, which is the one the
/// route-stop mapping is built from.
pub fn overlays_from_patterns(
    patterns: &[NandiPatternDetails],
    gtfs_id: &str,
) -> HashMap<String, TripOverlay> {
    let mut by_route: HashMap<String, (usize, TripOverlay)> = HashMap::new();
    let mut counts: HashMap<String, i32> = HashMap::new();
    for p in patterns {
        let Some((g, route)) = p.route_id.split_once(':') else {
            continue;
        };
        if g != gtfs_id {
            continue;
        }
        *counts.entry(route.to_string()).or_insert(0) += p.trips.len() as i32;
        let start = p.stops.first().and_then(|s| s.arrival_time).unwrap_or(0);
        let candidate = TripOverlay {
            pattern_id: p.id.clone(),
            desc: p.desc.clone(),
            trips: p.trips.clone(),
            trip_count: 0,
            start_seconds: start,
            schedule: p
                .stops
                .iter()
                .map(|s| {
                    let arrival = s.arrival_time.unwrap_or(0);
                    (s.code.clone(), arrival, s.departure_time.unwrap_or(arrival))
                })
                .collect(),
        };
        match by_route.get(route) {
            Some((len, _)) if *len >= p.stops.len() => {}
            _ => {
                by_route.insert(route.to_string(), (p.stops.len(), candidate));
            }
        }
    }
    by_route
        .into_iter()
        .map(|(route, (_, mut o))| {
            o.trip_count = counts.get(&route).copied().unwrap_or(o.trips.len() as i32);
            (route, o)
        })
        .collect()
}

/// The arrival and departure of each stop on a route, given the codes the DB
/// says the route calls at and the example trip the preprocessed data holds.
///
/// A feed with a real timetable - a metro every twelve minutes, a suburban line
/// on the hour - must keep serving it. The generator's synthetic spacing
/// (`start + 135·i`, 15 s of dwell) is only correct for a feed whose GTFS was
/// *built* that way, which is chennai_bus and nothing else: its preprocessed
/// times are that formula to the second, on all 71,269 of its pattern stops.
///
/// So the times come from the example trip whenever the DB still calls at the
/// same stops in the same order, and from the formula whenever it does not - a
/// route the editor has since changed has no trustworthy times for its new
/// shape, and half a real timetable is worse than none, because a stop inserted
/// mid-route would arrive before the stop ahead of it. The decision is per
/// route, never per stop.
///
/// For chennai_bus both answers are the same bytes, so nothing about it moves.
pub fn schedule(codes: &[&str], overlay: &TripOverlay) -> Vec<(i32, i32)> {
    let unchanged = overlay.schedule.len() == codes.len()
        && overlay
            .schedule
            .iter()
            .zip(codes)
            .all(|((code, _, _), db)| code == db);
    if unchanged {
        return overlay.schedule.iter().map(|(_, a, d)| (*a, *d)).collect();
    }
    let last = codes.len().saturating_sub(1);
    (0..codes.len())
        .map(|i| {
            let arrival = overlay.start_seconds + STOP_INTERVAL_SECONDS * i as i32;
            (
                arrival,
                if i == last {
                    arrival
                } else {
                    arrival + DWELL_SECONDS
                },
            )
        })
        .collect()
}

/// What a feed's headsign falls back to on a row that carries none of its own
/// (`gtfs_feed.headsign_source`, migration 0017).
///
/// The default is [`HeadsignSource::None`] because that is what every feed but
/// chennai_bus serves today: a metro pattern's stops have `headsign: null`, and
/// synthesising a fare stage number for a feed that has no fare stages would
/// change what its riders are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HeadsignSource {
    /// No headsign at all.
    #[default]
    None,
    /// MTC's fare stages, from `stage_no` and `stop_type` ([`fare_stage_headsign`]).
    FareStage,
}

impl HeadsignSource {
    /// From the column. An unknown value reads as [`HeadsignSource::None`]: a
    /// feed whose fallback cannot be understood serves no headsign rather than
    /// one invented from stage columns that may mean nothing to it.
    pub fn from_column(value: &str) -> Self {
        match value {
            "fare_stage" => Self::FareStage,
            _ => Self::None,
        }
    }
}

/// The generator's `stop_headsign` for a fare-stage feed.
pub fn fare_stage_headsign(stage_no: i32, stop_type: &str) -> String {
    if is_stage_boundary(stop_type) {
        format!("{{'fareStageNumber': '{}', 'isStageStop': true}}", stage_no)
    } else {
        stage_no.to_string()
    }
}

pub fn parse_headsign_stage(
    headsign: &str,
    feed_uses_fare_stages: bool,
) -> (Option<i32>, Option<bool>) {
    let raw = headsign.trim();
    if raw.is_empty() {
        return (None, None);
    }
    if !raw.starts_with('{') {
        if !feed_uses_fare_stages {
            return (None, None);
        }
        return match parse_stage_no(raw) {
            Some(stage_no) => (Some(stage_no), Some(false)),
            None => (None, None),
        };
    }
    let stage_raw = dict_value(raw, "fareStageNumber");
    let flag_raw = dict_value(raw, "isStageStop");
    if stage_raw.is_none() && flag_raw.is_none() {
        return (None, None);
    }
    let stage_no = stage_raw.and_then(parse_stage_no);
    if stage_raw.is_some() && stage_no.is_none() {
        return (None, None);
    }
    let is_stage_stop = match flag_raw {
        Some(v) if v.eq_ignore_ascii_case("true") => Some(true),
        Some(v) if v.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    };
    (stage_no, is_stage_stop)
}

pub fn is_fare_stage_dict(headsign: &str) -> bool {
    let raw = headsign.trim();
    raw.starts_with('{')
        && (dict_value(raw, "fareStageNumber").is_some()
            || dict_value(raw, "isStageStop").is_some())
}

fn parse_stage_no(raw: &str) -> Option<i32> {
    let v = raw.trim();
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse::<i32>().ok()
}

fn dict_value<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    for quote in ['\'', '"'] {
        let needle = format!("{quote}{key}{quote}");
        let mut from = 0;
        while let Some(rel) = raw[from..].find(&needle) {
            let after = from + rel + needle.len();
            if let Some(value) = value_after_colon(&raw[after..]) {
                return Some(value);
            }
            from += rel + 1;
        }
    }
    None
}

fn value_after_colon(rest: &str) -> Option<&str> {
    let value = rest.trim_start().strip_prefix(':')?.trim_start();
    let quoted = value.starts_with('\'') || value.starts_with('"');
    let value = value.trim_start_matches(['\'', '"']);
    let end = value.find([',', '}', '\'', '"']).unwrap_or(value.len());
    let out = value[..end].trim();
    if out.is_empty() || (!quoted && (out == "None" || out == "null" || out == "nil")) {
        return None;
    }
    Some(out)
}

/// The `stop_headsign` a pattern stop serves: the route-stop row's own when it
/// has one, else whatever the feed's [`HeadsignSource`] falls back to.
///
/// The row always wins, whatever the feed's fallback is, so a feed can give one
/// stop a headsign of its own without declaring fare stages. A blank row value
/// is treated as no value - a headsign of `""` says nothing a null does not, and
/// an ops edit that clears the field should serve what an untouched row serves.
pub fn headsign(
    row_headsign: Option<&str>,
    source: HeadsignSource,
    stage_no: i32,
    stop_type: &str,
) -> Option<String> {
    match row_headsign.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => Some(h.to_string()),
        None => match source {
            HeadsignSource::FareStage => Some(fare_stage_headsign(stage_no, stop_type)),
            HeadsignSource::None => None,
        },
    }
}

/// The fare stage a pattern stop reports as `stage_number` / `is_stage_stop`:
/// read from the columns only where the served headsign was synthesised from
/// them - a fare-stage feed, on a row with no headsign of its own. Anywhere
/// else it is left to the route-stop build, which parses the served headsign
/// exactly as it does for a preprocessed feed, so the two paths agree.
pub fn stage_columns(
    row_headsign: Option<&str>,
    source: HeadsignSource,
    stage_no: i32,
    stop_type: &str,
) -> (Option<i32>, Option<bool>) {
    let own = row_headsign.map(str::trim).is_some_and(|h| !h.is_empty());
    if source == HeadsignSource::FareStage && !own {
        (Some(stage_no), Some(is_stage_boundary(stop_type)))
    } else {
        (None, None)
    }
}

/// GTFS route_type -> the mode string GIMS stores (preprocessor's ROUTE_TYPE_MAP
/// followed by cast_vehicle_type).
pub fn route_mode(route_type: i16) -> String {
    let mode = match route_type {
        0 => "TRAM",
        1 => "SUBWAY",
        2 => "RAIL",
        4 => "FERRY",
        5 => "CABLE_TRAM",
        6 => "AERIAL_LIFT",
        7 => "FUNICULAR",
        11 => "TROLLEYBUS",
        12 => "MONORAIL",
        _ => "BUS",
    };
    crate::models::cast_vehicle_type(mode)
}

/// Merges `gtfs_feed` rows (as `live_feeds` fetched them) with the static
/// fallback list into the live decision `live_feeds` returns. Pure and
/// synchronous so the precedence rule - a feed's own row always wins over the
/// fallback list, even a row saying `preprocessed` - can be unit tested
/// without a database. See `live_feeds`'s doc comment for the exact rule.
fn merge_live_feeds(
    rows: &[(String, String, i64)], // (gtfs_id, data_source, version)
    fallback: &[String],
) -> HashMap<String, Option<i64>> {
    let known: HashMap<&str, (&str, i64)> = rows
        .iter()
        .map(|(id, src, v)| (id.as_str(), (src.as_str(), *v)))
        .collect();
    let mut out: HashMap<String, Option<i64>> = HashMap::new();
    for (id, (src, v)) in &known {
        if *src == "db" {
            out.insert((*id).to_string(), Some(*v));
        }
    }
    for id in fallback {
        if !known.contains_key(id.as_str()) {
            out.entry(id.clone()).or_insert(None);
        }
    }
    out
}

/// What the poll loop should do this cycle for one feed. Returned only for a
/// feed that needs something done; a feed that is up to date, or that has
/// never been touched (not live and not loaded), is simply absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedAction {
    /// Not loaded as a DB feed yet, or its live version moved: (re)load it
    /// from the DB. Covers both "just flipped to `data_source = 'db'` for the
    /// first time" and "a committed edit bumped its version" - `reload_db_feed`
    /// handles both the same way.
    LoadOrReload,
    /// Loaded as a DB feed but no longer in `live`: someone flipped it back
    /// to `data_source = 'preprocessed'`. Revert it to preprocessed data.
    Revert,
}

/// Diffs a poll's `live_feeds` result against what GIMS currently has loaded
/// as DB feeds (`GTFSData::db_feed_versions`), and says what to do with each
/// feed that needs anything done. Pure and synchronous - the actual loading/
/// reverting is async I/O the caller (`GTFSService::start_db_version_polling`)
/// does after consulting this.
///
/// A feed absent from both `live` and `loaded_versions` - one that has never
/// been flipped to `db`, e.g. Kolkata, Sambalpur, Bhubaneswar, Bangalore
/// metro today - is absent from the result too: completely untouched.
pub fn plan_feed_actions(
    live: &HashMap<String, Option<i64>>,
    loaded_versions: &HashMap<String, i64>,
) -> Vec<(String, FeedAction)> {
    let mut out = Vec::new();
    for (gtfs_id, latest) in live {
        let up_to_date = matches!(
            (loaded_versions.get(gtfs_id), latest),
            (Some(loaded), Some(v)) if loaded == v
        );
        if !up_to_date {
            out.push((gtfs_id.clone(), FeedAction::LoadOrReload));
        }
    }
    for gtfs_id in loaded_versions.keys() {
        if !live.contains_key(gtfs_id) {
            out.push((gtfs_id.clone(), FeedAction::Revert));
        }
    }
    out
}

/// The agency name a route is served with. A feed with agency rows (0023)
/// names a route by its agency_id exactly as the preprocessor does - blank
/// looks up the agency with no id, and an id with no agency names nothing; a
/// feed without them keeps the one name `gtfs_feed.agency_name`.
struct RouteAgency {
    agencies: HashMap<String, Option<String>>,
    fallback: Option<String>,
}

impl RouteAgency {
    fn name(&self, agency_id: Option<String>) -> Option<String> {
        if self.agencies.is_empty() {
            return self.fallback.clone();
        }
        self.agencies
            .get(agency_id.as_deref().unwrap_or(""))
            .cloned()
            .flatten()
    }
}

/// One `gtfs_route_stop` row a pattern is built from, already filtered to the
/// served types and ordered by `sequence`.
#[derive(Debug)]
struct ServedRow {
    stop_id: String,
    stop_type: String,
    /// MTC's fare stage. Read only by a feed whose headsign falls back to it;
    /// 0 on a feed that has no fare stages (migration 0017).
    stage_no: i32,
    headsign: Option<String>,
    /// The feed's own stop_sequence, when it is not the row's place (0023).
    stop_sequence: Option<i32>,
}

struct StopRow {
    stop_id: String,
    stop_code: Option<String>,
    name: String,
    lat: f64,
    lon: f64,
    location_type: i16,
    parent_station: Option<String>,
    platform_code: Option<String>,
    cluster_id: Option<String>,
    description: Option<String>,
    /// The stop's line in the stops.txt it was imported from (0023).
    sort_key: Option<i32>,
    /// Out of use for a while (0026): it stays on its routes and no trip calls
    /// there. See docs/gtfs-editor.md section 21.
    unserviceable: bool,
}

pub struct GtfsDbSource {
    pool: PgPool,
    /// The static `gtfs_db_feeds` config list. Since `gtfs_feed.data_source`
    /// became the live, per-feed source of truth (docs/gtfs-editor.md "Feed
    /// data source"), this is only a boot-time fallback: it is what
    /// `overlay_db_feeds`/`overlay_db_feeds_on_snapshot` load as DB feeds
    /// before the first poll runs, and what `live_feeds` treats as `db` mode
    /// for a feed that has no `gtfs_feed` row yet. A feed with a row is
    /// governed entirely by that row, even one saying `preprocessed` - the
    /// row always wins over this list.
    feeds: Vec<String>,
}

impl GtfsDbSource {
    pub fn new(pool: PgPool, feeds: Vec<String>) -> Self {
        Self { pool, feeds }
    }

    /// The static fallback list (see the field doc). Boot-time overlay code
    /// still uses this directly; the poll loop uses it only as `live_feeds`'s
    /// `fallback` argument.
    pub fn feeds(&self) -> &[String] {
        &self.feeds
    }

    /// The internal-DB pool, for the cache-state heartbeat and the webhook
    /// dispatcher that ride along with the version poll (`services::webhook`).
    /// They read and write their own tables and never the feed's.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The live, per-feed `data_source` decision the poll loop reconciles
    /// against each cycle: every feed with `data_source = 'db'` right now,
    /// plus every `fallback` feed with no `gtfs_feed` row at all. Returns
    /// `gtfs_id -> Some(version)` for a feed with a row, or `gtfs_id -> None`
    /// for a fallback feed with no row yet (nothing to load until one
    /// exists - same failure mode as before this feature existed).
    ///
    /// One query does both jobs: which feeds are DB-mode, and their current
    /// version, for the union of "has a 'db' row" and "named in `fallback`"
    /// (so a `preprocessed` row for a fallback feed is fetched too, and wins
    /// over the fallback list rather than being invisible to it).
    pub async fn live_feeds(&self, fallback: &[String]) -> AppResult<HashMap<String, Option<i64>>> {
        let rows = sqlx::query(
            "SELECT gtfs_id, data_source, version FROM gtfs_feed \
             WHERE data_source = 'db' OR gtfs_id = ANY($1)",
        )
        .bind(fallback)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Internal(format!("gtfs_feed live_feeds: {}", e)))?;
        let parsed = rows
            .iter()
            .map(|r| {
                Ok((
                    r.try_get::<String, _>("gtfs_id").map_err(db_err)?,
                    r.try_get::<String, _>("data_source").map_err(db_err)?,
                    r.try_get::<i64, _>("version").map_err(db_err)?,
                ))
            })
            .collect::<AppResult<Vec<(String, String, i64)>>>()?;
        Ok(merge_live_feeds(&parsed, fallback))
    }

    /// Whether a feed's trips come from the tables (`trips_source = 'db'`): a
    /// feed that does needs no preprocessed data to load.
    pub async fn trips_from_db(&self, gtfs_id: &str) -> AppResult<bool> {
        Ok(
            sqlx::query("SELECT trips_source FROM gtfs_feed WHERE gtfs_id = $1")
                .bind(gtfs_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?
                .map(|r| r.try_get::<String, _>("trips_source"))
                .transpose()
                .map_err(db_err)?
                .as_deref()
                == Some("db"),
        )
    }

    /// Build one feed from the tables. The version is read first: an edit that
    /// commits while the rows are being read bumps it past what this returns,
    /// so the next poll reloads again rather than missing the edit. `overlays`
    /// are read only by a feed whose trips come from the preprocessed data.
    pub async fn load_feed(
        &self,
        gtfs_id: &str,
        overlays: &HashMap<String, TripOverlay>,
    ) -> AppResult<DbFeed> {
        let started = std::time::Instant::now();
        let feed = sqlx::query(
            "SELECT version, agency_name, headsign_source, trips_source, default_run_s, default_dwell_s, \
                    stops_scope, use_stages \
             FROM gtfs_feed WHERE gtfs_id = $1",
        )
        .bind(gtfs_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::Internal(format!("gtfs_feed has no row for {}", gtfs_id)))?;
        let version: i64 = feed.try_get("version").map_err(db_err)?;
        let feed_agency: Option<String> = feed.try_get("agency_name").map_err(db_err)?;
        let all_stops = feed.try_get::<String, _>("stops_scope").map_err(db_err)? == "all";
        // agency_id -> name (0023); a route is named by its own agency_id the
        // way the preprocessor names it, and a feed with no agency rows keeps
        // the one name gtfs_feed has
        let mut agencies: HashMap<String, Option<String>> = HashMap::new();
        for r in sqlx::query("SELECT agency_id, agency_name FROM gtfs_agency WHERE gtfs_id = $1")
            .bind(gtfs_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?
        {
            agencies.insert(
                r.try_get("agency_id").map_err(db_err)?,
                r.try_get("agency_name").map_err(db_err)?,
            );
        }
        let agency_of = RouteAgency {
            agencies,
            fallback: feed_agency,
        };
        let headsign_source = HeadsignSource::from_column(
            &feed
                .try_get::<String, _>("headsign_source")
                .map_err(db_err)?,
        );
        let trips_source =
            TripsSource::from_column(&feed.try_get::<String, _>("trips_source").map_err(db_err)?);
        let default_timing = (
            feed.try_get::<i32, _>("default_run_s").map_err(db_err)?,
            feed.try_get::<i32, _>("default_dwell_s").map_err(db_err)?,
        );

        // `active`/`route_tag` through to_jsonb: every route is active and
        // untagged on a database that does not have the columns yet (0026,
        // 0031), so serving never waits on either
        let route_rows = sqlx::query(
            "SELECT route_id, short_name, long_name, route_type, color, encoded_polyline, agency_id,
                    COALESCE((j ->> 'active')::boolean, true) AS active,
                    j ->> 'route_tag' AS route_tag
             FROM (SELECT r.*, to_jsonb(r) AS j FROM gtfs_route r
                   WHERE gtfs_id = $1 AND NOT deleted) r",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        // a feed that takes its trips from the preprocessed data has one stop
        // order a route, pattern 1; one whose trips are in the tables, all of them.
        // A deleted route's rows are left out below, against `route_rows`, not by
        // a join with gtfs_route: a feed just seeded is read before its
        // statistics count it, and a nested loop of the two then reads the
        // whole feed once per route.
        let use_stages: bool = feed.try_get("use_stages").map_err(db_err)?;
        let route_stops = route_stops_source(use_stages);
        let served = sqlx::query(&format!(
            "SELECT rs.route_id, rs.pattern_key, rs.sequence, rs.stop_id, rs.stop_type, rs.stage_no,
                    rs.stop_headsign, rs.stop_sequence
             FROM {route_stops} rs
             WHERE rs.gtfs_id = $1 AND (rs.pattern_key = 1 OR $3) AND rs.stop_type = ANY($2)
             ORDER BY rs.route_id, rs.pattern_key, rs.sequence"
        ))
        .bind(gtfs_id)
        .bind(&SERVED_STOP_TYPES[..])
        .bind(trips_source == TripsSource::Db)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        let stop_rows = sqlx::query(
            "SELECT stop_id, stop_code, name, lat, lon, location_type, parent_station,
                    platform_code, cluster_id, description, sort_key, unserviceable
             FROM gtfs_stop WHERE gtfs_id = $1 AND NOT deleted",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        // stop_id -> its surveyed geofence (0034, 0035; docs/gtfs-editor.md
        // section 24), handed out on the stop and every mapping of it.
        let geofences = self.geofences(gtfs_id).await?;

        // Merged-away stops, for the alias map. A second, cheap query rather
        // than widening the one above: the stop query above must keep returning
        // live rows only (everything downstream of it builds the served feed),
        // and these rows are read for their provenance alone.
        let alias_started = std::time::Instant::now();
        let merged_rows = sqlx::query(
            "SELECT stop_id, stop_code, provenance->>'merged_into' AS merged_into
             FROM gtfs_stop
             WHERE gtfs_id = $1 AND deleted AND provenance->>'merged_into' IS NOT NULL",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let alias_query_ms = alias_started.elapsed().as_millis() as u64;

        let mut stops: HashMap<String, StopRow> = HashMap::with_capacity(stop_rows.len());
        for r in &stop_rows {
            let s = StopRow {
                unserviceable: r.try_get("unserviceable").map_err(db_err)?,
                stop_id: r.try_get("stop_id").map_err(db_err)?,
                stop_code: r.try_get("stop_code").map_err(db_err)?,
                name: r.try_get("name").map_err(db_err)?,
                lat: r.try_get("lat").map_err(db_err)?,
                lon: r.try_get("lon").map_err(db_err)?,
                location_type: r.try_get("location_type").map_err(db_err)?,
                parent_station: r.try_get("parent_station").map_err(db_err)?,
                platform_code: r.try_get("platform_code").map_err(db_err)?,
                cluster_id: r.try_get("cluster_id").map_err(db_err)?,
                description: r.try_get("description").map_err(db_err)?,
                sort_key: r.try_get("sort_key").map_err(db_err)?,
            };
            stops.insert(s.stop_id.clone(), s);
        }

        // (route_id, pattern) -> its served rows in sequence order; BTreeMap
        // keeps the output order independent of hashing.
        let mut rows_by_pattern: BTreeMap<(String, i16), Vec<ServedRow>> = BTreeMap::new();
        let live = route_rows
            .iter()
            .map(|r| r.try_get::<String, _>("route_id"))
            .collect::<Result<HashSet<_>, _>>()
            .map_err(db_err)?;
        for r in &served {
            let route_id: String = r.try_get("route_id").map_err(db_err)?;
            if !live.contains(&route_id) {
                continue;
            }
            let pattern: i16 = r.try_get("pattern_key").map_err(db_err)?;
            let stop_id: Option<String> = r.try_get("stop_id").map_err(db_err)?;
            let Some(stop_id) = stop_id else { continue };
            rows_by_pattern
                .entry((route_id, pattern))
                .or_default()
                .push(ServedRow {
                    stop_id,
                    stop_type: r.try_get("stop_type").map_err(db_err)?,
                    stage_no: r.try_get("stage_no").map_err(db_err)?,
                    headsign: r.try_get("stop_headsign").map_err(db_err)?,
                    stop_sequence: r.try_get("stop_sequence").map_err(db_err)?,
                });
        }

        // The alias map: every stop the editor has merged away, pointed at what
        // survives its chain today. Built from the live rows just read, so it
        // can never name a stop this feed does not serve.
        let mut merged = Vec::with_capacity(merged_rows.len());
        for r in &merged_rows {
            let merged_into: String = r.try_get("merged_into").map_err(db_err)?;
            if merged_into.trim().is_empty() {
                continue;
            }
            merged.push(MergedAwayStop {
                stop_id: r.try_get("stop_id").map_err(db_err)?,
                stop_code: r.try_get("stop_code").map_err(db_err)?,
                merged_into,
            });
        }
        let live = LiveStopCodes::from_pairs(stops.values().map(|s| {
            (
                s.stop_id.clone(),
                s.stop_code.clone().unwrap_or_else(|| s.stop_id.clone()),
            )
        }));
        let aliases = resolve_merge_chains(&merged, &live);
        let merged_away = merged.len();

        let prefixed = |id: &str| format!("{}:{}", gtfs_id, id);

        let mut out = DbFeed {
            gtfs_id: gtfs_id.to_string(),
            version,
            aliases,
            ..Default::default()
        };

        // Stops: everything a served row references (whether or not its route
        // runs trips - the generator writes those too), plus each station with
        // a platform among them (`listed_stop_ids`); or, for a feed imported
        // whole (stops_scope 'all'), every stop and station, as
        // the preprocessor reads them from stops.txt. Never an entrance, a
        // generic node or a boarding area, which the preprocessor leaves out
        // too: they share a station's code and would take over its name. In
        // the order the feed had them: GIMS keeps the last of several stops
        // sharing a code.
        //
        // A live stop left out - and a station with nothing listed under it -
        // goes to `unlisted_stops` instead: a feed whose stages call at other
        // records than its routes' own lists (chennai_bus at its switch,
        // 2026-11-05) still has callers holding the old ones.
        let mut referenced: HashSet<&str> = HashSet::new();
        for rows in rows_by_pattern.values() {
            for row in rows {
                referenced.insert(row.stop_id.as_str());
            }
        }
        let listed_ids = listed_stop_ids(&stops, &referenced, all_stops);
        let listed = |s: &StopRow| listed_ids.contains(s.stop_id.as_str());
        let out_of_use = out_of_use_ids(&stops, &listed_ids);
        let mut stop_ids: Vec<(&Option<i32>, &String)> = stops
            .values()
            .filter(|s| s.location_type <= 1)
            .map(|s| (&s.sort_key, &s.stop_id))
            .collect();
        stop_ids.sort_by(|a, b| (a.0.is_none(), a.0, a.1).cmp(&(b.0.is_none(), b.0, b.1)));
        let stop_ids: Vec<&String> = stop_ids.into_iter().map(|(_, id)| id).collect();
        for id in stop_ids {
            let s = &stops[id];
            let into = if listed(s) {
                &mut out.stops
            } else {
                &mut out.unlisted_stops
            };
            into.push(GTFSStop {
                id: prefixed(&s.stop_id),
                code: s.stop_code.clone().unwrap_or_else(|| s.stop_id.clone()),
                name: s.name.clone(),
                lat: s.lat,
                lon: s.lon,
                station_id: s.parent_station.as_deref().map(prefixed),
                cluster: None,
                hindi_name: None,
                regional_name: None,
                info_json: s
                    .cluster_id
                    .as_ref()
                    .map(|c| serde_json::json!({ "clusterId": c }).to_string()),
                cluster_id: None,
                location_type: s.location_type.to_string(),
                platform_code: s.platform_code.clone(),
                description: s.description.clone().filter(|d| !d.trim().is_empty()),
                geofence: geofences.get(&s.stop_id).cloned(),
                unserviceable: out_of_use.contains(s.stop_id.as_str()).then_some(true),
            });
        }

        // What stands in for each unlisted stop on the routes that used to call
        // there. Only a feed served from its stages has any: its routes' own
        // lists still name the stops its stages left out, and they are the only
        // record of which route called where.
        let replacement_started = std::time::Instant::now();
        if use_stages && !all_stops && !out.unlisted_stops.is_empty() {
            out.replacements = self
                .stop_replacements(gtfs_id, trips_source, &rows_by_pattern, &stops, &listed)
                .await?;
        }
        let replacement_ms = replacement_started.elapsed().as_millis() as u64;

        if trips_source == TripsSource::Db {
            let dropped = self
                .db_trips(
                    gtfs_id,
                    &route_rows,
                    &rows_by_pattern,
                    &stops,
                    &agency_of,
                    headsign_source,
                    default_timing,
                    &mut out,
                )
                .await?;
            info!(
                gtfs_id,
                version,
                routes = out.routes.len(),
                patterns = out.patterns.len(),
                trips = out.trips.as_ref().map(|t| t.len()).unwrap_or(0),
                stops = out.stops.len(),
                unlisted_stops = out.unlisted_stops.len(),
                stop_replacements = out.replacements.len(),
                replacement_ms,
                routes_without_trips = dropped,
                merged_away_stops = merged_away,
                stop_aliases = out.aliases.len(),
                alias_query_ms,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Loaded DB feed, trips from the tables"
            );
            return Ok(out);
        }

        let mut dropped_no_trips = 0usize;
        for r in &route_rows {
            let route_id: String = r.try_get("route_id").map_err(db_err)?;
            let polyline: Option<String> = r.try_get("encoded_polyline").map_err(db_err)?;
            out.polylines.insert(route_id.clone(), polyline);

            let Some(overlay) = overlays.get(&route_id) else {
                dropped_no_trips += 1;
                continue;
            };
            let Some(rows) = rows_by_pattern.get(&(route_id.clone(), 1)) else {
                continue;
            };
            let mut row_stops = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(s) = stops.get(&row.stop_id) else {
                    return Err(AppError::Internal(format!(
                        "{} route {} uses stop {} that is missing or deleted",
                        gtfs_id, route_id, row.stop_id
                    )));
                };
                row_stops.push((row, s));
            }
            let row_codes: Vec<&str> = row_stops
                .iter()
                .map(|(_, s)| s.stop_code.as_deref().unwrap_or(&s.stop_id))
                .collect();
            let times = schedule(&row_codes, overlay);

            let mut pattern_stops = Vec::with_capacity(rows.len());
            let mut codes: HashSet<&str> = HashSet::new();
            for (i, (row, s)) in row_stops.iter().enumerate() {
                let (arrival, departure) = times[i];
                codes.insert(row_codes[i]);
                let stage = stage_columns(
                    row.headsign.as_deref(),
                    headsign_source,
                    row.stage_no,
                    &row.stop_type,
                );
                pattern_stops.push(NandiStop {
                    id: prefixed(&s.stop_id),
                    code: s.stop_code.clone().unwrap_or_else(|| s.stop_id.clone()),
                    name: s.name.clone(),
                    lat: s.lat,
                    lon: s.lon,
                    arrival_time: Some(arrival),
                    departure_time: Some(departure),
                    stop_sequence: Some(i as i32 + 1),
                    platform_code: None,
                    headsign: headsign(
                        row.headsign.as_deref(),
                        headsign_source,
                        row.stage_no,
                        &row.stop_type,
                    ),
                    stage_number: stage.0,
                    is_stage_stop: stage.1,
                    unserviceable: s.unserviceable.then_some(true),
                });
            }
            let (Some(first), Some(end)) = (pattern_stops.first(), pattern_stops.last()) else {
                continue;
            };
            let route_type: i16 = r.try_get("route_type").map_err(db_err)?;
            out.routes.push(NandiRoutesRes {
                id: prefixed(&route_id),
                short_name: r.try_get("short_name").map_err(db_err)?,
                long_name: r.try_get("long_name").map_err(db_err)?,
                mode: route_mode(route_type),
                agency_name: agency_of.name(r.try_get("agency_id").map_err(db_err)?),
                color: r.try_get("color").map_err(db_err)?,
                trip_count: Some(overlay.trip_count),
                stop_count: Some(codes.len() as i32),
                start_point: Some(LatLong {
                    lat: first.lat,
                    lon: first.lon,
                }),
                end_point: Some(LatLong {
                    lat: end.lat,
                    lon: end.lon,
                }),
                service_tier_type: None,
                applicable_service_types: None,
                encoded_polyline: None,
                route_tag: r.try_get("route_tag").map_err(db_err)?,
                is_active: r.try_get("active").map_err(db_err)?,
            });
            out.patterns.push(NandiPatternDetails {
                id: overlay.pattern_id.clone(),
                desc: overlay.desc.clone(),
                route_id: prefixed(&route_id),
                stops: pattern_stops,
                trips: overlay.trips.clone(),
            });
        }

        info!(
            gtfs_id,
            version,
            routes = out.routes.len(),
            stops = out.stops.len(),
            unlisted_stops = out.unlisted_stops.len(),
            stop_replacements = out.replacements.len(),
            replacement_ms,
            routes_without_trips = dropped_no_trips,
            merged_away_stops = merged_away,
            stop_aliases = out.aliases.len(),
            alias_query_ms,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Loaded DB feed"
        );
        Ok(out)
    }

    /// The replacement map of a feed served from its stages, by public code
    /// (see [`stage_replacements`] and [`DbFeed::replacements`]).
    ///
    /// One query, of the routes' **own** lists (`gtfs_route_stop`), for the
    /// rows naming a stop the feed leaves unlisted - the same served stop types
    /// and patterns the served rows were read with. A station gets an entry
    /// only when none of its platforms is listed, and then answers with what
    /// stands in for its platforms: a station with a listed platform already
    /// answers through it.
    async fn stop_replacements(
        &self,
        gtfs_id: &str,
        trips_source: TripsSource,
        rows_by_pattern: &BTreeMap<(String, i16), Vec<ServedRow>>,
        stops: &HashMap<String, StopRow>,
        listed: &impl Fn(&StopRow) -> bool,
    ) -> AppResult<HashMap<String, Vec<String>>> {
        let unlisted: Vec<&str> = stops
            .values()
            .filter(|s| s.location_type == 0 && !listed(s))
            .map(|s| s.stop_id.as_str())
            .collect();
        let own = sqlx::query(
            "SELECT DISTINCT route_id, stop_id
             FROM gtfs_route_stop
             WHERE gtfs_id = $1 AND stop_id = ANY($2) AND stop_type = ANY($3)
               AND (pattern_key = 1 OR $4)",
        )
        .bind(gtfs_id)
        .bind(&unlisted)
        .bind(&SERVED_STOP_TYPES[..])
        .bind(trips_source == TripsSource::Db)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        // each live route's served stops; `rows_by_pattern` holds live routes only
        let mut served_by_route: HashMap<String, Vec<String>> = HashMap::new();
        for ((route_id, _), rows) in rows_by_pattern {
            let served = served_by_route.entry(route_id.clone()).or_default();
            for row in rows {
                if !served.contains(&row.stop_id) {
                    served.push(row.stop_id.clone());
                }
            }
        }
        let mut own_rows = Vec::with_capacity(own.len());
        for r in &own {
            let route_id: String = r.try_get("route_id").map_err(db_err)?;
            if served_by_route.contains_key(&route_id) {
                own_rows.push((route_id, r.try_get::<String, _>("stop_id").map_err(db_err)?));
            }
        }
        let position: HashMap<String, (f64, f64)> = stops
            .values()
            .map(|s| (s.stop_id.clone(), (s.lat, s.lon)))
            .collect();
        let by_id = stage_replacements(&own_rows, &served_by_route, &position);

        let code_of = |id: &str| {
            stops
                .get(id)
                .and_then(|s| s.stop_code.clone())
                .unwrap_or_else(|| id.to_string())
        };
        let mut replacements: HashMap<String, Vec<String>> = by_id
            .iter()
            .map(|(id, with)| (code_of(id), with.iter().map(|w| code_of(w)).collect()))
            .collect();

        // a station none of whose platforms is listed: its platforms' stand-ins,
        // platform by platform in id order, each code once
        let mut platforms: BTreeMap<&str, Vec<&StopRow>> = BTreeMap::new();
        for s in stops.values().filter(|s| s.location_type == 0) {
            if let Some(station) = s.parent_station.as_deref() {
                platforms.entry(station).or_default().push(s);
            }
        }
        for (station, mut kids) in platforms {
            let Some(station_row) = stops.get(station).filter(|s| s.location_type == 1) else {
                continue;
            };
            if kids.iter().any(|k| listed(k)) {
                continue;
            }
            kids.sort_by(|a, b| a.stop_id.cmp(&b.stop_id));
            let mut with: Vec<String> = Vec::new();
            for kid in kids {
                for w in by_id.get(&kid.stop_id).into_iter().flatten() {
                    let code = code_of(w);
                    if !with.contains(&code) {
                        with.push(code);
                    }
                }
            }
            if !with.is_empty() {
                replacements.insert(code_of(&station_row.stop_id), with);
            }
        }
        Ok(replacements)
    }

    /// Patterns, routes and trips from the trip tables (16.6). Every stop order
    /// of a live route with at least one trip is a pattern, with the public id
    /// the preprocessor computes, in the order of its first trip - which is the
    /// order the preprocessor meets them in `trips.txt` - and that trip's times.
    /// A route's trip count is all its trips. Returns how many routes have none.
    #[allow(clippy::too_many_arguments)]
    async fn db_trips(
        &self,
        gtfs_id: &str,
        route_rows: &[sqlx::postgres::PgRow],
        rows_by_pattern: &BTreeMap<(String, i16), Vec<ServedRow>>,
        stops: &HashMap<String, StopRow>,
        agency_of: &RouteAgency,
        headsign_source: HeadsignSource,
        (run_s, dwell_s): (i32, i32),
        out: &mut DbFeed,
    ) -> AppResult<usize> {
        let mut profiles: HashMap<(String, i16, i32), Arc<Offsets>> = HashMap::new();
        for r in sqlx::query(
            "SELECT route_id, pattern_key, profile_key, arrival_s, departure_s
             FROM gtfs_timing_profile WHERE gtfs_id = $1",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?
        {
            profiles.insert(
                (
                    r.try_get("route_id").map_err(db_err)?,
                    r.try_get("pattern_key").map_err(db_err)?,
                    r.try_get("profile_key").map_err(db_err)?,
                ),
                Arc::new(Offsets {
                    arrival: r.try_get("arrival_s").map_err(db_err)?,
                    departure: r.try_get("departure_s").map_err(db_err)?,
                }),
            );
        }
        struct Trip {
            id: String,
            pattern: i16,
            profile: Option<i32>,
            direction: Option<i16>,
            ref_s: i32,
        }
        // every trip, a deleted route's too: they are looked up below by the
        // live routes alone, and no join with gtfs_route (see `served`)
        let mut trips_by_route: HashMap<String, Vec<Trip>> = HashMap::new();
        for r in sqlx::query(
            "SELECT t.trip_id, t.route_id, t.pattern_key, t.profile_key, t.direction_id, t.ref_s
             FROM gtfs_trip t
             WHERE t.gtfs_id = $1
             ORDER BY t.route_id, t.sort_key, t.trip_id",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?
        {
            trips_by_route
                .entry(r.try_get("route_id").map_err(db_err)?)
                .or_default()
                .push(Trip {
                    id: r.try_get("trip_id").map_err(db_err)?,
                    pattern: r.try_get("pattern_key").map_err(db_err)?,
                    profile: r.try_get("profile_key").map_err(db_err)?,
                    direction: r.try_get("direction_id").map_err(db_err)?,
                    ref_s: r.try_get("ref_s").map_err(db_err)?,
                });
        }

        let prefixed = |id: &str| format!("{}:{}", gtfs_id, id);
        let mut index = DbTrips::default();
        // one entry per timing: a profile, or the default of a stop count
        let mut timing_at: HashMap<(String, i16, i32), u32> = HashMap::new();
        let mut default_at: HashMap<usize, u32> = HashMap::new();
        let mut dropped = 0usize;
        for r in route_rows {
            let route_id: String = r.try_get("route_id").map_err(db_err)?;
            let polyline: Option<String> = r.try_get("encoded_polyline").map_err(db_err)?;
            out.polylines.insert(route_id.clone(), polyline);
            let Some(trips) = trips_by_route.get(&route_id) else {
                dropped += 1;
                continue;
            };
            // Every stop order a trip runs gets its entry for /trip; the public
            // patterns are the stop orders as the preprocessor groups them, by
            // their stops alone, so two stop orders that differ only in what a
            // stop time says besides its stop (a pickup, a headsign, a
            // stop_sequence - 0023 keeps those apart) are one pattern. Its
            // stops and times are its first trip's, and its trips every trip of
            // either, in trip order, as the preprocessor meets them.
            let mut pattern_at: HashMap<i16, (u32, usize)> = HashMap::new();
            let mut groups: Vec<(Vec<&str>, Vec<&Trip>)> = Vec::new();
            let mut group_at: HashMap<Vec<&str>, usize> = HashMap::new();
            for t in trips {
                if let std::collections::hash_map::Entry::Vacant(slot) = pattern_at.entry(t.pattern)
                {
                    let rows = rows_by_pattern
                        .get(&(route_id.clone(), t.pattern))
                        .filter(|rows| !rows.is_empty())
                        .ok_or_else(|| {
                            AppError::Internal(format!(
                                "{} route {} runs trips on pattern {} that calls at no stop",
                                gtfs_id, route_id, t.pattern
                            ))
                        })?;
                    let mut trip_stops = Vec::with_capacity(rows.len());
                    let mut skip = Vec::with_capacity(rows.len());
                    for row in rows {
                        let Some(s) = stops.get(&row.stop_id) else {
                            return Err(AppError::Internal(format!(
                                "{} route {} uses stop {} that is missing or deleted",
                                gtfs_id, route_id, row.stop_id
                            )));
                        };
                        trip_stops.push(TripStop {
                            id: prefixed(&s.stop_id),
                            code: s.stop_code.clone().unwrap_or_else(|| s.stop_id.clone()),
                            name: s.name.clone(),
                            lat: s.lat,
                            lon: s.lon,
                            sequence: row.stop_sequence,
                        });
                        skip.push(s.unserviceable);
                    }
                    index.patterns.push(TripPattern {
                        route_id: prefixed(&route_id),
                        stops: trip_stops,
                        skip,
                    });
                    slot.insert((index.patterns.len() as u32 - 1, rows.len()));
                }
                let (at, n) = pattern_at[&t.pattern];
                let timing = match t.profile {
                    Some(p) => {
                        let key = (route_id.clone(), t.pattern, p);
                        match timing_at.get(&key) {
                            Some(at) => *at,
                            None => {
                                let offsets = profiles.get(&key).cloned().ok_or_else(|| {
                                    AppError::Internal(format!(
                                        "{} trip {} runs to profile {} of pattern {} of route {}, which does not exist",
                                        gtfs_id, t.id, p, t.pattern, route_id
                                    ))
                                })?;
                                if offsets.len() != n {
                                    return Err(AppError::Internal(format!(
                                        "{} profile {} of pattern {} of route {} times {} stops and the pattern serves {}",
                                        gtfs_id, p, t.pattern, route_id, offsets.len(), n
                                    )));
                                }
                                index.offsets.push(offsets);
                                let at = index.offsets.len() as u32 - 1;
                                timing_at.insert(key, at);
                                at
                            }
                        }
                    }
                    None => *default_at.entry(n).or_insert_with(|| {
                        index
                            .offsets
                            .push(Arc::new(gtfs_timing::default_offsets(n, run_s, dwell_s)));
                        index.offsets.len() as u32 - 1
                    }),
                };
                index.trips.insert(
                    t.id.clone(),
                    TripRef {
                        pattern: at,
                        offsets: timing,
                        ref_s: t.ref_s,
                        direction: t.direction,
                    },
                );
                let ids: Vec<&str> = rows_by_pattern[&(route_id.clone(), t.pattern)]
                    .iter()
                    .map(|r| r.stop_id.as_str())
                    .collect();
                let g = *group_at.entry(ids.clone()).or_insert_with(|| {
                    groups.push((ids, Vec::new()));
                    groups.len() - 1
                });
                groups[g].1.push(t);
            }
            let mut codes: HashSet<String> = HashSet::new();
            let mut longest: Option<(usize, LatLong, LatLong)> = None;
            for (ids, group_trips) in &groups {
                let first = group_trips[0];
                let rows = &rows_by_pattern[&(route_id.clone(), first.pattern)];
                let n = rows.len();
                let offsets = &index.offsets[index.trips[&first.id].offsets as usize];
                let times = gtfs_timing::stop_times(first.ref_s, offsets);
                let mut pattern_stops = Vec::with_capacity(n);
                for (i, row) in rows.iter().enumerate() {
                    let s = &stops[&row.stop_id];
                    let code = s.stop_code.clone().unwrap_or_else(|| s.stop_id.clone());
                    codes.insert(code.clone());
                    let stage = stage_columns(
                        row.headsign.as_deref(),
                        headsign_source,
                        row.stage_no,
                        &row.stop_type,
                    );
                    pattern_stops.push(NandiStop {
                        id: prefixed(&s.stop_id),
                        code,
                        name: s.name.clone(),
                        lat: s.lat,
                        lon: s.lon,
                        arrival_time: Some(times[i].0),
                        departure_time: Some(times[i].1),
                        stop_sequence: Some(row.stop_sequence.unwrap_or(i as i32 + 1)),
                        platform_code: s.platform_code.clone(),
                        headsign: headsign(
                            row.headsign.as_deref(),
                            headsign_source,
                            row.stage_no,
                            &row.stop_type,
                        ),
                        stage_number: stage.0,
                        is_stage_stop: stage.1,
                        unserviceable: s.unserviceable.then_some(true),
                    });
                }
                // the route's start and end are its longest stop order's, the
                // first of them on a tie, as the preprocessor picks it
                if longest.as_ref().is_none_or(|(len, _, _)| n > *len) {
                    let (a, b) = (&pattern_stops[0], &pattern_stops[n - 1]);
                    longest = Some((
                        n,
                        LatLong {
                            lat: a.lat,
                            lon: a.lon,
                        },
                        LatLong {
                            lat: b.lat,
                            lon: b.lon,
                        },
                    ));
                }
                out.patterns.push(NandiPatternDetails {
                    id: gtfs_timing::pattern_id(gtfs_id, &route_id, ids),
                    desc: Some(format!("Pattern for route {}", route_id)),
                    route_id: prefixed(&route_id),
                    stops: pattern_stops,
                    trips: group_trips
                        .iter()
                        .map(|t| NandiTrip {
                            id: t.id.clone(),
                            direction: t.direction.map(i32::from),
                        })
                        .collect(),
                });
            }
            let Some((_, start, end)) = longest else {
                continue;
            };
            let route_type: i16 = r.try_get("route_type").map_err(db_err)?;
            out.routes.push(NandiRoutesRes {
                id: prefixed(&route_id),
                short_name: r.try_get("short_name").map_err(db_err)?,
                long_name: r.try_get("long_name").map_err(db_err)?,
                mode: route_mode(route_type),
                agency_name: agency_of.name(r.try_get("agency_id").map_err(db_err)?),
                color: r.try_get("color").map_err(db_err)?,
                trip_count: Some(trips.len() as i32),
                stop_count: Some(codes.len() as i32),
                start_point: Some(start),
                end_point: Some(end),
                service_tier_type: None,
                applicable_service_types: None,
                encoded_polyline: None,
                route_tag: r.try_get("route_tag").map_err(db_err)?,
                is_active: r.try_get("active").map_err(db_err)?,
            });
        }
        out.trips = Some(Arc::new(index));
        Ok(dropped)
    }

    /// A feed's geofences by `stop_id`, as [`geofence_geojson`]. `shape` and the polygon read through `to_jsonb`, so a
    /// database without 0035 serves every geofence as the circle it then has to
    /// be; one without the table at all (no 0034) has none, rather than failing
    /// the feed's load.
    async fn geofences(&self, gtfs_id: &str) -> AppResult<HashMap<String, serde_json::Value>> {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('gtfs_geofence') IS NOT NULL")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
        if !exists {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(
            "SELECT stop_id, lat, lon, radius_m,
                    COALESCE(j ->> 'shape', 'circle') AS shape,
                    j -> 'polygon_lat' AS polygon_lat, j -> 'polygon_lon' AS polygon_lon
             FROM (SELECT g.*, to_jsonb(g) AS j FROM gtfs_geofence g WHERE gtfs_id = $1) g",
        )
        .bind(gtfs_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut out = HashMap::with_capacity(rows.len());
        for r in &rows {
            let coords = |col: &str| -> AppResult<Option<Vec<f64>>> {
                Ok(r.try_get::<Option<serde_json::Value>, _>(col)
                    .map_err(db_err)?
                    .and_then(|v| serde_json::from_value(v).ok()))
            };
            let fence = geofence_geojson(
                &r.try_get::<String, _>("shape").map_err(db_err)?,
                r.try_get("lat").map_err(db_err)?,
                r.try_get("lon").map_err(db_err)?,
                r.try_get("radius_m").map_err(db_err)?,
                coords("polygon_lat")?.zip(coords("polygon_lon")?),
            );
            let Some(fence) = fence else { continue };
            out.insert(r.try_get("stop_id").map_err(db_err)?, fence);
        }
        Ok(out)
    }
}

/// A `gtfs_geofence` row as the GeoJSON gps-processor reads off a mapping's
/// `geoJson` (its `StopFence::from_geojson`): a circle as a `Point` with
/// `radius_m`, a polygon as a `Polygon` whose ring is closed. GeoJSON
/// positions are `[lon, lat]`. `None` for a row the shape check (0035) would
/// not have let in.
pub fn geofence_geojson(
    shape: &str,
    lat: f64,
    lon: f64,
    radius_m: Option<i32>,
    polygon: Option<(Vec<f64>, Vec<f64>)>,
) -> Option<serde_json::Value> {
    if shape == "polygon" {
        let (la, lo) = polygon?;
        let mut ring: Vec<[f64; 2]> = la.into_iter().zip(lo).map(|(la, lo)| [lo, la]).collect();
        if ring.len() < 3 {
            return None;
        }
        if ring.first() != ring.last() {
            ring.push(ring[0]);
        }
        return Some(serde_json::json!({"type": "Polygon", "coordinates": [ring]}));
    }
    Some(serde_json::json!({
        "type": "Point",
        "coordinates": [lon, lat],
        "radius_m": radius_m?,
    }))
}

fn db_err(e: sqlx::Error) -> AppError {
    AppError::Internal(format!("gtfs DB source: {}", e))
}

#[cfg(test)]
mod tests {

    #[test]
    fn geofence_geojson_is_what_gps_processor_reads() {
        assert_eq!(
            geofence_geojson("circle", 25.57, 91.88, Some(60), None),
            Some(
                serde_json::json!({"type": "Point", "coordinates": [91.88, 25.57], "radius_m": 60})
            )
        );
        // [lon, lat], ring closed
        assert_eq!(
            geofence_geojson(
                "polygon",
                25.0,
                91.0,
                None,
                Some((vec![25.0, 25.1, 25.1], vec![91.0, 91.0, 91.1]))
            ),
            Some(serde_json::json!({"type": "Polygon", "coordinates": [[
                [91.0, 25.0], [91.0, 25.1], [91.1, 25.1], [91.0, 25.0]
            ]]}))
        );
        assert_eq!(geofence_geojson("circle", 25.0, 91.0, None, None), None);
        assert_eq!(
            geofence_geojson("polygon", 25.0, 91.0, None, Some((vec![25.0], vec![91.0]))),
            None
        );
    }

    use super::*;

    // ---------------------------------------------------------------- the schedule

    fn overlay_with(schedule: &[(&str, i32, i32)]) -> TripOverlay {
        TripOverlay {
            pattern_id: "p".into(),
            desc: None,
            trips: vec![],
            trip_count: 1,
            start_seconds: 21600,
            schedule: schedule
                .iter()
                .map(|(c, a, d)| ((*c).to_string(), *a, *d))
                .collect(),
        }
    }

    #[test]
    fn a_route_the_db_still_spells_the_same_keeps_its_real_timetable() {
        // A metro every few minutes: the times are the feed's own, not a stop
        // every 135 seconds.
        let o = overlay_with(&[
            ("A", 30000, 30030),
            ("B", 30240, 30270),
            ("C", 30500, 30500),
        ]);
        assert_eq!(
            schedule(&["A", "B", "C"], &o),
            vec![(30000, 30030), (30240, 30270), (30500, 30500)]
        );
    }

    #[test]
    fn a_route_the_editor_has_changed_falls_back_to_the_generators_spacing() {
        // A stop inserted in the middle: the preprocessed times describe a route
        // that no longer exists, and half of them would put the new stop ahead
        // of the stop before it. All or nothing, per route.
        let o = overlay_with(&[("A", 30000, 30030), ("C", 30500, 30500)]);
        assert_eq!(
            schedule(&["A", "B", "C"], &o),
            vec![(21600, 21615), (21735, 21750), (21870, 21870)]
        );
        // Same length, different stop: still not the route the times describe.
        assert_eq!(
            schedule(
                &["A", "X"],
                &overlay_with(&[("A", 30000, 30030), ("C", 30500, 30500)])
            ),
            vec![(21600, 21615), (21735, 21735)]
        );
    }

    #[test]
    fn with_no_timetable_at_all_the_spacing_is_what_it_always_was() {
        // A snapshot boot before this field existed, and every route of a feed
        // whose GTFS was built by the generator: start + 135·i, 15 s of dwell,
        // the last stop departing when it arrives.
        let times = schedule(&["A", "B", "C"], &overlay_with(&[]));
        assert_eq!(times, vec![(21600, 21615), (21735, 21750), (21870, 21870)]);
    }

    #[test]
    fn a_generator_built_timetable_gives_back_the_generators_spacing() {
        // chennai_bus: its preprocessed times *are* the formula, so keeping them
        // and computing them are the same bytes. This is the no-change claim.
        let kept = overlay_with(&[
            ("A", 21600, 21615),
            ("B", 21735, 21750),
            ("C", 21870, 21870),
        ]);
        assert_eq!(
            schedule(&["A", "B", "C"], &kept),
            schedule(&["A", "B", "C"], &overlay_with(&[]))
        );
    }

    #[test]
    fn fare_stage_headsign_matches_the_generator() {
        assert_eq!(
            fare_stage_headsign(3, "NEW STOP"),
            "{'fareStageNumber': '3', 'isStageStop': true}"
        );
        assert_eq!(fare_stage_headsign(3, "INTERMEDIATE STOP"), "3");
    }

    #[test]
    fn a_fare_stage_feed_serves_what_it_always_has() {
        // chennai_bus: every row's stop_headsign is null, so every headsign is
        // still synthesised from the stage. This is the whole no-change claim.
        assert_eq!(
            headsign(None, HeadsignSource::FareStage, 3, "NEW STOP").as_deref(),
            Some("{'fareStageNumber': '3', 'isStageStop': true}")
        );
        assert_eq!(
            headsign(None, HeadsignSource::FareStage, 3, "INTERMEDIATE STOP").as_deref(),
            Some("3")
        );
    }

    #[test]
    fn a_feed_with_no_fare_stages_serves_no_headsign() {
        // What metro serves today, and what it must keep serving once its rows
        // live in these tables: null, not the stage 0 the columns default to.
        assert_eq!(headsign(None, HeadsignSource::None, 0, "NEW STOP"), None);
        assert_eq!(
            headsign(None, HeadsignSource::None, 7, "INTERMEDIATE STOP"),
            None
        );
    }

    #[test]
    fn a_rows_own_headsign_wins_over_either_fallback() {
        for source in [HeadsignSource::None, HeadsignSource::FareStage] {
            assert_eq!(
                headsign(Some("Towards Airport"), source, 3, "NEW STOP").as_deref(),
                Some("Towards Airport")
            );
        }
    }

    #[test]
    fn a_blank_row_headsign_falls_back_like_an_empty_one() {
        assert_eq!(
            headsign(Some("   "), HeadsignSource::None, 3, "NEW STOP"),
            None
        );
        assert_eq!(
            headsign(Some(""), HeadsignSource::FareStage, 3, "INTERMEDIATE STOP").as_deref(),
            Some("3")
        );
    }

    #[test]
    fn headsign_source_defaults_to_none_for_anything_unknown() {
        assert_eq!(
            HeadsignSource::from_column("fare_stage"),
            HeadsignSource::FareStage
        );
        assert_eq!(HeadsignSource::from_column("none"), HeadsignSource::None);
        assert_eq!(HeadsignSource::from_column(""), HeadsignSource::None);
        assert_eq!(
            HeadsignSource::from_column("something_later"),
            HeadsignSource::None
        );
        assert_eq!(HeadsignSource::default(), HeadsignSource::None);
    }

    #[test]
    fn parse_headsign_stage_inverts_the_generator() {
        for stage_no in [1, 3, 12, 47] {
            assert_eq!(
                parse_headsign_stage(&fare_stage_headsign(stage_no, "NEW STOP"), true),
                (Some(stage_no), Some(true))
            );
            assert_eq!(
                parse_headsign_stage(&fare_stage_headsign(stage_no, "INTERMEDIATE STOP"), true),
                (Some(stage_no), Some(false))
            );
        }
    }

    #[test]
    fn parse_headsign_stage_tolerates_the_dialect() {
        assert_eq!(
            parse_headsign_stage("{'isStageStop': True, 'fareStageNumber': '7'}", true),
            (Some(7), Some(true))
        );
        assert_eq!(
            parse_headsign_stage("{\"fareStageNumber\":\"7\",\"isStageStop\":false}", true),
            (Some(7), Some(false))
        );
    }

    #[test]
    fn a_missing_or_unreadable_flag_is_unknown_not_a_boundary() {
        assert_eq!(
            parse_headsign_stage("{'fareStageNumber': 7}", true),
            (Some(7), None)
        );
        assert_eq!(
            parse_headsign_stage("{'fareStageNumber': '7', 'isStageStop': maybe}", true),
            (Some(7), None)
        );
        assert_eq!(
            parse_headsign_stage("{'isStageStop': true}", true),
            (None, Some(true))
        );
    }

    #[test]
    fn a_value_that_says_nothing_is_not_read_as_a_value() {
        for raw in [
            "{'fareStageNumber': None, 'isStageStop': None}",
            "{\"fareStageNumber\": null, \"isStageStop\": null}",
        ] {
            assert_eq!(parse_headsign_stage(raw, true), (None, None), "{raw}");
        }
        assert_eq!(
            parse_headsign_stage("{'fareStageNumber': 'None', 'isStageStop': true}", true),
            (None, None)
        );
    }

    #[test]
    fn a_stage_number_that_does_not_fit_is_not_published_as_a_stage() {
        for raw in [
            "{'fareStageNumber': '99999999999', 'isStageStop': true}",
            "{'fareStageNumber': '-4', 'isStageStop': true}",
            "{'fareStageNumber': '+7', 'isStageStop': true}",
            "{'fareStageNumber': '3.5', 'isStageStop': true}",
        ] {
            assert_eq!(parse_headsign_stage(raw, true), (None, None), "{raw}");
        }
    }

    #[test]
    fn a_key_named_inside_an_earlier_value_does_not_shadow_the_real_one() {
        assert_eq!(
            parse_headsign_stage(
                "{'note': 'see fareStageNumber below', 'fareStageNumber': '5'}",
                true
            ),
            (Some(5), None)
        );
        assert_eq!(
            parse_headsign_stage(
                "{'stopName': 'fareStageNumber Rd', 'fareStageNumber': '5'}",
                true
            ),
            (Some(5), None)
        );
        assert_eq!(
            parse_headsign_stage(
                "{'stopName': 'fareStageNumber', 'fareStageNumber': '5', 'isStageStop': true}",
                true
            ),
            (Some(5), Some(true))
        );
        assert_eq!(
            parse_headsign_stage(
                "{\"stopName\": \"isStageStop\", \"fareStageNumber\": \"5\", \"isStageStop\": false}",
                true
            ),
            (Some(5), Some(false))
        );
    }

    #[test]
    fn a_bare_number_is_a_stage_only_on_a_feed_that_uses_fare_stages() {
        assert_eq!(parse_headsign_stage("3", true), (Some(3), Some(false)));
        for raw in ["3", "500", "-4", "+7"] {
            assert_eq!(parse_headsign_stage(raw, false), (None, None), "{raw}");
        }
        assert_eq!(parse_headsign_stage("-4", true), (None, None));
        assert_eq!(parse_headsign_stage("+7", true), (None, None));
    }

    #[test]
    fn is_fare_stage_dict_recognises_only_the_generators_shape() {
        assert!(is_fare_stage_dict(
            "{'fareStageNumber': '1', 'isStageStop': true}"
        ));
        assert!(is_fare_stage_dict("{'isStageStop': false}"));
        assert!(!is_fare_stage_dict("3"));
        assert!(!is_fare_stage_dict("Towards Broadway"));
        assert!(!is_fare_stage_dict("{'headsign': 'Broadway'}"));
    }

    #[test]
    fn parse_headsign_stage_reports_nothing_for_a_headsign_that_is_not_a_stage() {
        assert_eq!(
            parse_headsign_stage("Towards Parrys Corner", true),
            (None, None)
        );
        assert_eq!(parse_headsign_stage("", true), (None, None));
        assert_eq!(parse_headsign_stage("  ", true), (None, None));
        assert_eq!(
            parse_headsign_stage("{'headsign': 'Broadway'}", true),
            (None, None)
        );
    }

    /// Parity: a feed reverted from `data_source = db` to preprocessed data
    /// (`FeedAction::Revert`, or a deploy with `gtfs_db_feeds` empty) must
    /// report the same stage. The DB path reads the columns; the preprocessed
    /// path parses the headsign built from those same columns.
    #[test]
    fn the_db_and_preprocessed_paths_report_the_same_stage() {
        for stage_no in [1, 2, 7, 23, 104] {
            for stop_type in SERVED_STOP_TYPES {
                let from_columns = (Some(stage_no), Some(is_stage_boundary(stop_type)));
                let from_headsign =
                    parse_headsign_stage(&fare_stage_headsign(stage_no, stop_type), true);
                assert_eq!(
                    from_columns, from_headsign,
                    "stage {stage_no} on {stop_type}"
                );
            }
        }
    }

    #[test]
    fn served_stop_types_are_the_ones_the_headsign_can_carry() {
        assert_eq!(
            SERVED_STOP_TYPES,
            [
                crate::editor::validation::NEW_STOP,
                crate::editor::validation::INTERMEDIATE_STOP
            ]
        );
    }

    #[test]
    fn route_type_maps_like_the_preprocessor() {
        assert_eq!(route_mode(3), "BUS");
        assert_eq!(route_mode(2), "METRO");
        assert_eq!(route_mode(99), "BUS");
    }

    #[test]
    fn overlay_keeps_longest_pattern_and_counts_all_trips() {
        let stop = |i: i32| NandiStop {
            id: format!("g:s{}", i),
            code: format!("s{}", i),
            name: "n".into(),
            lat: 0.0,
            lon: 0.0,
            arrival_time: Some(100 + i),
            departure_time: None,
            stop_sequence: Some(i),
            platform_code: None,
            headsign: None,
            stage_number: None,
            is_stage_stop: None,
            unserviceable: None,
        };
        let pat = |id: &str, n: i32, trips: usize| NandiPatternDetails {
            id: id.into(),
            desc: None,
            route_id: "g:r1".into(),
            stops: (0..n).map(stop).collect(),
            trips: (0..trips)
                .map(|t| NandiTrip {
                    id: format!("{}-{}", id, t),
                    direction: Some(0),
                })
                .collect(),
        };
        let o = overlays_from_patterns(&[pat("short", 2, 3), pat("long", 5, 1)], "g");
        let r = &o["r1"];
        assert_eq!(r.pattern_id, "long");
        assert_eq!(r.trip_count, 4);
        assert_eq!(r.start_seconds, 100);
    }

    // ---------------------------------------------------------------- merged stop aliases

    fn merged(stop_id: &str, into: &str) -> MergedAwayStop {
        MergedAwayStop {
            stop_id: stop_id.into(),
            stop_code: None,
            merged_into: into.into(),
        }
    }

    /// Live stops whose code is their id, the usual case.
    fn live(ids: &[&str]) -> LiveStopCodes {
        LiveStopCodes::from_pairs(ids.iter().map(|i| (i.to_string(), i.to_string())))
    }

    #[test]
    fn alias_points_a_merged_stop_at_the_survivor() {
        let a = resolve_merge_chains(&[merged("A", "B")], &live(&["B"]));
        assert_eq!(a.get("A"), Some(&"B".to_string()));
        assert_eq!(a.len(), 1);
    }

    #[test]
    fn alias_follows_a_chain_of_merges_to_the_end() {
        // A -> B -> C -> D, only D live: everything answers as D.
        let a = resolve_merge_chains(
            &[merged("A", "B"), merged("B", "C"), merged("C", "D")],
            &live(&["D"]),
        );
        assert_eq!(a.get("A"), Some(&"D".to_string()));
        assert_eq!(a.get("B"), Some(&"D".to_string()));
        assert_eq!(a.get("C"), Some(&"D".to_string()));
    }

    #[test]
    fn alias_chain_order_in_the_rows_does_not_matter() {
        // The same chain, rows in the reverse order: a later merge must not
        // depend on having seen the earlier one first.
        let a = resolve_merge_chains(
            &[merged("C", "D"), merged("B", "C"), merged("A", "B")],
            &live(&["D"]),
        );
        assert_eq!(a.get("A"), Some(&"D".to_string()));
    }

    #[test]
    fn alias_guards_against_a_cycle() {
        // A -> B -> A with neither live: no alias, and no hang.
        let a = resolve_merge_chains(&[merged("A", "B"), merged("B", "A")], &live(&["C"]));
        assert!(a.is_empty(), "{a:?}");
    }

    #[test]
    fn alias_guards_against_a_stop_merged_into_itself() {
        let a = resolve_merge_chains(&[merged("A", "A")], &live(&["B"]));
        assert!(a.is_empty(), "{a:?}");
    }

    #[test]
    fn alias_guards_against_a_cycle_that_a_live_chain_hangs_off() {
        // X -> A -> B -> A: X is as unanswerable as the cycle it runs into.
        let a = resolve_merge_chains(
            &[merged("X", "A"), merged("A", "B"), merged("B", "A")],
            &live(&["L"]),
        );
        assert!(a.is_empty(), "{a:?}");
    }

    #[test]
    fn alias_is_dropped_when_the_target_is_deleted_with_no_merged_into() {
        // B is deleted (absent from the live set) and was not merged into
        // anything: nothing survives to answer for A.
        let a = resolve_merge_chains(&[merged("A", "B")], &live(&["C"]));
        assert!(a.is_empty(), "{a:?}");
    }

    #[test]
    fn alias_never_shadows_a_live_stop() {
        // A stop id that is live again (recreated under the same id) keeps
        // answering for itself, whatever an old deleted row says.
        let a = resolve_merge_chains(&[merged("A", "B")], &live(&["A", "B"]));
        assert!(a.is_empty(), "{a:?}");
    }

    #[test]
    fn alias_covers_both_spellings_of_a_retired_stop() {
        let m = MergedAwayStop {
            stop_id: "old_id".into(),
            stop_code: Some("OLD".into()),
            merged_into: "new_id".into(),
        };
        let live = LiveStopCodes::from_pairs([("new_id".to_string(), "NEW".to_string())]);
        let a = resolve_merge_chains(&[m], &live);
        // Both the id and the code answer, and both give the survivor's code -
        // never its id, which is not what the feed serves.
        assert_eq!(a.get("old_id"), Some(&"NEW".to_string()));
        assert_eq!(a.get("OLD"), Some(&"NEW".to_string()));
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn alias_does_not_shadow_a_live_code_belonging_to_another_stop() {
        // A retired stop whose stop_code is now served by a different live
        // stop: that code must still reach the live stop.
        let m = MergedAwayStop {
            stop_id: "X".into(),
            stop_code: Some("SHARED".into()),
            merged_into: "S".into(),
        };
        let live = LiveStopCodes::from_pairs([
            ("S".to_string(), "S".to_string()),
            ("other".to_string(), "SHARED".to_string()),
        ]);
        let a = resolve_merge_chains(&[m], &live);
        assert_eq!(a.get("X"), Some(&"S".to_string()));
        assert_eq!(a.get("SHARED"), None);
    }

    // ---------------------------------------------------------------- live feed precedence

    #[test]
    fn merge_live_feeds_picks_up_a_db_row_even_outside_the_fallback_list() {
        let rows = vec![("chennai_bus".to_string(), "db".to_string(), 7i64)];
        let out = merge_live_feeds(&rows, &[]);
        assert_eq!(out.get("chennai_bus"), Some(&Some(7)));
    }

    #[test]
    fn merge_live_feeds_a_preprocessed_row_wins_over_the_fallback_list() {
        // A feed named in the static fallback list, but whose row explicitly
        // says 'preprocessed' (someone reverted it): the row wins, so it must
        // NOT appear in the live set at all.
        let rows = vec![("chennai_bus".to_string(), "preprocessed".to_string(), 9i64)];
        let out = merge_live_feeds(&rows, &["chennai_bus".to_string()]);
        assert_eq!(out.get("chennai_bus"), None);
    }

    #[test]
    fn merge_live_feeds_fallback_feed_with_no_row_is_db_mode_with_unknown_version() {
        let out = merge_live_feeds(&[], &["chennai_bus".to_string()]);
        assert_eq!(out.get("chennai_bus"), Some(&None));
    }

    #[test]
    fn merge_live_feeds_untouched_feed_is_absent() {
        let rows = vec![("chennai_bus".to_string(), "db".to_string(), 1i64)];
        let out = merge_live_feeds(&rows, &["chennai_bus".to_string()]);
        assert_eq!(out.get("kolkata_bus"), None);
        assert_eq!(out.len(), 1);
    }

    // ---------------------------------------------------------------- poll loop plan

    #[test]
    fn plan_loads_a_feed_freshly_flipped_to_db() {
        let mut live = HashMap::new();
        live.insert("chennai_bus".to_string(), Some(5));
        let loaded = HashMap::new(); // GIMS has never loaded it as a DB feed
        let plan = plan_feed_actions(&live, &loaded);
        assert_eq!(
            plan,
            vec![("chennai_bus".to_string(), FeedAction::LoadOrReload)]
        );
    }

    #[test]
    fn plan_skips_a_feed_whose_version_has_not_moved() {
        let mut live = HashMap::new();
        live.insert("chennai_bus".to_string(), Some(5));
        let mut loaded = HashMap::new();
        loaded.insert("chennai_bus".to_string(), 5);
        assert!(plan_feed_actions(&live, &loaded).is_empty());
    }

    #[test]
    fn plan_reloads_a_feed_whose_version_moved() {
        let mut live = HashMap::new();
        live.insert("chennai_bus".to_string(), Some(6));
        let mut loaded = HashMap::new();
        loaded.insert("chennai_bus".to_string(), 5);
        assert_eq!(
            plan_feed_actions(&live, &loaded),
            vec![("chennai_bus".to_string(), FeedAction::LoadOrReload)]
        );
    }

    #[test]
    fn plan_reverts_a_feed_flipped_back_to_static() {
        // Was loaded as a DB feed; the poll's live query no longer has it
        // (data_source flipped back to 'preprocessed').
        let live = HashMap::new();
        let mut loaded = HashMap::new();
        loaded.insert("chennai_bus".to_string(), 5);
        assert_eq!(
            plan_feed_actions(&live, &loaded),
            vec![("chennai_bus".to_string(), FeedAction::Revert)]
        );
    }

    #[test]
    fn plan_leaves_a_feed_with_no_row_and_never_loaded_untouched() {
        let live = HashMap::new();
        let loaded = HashMap::new();
        assert!(plan_feed_actions(&live, &loaded).is_empty());
    }

    #[test]
    fn plan_round_trips_static_to_db_and_back() {
        // db -> loaded -> flipped back to static -> flipped to db again.
        let mut loaded = HashMap::new();

        // 1) first seen live: load it.
        let mut live = HashMap::new();
        live.insert("chennai_bus".to_string(), Some(1));
        assert_eq!(
            plan_feed_actions(&live, &loaded),
            vec![("chennai_bus".to_string(), FeedAction::LoadOrReload)]
        );
        loaded.insert("chennai_bus".to_string(), 1); // simulate the load succeeding

        // 2) flipped back to static: revert.
        live.clear();
        assert_eq!(
            plan_feed_actions(&live, &loaded),
            vec![("chennai_bus".to_string(), FeedAction::Revert)]
        );
        loaded.remove("chennai_bus"); // simulate the revert succeeding

        // 3) flipped to db again: load it again.
        live.insert("chennai_bus".to_string(), Some(2));
        assert_eq!(
            plan_feed_actions(&live, &loaded),
            vec![("chennai_bus".to_string(), FeedAction::LoadOrReload)]
        );
    }

    // ---------------------------------------------- stage replacements

    /// A point `north_m` metres north of a fixed spot in Chennai (one degree
    /// of latitude is ~111.2 km).
    fn at(north_m: f64) -> (f64, f64) {
        (13.0 + north_m / 111_195.0, 80.2)
    }

    fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(r, s)| (r.to_string(), s.to_string()))
            .collect()
    }

    fn served(routes: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        routes
            .iter()
            .map(|(r, stops)| (r.to_string(), stops.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    fn positions(stops: &[(&str, f64)]) -> HashMap<String, (f64, f64)> {
        stops.iter().map(|(s, m)| (s.to_string(), at(*m))).collect()
    }

    #[test]
    fn a_left_out_stop_is_stood_in_for_by_the_nearest_stop_its_route_calls_at() {
        // chennai_bus at its stage switch: route 21's own list calls at
        // VELACHERY, its stage list at VELACHERY B.T 40 m away and at a stop
        // 900 m further on.
        let r = stage_replacements(
            &rows(&[("21", "velachery")]),
            &served(&[("21", &["far", "velachery_bt"])]),
            &positions(&[("velachery", 0.0), ("velachery_bt", 40.0), ("far", 900.0)]),
        );
        assert_eq!(r["velachery"], vec!["velachery_bt"]);
    }

    #[test]
    fn nothing_stands_in_beyond_the_radius() {
        let r = stage_replacements(
            &rows(&[("21", "gone")]),
            &served(&[("21", &["next"])]),
            &positions(&[("gone", 0.0), ("next", REPLACEMENT_RADIUS_M + 5.0)]),
        );
        assert!(r.is_empty(), "{r:?}");
        let r = stage_replacements(
            &rows(&[("21", "gone")]),
            &served(&[("21", &["next"])]),
            &positions(&[("gone", 0.0), ("next", REPLACEMENT_RADIUS_M - 5.0)]),
        );
        assert_eq!(r["gone"], vec!["next"]);
    }

    #[test]
    fn the_stand_in_most_routes_chose_comes_first_then_the_nearest() {
        // three routes used to call at OLD: two now call at A (60 m), one at
        // B (10 m). A serves more of OLD's routes, so it leads.
        let r = stage_replacements(
            &rows(&[("1", "old"), ("2", "old"), ("3", "old")]),
            &served(&[("1", &["a"]), ("2", &["a"]), ("3", &["b"])]),
            &positions(&[("old", 0.0), ("a", 60.0), ("b", 10.0)]),
        );
        assert_eq!(r["old"], vec!["a", "b"]);
        // one route each: the nearer one leads
        let r = stage_replacements(
            &rows(&[("1", "old"), ("3", "old")]),
            &served(&[("1", &["a"]), ("3", &["b"])]),
            &positions(&[("old", 0.0), ("a", 60.0), ("b", 10.0)]),
        );
        assert_eq!(r["old"], vec!["b", "a"]);
    }

    #[test]
    fn replacements_do_not_depend_on_input_order() {
        // two stand-ins the same distance away and chosen once each: the id
        // breaks the tie, so every pod and every reload answers the same
        let pos = positions(&[("old", 0.0), ("x", 50.0), ("y", -50.0)]);
        let a = stage_replacements(
            &rows(&[("1", "old"), ("2", "old")]),
            &served(&[("1", &["y"]), ("2", &["x"])]),
            &pos,
        );
        let b = stage_replacements(
            &rows(&[("2", "old"), ("1", "old"), ("1", "old")]),
            &served(&[("2", &["x"]), ("1", &["y"])]),
            &pos,
        );
        assert_eq!(a, b);
        assert_eq!(a["old"], vec!["x", "y"]);
    }

    #[test]
    fn a_route_with_no_served_stops_or_a_stop_with_no_position_stands_in_for_nothing() {
        let r = stage_replacements(
            &rows(&[("no_served", "old"), ("1", "nowhere")]),
            &served(&[("1", &["a"])]),
            &positions(&[("old", 0.0), ("a", 10.0)]),
        );
        assert!(r.is_empty(), "{r:?}");
    }

    #[test]
    fn a_stop_never_stands_in_for_itself() {
        // a route whose stage list still names the stop is not evidence of a
        // replacement (the stop is then listed and never asked about anyway)
        let r = stage_replacements(
            &rows(&[("1", "old")]),
            &served(&[("1", &["old", "a"])]),
            &positions(&[("old", 0.0), ("a", 30.0)]),
        );
        assert_eq!(r["old"], vec!["a"]);
    }

    // ---------------------------------------------- listed stops and stations

    /// Live stops by id: `(id, location_type, parent_station)`.
    fn stop_rows(spec: &[(&str, i16, Option<&str>)]) -> HashMap<String, StopRow> {
        spec.iter()
            .map(|(id, location_type, parent)| {
                let row = StopRow {
                    stop_id: id.to_string(),
                    stop_code: None,
                    name: id.to_string(),
                    lat: 0.0,
                    lon: 0.0,
                    location_type: *location_type,
                    parent_station: parent.map(str::to_string),
                    platform_code: None,
                    cluster_id: None,
                    description: None,
                    sort_key: None,
                    unserviceable: false,
                };
                (id.to_string(), row)
            })
            .collect()
    }

    fn listed_sorted(
        stops: &HashMap<String, StopRow>,
        referenced: &[&str],
        all_stops: bool,
    ) -> Vec<String> {
        let referenced: HashSet<&str> = referenced.iter().copied().collect();
        let mut ids: Vec<String> = listed_stop_ids(stops, &referenced, all_stops)
            .into_iter()
            .map(str::to_string)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn a_station_is_listed_while_any_of_its_platforms_is() {
        let stops = stop_rows(&[
            ("stn", 1, None),
            ("p1", 0, Some("stn")),
            ("p2", 0, Some("stn")),
            ("plain", 0, None),
        ]);
        // one served platform keeps the station; its unserved sibling stays out
        assert_eq!(listed_sorted(&stops, &["p1"], false), vec!["p1", "stn"]);
    }

    #[test]
    fn a_station_none_of_whose_platforms_is_served_is_unlisted() {
        // chennai_bus's stn_CHNS03094 (Chennai Airport Metro) at v209: both
        // platforms left out of the stage lists
        let stops = stop_rows(&[
            ("stn_air", 1, None),
            ("air_a", 0, Some("stn_air")),
            ("air_b", 0, Some("stn_air")),
            ("air_new", 0, None),
        ]);
        assert_eq!(listed_sorted(&stops, &["air_new"], false), vec!["air_new"]);
        // and a station with no platform at all has nothing to offer either
        let bare = stop_rows(&[("stn_bare", 1, None)]);
        assert!(listed_sorted(&bare, &[], false).is_empty());
    }

    #[test]
    fn a_station_is_out_of_use_once_every_platform_listed_under_it_is() {
        let mut stops = stop_rows(&[
            ("stn", 1, None),
            ("p1", 0, Some("stn")),
            ("p2", 0, Some("stn")),
            ("unserved", 0, Some("stn")),
            ("bare", 1, None),
            ("plain", 0, None),
        ]);
        let out = |stops: &HashMap<String, StopRow>| -> Vec<String> {
            let listed = HashSet::from(["stn", "p1", "p2", "bare", "plain"]);
            let mut ids: Vec<String> = out_of_use_ids(stops, &listed)
                .into_iter()
                .map(str::to_string)
                .collect();
            ids.sort();
            ids
        };
        assert!(out(&stops).is_empty(), "no platform is not a closed one");
        stops.get_mut("p1").unwrap().unserviceable = true;
        assert_eq!(out(&stops), vec!["p1"], "p2 keeps the station in use");
        stops.get_mut("stn").unwrap().unserviceable = true;
        assert_eq!(out(&stops), vec!["p1"], "whatever its own flag says");
        stops.get_mut("stn").unwrap().unserviceable = false;
        stops.get_mut("p2").unwrap().unserviceable = true;
        assert_eq!(out(&stops), vec!["p1", "p2", "stn"], "no bus calls there");
    }

    #[test]
    fn a_station_a_route_calls_at_directly_is_listed() {
        let stops = stop_rows(&[("stn", 1, None), ("p1", 0, Some("stn"))]);
        assert_eq!(listed_sorted(&stops, &["stn"], false), vec!["stn"]);
    }

    #[test]
    fn only_a_platform_lists_its_parent() {
        // a served stop whose parent is not a station (a bad import pointing
        // at a plain stop), or is not live, lists nothing besides itself
        let stops = stop_rows(&[
            ("host", 0, None),
            ("child", 0, Some("host")),
            ("orphan", 0, Some("gone")),
        ]);
        assert_eq!(
            listed_sorted(&stops, &["child", "orphan"], false),
            vec!["child", "orphan"]
        );
    }

    #[test]
    fn a_feed_imported_whole_lists_every_stop_and_station() {
        let stops = stop_rows(&[("stn", 1, None), ("p1", 0, Some("stn")), ("plain", 0, None)]);
        assert_eq!(listed_sorted(&stops, &[], true), vec!["p1", "plain", "stn"]);
    }
}
