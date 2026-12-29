//! Drafts from a plan file (docs/gtfs-editor.md section 37), against a real
//! Postgres holding the editor schema: the plan's routes become drafts by the
//! configured account, a route the editor refuses is left out whole, and
//! nothing goes live.
//!
//! Runs only when `EDITOR_TEST_DATABASE_URL` is set, and refuses any host that is
//! not local. Uses its own feed and account and removes its rows first.

use gtfs_routes_service::editor::{
    auth::{self, Ctx},
    crypto, gps_polyline_sync,
    plan_draft::{self, Plan},
    service, EditorSettings, EditorState,
};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

const FEED: &str = "editor_plan_draft_test_feed";
const AUTHOR: &str = "mtc-check@editor-plan-draft-test.invalid";

async fn local_pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("EDITOR_TEST_DATABASE_URL") else {
        eprintln!("EDITOR_TEST_DATABASE_URL not set; skipping");
        return None;
    };
    assert!(
        url.contains("@127.0.0.1") || url.contains("@localhost"),
        "the editor tests only run against a local database"
    );
    Some(
        PgPoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await
            .unwrap(),
    )
}

async fn seed(pool: &PgPool) {
    let mut s: Vec<String> = [
        "gtfs_change_set",
        "gtfs_route_stage",
        "gtfs_stage_stop",
        "gtfs_stage",
        "gtfs_route_stop",
        "gtfs_route",
        "gtfs_stop",
        "gtfs_feed",
    ]
    .iter()
    .map(|t| format!("DELETE FROM {t} WHERE gtfs_id = '{FEED}'"))
    .collect();
    s.extend([
        format!("INSERT INTO gtfs_feed (gtfs_id, display_name, use_stages) VALUES ('{FEED}', 'Plan draft test', true)"),
        format!("INSERT INTO gtfs_stop (gtfs_id, stop_id, stop_code, name, lat, lon) \
                 SELECT '{FEED}', c, c, 'STOP ' || c, 13.0 + ascii(c) * 0.001, 80.2 FROM unnest(ARRAY['A','B','C','D']) c"),
        format!("INSERT INTO gtfs_stage (gtfs_id, stage_id, direction, name) \
                 SELECT '{FEED}', 'stg_' || lower(c), 'up', 'STAGE ' || c FROM unnest(ARRAY['A','B','C','D']) c"),
        format!("INSERT INTO gtfs_stage_stop (gtfs_id, stage_id, direction, position, stop_id, stop_type) \
                 SELECT '{FEED}', 'stg_' || lower(c), 'up', 1, c, 'NEW STOP' FROM unnest(ARRAY['A','B','C','D']) c"),
        format!("INSERT INTO gtfs_route (gtfs_id, route_id, short_name, long_name, agency_id) VALUES \
                 ('{FEED}', '1', '1', 'A To C', 'AG'), ('{FEED}', '2', '2', 'A To B', 'AG'), ('{FEED}', '3', '3', 'A To B', 'AG')"),
        format!("INSERT INTO gtfs_route_stage (gtfs_id, route_id, position, stage_id, direction, stage_no) VALUES \
                 ('{FEED}', '1', 1, 'stg_a', 'up', 1), ('{FEED}', '1', 2, 'stg_c', 'up', 2), \
                 ('{FEED}', '2', 1, 'stg_a', 'up', 1), ('{FEED}', '2', 2, 'stg_b', 'up', 2), \
                 ('{FEED}', '3', 1, 'stg_a', 'up', 1), ('{FEED}', '3', 2, 'stg_b', 'up', 2)"),
        format!("INSERT INTO gtfs_editor_user (email, role) VALUES ('{AUTHOR}', 'viewer') ON CONFLICT DO NOTHING"),
        format!("UPDATE gtfs_editor_user SET status = 'active' WHERE email = '{AUTHOR}'"),
    ]);
    for q in s {
        sqlx::query(&q)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
}

fn state(pool: &PgPool) -> EditorState {
    use base64::Engine;
    EditorState::build(
        pool.clone(),
        EditorSettings {
            jwks_url: "file:///nowhere".into(),
            audience: "gtfs.editor-test.local".into(),
            bootstrap_admins: vec![],
            totp_key_b64: base64::engine::general_purpose::STANDARD
                .encode(crypto::random_bytes(32)),
            session_hours: 1,
            ui_dir: "no-ui".into(),
            osrm_url: None,
            webhook_policy: Default::default(),
        },
    )
    .unwrap()
}

async fn text(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .unwrap_or_default()
}

async fn live(pool: &PgPool) -> String {
    text(
        pool,
        &format!(
            "SELECT (SELECT version FROM gtfs_feed WHERE gtfs_id = '{FEED}') || ' ' || \
             (SELECT string_agg(route_id || active || row_version, ',' ORDER BY route_id) FROM gtfs_route WHERE gtfs_id = '{FEED}') || ' ' || \
             (SELECT string_agg(route_id || stage_id, ',' ORDER BY route_id, position) FROM gtfs_route_stage WHERE gtfs_id = '{FEED}')"
        ),
    )
    .await
}

fn stages(route: &str, ids: &[&str]) -> Value {
    json!({"entity": "route_stages", "op": "replace", "entity_key": route, "after": {"stages":
        ids.iter().map(|s| json!({"stage_id": s, "direction": "up"})).collect::<Vec<_>>()}})
}

fn plan(version: i64, drafts: Value) -> Plan {
    serde_json::from_value(json!({"gtfs_id": FEED, "feed_version": version, "drafts": drafts}))
        .unwrap()
}

#[actix_web::test]
async fn a_plan_becomes_drafts_and_nothing_goes_live() {
    let Some(pool) = local_pool().await else {
        return;
    };
    seed(&pool).await;
    let st = state(&pool);
    let before = live(&pool).await;
    let version: i64 = before.split(' ').next().unwrap().parse().unwrap();
    let create = |id: &str| {
        json!({"entity": "route", "op": "create", "entity_key": id,
        "after": {"route_id": id, "short_name": id, "long_name": "A To D", "route_type": 3}})
    };

    let p = plan(
        version,
        json!([
            {"title": "new and stopped", "routes": [
                {"route_id": "9", "changes": [create("9"), stages("9", &["stg_a", "stg_b", "stg_d"])]},
                {"route_id": "10", "changes": [create("10"), stages("10", &["stg_a", "stg_nowhere"])]},
                {"route_id": "2", "changes": [{"entity": "route", "op": "update", "entity_key": "2", "after": {"active": false}}]}]},
            {"title": "stages changed", "description": "one route", "routes": [
                {"route_id": "1", "changes": [stages("1", &["stg_a", "stg_b", "stg_c"])]}]},
            {"title": "all refused", "routes": [
                {"route_id": "3", "changes": [stages("3", &["stg_a", "stg_a"])]},
                {"route_id": "404", "changes": [{"entity": "route", "op": "update", "entity_key": "404", "after": {"active": false}}]}]},
        ]),
    );
    let out = plan_draft::run(&st, AUTHOR, &p).await.unwrap();
    assert!(out.error.is_none(), "{out:?}");
    let [first, second, third] = &out.drafts[..] else {
        panic!("{out:?}")
    };

    // the route with a stage nobody has is left out whole, its create too
    assert_eq!(first.routes, 2, "{first:?}");
    assert_eq!(first.refused.len(), 1);
    assert_eq!(first.refused[0].route_id, "10");
    let id = first.change_set_id.unwrap();
    assert_eq!(
        first.url.as_deref(),
        Some(
            format!("https://gtfs.editor-test.local/internal/gtfs-editor/ui/#/drafts/{id}")
                .as_str()
        )
    );
    assert_eq!(
        text(&pool, &format!("SELECT string_agg(entity || '/' || op || ' ' || entity_key, ', ' ORDER BY position) FROM gtfs_change WHERE change_set_id = '{id}'")).await,
        "route/create 9, route_stages/replace 9, route/update 2"
    );
    // made by the account, still a draft: a person submits it
    assert_eq!(
        text(&pool, &format!("SELECT s.status || ' ' || u.email FROM gtfs_change_set s JOIN gtfs_editor_user u ON u.user_id = s.created_by WHERE change_set_id = '{id}'")).await,
        format!("draft {AUTHOR}")
    );

    assert_eq!((second.routes, second.refused.len()), (1, 0), "{second:?}");

    // a draft with no route left is discarded
    assert_eq!((third.routes, third.change_set_id), (0, None), "{third:?}");
    assert_eq!(third.refused.len(), 2);
    assert_eq!(
        text(&pool, &format!("SELECT string_agg(status, ',' ORDER BY title) FROM gtfs_change_set WHERE gtfs_id = '{FEED}'")).await,
        "discarded,draft,draft"
    );
    assert_eq!(live(&pool).await, before, "a draft changed the live feed");

    // ---- the weekly map-line sync drafts as the same account: it takes back its own
    // older line for a route, never this job's change to it
    let ctx = Ctx {
        user: auth::user_for_email(&st, AUTHOR).await.unwrap().unwrap(),
    };
    let set = service::create_set(&st, &ctx, FEED, "GPS polylines 2026-W01", None)
        .await
        .unwrap();
    let lines: Uuid = set["change_set_id"].as_str().unwrap().parse().unwrap();
    let line = serde_json::from_value(json!({"entity": "route", "op": "update", "entity_key": "2",
        "after": {"encoded_polyline": "_p~iF~ps|U_ulLnnqC", "polyline_source": "gps"}}))
    .unwrap();
    service::add_change(&st, &ctx, lines, line).await.unwrap();
    gps_polyline_sync::replace_in_earlier_drafts(&st, &ctx, FEED, &[], &["2".into(), "9".into()])
        .await
        .unwrap();
    let status = |id: Uuid| {
        format!(
            "SELECT s.status || ' ' || count(c.*) FROM gtfs_change_set s \
             LEFT JOIN gtfs_change c USING (change_set_id) WHERE change_set_id = '{id}' GROUP BY s.status"
        )
    };
    assert_eq!(text(&pool, &status(lines)).await, "discarded 0");
    assert_eq!(text(&pool, &status(id)).await, "draft 3");

    // ---- what stops a run before it writes
    let sets =
        "SELECT count(*)::text FROM gtfs_change_set WHERE gtfs_id = 'editor_plan_draft_test_feed'";
    let one = |route: &str, change: Value| json!([{"title": "t", "routes": [{"route_id": route, "changes": [change]}]}]);
    let off =
        json!({"entity": "route", "op": "update", "entity_key": "3", "after": {"active": false}});
    let old = plan_draft::run(&st, AUTHOR, &plan(version - 1, one("3", off.clone())))
        .await
        .unwrap();
    assert!(old.error.unwrap().contains("moved from version"));
    let e = plan_draft::run(&st, "nobody@x.invalid", &plan(version, one("3", off)))
        .await
        .unwrap_err();
    assert_eq!(e.code, "author_missing");
    let gone = json!({"entity": "route", "op": "delete", "entity_key": "3", "after": null});
    let e = plan_draft::run(&st, AUTHOR, &plan(version, one("3", gone)))
        .await
        .unwrap_err();
    assert_eq!(e.code, "plan_not_allowed");
    assert_eq!(text(&pool, sets).await, "4");
}
