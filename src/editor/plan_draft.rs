//! Drafts from a plan file (docs/gtfs-editor.md section 37).
//!
//! A job outside GIMS works out route changes and writes them to a JSON file;
//! `gtfs-routes-service --draft-from-plan <plan.json> <drafts.json>` puts them
//! into drafts through the editor's own code, as the account named in
//! `GTFS_DRAFT_AUTHOR_EMAIL`. Nothing is submitted: a person checks each draft
//! and submits it, and someone else approves it. The first such job is the daily
//! MTC route check.
//!
//! A route whose stops the plan sets also gets a road line through them, until
//! the weekly GPS sync (section 25) has seen its buses.

use super::auth::{self, Ctx};
use super::error::{EditorError, EditorResult};
use super::gps_line::{self, Stop};
use super::gps_polyline_sync::HAND_DRAWN;
use super::service::{self, NewChange, Page};
use super::{handlers, stages, EditorState};
use crate::environment::AppConfig;
use crate::services::osrm;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use uuid::Uuid;

const AUTHOR_ENV: &str = "GTFS_DRAFT_AUTHOR_EMAIL";
/// A refused route is taken out and the draft checked again, this many times.
const ROUNDS: usize = 4;
/// A line farther than this from a stop the route did not have before goes another way.
const NEAR_M: f64 = 100.0;
/// OSRM's time for one route, and for all of a run's.
const LINE_BUDGET: Duration = Duration::from_secs(25);
const LINES_BUDGET: Duration = Duration::from_secs(300);
/// OSRM is not asked again after this many routes in a row without an answer.
const UNANSWERED: usize = 3;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub gtfs_id: String,
    /// The feed's version the plan was worked out on.
    pub feed_version: i64,
    pub drafts: Vec<PlannedDraft>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedDraft {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    pub routes: Vec<PlannedRoute>,
}

/// One route's changes: all of them go into the draft, or none.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedRoute {
    pub route_id: String,
    pub changes: Vec<NewChange>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Drafts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub drafts: Vec<Made>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Made {
    pub title: String,
    /// None when every route was refused, so no draft is left.
    pub change_set_id: Option<Uuid>,
    pub url: Option<String>,
    pub routes: usize,
    pub refused: Vec<Refused>,
    /// Routes given a road line, and those that need one and have none, with why.
    pub lines: usize,
    pub no_line: Vec<Refused>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Refused {
    pub route_id: String,
    pub why: String,
}

/// What a plan may change: a route's number, whether it is active, its stages,
/// and a new route. Anything else is a person's edit.
fn allowed(route_id: &str, c: &NewChange) -> Result<(), String> {
    let what = format!("{}/{}", c.entity, c.op);
    if c.entity_key != route_id {
        return Err(format!("{what} is for {}, not {route_id}", c.entity_key));
    }
    let fields: &[&str] = match what.as_str() {
        "route/create" => &["route_id", "short_name", "long_name", "route_type"],
        "route/update" => &["short_name", "active"],
        "route_stages/replace" => &["stages"],
        _ => return Err(format!("a plan cannot make a {what} change")),
    };
    match c.after.as_object() {
        None => Err(format!("{what} has no fields")),
        Some(m) => match m.keys().find(|k| !fields.contains(&k.as_str())) {
            Some(k) => Err(format!("{what} cannot set {k}")),
            None => Ok(()),
        },
    }
}

/// The editor's state and the account to work as, for a job run as a process of
/// its own.
pub(super) async fn start(config: &AppConfig) -> Result<(Arc<EditorState>, String), String> {
    let author = std::env::var(AUTHOR_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or(format!("{AUTHOR_ENV} is not set"))?;
    let state = EditorState::init(config)
        .await
        .ok_or("the GTFS editor is not enabled or its config is incomplete")?;
    Ok((state, author))
}

/// The editor account a job works as.
pub(super) async fn account(state: &EditorState, email: &str) -> EditorResult<Ctx> {
    let user = auth::user_for_email(state, email)
        .await?
        .filter(|u| u.status == "active")
        .ok_or_else(|| {
            EditorError::bad_request(
                "author_missing",
                format!("editor account {email} is missing or not active"),
            )
        })?;
    Ok(Ctx { user })
}

pub(super) fn draft_url(state: &EditorState, id: Uuid) -> String {
    format!(
        "https://{}/internal/gtfs-editor/ui/#/drafts/{id}",
        state.audience
    )
}

/// Make the plan's drafts. The whole plan is checked before anything is written.
pub async fn run(state: &EditorState, author_email: &str, plan: &Plan) -> EditorResult<Drafts> {
    for r in plan.drafts.iter().flat_map(|d| &d.routes) {
        for c in &r.changes {
            allowed(&r.route_id, c)
                .map_err(|why| EditorError::bad_request("plan_not_allowed", why))?;
        }
    }
    let ctx = account(state, author_email).await?;
    let mut out = Drafts::default();
    let mut roads = Roads {
        until: Instant::now() + LINES_BUDGET,
        unanswered: 0,
    };
    for d in &plan.drafts {
        // checked for each draft: a commit in between may have made the rest wrong
        let live = service::feed_version(&mut *state.pool.acquire().await?, &plan.gtfs_id).await?;
        if live != plan.feed_version {
            out.error = Some(format!(
                "the feed moved from version {} to {live} since the comparison; the next run drafts the rest",
                plan.feed_version
            ));
            break;
        }
        match make_draft(state, &ctx, &plan.gtfs_id, d, &mut roads).await {
            Ok(made) => out.drafts.push(made),
            // what was made so far is still reported
            Err(e) => {
                out.error = Some(format!("“{}”: {}", d.title, e.message));
                break;
            }
        }
    }
    Ok(out)
}

async fn make_draft(
    state: &EditorState,
    ctx: &Ctx,
    gtfs_id: &str,
    d: &PlannedDraft,
    roads: &mut Roads,
) -> EditorResult<Made> {
    let set = service::create_set(state, ctx, gtfs_id, &d.title, d.description.as_deref()).await?;
    let id: Uuid = set["change_set_id"]
        .as_str()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| EditorError::internal("create_set answered without an id"))?;

    // route -> its change ids; a refused route leaves the map
    let mut kept: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut refused: Vec<Refused> = vec![];
    for r in &d.routes {
        let mut ids = vec![];
        let mut why = None;
        for c in &r.changes {
            match add(state, ctx, gtfs_id, id, c.clone()).await {
                Ok(change_id) => ids.push(change_id),
                Err(e) => {
                    why = Some(e.message);
                    break;
                }
            }
        }
        match why {
            None => {
                kept.insert(r.route_id.clone(), ids);
            }
            Some(why) => take_out(state, ctx, id, &r.route_id, ids, why, &mut refused).await?,
        }
    }

    // replay the draft and take out the routes it does not apply for, so what is
    // left can be submitted as it is
    for round in 1..=ROUNDS {
        if kept.is_empty() {
            break;
        }
        let bad = problems(state, ctx, id, &kept).await?;
        if bad.is_empty() {
            break;
        }
        if round == ROUNDS {
            warn!("draft {id}: still has errors after {ROUNDS} rounds, left for a person");
            break;
        }
        for (route_id, why) in bad {
            let ids = kept.remove(&route_id).unwrap_or_default();
            take_out(state, ctx, id, &route_id, ids, why, &mut refused).await?;
        }
    }

    let empty = kept.is_empty();
    if empty {
        service::discard(state, ctx, id).await?;
    }
    let routes: Vec<String> = d
        .routes
        .iter()
        .filter(|r| kept.contains_key(&r.route_id) && r.changes.iter().any(sets_stops))
        .map(|r| r.route_id.clone())
        .collect();
    // a line is an extra: the draft stands without it
    let (lines, no_line) = match add_lines(state, ctx, gtfs_id, id, &routes, roads).await {
        Ok(done) => done,
        Err(e) => {
            let why = |route_id| Refused {
                route_id,
                why: e.message.clone(),
            };
            (0, routes.into_iter().map(why).collect())
        }
    };
    for n in &no_line {
        warn!("draft {id}: no road line for {}: {}", n.route_id, n.why);
    }
    info!(
        "draft {id} “{}”: {} routes, {} refused, {lines} road lines",
        d.title,
        kept.len(),
        refused.len()
    );
    Ok(Made {
        title: d.title.clone(),
        change_set_id: (!empty).then_some(id),
        url: (!empty).then(|| draft_url(state, id)),
        routes: kept.len(),
        refused,
        lines,
        no_line,
    })
}

/// Does the change decide where the route's buses stop? A new or a resumed route
/// does too: it is about to be shown.
fn sets_stops(c: &NewChange) -> bool {
    match (c.entity.as_str(), c.op.as_str()) {
        ("route", "create") | ("route_stages", "replace") => true,
        _ => c.after["active"] == json!(true),
    }
}

/// A route's map line as it is live: the line and where it came from.
type LiveLine = (Option<String>, Option<String>);

/// Give the draft's routes a road line through their stops, each as a change of
/// its own: the weekly sync can take the line back without the rest. Answers how
/// many got one, and which that need one did not.
async fn add_lines(
    state: &EditorState,
    ctx: &Ctx,
    gtfs_id: &str,
    set: Uuid,
    routes: &[String],
    roads: &mut Roads,
) -> EditorResult<(usize, Vec<Refused>)> {
    if routes.is_empty() {
        return Ok((0, vec![]));
    }
    let (live, had) = {
        let mut conn = state.pool.acquire().await?;
        let live: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT route_id, encoded_polyline, polyline_source FROM gtfs_route \
             WHERE gtfs_id = $1 AND route_id = ANY($2)",
        )
        .bind(gtfs_id)
        .bind(routes)
        .fetch_all(&mut *conn)
        .await?;
        let live: HashMap<String, LiveLine> =
            live.into_iter().map(|(id, l, s)| (id, (l, s))).collect();
        let had = service::load_routes_read_rows(&mut conn, gtfs_id, routes).await?;
        (live, had)
    };
    let mut rows = service::preview_stop_rows(state, ctx, set, routes).await?;
    let stops_of = |rows: &[Value]| gps_line::served_stops(&json!({ "rows": rows }));

    let (mut lines, mut none) = (BTreeMap::new(), vec![]);
    for route_id in routes {
        let rows = rows.remove(route_id).unwrap_or_default();
        let had: HashSet<String> = had
            .get(route_id)
            .map(|r| stops_of(r).into_iter().map(|s| s.stop_id).collect())
            .unwrap_or_default();
        if !needs_line(live.get(route_id), &had, &stops_of(&rows)) {
            continue;
        }
        let added = match roads.line(state, &json!({ "rows": rows })).await {
            Ok(line) => {
                let change = NewChange {
                    entity: "route".into(),
                    op: "update".into(),
                    entity_key: route_id.clone(),
                    after: json!({"encoded_polyline": line, "polyline_source": "osrm"}),
                    base_row_version: None,
                };
                let added = service::add_change(state, ctx, set, change).await;
                added.map_err(|e| e.message)
            }
            Err(why) => Err(why),
        };
        match added {
            Ok(change_id) => {
                lines.insert(route_id.clone(), vec![change_id]);
            }
            Err(why) => none.push(Refused {
                route_id: route_id.clone(),
                why,
            }),
        }
    }
    if !lines.is_empty() {
        for (route_id, why) in problems(state, ctx, set, &lines).await? {
            let ids = lines.remove(&route_id).unwrap_or_default();
            take_out(state, ctx, set, &route_id, ids, why, &mut none).await?;
        }
    }
    Ok((lines.len(), none))
}

/// Whether a route needs a road line: it has none, or the one it has does not come
/// near a stop it did not have before. A line drawn by hand stays.
fn needs_line(live: Option<&LiveLine>, had: &HashSet<String>, stops: &[Stop]) -> bool {
    let (line, source) = live.cloned().unwrap_or_default();
    let line = line
        .and_then(|l| osrm::decode_polyline(&l))
        .filter(|l| l.len() >= 2);
    let Some(line) = line else { return true };
    if source.is_some_and(|s| HAND_DRAWN.contains(&s.as_str())) {
        return false;
    }
    let pl = osrm::Planar::around(line[0].0, line[0].1);
    let line: Vec<_> = line.into_iter().map(|p| pl.xy(p)).collect();
    stops
        .iter()
        .filter(|s| !had.contains(&s.stop_id))
        .any(|s| gps_line::stop_coverage(&line, &[pl.xy((s.lat, s.lon))], NEAR_M) < 1.0)
}

/// The run's calls to OSRM, given up when it does not answer, so that the drafts
/// are still made and reported.
struct Roads {
    until: Instant,
    unanswered: usize,
}

impl Roads {
    /// A road route through the stops of `detail` (`{rows}`), or why there is none.
    async fn line(&mut self, state: &EditorState, detail: &Value) -> Result<String, String> {
        let base = state.osrm_url.as_deref().filter(|u| !u.is_empty());
        let base = base.ok_or("no OSRM server is configured")?;
        let left = self.until.saturating_duration_since(Instant::now());
        if self.unanswered >= UNANSWERED || left.is_zero() {
            return Err(
                "OSRM did not answer in time for earlier routes, so it was not asked".into(),
            );
        }
        let waypoints = service::polyline_waypoint_rows(detail);
        let points: Vec<(f64, f64)> = waypoints.iter().map(|w| (w.lat, w.lon)).collect();
        match osrm::route_through(&state.http, base, &points, left.min(LINE_BUDGET)).await {
            Ok(line) => {
                self.unanswered = 0;
                Ok(osrm::encode_polyline(&line.points))
            }
            Err(f) => {
                use osrm::FailReason::{Timeout, Unreachable};
                let silent = matches!(f.reason, Timeout | Unreachable);
                self.unanswered = if silent { self.unanswered + 1 } else { 0 };
                Err(handlers::osrm_failure(&f, &waypoints).message)
            }
        }
    }
}

/// Add one change. A stage list is based on the route's list as it is now.
async fn add(
    state: &EditorState,
    ctx: &Ctx,
    gtfs_id: &str,
    set: Uuid,
    mut c: NewChange,
) -> EditorResult<i64> {
    if c.entity == "route_stages" {
        let mut conn = state.pool.acquire().await?;
        let hash = stages::live_links_hash(&mut conn, gtfs_id, &c.entity_key, None).await?;
        c.after["base_stages_hash"] = json!(hash);
    }
    service::add_change(state, ctx, set, c).await
}

async fn take_out(
    state: &EditorState,
    ctx: &Ctx,
    set: Uuid,
    route_id: &str,
    change_ids: Vec<i64>,
    why: String,
    refused: &mut Vec<Refused>,
) -> EditorResult<()> {
    // last first: a later change may rest on an earlier one
    for change_id in change_ids.into_iter().rev() {
        service::delete_change(state, ctx, set, change_id).await?;
    }
    refused.push(Refused {
        route_id: route_id.to_string(),
        why,
    });
    Ok(())
}

/// The routes the draft has an error or a conflict for, with the first message.
async fn problems(
    state: &EditorState,
    ctx: &Ctx,
    set: Uuid,
    kept: &BTreeMap<String, Vec<i64>>,
) -> EditorResult<BTreeMap<String, String>> {
    let first = Page {
        limit: 1,
        offset: 0,
    };
    let detail = service::set_detail_page(state, ctx, set, &first, true).await?;
    let empty = vec![];
    let errors = detail["validation"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|v| v["level"] == "error");
    let conflicts = detail["conflicts"].as_array().unwrap_or(&empty).iter();
    let mut out = BTreeMap::new();
    for v in errors.chain(conflicts) {
        let Some(route_id) = route_of(v, kept) else {
            continue;
        };
        let why = v["message"]
            .as_str()
            .unwrap_or("the route changed while the draft was made");
        out.entry(route_id).or_insert_with(|| why.to_string());
    }
    Ok(out)
}

fn route_of(v: &Value, kept: &BTreeMap<String, Vec<i64>>) -> Option<String> {
    let change_id = v["change_id"].as_i64()?;
    kept.iter()
        .find(|(_, ids)| ids.contains(&change_id))
        .map(|(route_id, _)| route_id.clone())
}

/// `--draft-from-plan <plan.json> <drafts.json>`, a process of its own like the
/// GPS sync's. What was made, or why nothing was, is written to `drafts.json`
/// for the job that wrote the plan.
pub async fn run_job(config: &AppConfig, plan_path: &str, out_path: &str) -> Result<(), String> {
    let result = job(config, plan_path).await;
    let (out, failed) = match result {
        Ok(out) => {
            let failed = out.error.clone();
            (out, failed)
        }
        Err(e) => (
            Drafts {
                error: Some(e.clone()),
                ..Default::default()
            },
            Some(e),
        ),
    };
    let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    std::fs::write(out_path, text).map_err(|e| format!("cannot write {out_path}: {e}"))?;
    failed.map_or(Ok(()), Err)
}

async fn job(config: &AppConfig, plan_path: &str) -> Result<Drafts, String> {
    let text =
        std::fs::read_to_string(plan_path).map_err(|e| format!("cannot read {plan_path}: {e}"))?;
    let plan: Plan =
        serde_json::from_str(&text).map_err(|e| format!("{plan_path} is not a plan: {e}"))?;
    if plan.drafts.is_empty() {
        info!("the plan has no drafts");
        return Ok(Drafts::default());
    }
    let (state, author) = start(config).await?;
    run(&state, &author, &plan)
        .await
        .map_err(|e| format!("{}: {}", e.code, e.message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(entity: &str, op: &str, key: &str, after: Value) -> NewChange {
        NewChange {
            entity: entity.into(),
            op: op.into(),
            entity_key: key.into(),
            after,
            base_row_version: None,
        }
    }

    #[test]
    fn a_plan_makes_only_the_route_changes_it_is_for() {
        let ok = |c: NewChange| allowed("7", &c);
        assert!(ok(change("route", "update", "7", json!({"active": false}))).is_ok());
        assert!(ok(change("route", "update", "7", json!({"short_name": "7A"}))).is_ok());
        assert!(ok(change(
            "route_stages",
            "replace",
            "7",
            json!({"stages": []})
        ))
        .is_ok());
        assert!(ok(change(
            "route",
            "create",
            "7",
            json!({"route_id": "7", "short_name": "7", "long_name": "A To B", "route_type": 3})
        ))
        .is_ok());
        for bad in [
            change("route", "delete", "7", Value::Null),
            change("route", "update", "8", json!({"active": false})),
            change("route", "update", "7", json!({"encoded_polyline": "x"})),
            change("route", "update", "7", Value::Null),
            change("stop", "update", "7", json!({"name": "X"})),
            change("feed_config", "update", "7", json!({})),
        ] {
            assert!(ok(bad.clone()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_line_is_kept_while_it_passes_the_new_stops() {
        // a line north along one longitude; 0.001 degrees of longitude is ~108 m here
        let line = osrm::encode_polyline(&[(13.0, 80.2), (13.05, 80.2)]);
        let live = |source: &str| Some((Some(line.clone()), Some(source.to_string())));
        let stop = |id: &str, lon: f64| Stop {
            stop_id: id.into(),
            lat: 13.02,
            lon,
        };
        let had = HashSet::from(["old".to_string()]);
        let needs = |live: Option<LiveLine>, stops: &[Stop]| needs_line(live.as_ref(), &had, stops);
        let (near, far) = (stop("new", 80.2005), stop("new", 80.203));
        assert!(needs(None, &[near.clone()]));
        assert!(needs(Some((None, None)), &[near.clone()]));
        assert!(!needs(live("gps"), &[near]));
        assert!(needs(live("gps"), &[far.clone()]));
        assert!(!needs(live("manual"), &[far]), "drawn by hand");
        // it missed this stop before: not something the draft changed
        assert!(!needs(live("gps"), &[stop("old", 80.203)]));
        assert!(!needs(live("gps"), &[]));
    }

    #[test]
    fn the_plan_file_is_read_as_the_job_writes_it() {
        let plan: Plan = serde_json::from_value(json!({
            "gtfs_id": "chennai_bus", "feed_version": 242,
            "drafts": [{"title": "T", "description": "D", "routes": [
                {"route_id": "6715", "changes": [
                    {"entity": "route", "op": "create", "entity_key": "6715",
                     "after": {"route_id": "6715", "short_name": "113CT"}}]}]}]
        }))
        .unwrap();
        assert_eq!(plan.drafts[0].routes[0].changes[0].entity_key, "6715");
        assert!(serde_json::from_value::<Plan>(json!({"gtfs_id": "x"})).is_err());
    }
}
