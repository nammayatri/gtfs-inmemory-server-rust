//! A route's map line from GPS (docs/gtfs-editor.md section 17).
//!
//! `POST /feeds/{g}/routes/{route_id}/polyline:gps` reads the pings of the
//! buses that ran the route over the last `days` days, keeps the bus RUNS that
//! pass this route's stops in order, folds them into one consolidated path,
//! and snaps that path to roads with OSRM `/match`. It is the answer to
//! "OSRM could not route through these stops": where the stops are wrong or
//! the router's map disagrees with them, the buses still know the way.
//!
//! The ideas are nandi's `s0_gps_ingest.py`, ported. Pings are taken by the
//! GTFS `route_id` their trip was assigned (the waybill's trip, set by
//! gps-processor), not by the route number on them: a number (`21G`) covers
//! both directions and several variants, and the number on the pings can
//! differ from the GTFS one (1987 is `104A` here, `104ACT` on its pings). A
//! run still counts only if it passes at least [`Params::stop_share`] of this
//! route's served stops, within [`Params::stop_radius_m`], in increasing
//! sequence order: that cuts each trip at its first and last stop, and drops
//! the start of a next trip still carrying this route's id.
//!
//! The pipeline:
//!
//!  1. **Bus-days** (one query per day, the `days` days read three at a time,
//!     today first): which devices carried this route id that day, with
//!     enough pings inside a box around the route's stops - the busiest few a
//!     day. `enough_bus_days` are then taken across the days, the busiest bus
//!     of each day first, so the line draws on the whole week rather than its
//!     first few days. A past day's answer cannot change, so it is kept and
//!     never asked again. The table's sort key is the timestamp alone, so a
//!     day's bound is what makes a query cheap: one query over 14 cold days
//!     took 40 s and hit the 30 s ceiling; a day takes a second or three.
//!  2. **Tracks** (one query per day, or per few hours of one; the days three
//!     at a time): those devices'
//!     pings around the hours they carried the route id, still inside the box,
//!     averaged to one point per `bucket_s` seconds, and packed one device-hour
//!     per row - ClickHouse does the thinning, each answer is at most
//!     `page_rows` rows (some network paths stall above ~300), and no stretch
//!     of time is ever read twice (no `OFFSET` paging, which re-runs the scan).
//!
//!  Reading has a deadline: the whole suggestion answers within `timeout`
//!  (25 s), inside the 30 s the Google load balancer in front of the editor
//!  (and Pomerium behind it) waits for a request. Each query is given
//!  only the time left as its `max_execution_time`; when time runs out, the
//!  line is built from what was read, or the answer is "not enough runs" with
//!  the counts - and neither is cached, so the next click reads further (the
//!  days already read are kept, so it asks only for the rest).
//!  3. **Runs**: clean (impossible jumps), split by the feed's `trip_id` (the
//!     way control-center `/transit/routes` groups a trail), match the stops,
//!     keep the runs that pass enough of them in order, cut each from its
//!     first to its last matched stop. A trip id seen again after two hours
//!     is a new run. Pings with no trip id still split at feed gaps and
//!     terminal dwells.
//!  4. **Consolidate**: grid cells over every kept run, the mean point of each,
//!     ordered along a reference run (the one through the most-travelled
//!     cells), thin cells and off-corridor samples dropped, the direction the
//!     majority drove, simplified.
//!  5. **Snap**: OSRM `/match`, chunked; a stretch it cannot match keeps the
//!     GPS geometry (`services::osrm::match_path`).
//!
//! Nothing here writes anything: the answer is a proposal the dashboard puts
//! into a draft, like the OSRM one.
//!
//! The same reading answers a second question (section 17.8): the trips the
//! buses made along a route on one day ([`GpsLine::trips_on`]) - steps 1 to 3
//! for that day, every run that passed the stops in order, with when it did,
//! which bus, and its line.

pub mod batch;

use crate::services::clickhouse_reader::{
    quote, ClickHouseError, ClickHouseReader, ClickHouseSettings, RowSource,
};
use crate::services::osrm::{self, dist, seg_dist, MatchOptions, MatchQuality, Planar};
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub const DEFAULT_TABLE: &str = "atlas_kafka.amnex_direct_data";
/// How far back a suggestion looks: a week, every day of it read.
pub const DEFAULT_DAYS: u32 = 7;
/// A line is built from this many bus-days, taken across the days read. 6
/// bus-days of 21G gave 13-20 usable runs; twice that is plenty and leaves
/// room for a quiet day.
pub const DEFAULT_ENOUGH_BUS_DAYS: usize = 12;
pub const DEFAULT_MAX_BUS_DAYS: usize = 30;
pub const DEFAULT_PAGE_ROWS: usize = 100;
/// The whole suggestion, OSRM included: inside the 30 s the Google load
/// balancer in front of the editor waits (it answers 502 after that).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
/// No configured timeout may leave less room than this under 30 s.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(27);
/// Step 1 (finding bus-days) is given at most this long.
pub const DEFAULT_BUS_DAYS_BUDGET: Duration = Duration::from_secs(12);
/// Left for OSRM and building the line once reading stops.
pub const DEFAULT_OSRM_RESERVE: Duration = Duration::from_secs(5);
/// How far back the trips of a day may be asked for.
pub const TRIPS_LOOKBACK_DAYS: i64 = 30;
/// The buses read for a day's trips: the busiest this many.
const TRIP_BUSES: usize = 20;
/// Bus-days taken from one day: the busiest few, so a busy route's answer
/// still spans a few days rather than one.
const BUS_DAYS_PER_DAY: usize = 4;
/// A query is not started with less time than this left.
const MIN_QUERY_TIME: Duration = Duration::from_secs(2);

/// The table's columns. `long`, not `lon`; `deviceId` is the vehicle key
/// (`vehicleNumber` is empty throughout).
const COL_TIME: &str = "timestamp";
const COL_LAT: &str = "lat";
const COL_LON: &str = "long";
const COL_DEVICE: &str = "deviceId";
/// The trip's GTFS route id, as the trip assignment set it on each ping.
const COL_ROUTE_ID: &str = "route_id";
/// The waybill trip, as gps-processor set it on each ping (`{waybill}-{n}`).
const COL_TRIP_ID: &str = "trip_id";
/// A trip id seen again after this long is the next day's run of that leg
/// (control-center `STALE_TRIP_ID_GAP_MS`).
const STALE_TRIP_ID_GAP_S: i64 = 2 * 60 * 60;
/// Service days are Indian days (UTC+05:30): a bus's night is not split at
/// 05:30. Each day is asked for by its own bounds in unix seconds, so the
/// server's time zone never matters.
const DAY_OFFSET_S: i64 = 5 * 3600 + 30 * 60;

/// The algorithm's knobs. The defaults are the contract (docs section 17).
#[derive(Debug, Clone)]
pub struct Params {
    /// Pings are averaged to one point per this many seconds, in ClickHouse.
    pub bucket_s: i64,
    /// A bus-day needs this many pings carrying the route id in the box to be read.
    pub min_bus_day_pings: u32,
    /// Stop reading tracks after this many averaged points.
    pub max_points: usize,
    /// The box around the route's stops that pings must fall in.
    pub bbox_margin_m: f64,
    pub max_speed_kmh: f64,
    /// A run ends at a gap in the feed longer than this...
    pub gap_s: i64,
    /// ...or where the bus stays within `dwell_radius_m` for `dwell_s`.
    pub dwell_radius_m: f64,
    pub dwell_s: i64,
    pub run_min_points: usize,
    pub run_min_extent_m: f64,
    /// A stop is passed when the track comes this close to it.
    pub stop_radius_m: f64,
    /// A run is kept when it passes this share of the served stops, in order.
    pub stop_share: f64,
    /// Two stops matched in a row are at most this far apart in time.
    pub max_leg_s: i64,
    /// Fewer kept runs than this is not enough evidence.
    pub min_runs: usize,
    pub cell_m: f64,
    pub corridor_m: f64,
    pub modal_ratio: f64,
    pub ref_step_m: f64,
    pub simplify_m: f64,
    /// `stop_coverage` counts the stops within this distance of the line.
    pub coverage_m: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            bucket_s: 20,
            min_bus_day_pings: 120,
            max_points: 150_000,
            bbox_margin_m: 1_000.0,
            max_speed_kmh: 110.0,
            gap_s: 600,
            dwell_radius_m: 100.0,
            dwell_s: 300,
            run_min_points: 10,
            run_min_extent_m: 1_000.0,
            stop_radius_m: 60.0,
            stop_share: 0.7,
            max_leg_s: 1_800,
            min_runs: 3,
            cell_m: 30.0,
            corridor_m: 80.0,
            modal_ratio: 0.25,
            ref_step_m: 20.0,
            simplify_m: 5.0,
            coverage_m: 30.0,
        }
    }
}

// ---------------------------------------------------------------- inputs

/// A served stop of the route, in sequence order.
#[derive(Debug, Clone, PartialEq)]
pub struct Stop {
    pub stop_id: String,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ping {
    /// Unix seconds.
    pub t: i64,
    pub lat: f64,
    pub lon: f64,
    /// The feed's `trip_id`, empty when the ping carries none.
    pub trip_id: String,
}

impl Ping {
    pub fn new(t: i64, lat: f64, lon: f64) -> Self {
        Self {
            t,
            lat,
            lon,
            trip_id: String::new(),
        }
    }
}

/// One bus's (averaged) pings on one day.
#[derive(Debug, Clone)]
pub struct Track {
    pub device: String,
    pub pings: Vec<Ping>,
}

/// A route's served stops from its detail (`service::route_detail` shape):
/// boarded rows with a position; markers, jump and hidden stops are not
/// places a bus is seen at.
pub fn served_stops(detail: &Value) -> Vec<Stop> {
    detail["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|r| {
                    r["stop_type"]
                        .as_str()
                        .is_some_and(|t| !super::validation::UNSERVED_TYPES.contains(&t))
                })
                .filter_map(|r| {
                    let (lat, lon) = (r["lat"].as_f64()?, r["lon"].as_f64()?);
                    (super::validation::valid_lat_lon(lat, lon) && (lat, lon) != (0.0, 0.0)).then(
                        || Stop {
                            stop_id: r["stop_id"].as_str().unwrap_or("").to_string(),
                            lat,
                            lon,
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- runs

/// Drop what cannot be a bus: bad coordinates and jumps that imply an
/// impossible speed. The jump test compares with the last *kept* point, so one
/// wild fix does not drag the anchor; after five rejections in a row the
/// anchor is reset, because by then the bus really is somewhere else.
pub fn clean(pings: &[Ping], max_speed_kmh: f64) -> Vec<Ping> {
    let mut sorted: Vec<Ping> = pings
        .iter()
        .cloned()
        .filter(|p| super::validation::valid_lat_lon(p.lat, p.lon) && (p.lat, p.lon) != (0.0, 0.0))
        .collect();
    sorted.sort_by(|a, b| a.t.cmp(&b.t).then(a.trip_id.cmp(&b.trip_id)));
    sorted.dedup_by(|b, a| a.t == b.t && a.trip_id == b.trip_id);
    let mut kept: Vec<Ping> = Vec::with_capacity(sorted.len());
    let mut rejected = 0;
    for p in sorted {
        if let Some(a) = kept.last() {
            let d = super::validation::haversine_m(a.lat, a.lon, p.lat, p.lon);
            let dt = (p.t - a.t).max(1) as f64;
            if d / dt * 3.6 > max_speed_kmh && rejected < 5 {
                rejected += 1;
                continue;
            }
        }
        rejected = 0;
        kept.push(p);
    }
    kept
}

/// Points further than this from the line joining their neighbours, where the
/// track goes out and comes back, are GPS spikes.
const SPIKE_M: f64 = 80.0;

/// Which points of a track are not spikes. An averaged 20-second point
/// carrying one wild fix sits a few hundred metres off the road - well within
/// any speed limit, so [`clean`] keeps it - and comes straight back. One
/// point out and back, or two, is dropped; a corner is not (its neighbours
/// are far apart), and neither is a detour (it does not come straight back).
pub fn despike(xy: &[(f64, f64)]) -> Vec<bool> {
    let n = xy.len();
    let mut keep = vec![true; n];
    for _ in 0..2 {
        let idx: Vec<usize> = (0..n).filter(|&i| keep[i]).collect();
        let m = idx.len();
        for w in 1..m.saturating_sub(1) {
            let (a, b, c) = (xy[idx[w - 1]], xy[idx[w]], xy[idx[w + 1]]);
            if seg_dist(b, a, c).0 > SPIKE_M && dist(a, c) < 0.5 * (dist(a, b) + dist(b, c)) {
                keep[idx[w]] = false;
            }
        }
        let idx: Vec<usize> = (0..n).filter(|&i| keep[i]).collect();
        let m = idx.len();
        for w in 1..m.saturating_sub(2) {
            let (a, b, c, d) = (xy[idx[w - 1]], xy[idx[w]], xy[idx[w + 1]], xy[idx[w + 2]]);
            if keep[idx[w]]
                && seg_dist(b, a, d).0 > SPIKE_M
                && seg_dist(c, a, d).0 > SPIKE_M
                && dist(a, d) < 0.5 * (dist(a, b) + dist(b, c) + dist(c, d))
            {
                keep[idx[w]] = false;
                keep[idx[w + 1]] = false;
            }
        }
    }
    keep
}

/// A dwell's own spot: the points this close to where the bus stood.
const DWELL_CORE_M: f64 = 30.0;

/// Split a cleaned track into runs.
///
/// When the feed carries `trip_id` (control-center `/transit/routes`): one id
/// is one run, even across a hole in the pings. The same id after
/// [`STALE_TRIP_ID_GAP_S`] is a later day's run of that leg. Untagged pings
/// that fall inside a tagged run's span stay with it. Pings with no trip id
/// still split at a gap in the feed, and at a dwell - the bus standing within
/// `dwell_radius_m` for `dwell_s`. Stubs (too few points, too little extent)
/// are dropped.
pub fn split_runs(pings: &[Ping], pl: &Planar, p: &Params) -> Vec<Vec<Ping>> {
    let mut tagged: Vec<Vec<Ping>> = Vec::new();
    let mut open: HashMap<String, usize> = HashMap::new();
    for q in pings.iter().filter(|q| !q.trip_id.is_empty()) {
        if let Some(&i) = open.get(&q.trip_id) {
            if q.t - tagged[i].last().expect("open run").t <= STALE_TRIP_ID_GAP_S {
                tagged[i].push(q.clone());
                continue;
            }
        }
        let i = tagged.len();
        open.insert(q.trip_id.clone(), i);
        tagged.push(vec![q.clone()]);
    }
    let mut claimed = vec![false; pings.len()];
    for (i, q) in pings.iter().enumerate() {
        if !q.trip_id.is_empty() {
            claimed[i] = true;
        }
    }
    for run in &mut tagged {
        let (t0, t1) = (run[0].t, run.last().expect("non-empty").t);
        for (i, q) in pings.iter().enumerate() {
            if claimed[i] || q.t < t0 || q.t > t1 {
                continue;
            }
            claimed[i] = true;
            run.push(q.clone());
        }
        run.sort_by_key(|q| q.t);
    }
    let leftover: Vec<Ping> = pings
        .iter()
        .enumerate()
        .filter(|(i, _)| !claimed[*i])
        .map(|(_, q)| q.clone())
        .collect();
    let mut runs = tagged;
    runs.extend(split_at_gaps_and_dwells(&leftover, pl, p));
    runs.retain(|r| {
        r.len() >= p.run_min_points && {
            let o = pl.xy((r[0].lat, r[0].lon));
            r.iter()
                .any(|q| dist(o, pl.xy((q.lat, q.lon))) >= p.run_min_extent_m)
        }
    });
    runs
}

/// Split untagged pings at a gap in the feed, and at a dwell.
fn split_at_gaps_and_dwells(pings: &[Ping], pl: &Planar, p: &Params) -> Vec<Vec<Ping>> {
    if pings.is_empty() {
        return vec![];
    }
    let xy: Vec<(f64, f64)> = pings.iter().map(|q| pl.xy((q.lat, q.lon))).collect();
    let mut runs: Vec<Vec<Ping>> = Vec::new();
    let mut cur: Vec<Ping> = Vec::new();
    let n = pings.len();
    let mut i = 0;
    while i < n {
        if let Some(last) = cur.last() {
            if pings[i].t - last.t > p.gap_s {
                runs.push(std::mem::take(&mut cur));
            }
        }
        let mut j = i;
        while j + 1 < n
            && dist(xy[j + 1], xy[i]) <= p.dwell_radius_m
            && pings[j + 1].t - pings[j].t <= p.gap_s
        {
            j += 1;
        }
        if pings[j].t - pings[i].t >= p.dwell_s {
            // where it stood: the middle of the dwell. The run arriving ends
            // where the bus first got there, and the next starts where it
            // last was - not at the edge of the dwell radius, which would
            // cut up to that much off each end
            let mut mid: Vec<(f64, f64)> = xy[i..=j].to_vec();
            mid.sort_by(|a, b| a.0.total_cmp(&b.0));
            let cx = mid[mid.len() / 2].0;
            mid.sort_by(|a, b| a.1.total_cmp(&b.1));
            let c = (cx, mid[mid.len() / 2].1);
            let near = |k: usize| dist(xy[k], c) <= DWELL_CORE_M;
            let arrive = (i..=j).find(|&k| near(k)).unwrap_or(i);
            let leave = (i..=j).rev().find(|&k| near(k)).unwrap_or(j);
            cur.extend_from_slice(&pings[i..=arrive]);
            runs.push(std::mem::take(&mut cur));
            cur.extend_from_slice(&pings[leave..=j]);
            i = j + 1;
            continue;
        }
        cur.push(pings[i].clone());
        i += 1;
    }
    runs.push(cur);
    runs
}

/// The track passing one stop: where along the run (metres), when, how close.
#[derive(Debug, Clone, Copy)]
struct Event {
    /// Segment index + fraction: where to cut.
    pos: f64,
    arc: f64,
    t: f64,
    stop: usize,
    d: f64,
}

/// Segments longer than this are a gap, not a road: a stop is only matched at
/// their ends.
const MAX_INTERPOLATE_M: f64 = 600.0;
/// Two close stops may be met a little out of order.
const ORDER_SLACK_M: f64 = 30.0;

fn stop_events(xy: &[(f64, f64)], ts: &[i64], stops: &[(f64, f64)], radius: f64) -> Vec<Event> {
    let n = xy.len();
    if n < 2 {
        return vec![];
    }
    let mut cum = vec![0.0; n];
    for k in 1..n {
        cum[k] = cum[k - 1] + dist(xy[k - 1], xy[k]);
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for &(x, y) in xy {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    let mut out = Vec::new();
    for (j, &s) in stops.iter().enumerate() {
        if s.0 < x0 - radius || s.0 > x1 + radius || s.1 < y0 - radius || s.1 > y1 + radius {
            continue;
        }
        let mut visit: Option<Event> = None;
        for k in 0..n - 1 {
            let (a, b) = (xy[k], xy[k + 1]);
            let seg = cum[k + 1] - cum[k];
            let (d, f) = if seg <= MAX_INTERPOLATE_M {
                seg_dist(s, a, b)
            } else {
                let (da, db) = (dist(s, a), dist(s, b));
                if da <= db {
                    (da, 0.0)
                } else {
                    (db, 1.0)
                }
            };
            if d <= radius {
                let e = Event {
                    pos: k as f64 + f,
                    arc: cum[k] + f * seg,
                    t: ts[k] as f64 + f * (ts[k + 1] - ts[k]) as f64,
                    stop: j,
                    d,
                };
                visit = match visit {
                    Some(v) if v.d <= d => Some(v),
                    _ => Some(e),
                };
            } else if let Some(v) = visit.take() {
                out.push(v);
            }
        }
        if let Some(v) = visit {
            out.push(v);
        }
    }
    out
}

/// The longest chain of events with the stop index strictly increasing and
/// the track moving forward (up to [`ORDER_SLACK_M`] back, for close stops),
/// at most `max_leg_s` between two matched stops; among equally long chains
/// the one covering the shortest stretch of track. Indexes into `ev`.
fn best_chain(ev: &[Event], max_leg_s: f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..ev.len()).collect();
    order.sort_by(|&a, &b| {
        ev[a]
            .stop
            .cmp(&ev[b].stop)
            .then(ev[a].arc.total_cmp(&ev[b].arc))
    });
    // per event: (length, arc where the chain starts, previous event)
    let mut best: Vec<(usize, f64, Option<usize>)> = vec![(0, 0.0, None); ev.len()];
    for (oi, &e) in order.iter().enumerate() {
        let mut here = (1, ev[e].arc, None);
        for &f in &order[..oi] {
            if ev[f].stop >= ev[e].stop
                || ev[f].arc > ev[e].arc + ORDER_SLACK_M
                || ev[e].t - ev[f].t > max_leg_s
                || ev[e].t < ev[f].t - 60.0
            {
                continue;
            }
            let (len, start, _) = best[f];
            if len + 1 > here.0 || (len + 1 == here.0 && start > here.1) {
                here = (len + 1, start, Some(f));
            }
        }
        best[e] = here;
    }
    let Some(end) = (0..ev.len()).max_by(|&a, &b| {
        best[a]
            .0
            .cmp(&best[b].0)
            .then((ev[b].arc - best[b].1).total_cmp(&(ev[a].arc - best[a].1)))
            .then(b.cmp(&a))
    }) else {
        return vec![];
    };
    let mut chain = vec![end];
    while let Some(prev) = best[*chain.last().expect("non-empty")].2 {
        chain.push(prev);
    }
    chain.reverse();
    chain
}

/// Every chain of at least `need` stops in one run: the best one, then the
/// best ones in the stretches before and after it.
fn chains(ev: &[Event], need: usize, max_leg_s: f64) -> Vec<Vec<Event>> {
    if ev.len() < need || need == 0 {
        return vec![];
    }
    let idx = best_chain(ev, max_leg_s);
    if idx.len() < need {
        return vec![];
    }
    let chain: Vec<Event> = idx.iter().map(|&i| ev[i]).collect();
    let lo = chain.iter().map(|e| e.arc).fold(f64::MAX, f64::min);
    let hi = chain.iter().map(|e| e.arc).fold(f64::MIN, f64::max);
    let before: Vec<Event> = ev.iter().copied().filter(|e| e.arc < lo).collect();
    let after: Vec<Event> = ev.iter().copied().filter(|e| e.arc > hi).collect();
    let mut out = chains(&before, need, max_leg_s);
    out.push(chain);
    out.extend(chains(&after, need, max_leg_s));
    out
}

fn point_at(xy: &[(f64, f64)], pos: f64) -> (f64, f64) {
    let k = (pos.floor() as usize).min(xy.len() - 1);
    let f = pos - k as f64;
    let (a, b) = (xy[k], xy[(k + 1).min(xy.len() - 1)]);
    (a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f)
}

/// A kept run: planar points from its first matched stop to its last.
#[derive(Debug, Clone)]
pub struct KeptRun {
    pub device: String,
    pub xy: Vec<(f64, f64)>,
    pub first_stop: usize,
    pub last_stop: usize,
    pub stops_matched: usize,
    /// When it passed its first and its last matched stop, unix seconds.
    pub t_start: i64,
    pub t_end: i64,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct RunCounts {
    pub runs_seen: usize,
    pub runs_used: usize,
}

/// How many of `n` stops a run must pass, in order, to count.
fn stops_needed(n: usize, p: &Params) -> usize {
    ((n as f64 * p.stop_share).ceil() as usize).max(2)
}

/// A run as planar points and the time of each.
type PlanarRun = (Vec<(f64, f64)>, Vec<i64>);

/// A track's runs as step 3 looks at them: cleaned, split, their spikes
/// dropped.
fn prepared_runs(track: &Track, pl: &Planar, p: &Params) -> Vec<PlanarRun> {
    let cleaned = clean(&track.pings, p.max_speed_kmh);
    split_runs(&cleaned, pl, p)
        .into_iter()
        .map(|run| {
            let all: Vec<(f64, f64)> = run.iter().map(|q| pl.xy((q.lat, q.lon))).collect();
            let keep = despike(&all);
            run.iter()
                .zip(all)
                .zip(keep)
                .filter_map(|((q, xy), k)| k.then_some((xy, q.t)))
                .unzip()
        })
        .collect()
}

/// Steps 3 of the pipeline: the runs of these tracks that pass the stops.
pub fn select_runs(
    tracks: &[Track],
    stops: &[Stop],
    pl: &Planar,
    p: &Params,
) -> (Vec<KeptRun>, RunCounts) {
    let stops_xy: Vec<(f64, f64)> = stops.iter().map(|s| pl.xy((s.lat, s.lon))).collect();
    let need = stops_needed(stops.len(), p);
    let mut kept = Vec::new();
    let mut counts = RunCounts::default();
    for track in tracks {
        for (xy, ts) in prepared_runs(track, pl, p) {
            let ev = stop_events(&xy, &ts, &stops_xy, p.stop_radius_m);
            let found = chains(&ev, need, p.max_leg_s as f64);
            counts.runs_seen += found.len().max(1);
            for chain in found {
                let (lo, hi) = chain.iter().fold((f64::MAX, f64::MIN), |(lo, hi), e| {
                    (lo.min(e.pos), hi.max(e.pos))
                });
                let mut cut = vec![point_at(&xy, lo)];
                let first = (lo.floor() as usize) + 1;
                let last = hi.floor() as usize;
                if first <= last {
                    cut.extend_from_slice(&xy[first..=last]);
                }
                cut.push(point_at(&xy, hi));
                cut.dedup_by(|b, a| dist(*a, *b) < 0.01);
                if cut.len() < 2 {
                    continue;
                }
                let (t_start, t_end) = chain
                    .iter()
                    .fold((f64::MAX, f64::MIN), |(a, b), e| (a.min(e.t), b.max(e.t)));
                kept.push(KeptRun {
                    device: track.device.clone(),
                    xy: cut,
                    first_stop: chain[0].stop,
                    last_stop: chain[chain.len() - 1].stop,
                    stops_matched: chain.len(),
                    t_start: t_start.round() as i64,
                    t_end: t_end.round() as i64,
                });
            }
        }
    }
    counts.runs_used = kept.len();
    (kept, counts)
}

// ---------------------------------------------------------------- consolidate

/// Points every `step` along a run, each marked whether it is a position the
/// bus reported (true) or one filled in between two (false). A gap longer
/// than [`MAX_INTERPOLATE_M`] is not filled: a straight line across it would
/// be a guess.
fn densify(xy: &[(f64, f64)], step: f64) -> Vec<((f64, f64), bool)> {
    let mut out = Vec::with_capacity(xy.len() * 4);
    for w in xy.windows(2) {
        let (a, b) = (w[0], w[1]);
        out.push((a, true));
        let d = dist(a, b);
        if d <= MAX_INTERPOLATE_M && d > step {
            let k = (d / step).ceil() as usize;
            for i in 1..k {
                let f = i as f64 / k as f64;
                out.push(((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f), false));
            }
        }
    }
    if let Some(&last) = xy.last() {
        out.push((last, true));
    }
    out
}

/// A reported position outweighs the points filled in beside it: between two
/// pings 100 m apart the filled-in chord cuts every corner, and the ping is
/// where the bus actually was.
const REPORTED_WEIGHT: f64 = 5.0;

fn thin(xy: &[(f64, f64)], step: f64) -> Vec<(f64, f64)> {
    let mut out = vec![xy[0]];
    for &q in &xy[1..] {
        if dist(*out.last().expect("non-empty"), q) >= step {
            out.push(q);
        }
    }
    if out.last() != xy.last() {
        out.push(*xy.last().expect("non-empty"));
    }
    out
}

fn cell_of(q: (f64, f64), cell: f64) -> (i64, i64) {
    ((q.0 / cell).floor() as i64, (q.1 / cell).floor() as i64)
}

/// The reference track as segments with their cumulative arc length.
struct Reference {
    xy: Vec<(f64, f64)>,
    cum: Vec<f64>,
}

impl Reference {
    fn new(xy: Vec<(f64, f64)>) -> Self {
        let mut cum = vec![0.0; xy.len()];
        for k in 1..xy.len() {
            cum[k] = cum[k - 1] + dist(xy[k - 1], xy[k]);
        }
        Self { xy, cum }
    }

    fn length(&self) -> f64 {
        *self.cum.last().unwrap_or(&0.0)
    }

    /// The nearest point of the reference to `q` among the segments whose arc
    /// range meets [lo, hi]: (arc, distance).
    fn nearest(&self, q: (f64, f64), lo: f64, hi: f64) -> Option<(f64, f64)> {
        let n = self.xy.len();
        let start = self.cum.partition_point(|&c| c < lo).saturating_sub(1);
        let mut best: Option<(f64, f64)> = None;
        for k in start..n.saturating_sub(1) {
            if self.cum[k] > hi {
                break;
            }
            let (d, t) = seg_dist(q, self.xy[k], self.xy[k + 1]);
            if best.map_or(true, |(_, bd)| d < bd) {
                best = Some((self.cum[k] + t * (self.cum[k + 1] - self.cum[k]), d));
            }
        }
        best
    }

    /// The first stretch of the reference within `tol` of `q`: (arc, distance).
    fn earliest(&self, q: (f64, f64), tol: f64) -> Option<(f64, f64)> {
        let mut found: Option<(f64, f64)> = None;
        for k in 0..self.xy.len().saturating_sub(1) {
            let (d, t) = seg_dist(q, self.xy[k], self.xy[k + 1]);
            match found {
                None if d <= tol => {
                    found = Some((self.cum[k] + t * (self.cum[k + 1] - self.cum[k]), d))
                }
                // keep following while it gets closer
                Some((_, fd)) if d < fd => {
                    found = Some((self.cum[k] + t * (self.cum[k + 1] - self.cum[k]), d))
                }
                Some(_) if d > tol => break,
                _ => {}
            }
        }
        found
    }
}

/// Douglas-Peucker, iterative.
pub fn simplify(xy: &[(f64, f64)], tol: f64) -> Vec<(f64, f64)> {
    if xy.len() < 3 {
        return xy.to_vec();
    }
    let mut keep = vec![false; xy.len()];
    keep[0] = true;
    keep[xy.len() - 1] = true;
    let mut stack = vec![(0, xy.len() - 1)];
    while let Some((lo, hi)) = stack.pop() {
        if hi <= lo + 1 {
            continue;
        }
        let (mut worst, mut at) = (-1.0, lo);
        for i in lo + 1..hi {
            let (d, _) = seg_dist(xy[i], xy[lo], xy[hi]);
            if d > worst {
                worst = d;
                at = i;
            }
        }
        if worst > tol {
            keep[at] = true;
            stack.push((lo, at));
            stack.push((at, hi));
        }
    }
    xy.iter()
        .zip(keep)
        .filter_map(|(q, k)| k.then_some(*q))
        .collect()
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Consolidation {
    pub cells: usize,
    pub cells_kept: usize,
    pub samples_off_corridor: usize,
    pub degraded: bool,
    pub runs_same_direction: usize,
    pub runs_opposite_direction: usize,
    pub reference_device: String,
}

/// Step 4: one path (planar, in the direction the runs drove) out of many.
pub fn consolidate(
    runs: &[KeptRun],
    stops: &[(f64, f64)],
    p: &Params,
) -> Option<(Vec<(f64, f64)>, Consolidation)> {
    if runs.is_empty() {
        return None;
    }
    let step = p.cell_m / 2.0;
    let marked: Vec<Vec<((f64, f64), bool)>> = runs.iter().map(|r| densify(&r.xy, step)).collect();
    let dense: Vec<Vec<(f64, f64)>> = marked
        .iter()
        .map(|m| m.iter().map(|(q, _)| *q).collect())
        .collect();

    // how many runs go through each cell
    let mut cell_runs: BTreeMap<(i64, i64), BTreeSet<usize>> = BTreeMap::new();
    for (ri, pts) in dense.iter().enumerate() {
        for &q in pts {
            cell_runs
                .entry(cell_of(q, p.cell_m))
                .or_default()
                .insert(ri);
        }
    }
    // the reference: the run through the most-travelled cells (log-weighted,
    // distinct cells, so a bus stuck in traffic does not win)
    let score = |ri: usize| -> f64 {
        dense[ri]
            .iter()
            .map(|&q| cell_of(q, p.cell_m))
            .collect::<BTreeSet<_>>()
            .iter()
            .map(|c| (cell_runs[c].len() as f64).ln_1p())
            .sum()
    };
    let ref_i = (0..runs.len())
        .map(|ri| (ri, score(ri)))
        .fold(
            (0, f64::MIN),
            |best, (ri, s)| if s > best.1 { (ri, s) } else { best },
        )
        .0;
    let reference = Reference::new(thin(&dense[ref_i], p.ref_step_m));
    if reference.xy.len() < 2 || reference.length() <= 0.0 {
        return None;
    }

    // where each stop sits along the reference, in order: a run's first
    // sample is searched for near its first matched stop, which is what keeps
    // a route that ends where it began from folding onto itself
    let mut stop_arc: Vec<Option<f64>> = Vec::with_capacity(stops.len());
    let mut last = 0.0;
    for &s in stops {
        let hit = if stop_arc.iter().all(Option::is_none) {
            reference.earliest(s, p.corridor_m)
        } else {
            reference
                .nearest(s, last - 50.0, f64::MAX)
                .filter(|(_, d)| *d <= p.corridor_m)
        };
        if let Some((a, _)) = hit {
            last = a;
        }
        stop_arc.push(hit.map(|(a, _)| a));
    }

    // every sample of every run, placed along the reference, monotonically
    struct Sample {
        q: (f64, f64),
        arc: f64,
        run: usize,
        w: f64,
    }
    let mut samples: Vec<Sample> = Vec::new();
    let mut off = 0;
    for (ri, pts) in dense.iter().enumerate() {
        let anchor = stop_arc
            .get(runs[ri].first_stop)
            .copied()
            .flatten()
            .or_else(|| {
                stop_arc[..runs[ri].first_stop.min(stop_arc.len())]
                    .iter()
                    .rev()
                    .flatten()
                    .next()
                    .copied()
            });
        let mut prev: Option<f64> = None;
        let mut travelled = 0.0;
        for (k, &q) in pts.iter().enumerate() {
            if k > 0 {
                travelled += dist(pts[k - 1], q);
            }
            let hit = match (prev, anchor) {
                (Some(s), _) => {
                    // near where the last sample was; and when that is not
                    // close, a little further on too - past a detour the
                    // reference run took and this one did not
                    let near = reference.nearest(q, s - 50.0, s + 2.0 * travelled + 300.0);
                    match near {
                        Some((_, d)) if d <= 20.0 => near,
                        _ => {
                            let far = reference.nearest(q, s - 50.0, s + 2.0 * travelled + 3_000.0);
                            match (near, far) {
                                (Some(n), Some(f)) if f.1 < n.1 * 0.5 => Some(f),
                                (None, f) => f,
                                (n, _) => n,
                            }
                        }
                    }
                }
                (None, Some(a)) => reference
                    .nearest(q, a - 150.0, a + 1_500.0 + 2.0 * travelled)
                    .filter(|(_, d)| *d <= p.corridor_m)
                    .or_else(|| reference.earliest(q, p.corridor_m)),
                (None, None) => reference.earliest(q, p.corridor_m),
            };
            match hit {
                Some((arc, d)) if d <= p.corridor_m => {
                    let w = if marked[ri][k].1 {
                        REPORTED_WEIGHT
                    } else {
                        1.0
                    };
                    samples.push(Sample { q, arc, run: ri, w });
                    prev = Some(arc);
                    travelled = 0.0;
                }
                _ => off += 1,
            }
        }
    }

    // cells, and within a cell each separate pass (a road driven twice, out
    // and back, is two passes of the same cells)
    let mut by_cell: BTreeMap<(i64, i64), Vec<usize>> = BTreeMap::new();
    for (i, s) in samples.iter().enumerate() {
        by_cell.entry(cell_of(s.q, p.cell_m)).or_default().push(i);
    }
    struct Pass {
        arc: f64,
        x: f64,
        y: f64,
        w: f64,
        runs: usize,
    }
    let mut passes: Vec<Pass> = Vec::new();
    for idx in by_cell.values() {
        let mut idx = idx.clone();
        idx.sort_by(|&a, &b| samples[a].arc.total_cmp(&samples[b].arc).then(a.cmp(&b)));
        let mut group: Vec<usize> = Vec::new();
        let flush = |group: &mut Vec<usize>, passes: &mut Vec<Pass>| {
            if group.is_empty() {
                return;
            }
            let n = group.len();
            let (sx, sy, sw) = group.iter().fold((0.0, 0.0, 0.0), |(sx, sy, sw), &i| {
                let s = &samples[i];
                (sx + s.q.0 * s.w, sy + s.q.1 * s.w, sw + s.w)
            });
            let runs: BTreeSet<usize> = group.iter().map(|&i| samples[i].run).collect();
            passes.push(Pass {
                arc: samples[group[n / 2]].arc,
                x: sx / sw,
                y: sy / sw,
                w: sw,
                runs: runs.len(),
            });
            group.clear();
        };
        for i in idx {
            if let Some(&g) = group.last() {
                if samples[i].arc - samples[g].arc > 250.0 {
                    flush(&mut group, &mut passes);
                }
            }
            group.push(i);
        }
        flush(&mut group, &mut passes);
    }
    let total_passes = passes.len();

    // keep the passes the corridor is made of: a detour one bus took is an
    // order of magnitude thinner than the road they all drove
    let mut counts: Vec<usize> = passes.iter().map(|c| c.runs).collect();
    counts.sort_unstable();
    let median = counts.get(counts.len() / 2).copied().unwrap_or(0);
    let floor = if runs.len() >= 4 { 2 } else { 1 };
    let mut threshold = floor.max((p.modal_ratio * median as f64).ceil() as usize);
    let mut degraded = false;
    if passes.iter().filter(|c| c.runs >= threshold).count() < 10 {
        // too few left to be a corridor: one honest thin line beats none
        threshold = 1;
        degraded = true;
    }
    let mut kept: Vec<&Pass> = passes.iter().filter(|c| c.runs >= threshold).collect();
    kept.sort_by(|a, b| a.arc.total_cmp(&b.arc));

    // passes side by side at one arc length are the two carriageways of one
    // road: merge them so the line does not zig-zag across the median
    let mut line: Vec<(f64, f64)> = Vec::new();
    let mut bucket: Vec<&Pass> = Vec::new();
    let flush = |bucket: &mut Vec<&Pass>, line: &mut Vec<(f64, f64)>| {
        if bucket.is_empty() {
            return;
        }
        let w: f64 = bucket.iter().map(|c| c.w).sum();
        line.push((
            bucket.iter().map(|c| c.x * c.w).sum::<f64>() / w,
            bucket.iter().map(|c| c.y * c.w).sum::<f64>() / w,
        ));
        bucket.clear();
    };
    for &c in &kept {
        if let Some(first) = bucket.first() {
            if c.arc - first.arc > p.cell_m * 0.5 {
                flush(&mut bucket, &mut line);
            }
        }
        bucket.push(c);
    }
    flush(&mut bucket, &mut line);
    if line.len() < 2 {
        return None;
    }

    // the direction most runs drove, by their ends (a bent corridor defeats
    // bearings; a horseshoe does not defeat "where did it start"). Every run
    // kept met the stops in order, so this is a check rather than a choice:
    // the line is oriented by the stops, first to last, which also holds on a
    // route that ends where it began - where comparing ends is a coin toss.
    let (rs, re) = (reference.xy[0], *reference.xy.last().expect("non-empty"));
    let (mut same, mut opposite) = (0, 0);
    for r in runs {
        let (s, e) = (r.xy[0], *r.xy.last().expect("non-empty"));
        if dist(s, rs) + dist(e, re) <= dist(s, re) + dist(e, rs) {
            same += 1;
        } else {
            opposite += 1;
        }
    }
    let placed: Vec<f64> = stop_arc.iter().flatten().copied().collect();
    let backwards = match (placed.first(), placed.last()) {
        (Some(a), Some(b)) if placed.len() >= 2 => a > b,
        _ => opposite > same,
    };
    if backwards {
        line.reverse();
    }
    let line = simplify(&line, p.simplify_m);
    Some((
        line,
        Consolidation {
            cells: total_passes,
            cells_kept: kept.len(),
            samples_off_corridor: off,
            degraded,
            runs_same_direction: same,
            runs_opposite_direction: opposite,
            reference_device: runs[ref_i].device.clone(),
        },
    ))
}

/// Share of the stops within `tol` metres of the line.
pub fn stop_coverage(line: &[(f64, f64)], stops: &[(f64, f64)], tol: f64) -> f64 {
    if stops.is_empty() || line.len() < 2 {
        return 0.0;
    }
    let hit = stops
        .iter()
        .filter(|&&s| line.windows(2).any(|w| seg_dist(s, w[0], w[1]).0 <= tol))
        .count();
    hit as f64 / stops.len() as f64
}

/// What the pure half of the pipeline produced.
#[derive(Debug, Clone)]
pub struct Built {
    /// (lat, lon), in the route's direction.
    pub line: Vec<(f64, f64)>,
    pub counts: RunCounts,
    pub buses: usize,
    pub consolidation: Consolidation,
}

/// Steps 3 and 4 over tracks already read: no database, no network. `Err`
/// carries the counts when there is not enough evidence.
pub fn build_line(tracks: &[Track], stops: &[Stop], p: &Params) -> Result<Built, RunCounts> {
    let Some(first) = stops.first() else {
        return Err(RunCounts::default());
    };
    let pl = Planar::around(first.lat, first.lon);
    let (runs, counts) = select_runs(tracks, stops, &pl, p);
    if runs.len() < p.min_runs {
        return Err(counts);
    }
    let stops_xy: Vec<(f64, f64)> = stops.iter().map(|s| pl.xy((s.lat, s.lon))).collect();
    let Some((line, consolidation)) = consolidate(&runs, &stops_xy, p) else {
        return Err(counts);
    };
    let buses = runs
        .iter()
        .map(|r| r.device.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    Ok(Built {
        line: line
            .into_iter()
            .map(|q| {
                let (lat, lon) = pl.ll(q);
                ((lat * 1e6).round() / 1e6, (lon * 1e6).round() / 1e6)
            })
            .collect(),
        counts,
        buses,
        consolidation,
    })
}

/// One bus run that passed a route's stops in order: a trip, as its GPS saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct GpsTrip {
    pub device: String,
    /// When it passed its first and its last matched stop, unix seconds.
    pub start: i64,
    pub end: i64,
    /// Indexes into the stops.
    pub first_stop: usize,
    pub last_stop: usize,
    pub stops_matched: usize,
    /// (lat, lon), from its first matched stop to its last.
    pub line: Vec<(f64, f64)>,
}

/// One run of a bus as its GPS saw it, trip or not (docs section 17.8): where
/// it drove, and every stop it came within `stop_radius_m` of, in the order it
/// passed them - which is what shows why a run was not a trip (it drove the
/// other way, skipped a stop, or went somewhere else).
#[derive(Debug, Clone, PartialEq)]
pub struct BusRun {
    pub device: String,
    /// Its first and last ping, unix seconds.
    pub start: i64,
    pub end: i64,
    /// Indexes into the stops, in the order the bus passed them; a stop passed
    /// twice is in it twice.
    pub stops_passed: Vec<usize>,
    /// How many trips [`gps_trips`] takes from it: 0 when it did not pass
    /// enough of the stops in order.
    pub trips: usize,
    /// (lat, lon), simplified to [`RUN_SIMPLIFY_M`].
    pub line: Vec<(f64, f64)>,
}

/// How far a run's drawn line may stray from its pings: enough to see which
/// street it took, a few kilobytes a run.
pub const RUN_SIMPLIFY_M: f64 = 8.0;

/// Every run of these tracks - the ones [`gps_trips`] keeps and the ones it
/// does not - in the order they started. No database, no network.
pub fn bus_runs(tracks: &[Track], stops: &[Stop], p: &Params) -> Vec<BusRun> {
    let Some(first) = stops.first() else {
        return vec![];
    };
    let pl = Planar::around(first.lat, first.lon);
    let stops_xy: Vec<(f64, f64)> = stops.iter().map(|s| pl.xy((s.lat, s.lon))).collect();
    let need = stops_needed(stops.len(), p);
    let mut out = Vec::new();
    for track in tracks {
        for (xy, ts) in prepared_runs(track, &pl, p) {
            let (Some(&start), Some(&end)) = (ts.first(), ts.last()) else {
                continue;
            };
            let mut ev = stop_events(&xy, &ts, &stops_xy, p.stop_radius_m);
            let trips = chains(&ev, need, p.max_leg_s as f64).len();
            ev.sort_by(|a, b| a.t.total_cmp(&b.t));
            out.push(BusRun {
                device: track.device.clone(),
                start,
                end,
                stops_passed: ev.iter().map(|e| e.stop).collect(),
                trips,
                line: simplify(&xy, RUN_SIMPLIFY_M)
                    .into_iter()
                    .map(|q| {
                        let (lat, lon) = pl.ll(q);
                        ((lat * 1e6).round() / 1e6, (lon * 1e6).round() / 1e6)
                    })
                    .collect(),
            });
        }
    }
    out.sort_by(|a, b| a.start.cmp(&b.start).then(a.device.cmp(&b.device)));
    out
}

/// Step 3 over tracks already read, for a day's trips: every run that passes
/// enough of the stops in order, in the order they started. No database, no
/// network.
pub fn gps_trips(tracks: &[Track], stops: &[Stop], p: &Params) -> (Vec<GpsTrip>, RunCounts) {
    let Some(first) = stops.first() else {
        return (vec![], RunCounts::default());
    };
    let pl = Planar::around(first.lat, first.lon);
    let (runs, counts) = select_runs(tracks, stops, &pl, p);
    let mut trips: Vec<GpsTrip> = runs
        .into_iter()
        .map(|r| GpsTrip {
            line: r
                .xy
                .iter()
                .map(|&q| {
                    let (lat, lon) = pl.ll(q);
                    ((lat * 1e6).round() / 1e6, (lon * 1e6).round() / 1e6)
                })
                .collect(),
            device: r.device,
            start: r.t_start,
            end: r.t_end,
            first_stop: r.first_stop,
            last_stop: r.last_stop,
            stops_matched: r.stops_matched,
        })
        .collect();
    trips.sort_by(|a, b| a.start.cmp(&b.start).then(a.device.cmp(&b.device)));
    (trips, counts)
}

// ---------------------------------------------------------------- queries

/// The route id as the pings carry it, as a one-value list for `route_id IN
/// (...)`. Empty when the id cannot be one.
pub fn route_ids(route_id: &str) -> Vec<String> {
    batch::route_key(route_id).into_iter().collect()
}

fn in_list(values: &[String]) -> String {
    values
        .iter()
        .map(|v| quote(v))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bbox {
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
}

impl Bbox {
    pub fn around(stops: &[Stop], margin_m: f64) -> Option<Self> {
        let first = stops.first()?;
        let mut b = Bbox {
            min_lat: first.lat,
            min_lon: first.lon,
            max_lat: first.lat,
            max_lon: first.lon,
        };
        for s in stops {
            b.min_lat = b.min_lat.min(s.lat);
            b.min_lon = b.min_lon.min(s.lon);
            b.max_lat = b.max_lat.max(s.lat);
            b.max_lon = b.max_lon.max(s.lon);
        }
        let dlat = margin_m / 110_574.0;
        let dlon = margin_m / (111_320.0 * ((b.min_lat + b.max_lat) / 2.0).to_radians().cos());
        Some(Bbox {
            min_lat: b.min_lat - dlat,
            min_lon: b.min_lon - dlon,
            max_lat: b.max_lat + dlat,
            max_lon: b.max_lon + dlon,
        })
    }

    fn sql(&self) -> String {
        format!(
            "{COL_LAT} BETWEEN {:.6} AND {:.6} AND {COL_LON} BETWEEN {:.6} AND {:.6}",
            self.min_lat, self.max_lat, self.min_lon, self.max_lon
        )
    }
}

/// Step 1, for one day: the devices whose pings carry one of `ids` as their
/// `route_id` in `[from, to)` with at least `min_pings` pings in the box, busiest first, at most
/// `limit`, with the first and last ping that carried it - step 2 reads only
/// around that span.
pub fn bus_days_sql(
    table: &str,
    from: i64,
    to: i64,
    ids: &[String],
    bbox: &Bbox,
    min_pings: u32,
    limit: usize,
) -> String {
    format!(
        "SELECT {COL_DEVICE} AS device, count() AS n, \
         toUnixTimestamp(min({COL_TIME})) AS first_seen, toUnixTimestamp(max({COL_TIME})) AS last_seen \
         FROM {table} \
         WHERE {COL_TIME} >= toDateTime({from}) AND {COL_TIME} < toDateTime({to}) AND {COL_TIME} <= now() \
         AND {COL_ROUTE_ID} IN ({ids}) AND {bbox} AND {COL_DEVICE} != '' \
         GROUP BY device HAVING n >= {min_pings} \
         ORDER BY n DESC, device \
         LIMIT {limit}",
        ids = in_list(ids),
        bbox = bbox.sql(),
    )
}

/// A [`bus_days_sql`] answer, row by row.
type BusDayRows = Vec<Vec<String>>;
/// A bus-day: the device, and its first and last ping carrying the number.
type BusDay = (String, i64, i64);

/// A [`bus_days_sql`] answer as (device, first, last), at most `limit`, rows
/// that cannot be a bus-day left out.
fn bus_days_of(rows: &[Vec<String>], limit: usize) -> Vec<BusDay> {
    rows.iter()
        .filter_map(|r| {
            let (Some(device), Some(first), Some(last)) = (
                r.first(),
                r.get(2).and_then(|v| v.parse::<i64>().ok()),
                r.get(3).and_then(|v| v.parse::<i64>().ok()),
            ) else {
                return None;
            };
            (!device.is_empty() && !device.contains(';')).then(|| (device.clone(), first, last))
        })
        .take(limit)
        .collect()
}

/// Step 2: some devices' pings over one stretch of time, averaged to one point
/// per `bucket_s` per `trip_id`, packed one device-hour per row as
/// `t,lat,lon,hex(trip_id)|…`. Pings carrying another route id are left out;
/// ones with none stay (a quarter of pings carry no route id). At most one row
/// per device and hour, so `limit` = devices x hours of the stretch holds the
/// whole answer: it is never paged, and never read twice.
#[allow(clippy::too_many_arguments)]
pub fn tracks_sql(
    table: &str,
    from: i64,
    to: i64,
    devices: &[String],
    ids: &[String],
    bbox: &Bbox,
    bucket_s: i64,
    limit: usize,
) -> String {
    format!(
        "SELECT device, intDiv(t, 3600) AS h, count() AS points, sum(n) AS pings, \
         arrayStringConcat(groupArray(concat(toString(t), ',', toString(la), ',', toString(lo), ',', hex(tid))), '|') AS track \
         FROM (\
         SELECT {COL_DEVICE} AS device, intDiv(toUnixTimestamp({COL_TIME}), {bucket_s}) * {bucket_s} AS t, \
         ifNull(toString({COL_TRIP_ID}), '') AS tid, \
         round(avg({COL_LAT}), 6) AS la, round(avg({COL_LON}), 6) AS lo, count() AS n \
         FROM {table} \
         WHERE {COL_TIME} >= toDateTime({from}) AND {COL_TIME} < toDateTime({to}) AND {COL_TIME} <= now() \
         AND {COL_DEVICE} IN ({list}) \
         AND (isNull({COL_ROUTE_ID}) OR {COL_ROUTE_ID} IN ('', {ids})) AND {bbox} \
         GROUP BY device, t, tid) \
         GROUP BY device, h \
         ORDER BY device, h \
         LIMIT {limit}",
        list = in_list(devices),
        ids = in_list(ids),
        bbox = bbox.sql(),
    )
}

/// How step 2 reads one day's `[from, to)` for `devices`: stretches of whole
/// clock hours, and groups of devices, small enough that each answer is at
/// most `page_rows` rows (one per device and hour). Each stretch is read once:
/// (from, to, devices, row limit).
pub fn track_windows(
    from: i64,
    to: i64,
    devices: &[String],
    page_rows: usize,
) -> Vec<(i64, i64, Vec<String>, usize)> {
    let mut out = Vec::new();
    if from >= to || devices.is_empty() {
        return out;
    }
    for group in devices.chunks(page_rows.max(1)) {
        let hours = (page_rows / group.len()).max(1) as i64;
        let mut h = from.div_euclid(3600);
        let last = (to - 1).div_euclid(3600);
        while h <= last {
            let a = (h * 3600).max(from);
            let b = ((h + hours) * 3600).min(to);
            out.push((a, b, group.to_vec(), group.len() * hours as usize));
            h += hours;
        }
    }
    out
}

/// Parse one packed row's track.
pub fn parse_packed(track: &str) -> Vec<Ping> {
    track
        .split('|')
        .filter_map(|p| {
            let mut it = p.split(',');
            let t = it.next()?.trim().parse::<i64>().ok()?;
            let lat = it.next()?.trim().parse::<f64>().ok()?;
            let lon = it.next()?.trim().parse::<f64>().ok()?;
            let trip_id = it
                .next()
                .and_then(|h| String::from_utf8(hex::decode(h.trim()).ok()?).ok())
                .unwrap_or_default();
            Some(Ping {
                t,
                lat,
                lon,
                trip_id,
            })
        })
        .collect()
}

/// Pings read before a bus-day's first ping with the route id and after its last.
const SPAN_MARGIN_S: i64 = 45 * 60;

/// The unix second an Indian service day starts at.
fn day_start(day: chrono::NaiveDate) -> i64 {
    day.and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc()
        .timestamp()
        - DAY_OFFSET_S
}

fn today(now: i64) -> chrono::NaiveDate {
    chrono::DateTime::from_timestamp(now + DAY_OFFSET_S, 0)
        .expect("valid time")
        .date_naive()
}

/// Today, as the service days count (Indian days).
pub fn service_today() -> chrono::NaiveDate {
    today(chrono::Utc::now().timestamp())
}

// ---------------------------------------------------------------- service

#[derive(Debug, Clone)]
pub struct GpsLineSettings {
    pub clickhouse: ClickHouseSettings,
    /// `database.table`.
    pub table: String,
    /// How far back to look, at most.
    pub days: u32,
    /// The feeds whose routes the pings describe.
    pub feeds: Vec<String>,
    /// Stop looking further back once this many bus-days are found.
    pub enough_bus_days: usize,
    /// Never read more bus-days than this.
    pub max_bus_days: usize,
    /// Rows per ClickHouse answer.
    pub page_rows: usize,
    /// The whole suggestion - waiting for another one, the queries, OSRM.
    pub timeout: Duration,
    /// Step 1 stops looking further back after this long.
    pub bus_days_budget: Duration,
    /// Reading stops this long before `timeout`, for OSRM and the build.
    pub osrm_reserve: Duration,
    /// A query is not started with less time than this left.
    pub min_query_time: Duration,
    pub params: Params,
}

/// How long a suggestion may take, all told. One answered in its request has
/// to fit the 30 s the load balancer waits ([`GpsLineSettings::request_budget`]);
/// one run as a background job ([`background_budget`], section 17.10) may read
/// for minutes, as long as a slow cluster needs.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// The whole suggestion - waiting for another one, the queries, OSRM.
    pub total: Duration,
    /// Step 1 stops looking further back after this long.
    pub bus_days: Duration,
    /// Reading stops this long before `total`, for OSRM and the build.
    pub osrm_reserve: Duration,
}

/// A suggestion run in the background gives up only after this long - less
/// than the half hour after which its job counts as lost.
pub const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// The longest one ClickHouse query may run (`max_execution_time`): a
/// request's own budget keeps its queries far shorter.
pub const MAX_QUERY_TIME: Duration = Duration::from_secs(5 * 60);

/// A background suggestion's budget: half of it for finding the bus-days.
pub fn background_budget() -> Budget {
    Budget {
        total: BACKGROUND_TIMEOUT,
        bus_days: BACKGROUND_TIMEOUT / 2,
        osrm_reserve: Duration::from_secs(60),
    }
}

impl GpsLineSettings {
    /// A suggestion answered in its request: [`Self::timeout`] in all.
    pub fn request_budget(&self) -> Budget {
        Budget {
            total: self.timeout,
            bus_days: self.bus_days_budget,
            osrm_reserve: self.osrm_reserve,
        }
    }
}

/// The settings the dhall block describes, defaults filled in.
pub fn settings_from_config(
    c: &crate::environment::GtfsGpsConfig,
    password: Option<String>,
) -> GpsLineSettings {
    let timeout = c
        .timeout_seconds
        .map(|t| Duration::from_secs(u64::from(t)))
        .unwrap_or(DEFAULT_TIMEOUT)
        .clamp(Duration::from_secs(10), MAX_TIMEOUT);
    let max_bus_days = c
        .max_bus_days
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MAX_BUS_DAYS)
        .clamp(1, 200);
    GpsLineSettings {
        clickhouse: ClickHouseSettings {
            url: c.url.clone(),
            user: c.user.clone(),
            password,
            // each query is given what its budget has left, never more
            query_timeout: MAX_QUERY_TIME,
            min_gap: crate::services::clickhouse_reader::DEFAULT_MIN_GAP,
            max_concurrent: crate::services::clickhouse_reader::DEFAULT_MAX_CONCURRENT,
        },
        table: c
            .table
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TABLE.to_string()),
        days: c.days.unwrap_or(DEFAULT_DAYS),
        feeds: c
            .feeds
            .clone()
            .unwrap_or_else(|| vec!["chennai_bus".to_string()]),
        enough_bus_days: c
            .enough_bus_days
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_ENOUGH_BUS_DAYS)
            .clamp(1, max_bus_days),
        max_bus_days,
        page_rows: c
            .page_rows
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_PAGE_ROWS)
            .clamp(10, 10_000),
        timeout,
        // at most half the time for finding bus-days, whatever the timeout
        bus_days_budget: DEFAULT_BUS_DAYS_BUDGET.min(timeout / 2),
        osrm_reserve: DEFAULT_OSRM_RESERVE.min(timeout / 4),
        min_query_time: MIN_QUERY_TIME,
        params: Params::default(),
    }
}

/// Why no line.
#[derive(Debug)]
pub enum GpsFailure {
    /// The route id cannot be used to look the pings up by.
    BadRouteId,
    /// Fewer than two served stops with a position.
    NotEnoughStops(usize),
    /// Too little evidence, with the counts.
    NotEnoughRuns(Value),
    Timeout,
    Query(String),
    Internal(String),
}

impl From<ClickHouseError> for GpsFailure {
    fn from(e: ClickHouseError) -> Self {
        match e {
            ClickHouseError::Timeout(_) => GpsFailure::Timeout,
            ClickHouseError::ReadOnly(why) => GpsFailure::Internal(why),
            other => GpsFailure::Query(other.to_string()),
        }
    }
}

/// The part read from ClickHouse, kept per day so a second click is free.
#[derive(Debug, Clone)]
enum Stage {
    Line {
        line: Vec<(f64, f64)>,
        evidence: Value,
    },
    NotEnough(Value),
}

struct CacheEntry {
    at: Instant,
    stage: Option<Stage>,
    answer: Option<Value>,
}

const CACHE_ENTRIES: usize = 256;
/// Past days' bus-days kept: a week of a few hundred routes.
const DAY_CACHE_ENTRIES: usize = 4096;

pub struct GpsLine {
    pub settings: GpsLineSettings,
    reader: std::sync::Arc<dyn RowSource>,
    http: reqwest::Client,
    /// One suggestion (or day's trips) at a time per pod: the cluster is
    /// shared. Within one, at most `clickhouse.max_concurrent` queries.
    permit: Semaphore,
    cache: Mutex<HashMap<String, CacheEntry>>,
    /// A past day's bus-days for a route, which cannot change: asked once.
    day_cache: Mutex<HashMap<String, (Instant, BusDayRows)>>,
}

/// One day's tracks, as step 2 read them.
#[derive(Debug, Default)]
struct DayTracks {
    tracks: BTreeMap<String, Vec<Ping>>,
    points: usize,
    pings: u64,
    /// Reading stopped on the clock before the day was read.
    budget: bool,
}

impl std::fmt::Debug for GpsLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpsLine")
            .field("settings", &self.settings)
            .finish()
    }
}

/// What a suggestion is asked for.
pub struct RouteQuery<'a> {
    pub gtfs_id: &'a str,
    pub route_id: &'a str,
    pub short_name: &'a str,
    pub stops: &'a [Stop],
}

fn valid_table(t: &str) -> bool {
    let parts: Vec<&str> = t.split('.').collect();
    (1..=2).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

impl GpsLine {
    pub fn new(settings: GpsLineSettings) -> Result<Self, String> {
        let reader = ClickHouseReader::new(settings.clickhouse.clone())?;
        Self::with_source(settings, std::sync::Arc::new(reader))
    }

    /// With rows from somewhere other than a ClickHouse reader: a test's
    /// stand-in, or a reader wrapped to time its queries.
    pub fn with_source(
        settings: GpsLineSettings,
        reader: std::sync::Arc<dyn RowSource>,
    ) -> Result<Self, String> {
        if !valid_table(&settings.table) {
            return Err(format!("{:?} is not a table name", settings.table));
        }
        if settings.days == 0 || settings.days > 60 {
            return Err("gps days must be 1 to 60".into());
        }
        if settings.enough_bus_days == 0 {
            return Err("enough_bus_days must be at least 1".into());
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("cannot build the OSRM client: {}", e.without_url()))?;
        Ok(Self {
            settings,
            reader,
            http,
            permit: Semaphore::new(1),
            cache: Mutex::new(HashMap::new()),
            day_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn serves(&self, gtfs_id: &str) -> bool {
        self.settings.feeds.iter().any(|f| f == gtfs_id)
    }

    /// How many statements have been sent to ClickHouse.
    pub fn queries(&self) -> u64 {
        self.reader.sent()
    }

    fn cache_key(q: &RouteQuery, day: chrono::NaiveDate) -> String {
        let mut basis = String::new();
        for s in q.stops {
            basis.push_str(&format!("{}|{:.6}|{:.6}\n", s.stop_id, s.lat, s.lon));
        }
        format!(
            "{}|{}|{}|{}",
            q.gtfs_id,
            q.route_id,
            super::crypto::sha256_hex(basis.as_bytes()),
            day
        )
    }

    fn cached(&self, key: &str) -> (Option<Value>, Option<Stage>) {
        let cache = self.cache.lock().expect("cache lock");
        match cache.get(key) {
            Some(e) => (e.answer.clone(), e.stage.clone()),
            None => (None, None),
        }
    }

    fn remember(&self, key: &str, stage: Option<Stage>, answer: Option<Value>) {
        let mut cache = self.cache.lock().expect("cache lock");
        if !cache.contains_key(key) && cache.len() >= CACHE_ENTRIES {
            if let Some(old) = cache
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&old);
            }
        }
        let e = cache.entry(key.to_string()).or_insert(CacheEntry {
            at: Instant::now(),
            stage: None,
            answer: None,
        });
        e.at = Instant::now();
        if stage.is_some() {
            e.stage = stage;
        }
        if answer.is_some() {
            e.answer = answer;
        }
    }

    /// Suggest a line for a route, inside the request's budget. `osrm_base`
    /// is the OSRM server, if any.
    pub async fn suggest(
        &self,
        osrm_base: Option<&str>,
        q: RouteQuery<'_>,
    ) -> Result<Value, GpsFailure> {
        self.suggest_within(osrm_base, q, self.settings.request_budget())
            .await
    }

    /// [`Self::suggest`] with `budget` for all of it: a background job's
    /// ([`background_budget`]) reads every day it can, however long that takes.
    pub async fn suggest_within(
        &self,
        osrm_base: Option<&str>,
        q: RouteQuery<'_>,
        budget: Budget,
    ) -> Result<Value, GpsFailure> {
        let ids = route_ids(q.route_id);
        if ids.is_empty() {
            return Err(GpsFailure::BadRouteId);
        }
        if q.stops.len() < 2 {
            return Err(GpsFailure::NotEnoughStops(q.stops.len()));
        }
        let now = chrono::Utc::now().timestamp();
        let key = Self::cache_key(&q, today(now));
        if let (Some(mut answer), _) = self.cached(&key) {
            answer["evidence"]["cached"] = json!(true);
            return Ok(answer);
        }
        let deadline = Instant::now() + budget.total;
        let read_until = deadline - budget.osrm_reserve;
        let work = async {
            let (line, evidence) = self
                .stage(&q, &ids, &key, now, read_until, budget.bus_days)
                .await?;
            // whoever held the permit before us may have answered this already
            if let (Some(mut answer), _) = self.cached(&key) {
                answer["evidence"]["cached"] = json!(true);
                return Ok(answer);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let answer = self
                .finish(
                    osrm_base,
                    &q,
                    &line,
                    evidence,
                    left.saturating_sub(Duration::from_secs(1)),
                )
                .await;
            // a line OSRM could not snap because it was down is not kept: the
            // next click tries OSRM again (the GPS half stays cached)
            // nor is one read in a hurry: the next click reads further
            let settled = (answer["evidence"]["matched"] == json!(MatchQuality::Osrm)
                || osrm_base.map_or(true, |b| b.trim().is_empty()))
                && answer["evidence"]["stopped"] != "budget";
            if settled {
                self.remember(&key, None, Some(answer.clone()));
            }
            Ok(answer)
        };
        match tokio::time::timeout_at(deadline.into(), work).await {
            Ok(r) => r,
            Err(_) => Err(GpsFailure::Timeout),
        }
    }

    /// Steps 1-4: the consolidated GPS path (lat, lon) and its evidence, from
    /// the cache or from ClickHouse, one suggestion at a time per pod.
    /// Reading stops `budget` from now.
    pub async fn gps_path(
        &self,
        q: &RouteQuery<'_>,
        budget: Duration,
    ) -> Result<(Vec<(f64, f64)>, Value), GpsFailure> {
        let ids = route_ids(q.route_id);
        if ids.is_empty() {
            return Err(GpsFailure::BadRouteId);
        }
        if q.stops.len() < 2 {
            return Err(GpsFailure::NotEnoughStops(q.stops.len()));
        }
        let now = chrono::Utc::now().timestamp();
        let key = Self::cache_key(q, today(now));
        self.stage(
            q,
            &ids,
            &key,
            now,
            Instant::now() + budget,
            self.settings.bus_days_budget,
        )
        .await
    }

    async fn stage(
        &self,
        q: &RouteQuery<'_>,
        ids: &[String],
        key: &str,
        now: i64,
        read_until: Instant,
        bus_days_budget: Duration,
    ) -> Result<(Vec<(f64, f64)>, Value), GpsFailure> {
        let stage = {
            let wait = read_until.saturating_duration_since(Instant::now());
            let _one_at_a_time = tokio::time::timeout(wait, self.permit.acquire())
                .await
                .map_err(|_| GpsFailure::Timeout)?
                .map_err(|_| GpsFailure::Internal("the GPS permit is closed".into()))?;
            match self.cached(key).1 {
                Some(stage) => stage,
                None => {
                    let (stage, complete) = self
                        .read_and_build(q, ids, now, read_until, bus_days_budget)
                        .await?;
                    // a read cut short by the clock is not the day's answer
                    if complete {
                        self.remember(key, Some(stage.clone()), None);
                    }
                    stage
                }
            }
        };
        match stage {
            Stage::NotEnough(counts) => Err(GpsFailure::NotEnoughRuns(counts)),
            Stage::Line { line, evidence } => Ok((line, evidence)),
        }
    }

    /// Step 5 and the answer: snap the path with OSRM (where it can), measure
    /// it against the stops.
    pub async fn finish(
        &self,
        osrm_base: Option<&str>,
        q: &RouteQuery<'_>,
        line: &[(f64, f64)],
        mut evidence: Value,
        budget: Duration,
    ) -> Value {
        let matched = osrm::match_path(
            &self.http,
            osrm_base,
            line,
            &MatchOptions::default(),
            budget,
        )
        .await;
        let pl = Planar::around(q.stops[0].lat, q.stops[0].lon);
        let line_xy: Vec<(f64, f64)> = matched.points.iter().map(|&p| pl.xy(p)).collect();
        let stops_xy: Vec<(f64, f64)> = q.stops.iter().map(|s| pl.xy((s.lat, s.lon))).collect();
        let coverage = stop_coverage(&line_xy, &stops_xy, self.settings.params.coverage_m);
        evidence["stop_coverage"] = json!((coverage * 1000.0).round() / 1000.0);
        evidence["matched"] = json!(matched.quality);
        evidence["matched_share"] = json!((matched.matched_share * 1000.0).round() / 1000.0);
        if let Some(e) = &matched.error {
            evidence["osrm_error"] = json!(e);
        }
        evidence["osrm_detours_skipped"] = json!(matched.detours);
        evidence["osrm_off_path_skipped"] = json!(matched.off_path);
        evidence["points"] = json!(matched.points.len());
        evidence["length_m"] = json!(osrm::length_m(&matched.points).round());
        evidence["cached"] = json!(false);
        json!({
            "route_id": q.route_id,
            "encoded_polyline": osrm::encode_polyline(&matched.points),
            "polyline_source": "gps",
            "saved": false,
            "evidence": evidence,
        })
    }

    /// Step 1 for one day: its bus-days, busiest first, at most `limit`, as
    /// [`bus_days_sql`] answers them. A past day's answer cannot change, so it
    /// is kept and never asked for again. `None` when there was no time left to
    /// ask, or the cluster ran out of it.
    #[allow(clippy::too_many_arguments)]
    async fn day_bus_days(
        &self,
        q: &RouteQuery<'_>,
        ids: &[String],
        bbox: &Bbox,
        date: chrono::NaiveDate,
        now: i64,
        limit: usize,
        until: Instant,
    ) -> Result<Option<BusDayRows>, GpsFailure> {
        let s = &self.settings;
        let past = date < today(now);
        let key = format!("{}|bus-days|{limit}", Self::cache_key(q, date));
        if past {
            if let Some((_, rows)) = self.day_cache.lock().expect("day cache").get(&key) {
                return Ok(Some(rows.clone()));
            }
        }
        let time = until.saturating_duration_since(Instant::now());
        if time < s.min_query_time {
            return Ok(None);
        }
        let (a, b) = (day_start(date), (day_start(date) + 86_400).min(now));
        let sql = bus_days_sql(&s.table, a, b, ids, bbox, s.params.min_bus_day_pings, limit);
        match self.reader.rows(&sql, time).await {
            Ok(rows) => {
                if past {
                    let mut cache = self.day_cache.lock().expect("day cache");
                    if !cache.contains_key(&key) && cache.len() >= DAY_CACHE_ENTRIES {
                        if let Some(old) = cache
                            .iter()
                            .min_by_key(|(_, (at, _))| *at)
                            .map(|(k, _)| k.clone())
                        {
                            cache.remove(&old);
                        }
                    }
                    cache.insert(key, (Instant::now(), rows.clone()));
                }
                Ok(Some(rows))
            }
            Err(ClickHouseError::Timeout(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Step 2 for one day: these devices' pings over `span` (their first and
    /// last ping with the route id), with a margin each side, never before
    /// `bounds.0` nor after `bounds.1`, in stretches of at most `page_rows`
    /// rows, each read once. Stops at `until`.
    #[allow(clippy::too_many_arguments)]
    async fn day_tracks(
        &self,
        ids: &[String],
        bbox: &Bbox,
        date: chrono::NaiveDate,
        devices: &[String],
        span: (i64, i64),
        bounds: (i64, i64),
        until: Instant,
    ) -> Result<DayTracks, GpsFailure> {
        let s = &self.settings;
        let a = day_start(date).max(bounds.0).max(span.0 - SPAN_MARGIN_S);
        let b = (day_start(date) + 86_400)
            .min(bounds.1)
            .min(span.1 + SPAN_MARGIN_S + 1);
        let mut out = DayTracks::default();
        for (wa, wb, group, limit) in track_windows(a, b, devices, s.page_rows) {
            let time = until.saturating_duration_since(Instant::now());
            if time < s.min_query_time {
                out.budget = true;
                break;
            }
            let sql = tracks_sql(
                &s.table,
                wa,
                wb,
                &group,
                ids,
                bbox,
                s.params.bucket_s,
                limit,
            );
            let rows = match self.reader.rows(&sql, time).await {
                Ok(rows) => rows,
                Err(ClickHouseError::Timeout(_)) => {
                    out.budget = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            for r in rows {
                let (Some(device), Some(n), Some(track)) = (r.first(), r.get(3), r.get(4)) else {
                    continue;
                };
                let parsed = parse_packed(track);
                out.points += parsed.len();
                out.pings += n.parse::<u64>().unwrap_or(0);
                out.tracks.entry(device.clone()).or_default().extend(parsed);
            }
        }
        Ok(out)
    }

    /// The trips the buses made along a route on `date` (docs section 17.8):
    /// every run that passed its stops in order, with when it did, which bus
    /// and its line - steps 1 to 3 for that one day, the busiest
    /// [`TRIP_BUSES`] buses whose trips were assigned its route id (not the
    /// number the crew typed, see [`batch`]). A past day's answer is kept: it
    /// cannot change.
    pub async fn trips_on(
        &self,
        q: RouteQuery<'_>,
        date: chrono::NaiveDate,
    ) -> Result<Value, GpsFailure> {
        let ids = route_ids(q.route_id);
        if ids.is_empty() {
            return Err(GpsFailure::BadRouteId);
        }
        if q.stops.len() < 2 {
            return Err(GpsFailure::NotEnoughStops(q.stops.len()));
        }
        let now = chrono::Utc::now().timestamp();
        let past = date < today(now);
        let key = format!("{}|trips", Self::cache_key(&q, date));
        if past {
            if let (Some(mut answer), _) = self.cached(&key) {
                answer["evidence"]["cached"] = json!(true);
                return Ok(answer);
            }
        }
        let s = &self.settings;
        let deadline = Instant::now() + s.timeout;
        let until = deadline - Duration::from_secs(1).min(s.timeout / 4);
        let work = async {
            let wait = until.saturating_duration_since(Instant::now());
            let _one_at_a_time = tokio::time::timeout(wait, self.permit.acquire())
                .await
                .map_err(|_| GpsFailure::Timeout)?
                .map_err(|_| GpsFailure::Internal("the GPS permit is closed".into()))?;
            let bbox = Bbox::around(q.stops, s.params.bbox_margin_m)
                .ok_or(GpsFailure::NotEnoughStops(q.stops.len()))?;
            let started = Instant::now();
            let queries_before = self.reader.sent();
            let Some(rows) = self
                .day_bus_days(&q, &ids, &bbox, date, now, TRIP_BUSES, until)
                .await?
            else {
                return Err(GpsFailure::Timeout);
            };
            let buses = bus_days_of(&rows, TRIP_BUSES);
            let read = match (
                buses.iter().map(|b| b.1).min(),
                buses.iter().map(|b| b.2).max(),
            ) {
                (Some(first), Some(last)) => {
                    let devices: Vec<String> = buses.iter().map(|b| b.0.clone()).collect();
                    self.day_tracks(
                        &ids,
                        &bbox,
                        date,
                        &devices,
                        (first, last),
                        (i64::MIN, now),
                        until,
                    )
                    .await?
                }
                _ => DayTracks::default(),
            };
            let tracks: Vec<Track> = read
                .tracks
                .into_iter()
                .map(|(device, pings)| Track { device, pings })
                .collect();
            let (trips, counts) = gps_trips(&tracks, q.stops, &s.params);
            let runs = bus_runs(&tracks, q.stops, &s.params);
            let answer = json!({
                "route_id": q.route_id,
                "route_number": q.short_name.trim(),
                "date": date.to_string(),
                "stops": q.stops.len(),
                "trips": trips.iter().map(|t| json!({
                    "device": t.device,
                    "start": t.start,
                    "end": t.end,
                    "stops_matched": t.stops_matched,
                    "first_stop_id": q.stops[t.first_stop].stop_id,
                    "last_stop_id": q.stops[t.last_stop].stop_id,
                    "encoded_polyline": osrm::encode_polyline(&t.line),
                })).collect::<Vec<_>>(),
                // every run, trip or not: where each bus drove, and the stops
                // it passed in its own order (`n` counts from 1 along the route)
                "runs": runs.iter().map(|r| json!({
                    "device": r.device,
                    "start": r.start,
                    "end": r.end,
                    "trips": r.trips,
                    "stops_passed": r.stops_passed.iter().map(|&i| json!({
                        "n": i + 1,
                        "stop_id": q.stops[i].stop_id,
                    })).collect::<Vec<_>>(),
                    "encoded_polyline": osrm::encode_polyline(&r.line),
                })).collect::<Vec<_>>(),
                "evidence": {
                    "buses": buses.len(),
                    "buses_read": tracks.len(),
                    "runs_seen": counts.runs_seen,
                    "runs_used": counts.runs_used,
                    "stop_share": s.params.stop_share,
                    "pings": read.pings,
                    "stopped": if read.budget { "budget" } else { "complete" },
                    "queries": self.reader.sent() - queries_before,
                    "read_seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                    "cached": false,
                },
            });
            if past && !read.budget {
                self.remember(&key, None, Some(answer.clone()));
            }
            Ok(answer)
        };
        match tokio::time::timeout_at(deadline.into(), work).await {
            Ok(r) => r,
            Err(_) => Err(GpsFailure::Timeout),
        }
    }

    /// Steps 1 to 4, reading until `read_until` at the latest. The flag is
    /// whether reading finished on its own (enough found, or the whole
    /// lookback read) rather than on the clock.
    async fn read_and_build(
        &self,
        q: &RouteQuery<'_>,
        ids: &[String],
        now: i64,
        read_until: Instant,
        bus_days_budget: Duration,
    ) -> Result<(Stage, bool), GpsFailure> {
        let s = &self.settings;
        let p = &s.params;
        let bbox = Bbox::around(q.stops, p.bbox_margin_m)
            .ok_or(GpsFailure::NotEnoughStops(q.stops.len()))?;
        let started = Instant::now();
        let queries_before = self.reader.sent();
        let last_day = today(now);
        let lookback_start = day_start(last_day - chrono::Duration::days(i64::from(s.days) - 1));
        let at_once = s.clickhouse.max_concurrent.max(1);

        // 1. bus-days: every day of the lookback, a few at a time, today first
        let step1_until = read_until.min(started + bus_days_budget);
        let per_day = BUS_DAYS_PER_DAY.min(s.max_bus_days);
        let dates: Vec<chrono::NaiveDate> = (0..s.days)
            .map(|k| last_day - chrono::Duration::days(i64::from(k)))
            .collect();
        let answers: Vec<(chrono::NaiveDate, Result<Option<BusDayRows>, GpsFailure>)> =
            futures::stream::iter(dates)
                .map(|date| async move {
                    let rows = self
                        .day_bus_days(q, ids, &bbox, date, now, per_day, step1_until)
                        .await;
                    (date, rows)
                })
                .buffered(at_once)
                .collect()
                .await;
        let mut read: Vec<(chrono::NaiveDate, Vec<BusDay>)> = Vec::new();
        let mut unread = 0u32;
        for (date, rows) in answers {
            match rows? {
                Some(rows) => read.push((date, bus_days_of(&rows, per_day))),
                None => unread += 1,
            }
        }
        let days_read = read.len() as u32;
        let first_read = read.iter().map(|(d, _)| *d).min().unwrap_or(last_day);
        // the bus-days to read: the busiest of each day first, newest day
        // first, so the line draws on the whole lookback
        let want = s.enough_bus_days.min(s.max_bus_days);
        let mut chosen: Vec<(String, chrono::NaiveDate, i64, i64)> = Vec::new();
        'pick: for rank in 0..per_day {
            for (date, buses) in &read {
                if chosen.len() >= want {
                    break 'pick;
                }
                if let Some((device, first, last)) = buses.get(rank) {
                    chosen.push((device.clone(), *date, *first, *last));
                }
            }
        }
        let mut stopped = if unread > 0 {
            "budget"
        } else if chosen.len() >= want {
            "enough"
        } else {
            "lookback"
        };

        // 2. their tracks, a few days at a time: only around the hours the
        // chosen buses carried the route id (the sort key is the
        // timestamp, so a narrower span is fewer rows read), with room for a
        // run that began before its first ping with the route id or ended after its
        // last; each stretch read once, in answers of at most `page_rows` rows
        let mut by_day: BTreeMap<chrono::NaiveDate, (Vec<String>, i64, i64)> = BTreeMap::new();
        for (device, date, first, last) in &chosen {
            let e = by_day.entry(*date).or_insert((vec![], i64::MAX, i64::MIN));
            e.0.push(device.clone());
            e.1 = e.1.min(*first);
            e.2 = e.2.max(*last);
        }
        let days: Vec<(chrono::NaiveDate, Vec<String>, i64, i64)> = by_day
            .into_iter()
            .rev()
            .map(|(date, (devices, first, last))| (date, devices, first, last))
            .collect();
        let day_reads: Vec<Result<DayTracks, GpsFailure>> = futures::stream::iter(&days)
            .map(|(date, devices, first, last)| {
                self.day_tracks(
                    ids,
                    &bbox,
                    *date,
                    devices,
                    (*first, *last),
                    (lookback_start, now),
                    read_until,
                )
            })
            .buffered(at_once)
            .collect()
            .await;
        let mut tracks: BTreeMap<(String, chrono::NaiveDate), Vec<Ping>> = BTreeMap::new();
        let (mut points, mut pings, mut truncated) = (0usize, 0u64, false);
        let mut bus_days_read = 0usize;
        for ((date, devices, _, _), day) in days.iter().zip(day_reads) {
            let day = day?;
            if points >= p.max_points {
                truncated = true;
                break;
            }
            if day.budget {
                stopped = "budget";
            } else {
                bus_days_read += devices.len();
            }
            points += day.points;
            pings += day.pings;
            for (device, found) in day.tracks {
                tracks.insert((device, *date), found);
            }
        }
        let mut evidence = json!({
            "from": first_read.to_string(),
            "to": last_day.to_string(),
            "days": s.days,
            "days_read": days_read,
            "days_unread": unread,
            "stopped": stopped,
            "route_id": q.route_id,
            "route_number": q.short_name.trim(),
            "stops": q.stops.len(),
            "bus_days": chosen.len(),
            "bus_days_read": bus_days_read,
            "pings": pings,
            "points_read": points,
            "truncated": truncated,
            "queries": self.reader.sent() - queries_before,
            "read_seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        });
        let complete = stopped != "budget";

        // 3 and 4
        let tracks: Vec<Track> = tracks
            .into_iter()
            .map(|((device, _), pings)| Track { device, pings })
            .collect();
        let stage = match build_line(&tracks, q.stops, p) {
            Ok(built) => {
                evidence["buses"] = json!(built.buses);
                evidence["runs_seen"] = json!(built.counts.runs_seen);
                evidence["runs_used"] = json!(built.counts.runs_used);
                evidence["consolidation"] = json!({
                    "cells": built.consolidation.cells,
                    "cells_kept": built.consolidation.cells_kept,
                    "samples_off_corridor": built.consolidation.samples_off_corridor,
                    "degraded": built.consolidation.degraded,
                    "runs_same_direction": built.consolidation.runs_same_direction,
                    "runs_opposite_direction": built.consolidation.runs_opposite_direction,
                });
                Stage::Line {
                    line: built.line,
                    evidence,
                }
            }
            Err(counts) => {
                evidence["runs_seen"] = json!(counts.runs_seen);
                evidence["runs_used"] = json!(counts.runs_used);
                evidence["min_runs"] = json!(p.min_runs);
                evidence["buses"] = json!(tracks
                    .iter()
                    .map(|t| t.device.as_str())
                    .collect::<BTreeSet<_>>()
                    .len());
                Stage::NotEnough(evidence)
            }
        };
        Ok((stage, complete))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // ------------------------------------------------------------ synthetic data

    /// A small deterministic generator: no `rand` in the tree.
    pub struct Rng(u64);

    impl Rng {
        pub fn new(seed: u64) -> Self {
            Self(
                seed.wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407),
            )
        }
        pub fn next_f64(&mut self) -> f64 {
            // xorshift64*
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            (x.wrapping_mul(0x2545F4914F6CDD1D) >> 11) as f64 / (1u64 << 53) as f64
        }
        pub fn uniform(&mut self, a: f64, b: f64) -> f64 {
            a + (b - a) * self.next_f64()
        }
        pub fn gauss(&mut self, sigma: f64) -> f64 {
            let u1 = self.next_f64().max(1e-12);
            let u2 = self.next_f64();
            sigma * (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
        }
    }

    pub const ORIGIN: (f64, f64) = (13.0, 80.2);

    /// A 7.5 km corridor (planar metres): straight, a right angle, a long
    /// curve, a dog-leg - the shapes a chord between pings cuts.
    pub fn corridor() -> Vec<(f64, f64)> {
        let mut pts = vec![(0.0, 0.0)];
        let push_line = |pts: &mut Vec<(f64, f64)>, dx: f64, dy: f64, n: usize| {
            let (x0, y0) = *pts.last().unwrap();
            for i in 1..=n {
                let f = i as f64 / n as f64;
                pts.push((x0 + dx * f, y0 + dy * f));
            }
        };
        push_line(&mut pts, 2_000.0, 0.0, 40);
        push_line(&mut pts, 0.0, 1_200.0, 24);
        // a quarter circle of radius 400 m, turning right
        let (cx, cy) = (pts.last().unwrap().0 + 400.0, pts.last().unwrap().1);
        for i in 1..=30 {
            let a = std::f64::consts::PI - (i as f64 / 30.0) * std::f64::consts::FRAC_PI_2;
            pts.push((cx + 400.0 * a.cos(), cy + 400.0 * a.sin()));
        }
        push_line(&mut pts, 1_500.0, 0.0, 30);
        push_line(&mut pts, 300.0, -300.0, 8);
        push_line(&mut pts, 1_200.0, 0.0, 24);
        pts
    }

    pub fn resample_xy(xy: &[(f64, f64)], step: f64) -> Vec<(f64, f64)> {
        let mut out = vec![xy[0]];
        let mut carry = 0.0;
        for w in xy.windows(2) {
            let (a, b) = (w[0], w[1]);
            let seg = dist(a, b);
            let mut t = step - carry;
            while t <= seg {
                let f = t / seg;
                out.push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f));
                t += step;
            }
            carry = seg - (t - step);
        }
        out.push(*xy.last().unwrap());
        out
    }

    /// A parallel line `off` metres to the left of travel.
    pub fn offset(xy: &[(f64, f64)], off: f64) -> Vec<(f64, f64)> {
        (0..xy.len())
            .map(|i| {
                let (a, b) = (xy[i.saturating_sub(1)], xy[(i + 1).min(xy.len() - 1)]);
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let n = (dx * dx + dy * dy).sqrt().max(1e-9);
                (xy[i].0 - dy / n * off, xy[i].1 + dx / n * off)
            })
            .collect()
    }

    pub fn to_ll(xy: (f64, f64)) -> (f64, f64) {
        Planar::new(ORIGIN.0, ORIGIN.1).ll(xy)
    }

    /// Stops every ~400 m on the left kerb (traffic keeps left), in order.
    pub fn stops_along(path: &[(f64, f64)], prefix: &str) -> Vec<Stop> {
        let dense = resample_xy(path, 5.0);
        let kerb = offset(&dense, 6.0);
        kerb.iter()
            .step_by(80)
            .chain(std::iter::once(kerb.last().unwrap()))
            .enumerate()
            .map(|(i, &q)| {
                let (lat, lon) = to_ll(q);
                Stop {
                    stop_id: format!("{prefix}{i}"),
                    lat,
                    lon,
                }
            })
            .collect()
    }

    /// A bus driving `path`: a ping every 10 s (averaged in 20 s buckets as
    /// ClickHouse would), 8 m of noise, the odd wild fix, dwells at stops.
    pub fn drive(path: &[(f64, f64)], rng: &mut Rng, t0: i64, outliers: f64) -> Vec<Ping> {
        let track = resample_xy(path, 5.0);
        let total = 5.0 * (track.len() - 1) as f64;
        let mut raw: Vec<(i64, (f64, f64))> = Vec::new();
        let (mut pos, mut t) = (0.0, t0);
        while pos < total {
            let i = ((pos / 5.0) as usize).min(track.len() - 2);
            let f = pos / 5.0 - i as f64;
            let (a, b) = (track[i], track[i + 1]);
            let mut q = (a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f);
            if rng.next_f64() < outliers {
                let ang = rng.uniform(0.0, std::f64::consts::TAU);
                let r = rng.uniform(300.0, 1_500.0);
                q = (q.0 + r * ang.cos(), q.1 + r * ang.sin());
            } else {
                q = (q.0 + rng.gauss(8.0), q.1 + rng.gauss(8.0));
            }
            raw.push((t, q));
            let speed = if rng.next_f64() < 0.12 {
                0.5
            } else {
                rng.uniform(4.0, 9.0)
            };
            pos += speed * 10.0;
            t += 10;
        }
        // the 20 s buckets ClickHouse averages to
        let mut buckets: BTreeMap<i64, Vec<(f64, f64)>> = BTreeMap::new();
        for (t, q) in raw {
            buckets.entry(t / 20 * 20).or_default().push(q);
        }
        buckets
            .into_iter()
            .map(|(t, qs)| {
                let n = qs.len() as f64;
                let (lat, lon) = to_ll((
                    qs.iter().map(|q| q.0).sum::<f64>() / n,
                    qs.iter().map(|q| q.1).sum::<f64>() / n,
                ));
                Ping::new(t, lat, lon)
            })
            .collect()
    }

    /// A bus standing still for `secs`.
    pub fn stand(at: (f64, f64), rng: &mut Rng, t0: i64, secs: i64) -> Vec<Ping> {
        (0..secs / 20)
            .map(|i| {
                let (lat, lon) = to_ll((at.0 + rng.gauss(4.0), at.1 + rng.gauss(4.0)));
                Ping::new(t0 + i * 20, lat, lon)
            })
            .collect()
    }

    /// A bus-day: the plan's legs in turn with a 12-minute dwell after each.
    pub fn bus_day(device: &str, legs: &[Vec<(f64, f64)>], rng: &mut Rng, t0: i64) -> Track {
        // out of the depot onto the first stand, as a bus's day starts
        let mut pings = stand(legs[0][0], rng, t0, 300);
        let mut t = pings.last().unwrap().t + 20;
        for leg in legs {
            let run = drive(leg, rng, t, 0.02);
            t = run.last().unwrap().t + 20;
            pings.extend(run);
            let end = *leg.last().unwrap();
            let dwell = stand(end, rng, t, 720);
            t = dwell.last().unwrap().t + 20;
            pings.extend(dwell);
        }
        Track {
            device: device.into(),
            pings,
        }
    }

    fn reversed(xy: &[(f64, f64)]) -> Vec<(f64, f64)> {
        xy.iter().rev().copied().collect()
    }

    /// Distances from each point of `line` to `path` (planar).
    fn distances(line: &[(f64, f64)], path: &[(f64, f64)]) -> Vec<f64> {
        let mut d: Vec<f64> = line
            .iter()
            .map(|&q| {
                path.windows(2)
                    .map(|w| seg_dist(q, w[0], w[1]).0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        d.sort_by(f64::total_cmp);
        d
    }

    /// The fleet of the self-test: 10 runs of the route, 4 the other way, 2 of
    /// a variant that leaves the corridor half way, 2 of another route
    /// altogether that carried this route's label.
    pub fn fleet(truth: &[(f64, f64)], rng: &mut Rng) -> Vec<Track> {
        let back = offset(&reversed(truth), 0.0);
        // the variant: the first 40% of the corridor, then a parallel road
        // 700 m away
        let dense = resample_xy(truth, 5.0);
        let split = dense.len() * 2 / 5;
        let mut variant: Vec<(f64, f64)> = dense[..split].to_vec();
        let away = offset(&dense[split..], 700.0);
        variant.push(away[0]);
        variant.extend(away);
        let elsewhere: Vec<(f64, f64)> = truth.iter().map(|q| (q.0, q.1 - 2_500.0)).collect();
        let t0 = 1_758_000_000;
        vec![
            bus_day(
                "dev-a",
                &[truth.to_vec(), back.clone(), truth.to_vec(), back.clone()],
                rng,
                t0,
            ),
            bus_day(
                "dev-b",
                &[truth.to_vec(), back.clone(), truth.to_vec()],
                rng,
                t0 + 900,
            ),
            bus_day(
                "dev-c",
                &[truth.to_vec(), variant.clone(), truth.to_vec()],
                rng,
                t0 + 1_800,
            ),
            bus_day(
                "dev-d",
                &[truth.to_vec(), elsewhere.clone(), truth.to_vec()],
                rng,
                t0 + 2_700,
            ),
            bus_day(
                "dev-e",
                &[variant, back, truth.to_vec(), elsewhere],
                rng,
                t0 + 3_600,
            ),
        ]
    }

    #[test]
    fn every_run_is_shown_with_the_stops_it_passed_in_its_own_order() {
        let truth = corridor();
        let stops = stops_along(&truth, "S");
        let mut rng = Rng::new(7);
        let tracks = fleet(&truth, &mut rng);
        let p = Params::default();
        let runs = bus_runs(&tracks, &stops, &p);
        let (trips, _) = gps_trips(&tracks, &stops, &p);

        // the trips come out of these runs, and the runs that gave none are here too
        assert_eq!(runs.iter().map(|r| r.trips).sum::<usize>(), trips.len());
        assert!(runs.iter().any(|r| r.trips == 0), "{} runs", runs.len());
        assert!(runs.windows(2).all(|w| w[0].start <= w[1].start));
        for r in &runs {
            assert!(r.start <= r.end);
            assert!(r.line.len() >= 2, "{}: {:?}", r.device, r.line);
            assert!(r.stops_passed.iter().all(|&i| i < stops.len()));
        }

        // a run that is a trip passed the stops first to last; the four that
        // drove back passed the same stops last to first, and gave no trip
        let forward = |r: &BusRun| r.stops_passed.windows(2).filter(|w| w[1] > w[0]).count();
        let backward = |r: &BusRun| r.stops_passed.windows(2).filter(|w| w[1] < w[0]).count();
        for r in runs.iter().filter(|r| r.trips > 0) {
            assert!(
                forward(r) > backward(r),
                "{}: {:?}",
                r.device,
                r.stops_passed
            );
        }
        let back: Vec<&BusRun> = runs
            .iter()
            .filter(|r| r.stops_passed.len() >= stops.len() / 2 && backward(r) > forward(r))
            .collect();
        assert_eq!(
            back.len(),
            4,
            "{:?}",
            back.iter().map(|r| &r.stops_passed).collect::<Vec<_>>()
        );
        assert!(back.iter().all(|r| r.trips == 0));
    }

    #[test]
    fn run_selection_keeps_this_route_in_this_direction_only() {
        let truth = corridor();
        let stops = stops_along(&truth, "S");
        let mut rng = Rng::new(7);
        let tracks = fleet(&truth, &mut rng);
        let p = Params::default();
        let pl = Planar::around(stops[0].lat, stops[0].lon);
        let (runs, counts) = select_runs(&tracks, &stops, &pl, &p);
        // dev-a 2 + dev-b 2 + dev-c 2 + dev-d 2 + dev-e 1
        assert_eq!(counts.runs_used, 9, "{counts:?}");
        assert!(counts.runs_seen >= 17, "{counts:?}");
        assert_eq!(runs.len(), 9);
        for r in &runs {
            assert!(
                r.stops_matched * 10 >= stops.len() * 7,
                "{} of {}",
                r.stops_matched,
                stops.len()
            );
        }

        // the reverse route: its stops on the other kerb, in the other order -
        // the runs kept now are exactly the four that drove back
        let back_stops = stops_along(&reversed(&truth), "B");
        let (back_runs, _) = select_runs(&tracks, &back_stops, &pl, &p);
        assert_eq!(back_runs.len(), 4);

        // a variant sharing only the first 40%: none of the runs of the route
        // pass 70% of its stops, only the variant's own two
        let dense = resample_xy(&truth, 5.0);
        let split = dense.len() * 2 / 5;
        let mut variant: Vec<(f64, f64)> = dense[..split].to_vec();
        variant.extend(offset(&dense[split..], 700.0));
        let variant_stops = stops_along(&variant, "V");
        let (variant_runs, _) = select_runs(&tracks, &variant_stops, &pl, &p);
        assert_eq!(
            variant_runs.len(),
            2,
            "only dev-c's and dev-e's variant runs"
        );
        assert!(variant_runs
            .iter()
            .all(|r| r.device == "dev-c" || r.device == "dev-e"));
    }

    #[test]
    fn a_run_is_cut_to_the_stops_it_passed() {
        let truth = corridor();
        let stops = stops_along(&truth, "S");
        // the bus starts 800 m before the first stop and runs 800 m past the last
        let dense = resample_xy(&truth, 5.0);
        let (a, b) = (dense[0], dense[1]);
        let before = (a.0 - (b.0 - a.0) / dist(a, b) * 800.0, a.1);
        let (y, z) = (dense[dense.len() - 2], dense[dense.len() - 1]);
        let after = (
            z.0 + (z.0 - y.0) / dist(y, z) * 800.0,
            z.1 + (z.1 - y.1) / dist(y, z) * 800.0,
        );
        let mut longer = vec![before];
        longer.extend(truth.iter().copied());
        longer.push(after);
        let mut rng = Rng::new(3);
        let track = Track {
            device: "x".into(),
            pings: drive(&longer, &mut rng, 1_758_000_000, 0.0),
        };
        let pl = Planar::around(stops[0].lat, stops[0].lon);
        let (runs, _) = select_runs(&[track], &stops, &pl, &Params::default());
        assert_eq!(runs.len(), 1);
        let first = pl.xy((stops[0].lat, stops[0].lon));
        let last = pl.xy((stops.last().unwrap().lat, stops.last().unwrap().lon));
        let r = &runs[0];
        assert!(
            dist(r.xy[0], first) < 60.0,
            "starts at the first stop: {}",
            dist(r.xy[0], first)
        );
        assert!(
            dist(*r.xy.last().unwrap(), last) < 60.0,
            "ends at the last stop"
        );
    }

    #[test]
    fn consolidated_line_lands_on_the_true_corridor() {
        let truth = corridor();
        let stops = stops_along(&truth, "S");
        let mut rng = Rng::new(20260921);
        let tracks = fleet(&truth, &mut rng);
        let p = Params::default();
        let built = build_line(&tracks, &stops, &p).expect("a line");
        assert_eq!(built.counts.runs_used, 9);
        assert_eq!(built.buses, 5);
        assert!(!built.consolidation.degraded);
        let pl = Planar::new(ORIGIN.0, ORIGIN.1);
        let line: Vec<(f64, f64)> = built.line.iter().map(|&q| pl.xy(q)).collect();

        // the line sits on the true road (measured every 10 m along it, not
        // at its vertices, which crowd into the corners)...
        let to_truth = distances(&resample_xy(&line, 10.0), &truth);
        let median = to_truth[to_truth.len() / 2];
        let p90 = to_truth[to_truth.len() * 9 / 10];
        eprintln!(
            "self-test: {} runs, {} points, median {median:.1} m, p90 {p90:.1} m, max {:.1} m, {:?}",
            built.counts.runs_used,
            line.len(),
            to_truth.last().unwrap(),
            built.consolidation
        );
        assert!(median < 4.0, "median {median:.1} m");
        assert!(p90 < 10.0, "p90 {p90:.1} m");
        // ...and the true road is all there
        let truth_pts = resample_xy(&truth, 20.0);
        let from_truth = distances(&truth_pts, &line);
        let covered =
            from_truth.iter().filter(|&&d| d <= 15.0).count() as f64 / from_truth.len() as f64;
        assert!(covered >= 0.95, "{covered:.3} of the corridor within 15 m");
        // in the direction of the route, first stop to last
        let (s0, sn) = (
            pl.xy((stops[0].lat, stops[0].lon)),
            pl.xy((stops.last().unwrap().lat, stops.last().unwrap().lon)),
        );
        assert!(dist(line[0], s0) < 60.0, "starts at the first stop");
        assert!(
            dist(*line.last().unwrap(), sn) < 60.0,
            "ends at the last stop"
        );
        // every stop is on it
        let stops_xy: Vec<(f64, f64)> = stops.iter().map(|s| pl.xy((s.lat, s.lon))).collect();
        assert_eq!(stop_coverage(&line, &stops_xy, 30.0), 1.0);
        // and the length is the road's, not a zig-zag's
        let len: f64 = line.windows(2).map(|w| dist(w[0], w[1])).sum();
        let truth_len: f64 = truth.windows(2).map(|w| dist(w[0], w[1])).sum();
        assert!(
            (len - truth_len).abs() / truth_len < 0.03,
            "{len:.0} m vs {truth_len:.0} m"
        );
        // simplified: nothing like one point per ping
        assert!(line.len() < 150, "{} points", line.len());

        // deterministic
        let mut rng2 = Rng::new(20260921);
        let again = build_line(&fleet(&truth, &mut rng2), &stops, &p).unwrap();
        assert_eq!(
            osrm::encode_polyline(&built.line),
            osrm::encode_polyline(&again.line)
        );
        eprintln!(
            "self-test: {} runs, {} points, median {median:.1} m, p90 {p90:.1} m, corridor covered {:.1}%, length {len:.0}/{truth_len:.0} m",
            built.counts.runs_used,
            line.len(),
            covered * 100.0
        );
    }

    #[test]
    fn a_route_that_ends_where_it_began_does_not_fold() {
        // out along a road, round a block, and back along the other
        // carriageway 20 m away: every cell near the terminus is visited at
        // the start and again at the end
        let loop_path = vec![
            (0.0, 0.0),
            (2_000.0, 0.0),
            (2_000.0, 400.0),
            (2_400.0, 400.0),
            (2_400.0, -60.0),
            (2_100.0, -60.0),
            (2_100.0, -20.0),
            (0.0, -20.0),
        ];
        let stops = stops_along(&loop_path, "L");
        let mut rng = Rng::new(11);
        let tracks: Vec<Track> = (0..5)
            .map(|i| {
                bus_day(
                    &format!("loop-{i}"),
                    &[loop_path.clone()],
                    &mut rng,
                    1_758_000_000 + i * 600,
                )
            })
            .collect();
        let built = build_line(&tracks, &stops, &Params::default()).expect("a line");
        assert_eq!(built.counts.runs_used, 5);
        let pl = Planar::new(ORIGIN.0, ORIGIN.1);
        let line: Vec<(f64, f64)> = built.line.iter().map(|&q| pl.xy(q)).collect();
        let len: f64 = line.windows(2).map(|w| dist(w[0], w[1])).sum();
        let truth_len: f64 = loop_path.windows(2).map(|w| dist(w[0], w[1])).sum();
        // a folded line would be about half as long
        assert!(
            (len - truth_len).abs() / truth_len < 0.06,
            "{len:.0} m vs {truth_len:.0} m"
        );
        // out on the north carriageway, back on the south one, in that order
        assert!(
            dist(line[0], (0.0, 0.0)) < 40.0,
            "starts at the terminus: {:?}",
            line[0]
        );
        assert!(
            dist(*line.last().unwrap(), (0.0, -20.0)) < 40.0,
            "ends there too: {:?}",
            line.last()
        );
        let at_1000: Vec<usize> = (0..line.len() - 1)
            .filter(|&i| (line[i].0 - 1_000.0) * (line[i + 1].0 - 1_000.0) <= 0.0)
            .collect();
        assert_eq!(at_1000.len(), 2, "crosses x = 1000 m once each way");
        let y_at = |i: usize| {
            let (a, b) = (line[i], line[i + 1]);
            a.1 + (b.1 - a.1) * (1_000.0 - a.0) / (b.0 - a.0)
        };
        assert!(y_at(at_1000[0]).abs() < 8.0 && (y_at(at_1000[1]) + 20.0).abs() < 8.0);
        let (y_out, y_back) = (y_at(at_1000[0]), y_at(at_1000[1]));
        assert!(y_out > y_back, "outbound {y_out:.1}, back {y_back:.1}");
        // the stops: all but those on the block's corners, which 20-second
        // chords cut (OSRM puts the corners back)
        let stops_xy: Vec<(f64, f64)> = stops.iter().map(|s| pl.xy((s.lat, s.lon))).collect();
        assert!(stop_coverage(&line, &stops_xy, 30.0) >= 0.8);
    }

    #[test]
    fn too_few_runs_is_not_enough() {
        let truth = corridor();
        let stops = stops_along(&truth, "S");
        let mut rng = Rng::new(5);
        let tracks = vec![bus_day(
            "solo",
            &[truth.clone(), reversed(&truth)],
            &mut rng,
            1_758_000_000,
        )];
        let counts = build_line(&tracks, &stops, &Params::default()).unwrap_err();
        assert_eq!(counts.runs_used, 1);
        assert!(counts.runs_seen >= 2);
    }

    #[test]
    fn a_feed_gap_and_a_terminal_dwell_split_runs() {
        let pl = Planar::new(ORIGIN.0, ORIGIN.1);
        let p = Params::default();
        let mut rng = Rng::new(9);
        let leg: Vec<(f64, f64)> = vec![(0.0, 0.0), (3_000.0, 0.0)];
        let mut pings = drive(&leg, &mut rng, 0, 0.0);
        let t = pings.last().unwrap().t;
        pings.extend(stand((3_000.0, 0.0), &mut rng, t + 20, 600));
        let t = pings.last().unwrap().t;
        pings.extend(drive(&reversed(&leg), &mut rng, t + 20, 0.0));
        let t = pings.last().unwrap().t;
        // a 20 minute hole in the feed, then out again
        pings.extend(drive(&leg, &mut rng, t + 1_200, 0.0));
        let runs = split_runs(&clean(&pings, p.max_speed_kmh), &pl, &p);
        assert_eq!(runs.len(), 3);
    }

    #[test]
    fn trip_ids_split_runs_the_way_control_center_does() {
        let pl = Planar::new(ORIGIN.0, ORIGIN.1);
        let p = Params::default();
        let mut rng = Rng::new(9);
        let leg: Vec<(f64, f64)> = vec![(0.0, 0.0), (3_000.0, 0.0)];
        let mut a = drive(&leg, &mut rng, 0, 0.0);
        for q in &mut a {
            q.trip_id = "wb-1".into();
        }
        let t = a.last().unwrap().t;
        // a long hole and a terminus dwell: still one trip when the id is the same
        let mut dwell = stand((3_000.0, 0.0), &mut rng, t + 20, 600);
        for q in &mut dwell {
            q.trip_id = "wb-1".into();
        }
        let t = dwell.last().unwrap().t;
        let mut hole = drive(&reversed(&leg), &mut rng, t + 1_200, 0.0);
        for q in &mut hole {
            q.trip_id = "wb-1".into();
        }
        let mut pings = a;
        pings.extend(dwell);
        pings.extend(hole);
        let runs = split_runs(&clean(&pings, p.max_speed_kmh), &pl, &p);
        assert_eq!(runs.len(), 1, "one trip_id stays one run");
        assert!(runs[0].iter().all(|q| q.trip_id == "wb-1"));

        let mut b = drive(&leg, &mut rng, pings.last().unwrap().t + 20, 0.0);
        for q in &mut b {
            q.trip_id = "wb-2".into();
        }
        pings.extend(b);
        let runs = split_runs(&clean(&pings, p.max_speed_kmh), &pl, &p);
        let ids: Vec<&str> = runs.iter().map(|r| r[0].trip_id.as_str()).collect();
        assert_eq!(ids, vec!["wb-1", "wb-2"]);

        let mut later = drive(&leg, &mut rng, pings.last().unwrap().t + 3 * 3600, 0.0);
        for q in &mut later {
            q.trip_id = "wb-2".into();
        }
        pings.extend(later);
        let runs = split_runs(&clean(&pings, p.max_speed_kmh), &pl, &p);
        let ids: Vec<&str> = runs.iter().map(|r| r[0].trip_id.as_str()).collect();
        assert_eq!(ids, vec!["wb-1", "wb-2", "wb-2"]);
    }

    #[test]
    fn queries_are_bounded_and_pass_the_guard() {
        let stops = vec![
            Stop {
                stop_id: "a".into(),
                lat: 13.0,
                lon: 80.2,
            },
            Stop {
                stop_id: "b".into(),
                lat: 13.05,
                lon: 80.25,
            },
        ];
        let bbox = Bbox::around(&stops, 1_000.0).unwrap();
        assert!(bbox.min_lat < 13.0 - 0.008 && bbox.max_lon > 80.25 + 0.008);
        let ids = route_ids(" 2288 ");
        let q1 = bus_days_sql(
            DEFAULT_TABLE,
            1_757_000_000,
            1_757_086_400,
            &ids,
            &bbox,
            120,
            4,
        );
        let q2 = tracks_sql(
            DEFAULT_TABLE,
            1_757_000_000,
            1_757_007_200,
            &["864'1".into(), "x".into()],
            &ids,
            &bbox,
            20,
            4,
        );
        for q in [&q1, &q2] {
            crate::services::clickhouse_reader::assert_read_only(q).unwrap();
            assert!(!q.contains("OFFSET"), "never paged by OFFSET: {q}");
            assert!(
                q.contains("timestamp >= toDateTime(1757") && q.contains("timestamp <= now()"),
                "time bound: {q}"
            );
            assert!(
                q.contains("lat BETWEEN") && q.contains("long BETWEEN"),
                "box: {q}"
            );
            // the column as it is: no per-row conversion, and never the route number
            assert!(
                !q.contains("lowerUTF8") && !q.contains("toString(route_id)"),
                "{q}"
            );
            assert!(!q.contains("routeNumber"), "{q}");
        }
        assert!(
            q1.contains("route_id IN ('2288')") && q1.ends_with("LIMIT 4"),
            "{q1}"
        );
        assert!(
            q2.contains("deviceId IN ('864\\'1', 'x')")
                && q2.contains("(isNull(route_id) OR route_id IN ('', '2288'))")
                && q2.ends_with("LIMIT 4"),
            "{q2}"
        );
        assert_eq!(route_ids(" 2288 "), vec!["2288".to_string()]);
        assert!(route_ids("  ").is_empty() && route_ids("a;b").is_empty());
        // a quote in an id cannot leave the literal
        assert!(in_list(&route_ids("5'A")).starts_with("'5\\'A'"));
        assert_eq!(
            parse_packed("1757000000,13.1,80.2|1757000020,13.2,80.3|junk"),
            vec![
                Ping::new(1_757_000_000, 13.1, 80.2),
                Ping::new(1_757_000_020, 13.2, 80.3),
            ]
        );
        assert_eq!(
            parse_packed(&format!(
                "1757000000,13.1,80.2,{}|1757000020,13.2,80.3,",
                hex::encode("wb-1")
            )),
            vec![
                Ping {
                    t: 1_757_000_000,
                    lat: 13.1,
                    lon: 80.2,
                    trip_id: "wb-1".into(),
                },
                Ping::new(1_757_000_020, 13.2, 80.3),
            ]
        );
        assert!(
            q2.contains("trip_id") && q2.contains("GROUP BY device, t, tid"),
            "{q2}"
        );
    }

    #[test]
    fn a_days_tracks_are_cut_into_stretches_read_once() {
        let devices: Vec<String> = (0..4).map(|i| format!("d{i}")).collect();
        let (a, b) = (1_757_000_000 + 1_234, 1_757_000_000 + 30_000);
        let w = track_windows(a, b, &devices, 10);
        // 4 devices x 2 hours = 8 rows at most per answer
        assert!(w.iter().all(|(_, _, g, limit)| g.len() == 4 && *limit == 8));
        assert_eq!(w.first().unwrap().0, a);
        assert_eq!(w.last().unwrap().1, b);
        for pair in w.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "stretches meet, never overlap");
        }
        for (wa, wb, _, _) in &w {
            // whole clock hours inside: one row per device and hour, at most 2
            assert!((wb - 1).div_euclid(3600) - wa.div_euclid(3600) < 2);
        }
        // more devices than a page: groups of page_rows, an hour at a time
        let many: Vec<String> = (0..25).map(|i| format!("d{i}")).collect();
        let w = track_windows(a, a + 3_600, &many, 10);
        assert!(w
            .iter()
            .all(|(_, _, g, limit)| g.len() <= 10 && *limit <= 10));
        // every device's span is read, exactly once
        for d in &many {
            let mut mine: Vec<(i64, i64)> = w
                .iter()
                .filter(|(_, _, g, _)| g.contains(d))
                .map(|(wa, wb, _, _)| (*wa, *wb))
                .collect();
            mine.sort();
            assert_eq!((mine[0].0, mine[mine.len() - 1].1), (a, a + 3_600), "{d}");
            assert!(mine.windows(2).all(|p| p[0].1 == p[1].0), "{d}");
        }
        assert!(track_windows(b, a, &devices, 10).is_empty());
    }

    // ------------------------------------------------------------ a fake cluster

    /// Answers the two queries from synthetic bus-days, after `latency`; a
    /// query given less time than that is stopped, as ClickHouse stops one at
    /// its `max_execution_time`.
    struct FakeRows {
        days: BTreeMap<i64, Vec<Track>>,
        latency: Duration,
        log: Mutex<Vec<(String, Duration)>>,
        overflow: std::sync::atomic::AtomicBool,
        sent: std::sync::atomic::AtomicU64,
        /// Queries being answered now, and the most there were at once.
        out: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
    }

    fn numbers(sql: &str, pattern: &str) -> Vec<i64> {
        regex::Regex::new(pattern)
            .unwrap()
            .captures_iter(sql)
            .map(|c| c[1].parse().unwrap())
            .collect()
    }

    #[async_trait::async_trait]
    impl RowSource for FakeRows {
        async fn rows(
            &self,
            sql: &str,
            limit: Duration,
        ) -> Result<Vec<Vec<String>>, ClickHouseError> {
            use std::sync::atomic::Ordering::SeqCst;
            crate::services::clickhouse_reader::assert_read_only(sql).unwrap();
            self.sent.fetch_add(1, SeqCst);
            self.log.lock().unwrap().push((sql.to_string(), limit));
            let now_out = self.out.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now_out, SeqCst);
            if self.latency > limit {
                tokio::time::sleep(limit).await;
                self.out.fetch_sub(1, SeqCst);
                return Err(ClickHouseError::Timeout(limit.as_secs()));
            }
            tokio::time::sleep(self.latency).await;
            self.out.fetch_sub(1, SeqCst);
            let t = numbers(sql, r"toDateTime\((\d+)\)");
            let (a, b) = (t[0], t[1]);
            let rows_limit = *numbers(sql, r"LIMIT (\d+)").last().unwrap() as usize;
            let day = a - (a + DAY_OFFSET_S).rem_euclid(86_400);
            let tracks = self.days.get(&day).cloned().unwrap_or_default();
            let mut out: Vec<Vec<String>> = vec![];
            if sql.contains("arrayStringConcat") {
                let list = regex::Regex::new(r"deviceId IN \(([^)]*)\)")
                    .unwrap()
                    .captures(sql)
                    .unwrap()[1]
                    .to_string();
                let wanted: Vec<String> = list
                    .split(", ")
                    .map(|d| d.trim_matches('\'').to_string())
                    .collect();
                for tr in tracks.iter().filter(|tr| wanted.contains(&tr.device)) {
                    let mut hours: BTreeMap<i64, Vec<String>> = BTreeMap::new();
                    for p in tr.pings.iter().filter(|p| p.t >= a && p.t < b) {
                        hours
                            .entry(p.t.div_euclid(3600))
                            .or_default()
                            .push(format!("{},{:.6},{:.6}", p.t, p.lat, p.lon));
                    }
                    for (h, pts) in hours {
                        let n = pts.len();
                        out.push(vec![
                            tr.device.clone(),
                            h.to_string(),
                            n.to_string(),
                            n.to_string(),
                            pts.join("|"),
                        ]);
                    }
                }
            } else {
                for tr in &tracks {
                    let seen: Vec<&Ping> =
                        tr.pings.iter().filter(|p| p.t >= a && p.t < b).collect();
                    if seen.len() >= 120 {
                        out.push(vec![
                            tr.device.clone(),
                            seen.len().to_string(),
                            seen[0].t.to_string(),
                            seen[seen.len() - 1].t.to_string(),
                        ]);
                    }
                }
                out.sort_by(|x, y| y[1].parse::<usize>().unwrap().cmp(&x[1].parse().unwrap()));
            }
            if out.len() > rows_limit {
                // a track answer cut off by its LIMIT loses a device-hour; a
                // bus-day answer is meant to keep only the busiest few
                if sql.contains("arrayStringConcat") {
                    self.overflow
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                out.truncate(rows_limit);
            }
            Ok(out)
        }

        fn sent(&self) -> u64 {
            self.sent.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// The fleet on the service days `ago` days before today (0 = today),
    /// starting at 06:00 (or at midnight today, if it is not 06:00 yet), keeping
    /// the first `per_day` buses of it.
    fn fake(now: i64, ago: &[i64], per_day: usize, latency: Duration) -> FakeRows {
        let truth = corridor();
        let mut days = BTreeMap::new();
        for &k in ago {
            let start = day_start(today(now) - chrono::Duration::days(k));
            let begin = if k == 0 { start } else { start + 6 * 3600 };
            let mut rng = Rng::new(100 + k as u64);
            let tracks: Vec<Track> = fleet(&truth, &mut rng)
                .into_iter()
                .take(per_day)
                .map(|mut tr| {
                    for p in &mut tr.pings {
                        p.t = p.t - 1_758_000_000 + begin;
                    }
                    // nothing from the future: today's buses are still out
                    tr.pings.retain(|p| p.t < now);
                    tr
                })
                .collect();
            days.insert(start, tracks);
        }
        FakeRows {
            days,
            latency,
            log: Mutex::new(vec![]),
            overflow: Default::default(),
            sent: Default::default(),
            out: Default::default(),
            most: Default::default(),
        }
    }

    pub fn settings_for_tests() -> GpsLineSettings {
        GpsLineSettings {
            clickhouse: ClickHouseSettings {
                url: "http://127.0.0.1:1".into(),
                user: "u".into(),
                password: None,
                query_timeout: Duration::from_secs(30),
                min_gap: Duration::ZERO,
                max_concurrent: 3,
            },
            table: DEFAULT_TABLE.into(),
            days: 14,
            feeds: vec!["f".into()],
            enough_bus_days: 12,
            max_bus_days: 30,
            page_rows: 100,
            timeout: Duration::from_secs(45),
            bus_days_budget: Duration::from_secs(15),
            osrm_reserve: Duration::from_secs(8),
            min_query_time: Duration::from_millis(50),
            params: Params::default(),
        }
    }

    async fn read_with(
        rows: Arc<FakeRows>,
        settings: GpsLineSettings,
        budget: Duration,
    ) -> (Stage, bool, Duration) {
        let gps = GpsLine::with_source(settings, rows).unwrap();
        let stops = stops_along(&corridor(), "S");
        let q = RouteQuery {
            gtfs_id: "f",
            route_id: "r",
            short_name: "21G",
            stops: &stops,
        };
        let now = chrono::Utc::now().timestamp();
        let started = Instant::now();
        let (stage, complete) = gps
            .read_and_build(
                &q,
                &route_ids(q.route_id),
                now,
                started + budget,
                gps.settings.bus_days_budget,
            )
            .await
            .unwrap();
        (stage, complete, started.elapsed())
    }

    fn evidence(stage: &Stage) -> &Value {
        match stage {
            Stage::Line { evidence, .. } | Stage::NotEnough(evidence) => evidence,
        }
    }

    use std::sync::Arc;

    #[tokio::test]
    async fn a_busy_route_draws_on_every_day_of_the_week() {
        let now = chrono::Utc::now().timestamp();
        let rows = Arc::new(fake(now, &(0..7).collect::<Vec<_>>(), 5, Duration::ZERO));
        let mut settings = settings_for_tests();
        settings.days = 7;
        let (stage, complete, _) = read_with(rows.clone(), settings, Duration::from_secs(30)).await;
        let ev = evidence(&stage);
        assert!(matches!(stage, Stage::Line { .. }), "{ev}");
        assert!(complete);
        // every day read, and twelve bus-days taken across them
        assert_eq!(ev["days_read"], 7, "{ev}");
        assert_eq!(ev["stopped"], "enough", "{ev}");
        assert_eq!(ev["bus_days"], 12, "{ev}");
        let log = rows.log.lock().unwrap();
        // each day asked for once, one day each
        let mut starts: Vec<i64> = log
            .iter()
            .map(|(q, _)| q)
            .filter(|q| !q.contains("arrayStringConcat"))
            .map(|q| numbers(q, r"toDateTime\((\d+)\)")[0])
            .collect();
        starts.sort();
        let week: Vec<i64> = (0..7)
            .rev()
            .map(|k| day_start(today(now) - chrono::Duration::days(k)))
            .collect();
        assert_eq!(starts, week);
        // the busiest bus of each day first: tracks from the whole week, not
        // its first three days (today's buses may not have run yet)
        let track_days: BTreeSet<i64> = log
            .iter()
            .filter(|(q, _)| q.contains("arrayStringConcat"))
            .map(|(q, _)| {
                let a = numbers(q, r"toDateTime\((\d+)\)")[0];
                a - (a + DAY_OFFSET_S).rem_euclid(86_400)
            })
            .collect();
        assert!(track_days.len() >= 6, "{track_days:?}");
        assert!(!rows.overflow.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_week_is_read_three_days_at_a_time() {
        let now = chrono::Utc::now().timestamp();
        let rows = Arc::new(fake(
            now,
            &(0..7).collect::<Vec<_>>(),
            5,
            Duration::from_millis(200),
        ));
        let mut settings = settings_for_tests();
        settings.days = 7;
        let (stage, complete, _) = read_with(rows.clone(), settings, Duration::from_secs(30)).await;
        let ev = evidence(&stage);
        assert!(complete, "{ev}");
        assert_eq!(ev["days_read"], 7, "{ev}");
        assert_eq!(
            rows.most.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "three queries out at once, never more"
        );
        // 7 day queries and a track query per day, 200 ms each: one at a
        // time would be 2.8 s or more
        let queries = ev["queries"].as_u64().unwrap();
        assert!(queries >= 13, "{ev}");
        assert!(ev["read_seconds"].as_f64().unwrap() < 2.0, "{ev}");
    }

    #[tokio::test]
    async fn a_past_day_is_asked_for_once() {
        let now = chrono::Utc::now().timestamp();
        let rows = Arc::new(fake(now, &(0..7).collect::<Vec<_>>(), 5, Duration::ZERO));
        let mut settings = settings_for_tests();
        settings.days = 7;
        let gps = GpsLine::with_source(settings, rows.clone()).unwrap();
        let stops = stops_along(&corridor(), "S");
        let q = RouteQuery {
            gtfs_id: "f",
            route_id: "r",
            short_name: "21G",
            stops: &stops,
        };
        let ids = route_ids(q.route_id);
        let asked = || {
            rows.log
                .lock()
                .unwrap()
                .iter()
                .filter(|(q, _)| !q.contains("arrayStringConcat"))
                .count()
        };
        let until = || Instant::now() + Duration::from_secs(30);
        let step1 = gps.settings.bus_days_budget;
        gps.read_and_build(&q, &ids, now, until(), step1)
            .await
            .unwrap();
        assert_eq!(asked(), 7);
        let (stage, complete) = gps
            .read_and_build(&q, &ids, now, until(), step1)
            .await
            .unwrap();
        assert!(complete);
        assert_eq!(evidence(&stage)["days_read"], 7);
        // only today is asked for again: it can still change
        assert_eq!(asked(), 8);
    }

    #[tokio::test]
    async fn a_days_trips_are_the_runs_that_passed_the_stops_in_order() {
        let now = chrono::Utc::now().timestamp();
        let rows = Arc::new(fake(now, &[1], 5, Duration::ZERO));
        let gps = GpsLine::with_source(settings_for_tests(), rows.clone()).unwrap();
        let stops = stops_along(&corridor(), "S");
        let q = || RouteQuery {
            gtfs_id: "f",
            route_id: "r",
            short_name: "21G",
            stops: &stops,
        };
        let yesterday = today(now) - chrono::Duration::days(1);
        let answer = gps.trips_on(q(), yesterday).await.unwrap();
        assert_eq!(answer["date"], yesterday.to_string());
        assert_eq!(answer["evidence"]["stopped"], "complete", "{answer}");
        let trips = answer["trips"].as_array().unwrap();
        // the forward runs of the corridor: a, b, c and d twice, e once; the
        // runs back, the variant and the parallel road are not this route
        assert_eq!(trips.len(), 9, "{answer}");
        let need = (stops.len() as f64 * Params::default().stop_share).ceil() as u64;
        let mut last_start = i64::MIN;
        for t in trips {
            let (start, end) = (t["start"].as_i64().unwrap(), t["end"].as_i64().unwrap());
            assert!(
                start < end && start >= last_start,
                "in the order they started: {t}"
            );
            last_start = start;
            assert!(start >= day_start(yesterday), "{t}");
            assert!(t["stops_matched"].as_u64().unwrap() >= need, "{t}");
            assert!(["dev-a", "dev-b", "dev-c", "dev-d", "dev-e"]
                .contains(&t["device"].as_str().unwrap()));
            let line = osrm::decode_polyline(t["encoded_polyline"].as_str().unwrap()).unwrap();
            assert!(line.len() >= 2, "{t}");
        }
        // a past day's trips are kept: asked again, nothing is read
        let sent = rows.sent();
        let again = gps.trips_on(q(), yesterday).await.unwrap();
        assert_eq!(again["evidence"]["cached"], true);
        assert_eq!(again["trips"], answer["trips"]);
        assert_eq!(rows.sent(), sent);
        // a day no bus ran: no trips, and no error
        let quiet = gps
            .trips_on(q(), today(now) - chrono::Duration::days(3))
            .await
            .unwrap();
        assert_eq!(quiet["trips"], json!([]));
        assert_eq!(quiet["evidence"]["buses"], 0);
    }

    #[tokio::test]
    async fn a_quiet_route_reads_back_to_the_lookback() {
        let now = chrono::Utc::now().timestamp();
        let rows = Arc::new(fake(now, &[5], 5, Duration::ZERO));
        let mut settings = settings_for_tests();
        settings.days = 7;
        let (stage, complete, _) = read_with(rows.clone(), settings, Duration::from_secs(30)).await;
        let ev = evidence(&stage);
        assert!(matches!(stage, Stage::Line { .. }), "{ev}");
        assert!(complete);
        assert_eq!(ev["stopped"], "lookback", "{ev}");
        assert_eq!(ev["days_read"], 7);
        assert_eq!(ev["bus_days"], 4, "the busiest four of its one day: {ev}");
        let from = (today(now) - chrono::Duration::days(6)).to_string();
        assert_eq!(ev["from"], from.as_str());
    }

    #[tokio::test]
    async fn the_clock_stops_the_read_and_the_answer_is_on_time() {
        let now = chrono::Utc::now().timestamp();
        // one bus a day: twelve bus-days would take twelve days
        let rows = Arc::new(fake(
            now,
            &(1..14).collect::<Vec<_>>(),
            1,
            Duration::from_millis(250),
        ));
        let mut settings = settings_for_tests();
        settings.bus_days_budget = Duration::from_millis(900);
        let budget = Duration::from_millis(2_000);
        let (stage, complete, took) = read_with(rows.clone(), settings, budget).await;
        let ev = evidence(&stage);
        assert!(!complete, "a read cut short is not complete: {ev}");
        assert_eq!(ev["stopped"], "budget", "{ev}");
        // three at a time: about three rounds of 250 ms in 900 ms
        let read = ev["days_read"].as_u64().unwrap();
        assert!((6..=12).contains(&read), "{ev}");
        assert_eq!(read + ev["days_unread"].as_u64().unwrap(), 14, "{ev}");
        assert!(took <= budget + Duration::from_millis(300), "{took:?}");
        // each query was allowed no more than the time that was left
        for (q, limit) in rows.log.lock().unwrap().iter() {
            let bus_day = !q.contains("arrayStringConcat");
            let cap = if bus_day { 900 } else { 2_000 };
            assert!(limit.as_millis() <= cap, "{limit:?} for {q}");
        }

        // a cluster slower than the whole budget: the first query is stopped
        // at the budget, nothing is read, and the answer says so on time
        let rows = Arc::new(fake(now, &[1], 5, Duration::from_secs(5)));
        let mut settings = settings_for_tests();
        settings.bus_days_budget = Duration::from_millis(800);
        let (stage, complete, took) =
            read_with(rows.clone(), settings, Duration::from_millis(1_500)).await;
        let ev = evidence(&stage);
        assert!(matches!(stage, Stage::NotEnough(_)), "{ev}");
        assert!(!complete);
        assert_eq!(
            (ev["days_read"].as_u64(), ev["stopped"].as_str()),
            (Some(0), Some("budget"))
        );
        assert_eq!(ev["runs_used"], 0);
        assert!(took <= Duration::from_millis(1_200), "{took:?}");
    }

    #[tokio::test]
    async fn a_days_tracks_are_never_read_twice() {
        let now = chrono::Utc::now().timestamp();
        let rows = Arc::new(fake(now, &[2], 5, Duration::ZERO));
        let mut settings = settings_for_tests();
        settings.days = 3;
        settings.page_rows = 10;
        let (stage, _, _) = read_with(rows.clone(), settings, Duration::from_secs(30)).await;
        assert!(matches!(stage, Stage::Line { .. }), "{}", evidence(&stage));
        let log = rows.log.lock().unwrap();
        let mut windows: Vec<(i64, i64)> = log
            .iter()
            .filter(|(q, _)| q.contains("arrayStringConcat"))
            .map(|(q, _)| {
                let t = numbers(q, r"toDateTime\((\d+)\)");
                assert!(!q.contains("OFFSET"), "{q}");
                assert!(*numbers(q, r"LIMIT (\d+)").last().unwrap() <= 10, "{q}");
                (t[0], t[1])
            })
            .collect();
        assert!(
            windows.len() >= 3,
            "a day in several stretches: {windows:?}"
        );
        windows.sort();
        for pair in windows.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "stretches meet and never overlap");
        }
        // and each answer fitted its limit: nothing was cut off
        assert!(!rows.overflow.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn service_days_are_indian_days() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
        // 2026-09-21 00:00 IST is 2026-09-20 18:30 UTC
        assert_eq!(
            day_start(d),
            chrono::DateTime::parse_from_rfc3339("2026-09-20T18:30:00Z")
                .unwrap()
                .timestamp()
        );
        assert_eq!(today(day_start(d)), d);
        assert_eq!(today(day_start(d) - 1), d.pred_opt().unwrap());
    }
}
