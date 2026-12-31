//! Master to prod by the migration job (docs/gtfs-editor.md section 38), against
//! two real Postgres databases holding the editor schema: master's feed is
//! written to a file, prod's job account reads it in a step at a time, and a
//! person commits each step before the next is drafted.
//!
//! What it must not do is most of this: nothing before an admin's first
//! migration, nothing while a draft is open, nothing again that a person turned
//! down, nothing over prod's own edit, and no approval or commit of its own.
//!
//! Runs only when `EDITOR_TEST_DATABASE_URL` (master) and
//! `EDITOR_TEST_PROD_DATABASE_URL` (prod) are both set, local, and different.
//! Uses its own feed and accounts and removes its rows first.

use gtfs_routes_service::editor::{
    auth::{self, Ctx},
    crypto,
    migration::{self, ImportOpts},
    migration_job::{self, Imported, Outcome},
    service, EditorSettings, EditorState,
};
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

const FEED: &str = "editor_migration_job_test_feed";
const JOB: &str = "job@editor-migration-job-test.invalid";
const ADMIN: &str = "admin@editor-migration-job-test.invalid";
const PERSON: &str = "person@editor-migration-job-test.invalid";
const SCOPES: &str = "stops,routes,stages";

async fn pool_of(var: &str) -> Option<PgPool> {
    let Ok(url) = std::env::var(var) else {
        eprintln!("{var} not set; skipping");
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

async fn run(pool: &PgPool, sql: &str) {
    sqlx::query(sql)
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn text(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .unwrap_or_default()
}

async fn clear(pool: &PgPool) {
    for t in [
        "gtfs_migration_import",
        "gtfs_change_set",
        "gtfs_route_stage",
        "gtfs_stage_stop",
        "gtfs_stage",
        "gtfs_route",
        "gtfs_stop",
        "gtfs_editor_feed_access",
        "gtfs_feed",
    ] {
        run(pool, &format!("DELETE FROM {t} WHERE gtfs_id = '{FEED}'")).await;
    }
}

/// The same feed on both sides, served from its stages.
async fn seed(pool: &PgPool) {
    clear(pool).await;
    for q in [
        format!("INSERT INTO gtfs_feed (gtfs_id, display_name, use_stages) VALUES ('{FEED}', 'Migration job test', true)"),
        format!("INSERT INTO gtfs_stop (gtfs_id, stop_id, stop_code, name, lat, lon) \
                 SELECT '{FEED}', c, c, 'STOP ' || c, 13.0 + ascii(c) * 0.001, 80.2 FROM unnest(ARRAY['A','B','C','D']) c"),
        format!("INSERT INTO gtfs_stage (gtfs_id, stage_id, direction, name) \
                 SELECT '{FEED}', 'stg_' || lower(c), 'up', 'STAGE ' || c FROM unnest(ARRAY['A','B','C']) c"),
        format!("INSERT INTO gtfs_stage_stop (gtfs_id, stage_id, direction, position, stop_id, stop_type) \
                 SELECT '{FEED}', 'stg_' || lower(c), 'up', 1, c, 'NEW STOP' FROM unnest(ARRAY['A','B','C']) c"),
        format!("INSERT INTO gtfs_route (gtfs_id, route_id, short_name, long_name, agency_id) VALUES ('{FEED}', '1', '1', 'A To C', 'AG')"),
        format!("INSERT INTO gtfs_route_stage (gtfs_id, route_id, position, stage_id, direction, stage_no) VALUES \
                 ('{FEED}', '1', 1, 'stg_a', 'up', 1), ('{FEED}', '1', 2, 'stg_c', 'up', 2)"),
        format!("INSERT INTO gtfs_editor_user (email, role) VALUES ('{JOB}', 'viewer'), ('{ADMIN}', 'admin'), ('{PERSON}', 'viewer') \
                 ON CONFLICT DO NOTHING"),
        format!("UPDATE gtfs_editor_user SET status = 'active' WHERE email IN ('{JOB}', '{ADMIN}', '{PERSON}')"),
        format!("INSERT INTO gtfs_editor_feed_access (user_id, gtfs_id, role) \
                 SELECT user_id, '{FEED}', 'approver' FROM gtfs_editor_user WHERE email = '{PERSON}'"),
    ] {
        run(pool, &q).await;
    }
}

fn state(pool: &PgPool, is_master: bool) -> EditorState {
    use base64::Engine;
    let mut st = EditorState::build(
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
    .unwrap();
    st.is_master = is_master;
    st
}

async fn ctx(st: &EditorState, email: &str) -> Ctx {
    Ctx {
        user: auth::user_for_email(st, email).await.unwrap().unwrap(),
    }
}

/// Master's feed after an edit, as its job would write it.
async fn master_file(st: &EditorState, edit: &str) -> Vec<u8> {
    run(&st.pool, edit).await;
    run(
        &st.pool,
        &format!("UPDATE gtfs_feed SET version = version + 1 WHERE gtfs_id = '{FEED}'"),
    )
    .await;
    migration_job::export(st, JOB, FEED, SCOPES, None)
        .await
        .unwrap()
        .1
        .expect("a file")
}

async fn read_in(st: &EditorState, file: &[u8]) -> Imported {
    migration_job::import(st, JOB, FEED, file).await.unwrap()
}

/// The person approves and commits the one draft of `r`.
async fn ship(st: &EditorState, r: &Imported) {
    let person = ctx(st, PERSON).await;
    assert_eq!(r.drafts.len(), 1, "{r:?}");
    let id = r.drafts[0].change_set_id;
    service::review(st, &person, id, true, None, false)
        .await
        .unwrap();
    service::commit(st, &person, id).await.unwrap();
}

/// An edit of prod's own, made and committed by people.
async fn prod_edit(st: &EditorState, stop: &str, name: &str) {
    let (admin, person) = (ctx(st, ADMIN).await, ctx(st, PERSON).await);
    let set = service::create_set(st, &admin, FEED, "prod's own", None)
        .await
        .unwrap();
    let id: Uuid = set["change_set_id"].as_str().unwrap().parse().unwrap();
    let change = serde_json::from_value(serde_json::json!({
        "entity": "stop", "op": "update", "entity_key": stop, "after": {"name": name}}))
    .unwrap();
    service::add_change(st, &admin, id, change).await.unwrap();
    service::submit(st, &admin, id).await.unwrap();
    service::review(st, &person, id, true, None, false)
        .await
        .unwrap();
    service::commit(st, &person, id).await.unwrap();
}

async fn stop_name(pool: &PgPool, id: &str) -> String {
    text(
        pool,
        &format!("SELECT name FROM gtfs_stop WHERE gtfs_id = '{FEED}' AND stop_id = '{id}'"),
    )
    .await
}

async fn count(pool: &PgPool, what: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {what} AND gtfs_id = '{FEED}'"
    ))
    .fetch_one(pool)
    .await
    .unwrap()
}

#[actix_web::test]
async fn the_job_carries_master_to_prod_and_a_person_commits_each_step() {
    let (Some(mpool), Some(ppool)) = (
        pool_of("EDITOR_TEST_DATABASE_URL").await,
        pool_of("EDITOR_TEST_PROD_DATABASE_URL").await,
    ) else {
        return;
    };
    assert_ne!(
        std::env::var("EDITOR_TEST_DATABASE_URL").unwrap(),
        std::env::var("EDITOR_TEST_PROD_DATABASE_URL").unwrap(),
        "master and prod are two databases"
    );
    seed(&mpool).await;
    seed(&ppool).await;
    let (master, prod) = (state(&mpool, true), state(&ppool, false));
    let code = |e: gtfs_routes_service::editor::error::EditorError| e.code;

    // ======================================================== the file
    let first = master_file(
        &master,
        &format!(
            "UPDATE gtfs_stop SET name = 'STOP B NEW' WHERE gtfs_id = '{FEED}' AND stop_id = 'B'"
        ),
    )
    .await;
    let (told, file) = migration_job::export(&master, JOB, FEED, SCOPES, None)
        .await
        .unwrap();
    let version = told.version.unwrap();
    assert!(told.written && file.is_some());
    let (told, file) = migration_job::export(&master, JOB, FEED, SCOPES, Some(version))
        .await
        .unwrap();
    assert!(
        !told.written && file.is_none(),
        "the job has this version: {told:?}"
    );
    assert!(
        migration_job::export(&master, JOB, FEED, SCOPES, Some(version - 1))
            .await
            .unwrap()
            .1
            .is_some()
    );
    // each side does only its own half
    let e = migration_job::export(&prod, JOB, FEED, SCOPES, None).await;
    assert_eq!(code(e.unwrap_err()), "not_master");
    let e = migration_job::import(&master, JOB, FEED, &first).await;
    assert_eq!(code(e.unwrap_err()), "import_on_master");
    // the account is still no admin where the server asks for one
    let job = ctx(&master, JOB).await;
    let scopes = migration::parse_scopes(Some(SCOPES)).unwrap();
    let e = migration::export_feed(&master, &job, FEED, &scopes).await;
    assert_eq!(code(e.map(|_| ()).unwrap_err()), "role_required");

    // ======================================================== an admin's first one comes before
    let e = migration_job::import(&prod, JOB, FEED, &first).await;
    assert_eq!(code(e.unwrap_err()), "since_version_required");
    assert_eq!(count(&ppool, "gtfs_change_set WHERE true").await, 0);
    let since: i64 = sqlx::query_scalar(&format!(
        "SELECT version FROM gtfs_feed WHERE gtfs_id = '{FEED}'"
    ))
    .fetch_one(&ppool)
    .await
    .unwrap();
    let admin = ctx(&prod, ADMIN).await;
    let opts = ImportOpts {
        since_version: Some(since),
        ..ImportOpts::default()
    };
    let by_hand = migration::import(&ppool, false, &admin, FEED, &first, &opts)
        .await
        .unwrap();
    let by_hand = by_hand.change_sets[0].change_set_id.unwrap();

    // while it is open, the job waits, however often it runs
    for _ in 0..2 {
        let r = read_in(&prod, &first).await;
        assert_eq!(r.outcome, Some(Outcome::Waiting), "{r:?}");
        assert_eq!(r.drafts[0].change_set_id, by_hand);
        assert_eq!(r.drafts[0].status, "draft", "not the job's to submit");
        assert_eq!(r.drafts[0].changes, 1);
        assert!(r.drafts[0].created_at.is_some());
    }
    assert_eq!(count(&ppool, "gtfs_change_set WHERE true").await, 1);
    service::submit(&prod, &admin, by_hand).await.unwrap();
    let r = read_in(&prod, &first).await;
    assert_eq!(r.drafts[0].status, "submitted");
    ship(&prod, &r).await;
    let r = read_in(&prod, &first).await;
    assert_eq!(r.outcome, Some(Outcome::UpToDate), "{r:?}");
    assert_eq!(r.left_out_total, 0);

    // ======================================================== a stop, its stage and a route's stages
    let second = master_file(
        &master,
        &format!(
            "WITH s AS (INSERT INTO gtfs_stop (gtfs_id, stop_id, stop_code, name, lat, lon) \
                        VALUES ('{FEED}', 'N', 'N', 'STOP N', 13.09, 80.2)), \
                  g AS (INSERT INTO gtfs_stage (gtfs_id, stage_id, direction, name) VALUES ('{FEED}', 'stg_n', 'up', 'STAGE N')) \
             UPDATE gtfs_stop SET name = 'STOP D NEW' WHERE gtfs_id = '{FEED}' AND stop_id = 'D'"
        ),
    )
    .await;
    assert_ne!(first, second);
    let second = master_file(
        &master,
        &format!(
            "WITH g AS (INSERT INTO gtfs_stage_stop (gtfs_id, stage_id, direction, position, stop_id, stop_type) \
                        VALUES ('{FEED}', 'stg_n', 'up', 1, 'N', 'NEW STOP')) \
             INSERT INTO gtfs_route_stage (gtfs_id, route_id, position, stage_id, direction, stage_no) \
             VALUES ('{FEED}', '1', 3, 'stg_n', 'up', 3)"
        ),
    )
    .await;
    let live = text(
        &ppool,
        &format!("SELECT version::text FROM gtfs_feed WHERE gtfs_id = '{FEED}'"),
    )
    .await;
    let r = read_in(&prod, &second).await;
    assert_eq!(r.outcome, Some(Outcome::Drafted), "{r:?}");
    assert_eq!(r.drafts[0].status, "submitted", "{r:?}");
    assert!(r.drafts[0].not_submitted.is_none());
    assert!(r.drafts[0].url.ends_with(&format!(
        "/internal/gtfs-editor/ui/#/drafts/{}",
        r.drafts[0].change_set_id
    )));
    assert_eq!(r.next_steps.len(), 2, "stages, then stage lists: {r:?}");
    assert_eq!(stop_name(&ppool, "D").await, "STOP D", "nothing is live");
    assert_eq!(
        text(
            &ppool,
            &format!("SELECT version::text FROM gtfs_feed WHERE gtfs_id = '{FEED}'")
        )
        .await,
        live
    );
    // the job's account cannot approve or commit what it submitted
    let job = ctx(&prod, JOB).await;
    let id = r.drafts[0].change_set_id;
    for own in [false, true] {
        let e = service::review(&prod, &job, id, true, None, own).await;
        assert_eq!(code(e.unwrap_err()), "own_change_set");
    }
    assert!(service::commit(&prod, &job, id).await.is_err());

    // one step after another, each once the one before is committed
    ship(&prod, &r).await;
    assert_eq!(stop_name(&ppool, "D").await, "STOP D NEW");
    let stages = read_in(&prod, &second).await;
    assert!(stages.drafts[0].title.ends_with("Stages"), "{stages:?}");
    assert_eq!(stages.next_steps.len(), 1);

    // ======================================================== turned down
    let admin = ctx(&prod, ADMIN).await;
    service::discard(&prod, &admin, stages.drafts[0].change_set_id)
        .await
        .unwrap();
    let before = count(&ppool, "gtfs_change_set WHERE true").await;
    for _ in 0..2 {
        let r = read_in(&prod, &second).await;
        assert_eq!(r.outcome, Some(Outcome::TurnedDown), "{r:?}");
        assert!(r.drafts.is_empty());
    }
    assert_eq!(count(&ppool, "gtfs_change_set WHERE true").await, before);

    // prod moves by an edit of its own: worth another look, and the edit is kept
    prod_edit(&prod, "C", "PROD C").await;
    let r = read_in(&prod, &second).await;
    assert_eq!(r.outcome, Some(Outcome::Drafted), "{r:?}");
    ship(&prod, &r).await;
    let r = read_in(&prod, &second).await;
    assert_eq!(r.outcome, Some(Outcome::Drafted), "{r:?}");
    assert!(r.next_steps.is_empty(), "the last step: {r:?}");
    assert_eq!(
        r.left_out.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
        ["stop:C"],
        "{r:?}"
    );
    assert!(!r.left_out[0].why.is_empty() && r.left_out[0].what != Value::Null);
    assert!(!r.left_out[0].new, "the run before told it: {r:?}");
    ship(&prod, &r).await;
    assert_eq!(
        text(
            &ppool,
            &format!(
                "SELECT string_agg(stage_id, ',' ORDER BY position) FROM gtfs_route_stage \
                 WHERE gtfs_id = '{FEED}' AND route_id = '1'"
            )
        )
        .await,
        "stg_a,stg_c,stg_n"
    );
    let r = read_in(&prod, &second).await;
    assert_eq!(r.outcome, Some(Outcome::UpToDate), "{r:?}");
    assert_eq!((r.left_out_total, r.left_out[0].new), (1, false), "{r:?}");
    assert_eq!(stop_name(&ppool, "C").await, "PROD C");

    // then nothing is compared, or written, until a side moves
    let audited = count(&ppool, "gtfs_audit_log WHERE action = 'migration_checked'").await;
    for _ in 0..2 {
        let r = read_in(&prod, &second).await;
        assert_eq!(r.outcome, Some(Outcome::Unchanged), "{r:?}");
    }
    assert_eq!(
        count(&ppool, "gtfs_audit_log WHERE action = 'migration_checked'").await,
        audited
    );

    // a change of master's that meets prod's own edit is told once as new
    prod_edit(&prod, "A", "PROD A").await;
    let r = read_in(&prod, &second).await;
    assert_eq!(r.outcome, Some(Outcome::UpToDate), "{r:?}");
    let new: Vec<&str> = r
        .left_out
        .iter()
        .filter(|l| l.new)
        .map(|l| l.id.as_str())
        .collect();
    assert_eq!((r.left_out_total, new), (2, vec!["stop:A"]), "{r:?}");

    // ======================================================== files it must not read in
    let e = migration_job::import(&prod, JOB, FEED, &first).await;
    assert_eq!(code(e.unwrap_err()), "older_file");
    let e = migration_job::import(&prod, JOB, FEED, b"not a zip").await;
    assert_eq!(code(e.unwrap_err()), "invalid_migration");
    let e = migration_job::import(&prod, JOB, "another_feed", &second).await;
    assert_eq!(code(e.unwrap_err()), "feed_mismatch");
    let e = migration_job::import(&prod, "nobody@example.invalid", FEED, &second).await;
    assert_eq!(code(e.unwrap_err()), "author_missing");

    clear(&mpool).await;
    clear(&ppool).await;
}
