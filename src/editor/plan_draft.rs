//! Drafts from a plan file (docs/gtfs-editor.md section 37).
//!
//! A job outside GIMS works out route changes and writes them to a JSON file;
//! `gtfs-routes-service --draft-from-plan <plan.json> <drafts.json>` puts them
//! into drafts through the editor's own code, as the account named in
//! `GTFS_DRAFT_AUTHOR_EMAIL`. Nothing is submitted: a person checks each draft
//! and submits it, and someone else approves it. The first such job is the daily
//! MTC route check.

use super::auth::{self, Ctx};
use super::error::{EditorError, EditorResult};
use super::service::{self, NewChange, Page};
use super::{stages, EditorState};
use crate::environment::AppConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tracing::{info, warn};
use uuid::Uuid;

const AUTHOR_ENV: &str = "GTFS_DRAFT_AUTHOR_EMAIL";
/// A refused route is taken out and the draft checked again, this many times.
const ROUNDS: usize = 4;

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

/// Make the plan's drafts. The whole plan is checked before anything is written.
pub async fn run(state: &EditorState, author_email: &str, plan: &Plan) -> EditorResult<Drafts> {
    for r in plan.drafts.iter().flat_map(|d| &d.routes) {
        for c in &r.changes {
            allowed(&r.route_id, c)
                .map_err(|why| EditorError::bad_request("plan_not_allowed", why))?;
        }
    }
    let author = auth::user_for_email(state, author_email)
        .await?
        .filter(|u| u.status == "active")
        .ok_or_else(|| {
            EditorError::bad_request(
                "author_missing",
                format!("editor account {author_email} is missing or not active"),
            )
        })?;
    let ctx = Ctx { user: author };
    let mut out = Drafts::default();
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
        match make_draft(state, &ctx, &plan.gtfs_id, d).await {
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
    info!(
        "draft {id} “{}”: {} routes, {} refused",
        d.title,
        kept.len(),
        refused.len()
    );
    Ok(Made {
        title: d.title.clone(),
        change_set_id: (!empty).then_some(id),
        url: (!empty).then(|| {
            format!(
                "https://{}/internal/gtfs-editor/ui/#/drafts/{id}",
                state.audience
            )
        }),
        routes: kept.len(),
        refused,
    })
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
    let author = std::env::var(AUTHOR_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or(format!("{AUTHOR_ENV} is not set"))?;
    let state = EditorState::init(config)
        .await
        .ok_or("the GTFS editor is not enabled or its config is incomplete")?;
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
