//! Master to prod without a person moving the file (docs/gtfs-editor.md section
//! 38): two modes of the server's binary, run by a job outside GIMS.
//!
//! `--export-migration`, on master, writes the whole feed's migration file
//! (section 23), unless the feed is still at the version the job already has.
//! `--import-migration`, on prod, reads such a file in: the first step with
//! something to do becomes drafts, which it submits. A person approves and
//! commits them, and the next run drafts the next step.
//!
//! On the server the whole feed's file is an admin's to write and to read in.
//! The account these modes work as is no admin and needs no grant: what it may
//! do is what is written here, and no endpoint leads here. It approves and
//! commits nothing, never takes master's side of a conflict, cannot change the
//! feed's settings (`feed_config` is an admin's change), and does not say from
//! which version on prod's edits are its own: the feed's first migration, read
//! in by an admin, did.

use super::auth::{self, Ctx};
use super::error::{EditorError, EditorResult};
use super::migration::{self, ImportOpts, Report};
use super::plan_draft::{account, draft_url, start};
use super::{service, EditorState};
use crate::environment::AppConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::collections::HashSet;
use tracing::{info, warn};
use uuid::Uuid;

/// The audit row of a comparison: which versions it compared, what came of it
/// and what it left out.
const CHECKED: &str = "migration_checked";
/// How many changes left out are listed; `left_out_total` counts them all.
const LISTED: usize = 200;

// ---------------------------------------------------------------- export

#[derive(Debug, Default, Serialize)]
pub struct Exported {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub gtfs_id: String,
    pub version: Option<i64>,
    /// False when the feed is still at the version the job has: no file.
    pub written: bool,
}

/// Feed `g` as a migration file, unless it is still at version `have`.
pub async fn export(
    state: &EditorState,
    author_email: &str,
    g: &str,
    scopes: &str,
    have: Option<i64>,
) -> EditorResult<(Exported, Option<Vec<u8>>)> {
    if !state.is_master {
        return Err(EditorError::bad_request(
            "not_master",
            "this is prod: the file prod reads in is written on master",
        ));
    }
    let scopes = migration::parse_scopes(Some(scopes))?;
    let ctx = account(state, author_email).await?;
    let mut out = Exported {
        gtfs_id: g.to_string(),
        ..Exported::default()
    };
    let version = service::feed_version(&mut *state.pool.acquire().await?, g).await?;
    out.version = Some(version);
    if have == Some(version) {
        return Ok((out, None));
    }
    let (version, file) = migration::write_feed(state, &ctx, g, &scopes).await?;
    out.version = Some(version);
    out.written = true;
    Ok((out, Some(file.bytes)))
}

// ---------------------------------------------------------------- import

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Drafts of an earlier read-in are still open; they are listed.
    Waiting,
    /// Neither side has moved since the last comparison, which found nothing to draft.
    Unchanged,
    /// Neither side has moved since the last drafts, and somebody turned them down.
    TurnedDown,
    /// Drafts were made and submitted.
    Drafted,
    /// Nothing to draft: prod has it all, but for what is left out.
    UpToDate,
}

#[derive(Debug, Default, Serialize)]
pub struct Imported {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub gtfs_id: String,
    pub outcome: Option<Outcome>,
    pub master_version: Option<i64>,
    pub prod_version: Option<i64>,
    /// The drafts made, or the ones still open.
    pub drafts: Vec<Draft>,
    /// Steps that follow once these drafts are committed.
    pub next_steps: Vec<NextStep>,
    pub left_out: Vec<LeftOut>,
    pub left_out_total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Draft {
    pub change_set_id: Uuid,
    pub title: String,
    pub url: String,
    pub status: String,
    pub changes: usize,
    pub created_at: Option<String>,
    /// Why this draft could not be submitted; it stays a draft.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_submitted: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NextStep {
    pub title: &'static str,
    pub changes: usize,
}

/// A change of master's that is not drafted.
#[derive(Debug, Clone, Serialize)]
pub struct LeftOut {
    pub id: String,
    pub what: Value,
    pub why: String,
    /// Not left out by the comparison before this one.
    pub new: bool,
}

/// The last comparison this account made of the feed.
#[derive(Debug, Deserialize)]
struct Check {
    master_version: i64,
    prod_version: i64,
    outcome: Outcome,
    left_out: Vec<String>,
}

/// Read master's file for feed `g` in and submit the drafts it makes.
pub async fn import(
    state: &EditorState,
    author_email: &str,
    g: &str,
    bytes: &[u8],
) -> EditorResult<Imported> {
    let pkg = migration::package_for(state.is_master, g, bytes)?;
    if pkg.manifest.kind != "full" {
        return Err(EditorError::bad_request(
            "not_the_whole_feed",
            "this file is one draft; the job reads in the whole feed's",
        ));
    }
    let ctx = account(state, author_email).await?;
    let master_version = pkg.manifest.source.version;

    let mut conn = state.pool.acquire().await?;
    let prod_version = service::feed_version(&mut conn, g).await?;
    let mut out = Imported {
        gtfs_id: g.to_string(),
        master_version: Some(master_version),
        prod_version: Some(prod_version),
        ..Imported::default()
    };
    out.drafts = open_drafts(state, &mut conn, g).await?;
    if !out.drafts.is_empty() {
        out.outcome = Some(Outcome::Waiting);
        return Ok(out);
    }
    // a file left behind by a newer one would propose master's old values
    let newest: Option<i64> = sqlx::query_scalar(
        "SELECT max((source -> 'source' ->> 'version')::bigint) FROM gtfs_migration_import \
         WHERE gtfs_id = $1 AND kind = 'full'",
    )
    .bind(g)
    .fetch_one(&mut *conn)
    .await?;
    if let Some(newest) = newest.filter(|n| *n > master_version) {
        return Err(EditorError::bad_request(
            "older_file",
            format!("this file is master's version {master_version}; version {newest} was read in already"),
        ));
    }
    let last = last_check(&mut conn, &ctx, g).await?;
    if let Some(c) = &last {
        if (c.master_version, c.prod_version) == (master_version, prod_version) {
            out.outcome = Some(match c.outcome {
                Outcome::Drafted => Outcome::TurnedDown,
                _ => Outcome::Unchanged,
            });
            return Ok(out);
        }
    }
    drop(conn);

    let report = migration::import_full(&state.pool, &ctx, g, &pkg, &ImportOpts::default()).await?;
    if !report.problems.is_empty() {
        let why: Vec<&str> = report.problems.iter().filter_map(message).collect();
        return Err(EditorError::bad_request(
            "validation_failed",
            format!(
                "prod refused the {} drafts: {}",
                report.step.unwrap_or(""),
                why.join("; ")
            ),
        ));
    }
    let known: HashSet<String> = last
        .map(|c| c.left_out.into_iter().collect())
        .unwrap_or_default();
    out.left_out = left_out(&report, &known);
    out.left_out_total = count(&report, "conflicts") + count(&report, "dropped");
    out.next_steps = report
        .steps
        .iter()
        .filter(|s| s.waiting.is_some())
        .map(|s| NextStep {
            title: s.title,
            changes: s.planned.values().sum(),
        })
        .collect();
    out.drafts = submit(state, &ctx, g, &report).await;
    let outcome = if out.drafts.is_empty() {
        Outcome::UpToDate
    } else {
        Outcome::Drafted
    };
    out.outcome = Some(outcome);
    auth::audit(
        &state.pool,
        Some(ctx.user.user_id),
        Some(&ctx.user.email),
        CHECKED,
        Some(g),
        None,
        json!({"master_version": master_version, "prod_version": prod_version, "outcome": outcome,
               "left_out": out.left_out.iter().map(|l| &l.id).collect::<Vec<_>>()}),
    )
    .await?;
    Ok(out)
}

/// The feed's open migration drafts, whoever read them in.
async fn open_drafts(
    state: &EditorState,
    conn: &mut PgConnection,
    g: &str,
) -> EditorResult<Vec<Draft>> {
    Ok(migration::open_migration_sets(conn, g)
        .await?
        .iter()
        .filter_map(|s| {
            let id: Uuid = s["change_set_id"].as_str()?.parse().ok()?;
            Some(Draft {
                change_set_id: id,
                title: s["title"].as_str()?.to_string(),
                url: draft_url(state, id),
                status: s["status"].as_str()?.to_string(),
                changes: s["changes"].as_u64()? as usize,
                created_at: s["created_at"].as_str().map(str::to_string),
                not_submitted: None,
            })
        })
        .collect())
}

/// Submit the report's drafts. One that cannot be submitted stays a draft, with
/// the reason: the drafts are made already, so this is told and is no error.
async fn submit(state: &EditorState, ctx: &Ctx, g: &str, report: &Report) -> Vec<Draft> {
    let mut drafts: Vec<Draft> = report
        .change_sets
        .iter()
        .filter_map(|s| {
            let id = s.change_set_id?;
            Some(Draft {
                change_set_id: id,
                title: s.title.clone(),
                url: draft_url(state, id),
                status: "submitted".into(),
                changes: s.changes,
                created_at: None,
                not_submitted: None,
            })
        })
        .collect();
    if drafts.is_empty() {
        return drafts;
    }
    let ids: Vec<Uuid> = drafts.iter().map(|d| d.change_set_id).collect();
    let answer = service::submit_many(state, ctx, g, &ids).await;
    for d in &mut drafts {
        let why = match &answer {
            Err(e) => Some(e.message.clone()),
            Ok(a) => a["failed"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|f| f["change_set_id"] == json!(d.change_set_id))
                .map(|f| message(&f["error"]).unwrap_or("refused").to_string()),
        };
        if let Some(why) = why {
            warn!("draft {}: not submitted: {why}", d.change_set_id);
            d.status = "draft".into();
            d.not_submitted = Some(why);
        }
    }
    drafts
}

async fn last_check(conn: &mut PgConnection, ctx: &Ctx, g: &str) -> EditorResult<Option<Check>> {
    let detail: Option<String> = sqlx::query_scalar(
        "SELECT detail::text FROM gtfs_audit_log \
         WHERE actor = $1 AND action = $2 AND gtfs_id = $3 ORDER BY at DESC LIMIT 1",
    )
    .bind(ctx.user.user_id)
    .bind(CHECKED)
    .bind(g)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(detail.and_then(|d| serde_json::from_str(&d).ok()))
}

fn message(v: &Value) -> Option<&str> {
    v["message"].as_str()
}

fn count(report: &Report, what: &str) -> usize {
    report.counts.get(what).copied().unwrap_or(0)
}

/// Prod's own edits that were kept, and the changes prod refused.
fn left_out(report: &Report, known: &HashSet<String>) -> Vec<LeftOut> {
    let kept = report
        .conflicts
        .iter()
        .map(|c| (c, message(c).map(str::to_string)));
    let refused = report.dropped.iter().map(|d| {
        let found = d["findings"].as_array().into_iter().flatten();
        let why: Vec<&str> = found.filter_map(message).collect();
        (d, (!why.is_empty()).then(|| why.join("; ")))
    });
    kept.chain(refused)
        .map(|(v, why)| {
            let id = v["id"].as_str().unwrap_or("").to_string();
            LeftOut {
                new: !known.contains(&id),
                id,
                what: v["what"].clone(),
                why: why.unwrap_or_else(|| "prod refused it".into()),
            }
        })
        .take(LISTED)
        .collect()
}

// ---------------------------------------------------------------- the processes

/// `--export-migration <feed> <scopes> <out.zip> <out.json> [version you have]`.
/// What came of it is written to `out.json`, on failure too.
pub async fn export_job(
    config: &AppConfig,
    g: &str,
    scopes: &str,
    have: Option<&str>,
    zip_path: &str,
    out_path: &str,
) -> Result<(), String> {
    let work = async {
        let have = match have.map(str::trim).filter(|v| !v.is_empty()) {
            None => None,
            Some(v) => Some(v.parse().map_err(|_| format!("{v:?} is not a version"))?),
        };
        let (state, author) = start(config).await?;
        let (out, file) = export(&state, &author, g, scopes, have)
            .await
            .map_err(told)?;
        if let Some(bytes) = file {
            std::fs::write(zip_path, bytes).map_err(|e| format!("cannot write {zip_path}: {e}"))?;
        }
        info!(
            "{g} is at version {:?}, file written: {}",
            out.version, out.written
        );
        Ok(out)
    };
    finish(work.await, out_path, |error| Exported {
        error: Some(error),
        gtfs_id: g.to_string(),
        ..Exported::default()
    })
}

/// `--import-migration <feed> <in.zip> <out.json>`, likewise.
pub async fn import_job(
    config: &AppConfig,
    g: &str,
    zip_path: &str,
    out_path: &str,
) -> Result<(), String> {
    let work = async {
        let bytes = std::fs::read(zip_path).map_err(|e| format!("cannot read {zip_path}: {e}"))?;
        let (state, author) = start(config).await?;
        let out = import(&state, &author, g, &bytes).await.map_err(told)?;
        info!(
            "{g}: master v{:?}, prod v{:?}: {:?}, {} drafts, {} left out",
            out.master_version,
            out.prod_version,
            out.outcome,
            out.drafts.len(),
            out.left_out_total
        );
        Ok(out)
    };
    finish(work.await, out_path, |error| Imported {
        error: Some(error),
        gtfs_id: g.to_string(),
        ..Imported::default()
    })
}

fn told(e: EditorError) -> String {
    format!("{}: {}", e.code, e.message)
}

/// Write what came of a job to `out_path`, and pass its failure on.
fn finish<T: Serialize>(
    result: Result<T, String>,
    out_path: &str,
    failed: impl FnOnce(String) -> T,
) -> Result<(), String> {
    let (out, error) = match result {
        Ok(out) => (out, None),
        Err(e) => (failed(e.clone()), Some(e)),
    };
    let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    std::fs::write(out_path, text).map_err(|e| format!("cannot write {out_path}: {e}"))?;
    error.map_or(Ok(()), Err)
}
