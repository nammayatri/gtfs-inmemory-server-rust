//! HTTP handlers: parse, authorize, call the service, shape the response.

use super::auth::{self, Object, Role};
use super::bulk;
use super::context;
use super::crypto::{self, TotpCheck};
use super::error::{EditorError, EditorResult};
use super::feed_io;
use super::feed_lock;
use super::geofence;
use super::gps_line::{self, GpsFailure};
use super::gps_polyline_sync;
use super::import_jobs;
use super::position_reviews;
use super::proposals;
use super::records;
use super::route_copy;
use super::route_issues;
use super::served;
use super::service::{self as svc, Page, StopQuery};
use super::stage_reviews;
use super::stages;
use super::trips;
use super::validation::valid_lat_lon;
use super::variants;
use super::webhooks;
use super::EditorState;
use crate::environment::AppState;
use crate::gtfs::write as gtfs_write;
use crate::services::osrm;
use actix_web::cookie::{time::Duration as CookieDuration, Cookie, SameSite};
use actix_web::error::{JsonPayloadError, PathError, QueryPayloadError};
use actix_web::http::StatusCode;
use actix_web::{web, HttpRequest, HttpResponse};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

type Data = web::Data<EditorState>;

pub fn json_error(err: JsonPayloadError, _req: &HttpRequest) -> actix_web::Error {
    EditorError::bad_request("invalid_json", format!("request body is not valid: {err}")).into()
}

pub fn query_error(err: QueryPayloadError, _req: &HttpRequest) -> actix_web::Error {
    EditorError::bad_request("invalid_query", format!("query string is not valid: {err}")).into()
}

pub fn path_error(err: PathError, _req: &HttpRequest) -> actix_web::Error {
    EditorError::bad_request("invalid_path", format!("path is not valid: {err}")).into()
}

pub async fn not_found() -> EditorResult<HttpResponse> {
    Err(EditorError::not_found(
        "endpoint_not_found",
        "no such editor endpoint",
    ))
}

fn ok(v: serde_json::Value) -> EditorResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(v))
}

// ---------------------------------------------------------------- auth

fn session_cookie(token: String, hours: i64) -> Cookie<'static> {
    Cookie::build(auth::SESSION_COOKIE, token)
        .path("/")
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Strict)
        .max_age(CookieDuration::hours(hours))
        .finish()
}

fn client_ip(req: &HttpRequest) -> Option<String> {
    let addr = req.peer_addr()?;
    Some(addr.ip().to_string())
}

async fn start_session(
    req: &HttpRequest,
    st: &EditorState,
    user: &auth::User,
) -> EditorResult<(String, chrono::DateTime<chrono::Utc>)> {
    let token = crypto::random_token();
    sqlx::query("DELETE FROM gtfs_editor_session WHERE expires_at < now() - interval '1 day'")
        .execute(&st.pool)
        .await?;
    let expires_at: chrono::DateTime<chrono::Utc> = sqlx::query(
        "INSERT INTO gtfs_editor_session (token_hash, user_id, expires_at, mfa_verified_at, last_seen_at, client_ip, user_agent) \
         VALUES ($1, $2, now() + make_interval(hours => $3), now(), now(), $4::inet, $5) RETURNING expires_at",
    )
    .bind(crypto::sha256(token.as_bytes()))
    .bind(user.user_id)
    .bind(st.session_hours as i32)
    .bind(client_ip(req))
    .bind(
        req.headers()
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.chars().take(300).collect::<String>()),
    )
    .fetch_one(&st.pool)
    .await?
    .try_get("expires_at")?;
    Ok((token, expires_at))
}

pub async fn me(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    let user = auth::active_user(&req, &st).await?;
    let session = user.totp_enabled && auth::session_user(&req, &st, &user).await?;
    let locked = auth::lockout_seconds(&st, user.user_id).await?;
    let feeds = svc::my_feeds(&st, &user).await?;
    ok(json!({
        "user_id": user.user_id,
        "email": user.email,
        "display_name": user.display_name,
        "role": user.role,
        "is_admin": user.is_admin(),
        "feeds": feeds,
        "status": user.status,
        "totp_enabled": user.totp_enabled,
        "session": session,
        "sign_in_locked_seconds": locked,
        // which side of a migration this editor is (section 23)
        "environment": if st.is_master { "master" } else { "prod" },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeBody {
    code: String,
}

fn locked_error(seconds: i64) -> EditorError {
    EditorError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "locked",
        format!(
            "too many wrong codes; try again in {} minute(s)",
            (seconds + 59) / 60
        ),
    )
    .with_details(json!({"retry_after_seconds": seconds}))
}

pub async fn totp_enroll(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    let user = auth::active_user(&req, &st).await?;
    if user.totp_enabled {
        return Err(EditorError::conflict(
            "totp_already_enabled",
            "an authenticator is already set up; ask an admin to reset it",
        ));
    }
    let secret = crypto::random_bytes(20);
    let sealed = st.secrets.seal(&secret, user.user_id.as_bytes());
    let n = sqlx::query(
        "UPDATE gtfs_editor_user SET totp_secret_enc = $2, totp_last_step = NULL \
         WHERE user_id = $1 AND NOT totp_enabled",
    )
    .bind(user.user_id)
    .bind(sealed)
    .execute(&st.pool)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(EditorError::conflict(
            "totp_already_enabled",
            "an authenticator is already set up",
        ));
    }
    auth::audit(
        &st.pool,
        Some(user.user_id),
        Some(&user.email),
        "totp_enroll_started",
        None,
        None,
        json!({}),
    )
    .await?;
    let b32 = crypto::base32_encode(&secret);
    let issuer = "GTFS Editor";
    let uri = format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits=6&period=30",
        urlencoding::encode(issuer),
        urlencoding::encode(&user.email),
        b32,
        urlencoding::encode(issuer),
    );
    ok(json!({"otpauth_uri": uri, "secret_base32": b32}))
}

fn open_secret(st: &EditorState, user: &auth::User) -> EditorResult<Vec<u8>> {
    let sealed = user.totp_secret_enc.as_ref().ok_or_else(|| {
        EditorError::conflict("totp_not_enrolled", "start authenticator setup first")
    })?;
    st.secrets
        .open(sealed, user.user_id.as_bytes())
        .ok_or_else(|| {
            EditorError::internal(
                "the stored authenticator secret cannot be read; ask an admin to reset it",
            )
        })
}

/// Record a wrong or replayed code; returns how many tries are left before
/// sign-in locks.
async fn record_failure(st: &EditorState, user: &auth::User, reason: &str) -> EditorResult<i64> {
    auth::audit(
        &st.pool,
        Some(user.user_id),
        Some(&user.email),
        "totp_failed",
        None,
        None,
        json!({"reason": reason}),
    )
    .await?;
    let failed = auth::failed_codes(st, user.user_id).await?;
    Ok((auth::MAX_FAILED_CODES - failed).max(0))
}

fn invalid_code(attempts_left: i64) -> EditorError {
    EditorError::unauthorized(
        "invalid_code",
        "that code is not right; check the time on your phone",
    )
    .with_details(json!({"attempts_left": attempts_left}))
}

fn code_reused(attempts_left: i64) -> EditorError {
    EditorError::unauthorized(
        "code_reused",
        "that code was already used; wait for the next one",
    )
    .with_details(json!({"attempts_left": attempts_left}))
}

pub async fn totp_confirm(
    req: HttpRequest,
    st: Data,
    body: web::Json<CodeBody>,
) -> EditorResult<HttpResponse> {
    let user = auth::active_user(&req, &st).await?;
    if user.totp_enabled {
        return Err(EditorError::conflict(
            "totp_already_enabled",
            "an authenticator is already set up",
        ));
    }
    if let Some(s) = auth::lockout_seconds(&st, user.user_id).await? {
        return Err(locked_error(s));
    }
    let secret = open_secret(&st, &user)?;
    let now = chrono::Utc::now().timestamp() as u64;
    let TotpCheck::Valid(step) = crypto::totp_check(&secret, &body.code, now, None) else {
        let left = record_failure(&st, &user, "invalid").await?;
        return Err(invalid_code(left));
    };
    let updated = sqlx::query(
        "UPDATE gtfs_editor_user SET totp_enabled = true, totp_last_step = $2, last_login_at = now() \
         WHERE user_id = $1 AND NOT totp_enabled RETURNING user_id",
    )
    .bind(user.user_id)
    .bind(step)
    .fetch_optional(&st.pool)
    .await?;
    if updated.is_none() {
        return Err(EditorError::conflict(
            "totp_already_enabled",
            "an authenticator is already set up",
        ));
    }
    let (token, expires_at) = start_session(&req, &st, &user).await?;
    auth::audit(
        &st.pool,
        Some(user.user_id),
        Some(&user.email),
        "totp_confirmed",
        None,
        None,
        json!({}),
    )
    .await?;
    Ok(HttpResponse::Ok()
        .cookie(session_cookie(token, st.session_hours))
        .json(json!({"totp_enabled": true, "expires_at": expires_at})))
}

/// Check a code from `user`'s authenticator and use it up: within the lockout,
/// at a step newer than any used before - two pods racing one code cannot both
/// win - and a wrong or replayed code counted toward the lockout. `sign_in`
/// also stamps `last_login_at`. Returns the step the code was for.
async fn use_code(
    st: &EditorState,
    user: &auth::User,
    code: &str,
    sign_in: bool,
) -> EditorResult<i64> {
    if let Some(s) = auth::lockout_seconds(st, user.user_id).await? {
        return Err(locked_error(s));
    }
    let secret = open_secret(st, user)?;
    let now = chrono::Utc::now().timestamp() as u64;
    match crypto::totp_check(&secret, code, now, user.totp_last_step) {
        TotpCheck::Valid(step) => {
            let won = sqlx::query(if sign_in {
                "UPDATE gtfs_editor_user SET totp_last_step = $2, last_login_at = now() \
                 WHERE user_id = $1 AND (totp_last_step IS NULL OR totp_last_step < $2) RETURNING user_id"
            } else {
                "UPDATE gtfs_editor_user SET totp_last_step = $2 \
                 WHERE user_id = $1 AND (totp_last_step IS NULL OR totp_last_step < $2) RETURNING user_id"
            })
            .bind(user.user_id)
            .bind(step)
            .fetch_optional(&st.pool)
            .await?;
            if won.is_none() {
                let left = record_failure(st, user, "reused").await?;
                return Err(code_reused(left));
            }
            Ok(step)
        }
        TotpCheck::Reused => {
            let left = record_failure(st, user, "reused").await?;
            Err(code_reused(left))
        }
        TotpCheck::Invalid => {
            let left = record_failure(st, user, "invalid").await?;
            Err(invalid_code(left))
        }
    }
}

pub async fn session_create(
    req: HttpRequest,
    st: Data,
    body: web::Json<CodeBody>,
) -> EditorResult<HttpResponse> {
    let user = auth::active_user(&req, &st).await?;
    if !user.totp_enabled {
        return Err(EditorError::unauthorized(
            "totp_enrollment_required",
            "set up your authenticator app first",
        ));
    }
    use_code(&st, &user, &body.code, true).await?;
    let (token, expires_at) = start_session(&req, &st, &user).await?;
    auth::audit(
        &st.pool,
        Some(user.user_id),
        Some(&user.email),
        "session_created",
        None,
        None,
        json!({}),
    )
    .await?;
    Ok(HttpResponse::Ok()
        .cookie(session_cookie(token, st.session_hours))
        .json(json!({"expires_at": expires_at})))
}

pub async fn session_delete(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    auth::identity(&req)?;
    if let Some(c) = req.cookie(auth::SESSION_COOKIE) {
        sqlx::query("DELETE FROM gtfs_editor_session WHERE token_hash = $1")
            .bind(crypto::sha256(c.value().as_bytes()))
            .execute(&st.pool)
            .await?;
    }
    let mut gone = session_cookie(String::new(), 1);
    gone.make_removal();
    Ok(HttpResponse::NoContent().cookie(gone).finish())
}

// ---------------------------------------------------------------- reads

/// The GTFS reference as data (section 18): every file and field, what each
/// may hold, what it points at and where the editor keeps it. The dashboard
/// builds its file list and forms from this.
pub async fn gtfs_spec(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    auth::signed_in(&req, &st).await?;
    ok(crate::gtfs::spec::spec_json())
}

pub async fn feeds(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    let ctx = auth::signed_in(&req, &st).await?;
    ok(svc::feeds(&st, &ctx).await?)
}

// ---------------------------------------------------------------- GTFS files (section 18)

#[derive(Deserialize)]
pub struct FilesQuery {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

/// The record file `file` names (`pathways.txt` or `pathways`); a file the
/// editor keeps in tables of its own is read through its own endpoints.
fn record_file(file: &str) -> EditorResult<&'static crate::gtfs::spec::FileSpec> {
    let fspec = crate::gtfs::spec::file(file).ok_or_else(|| {
        EditorError::not_found(
            "file_not_found",
            format!("{file} is not a file of the GTFS reference"),
        )
    })?;
    if fspec.table().is_none() {
        return Err(EditorError::bad_request(
            "not_a_record_file",
            format!(
                "{} is kept in the editor's own tables: read it through /stops, /routes, /routes/{{id}}/trips or /services",
                fspec.name
            ),
        ));
    }
    Ok(fspec)
}

/// Every file of the reference, with how many rows the feed has in each.
pub async fn files(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(records::list_files(&mut conn, &path).await?)
}

/// A record file's rows, paged, `q` matching any of their text.
pub async fn file_rows(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
    q: web::Query<FilesQuery>,
) -> EditorResult<HttpResponse> {
    let (g, file) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let fspec = record_file(&file)?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    let mut conn = st.pool.acquire().await?;
    ok(records::list_records(&mut conn, &g, fspec, q.q.as_deref(), &page).await?)
}

/// One record, with what points at it.
pub async fn file_row(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, file, key) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let fspec = record_file(&file)?;
    let mut conn = st.pool.acquire().await?;
    ok(records::record_detail(&mut conn, &g, fspec, &key).await?)
}

/// A record file's rows with a draft applied.
pub async fn change_set_preview_file(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
    q: web::Query<FilesQuery>,
) -> EditorResult<HttpResponse> {
    let (id, file) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    let fspec = record_file(&file)?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    ok(svc::preview_records(&st, &ctx, id, fspec, q.q.as_deref(), &page).await?)
}

#[derive(Deserialize)]
pub struct GtfsZipQuery {
    /// `published`: the zip the feed publishes, without its inactive routes.
    /// Otherwise everything the tables hold, an inactive route marked
    /// `route_active = 0`, which a reload takes back as it was (section 18.17).
    #[serde(rename = "as")]
    form: Option<String>,
}

/// A feed's whole GTFS as a zip, from the tables (section 18).
pub async fn feed_gtfs_zip(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<GtfsZipQuery>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let published = match q.form.as_deref() {
        None | Some("full") => false,
        Some("published") => true,
        Some(other) => {
            return Err(EditorError::bad_request(
                "invalid_query",
                format!("as is full or published, not {other:?}"),
            ))
        }
    };
    let mut conn = st.pool.acquire().await?;
    let (mut m, findings) = feed_io::load_model(&mut conn, &g).await?;
    let left_out = if published {
        feed_io::published(&mut m).len()
    } else {
        0
    };
    // the lines drawn in the editor, as the routes' shapes (section 32)
    let lines = feed_io::with_route_lines(&mut conn, &g, &mut m).await?;
    let bytes = gtfs_write::zip_bytes(&gtfs_write::to_raw(&m))
        .map_err(|e| EditorError::new(StatusCode::INTERNAL_SERVER_ERROR, "export_failed", e))?;
    let name = if published {
        format!("{g}.published.gtfs.zip")
    } else {
        format!("{g}.gtfs.zip")
    };
    Ok(HttpResponse::Ok()
        .content_type("application/zip")
        .insert_header((
            "Content-Disposition",
            format!("attachment; filename=\"{name}\""),
        ))
        // values the tables hold that the reference does not accept, left out
        .insert_header(("X-Export-Findings", findings.len().to_string()))
        // inactive routes the published zip leaves out
        .insert_header(("X-Inactive-Routes-Left-Out", left_out.to_string()))
        // routes whose map line drawn in the editor is now their shape
        .insert_header(("X-Map-Lines-As-Shapes", lines.routes.to_string()))
        .body(bytes))
}

/// What the feed breaks of the GTFS reference as it stands (section 18): the
/// report its zip would get, counted by kind.
pub async fn feed_validation(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    let (mut m, mut findings) = feed_io::load_model(&mut conn, &g).await?;
    feed_io::with_route_lines(&mut conn, &g, &mut m).await?;
    let today = chrono::Utc::now().date_naive().to_string();
    findings.extend(crate::gtfs::validate::validate(&m, &today));
    ok(json!({
        "gtfs_id": g,
        "today": today,
        "counts": m.counts(),
        "report": crate::gtfs::validate::summarise(&findings, 20),
    }))
}

#[derive(Deserialize)]
pub struct ImportQuery {
    /// `true` writes a seed; anything else is a dry run.
    pub seed: Option<bool>,
    /// `drafts`: bring the zip into a feed that has rows, through change sets
    /// (section 18); `seed` (the default): load a feed that has none.
    pub mode: Option<String>,
    /// mode `drafts`: `false` writes the change sets; a dry run otherwise.
    pub dry_run: Option<bool>,
    /// mode `drafts`: the files it may write, comma separated.
    pub files: Option<String>,
    /// mode `drafts`: `true` updates the routes too - their `routes.txt`
    /// fields and map lines (section 32) - besides the files.
    pub routes: Option<bool>,
    /// `true`: answer at once with a job to poll (section 18.15).
    pub background: Option<bool>,
}

/// Load a feed that has no rows yet from its GTFS zip, the request's body
/// (section 18). Admin only: it writes a whole feed without a draft, which is
/// allowed only while there is nothing a draft could have been based on. With
/// `mode=drafts` it instead drafts change sets that bring the zip into a feed
/// that has rows, for review like any other.
pub async fn feed_import(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<ImportQuery>,
    body: web::Bytes,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    let ctx = auth::require_admin(&req, &st).await?;
    let background = q.background.unwrap_or(false);
    match q.mode.as_deref() {
        None | Some("seed") => {}
        Some("drafts") => {
            let opts = super::draft_import::DraftImport {
                files: q
                    .files
                    .as_deref()
                    .map(|f| f.split(',').map(str::to_string).collect()),
                with_routes: q.routes.unwrap_or(false),
                dry_run: q.dry_run.unwrap_or(true),
                user_id: ctx.user.user_id,
                email: ctx.user.email.clone(),
                exclude_routes: Default::default(),
                exclude_records: Default::default(),
                whole_feed: false,
                title: None,
            };
            if !background {
                let report =
                    super::draft_import::draft_import(&st.pool, &body, Some(&g), &opts).await?;
                return ok(json!(report));
            }
            let dry_run = opts.dry_run;
            let job_g = g.clone();
            let work: import_jobs::Work = Box::new(move |pool| {
                Box::pin(async move {
                    let report =
                        super::draft_import::draft_import(&pool, &body, Some(&job_g), &opts)
                            .await?;
                    Ok(json!(report))
                })
            });
            let job_id = import_jobs::start(
                &st.pool,
                Some(&g),
                "drafts",
                dry_run,
                ctx.user.user_id,
                work,
            )
            .await?;
            return accepted(job_id);
        }
        Some(other) => {
            return Err(EditorError::bad_request(
                "invalid_mode",
                format!("mode {other:?} is not seed or drafts"),
            ))
        }
    }
    let dry_run = !q.seed.unwrap_or(false);
    seed_import(&st, &ctx, body, Some(g), dry_run, background).await
}

fn importer(ctx: &auth::Ctx) -> feed_io::Importer {
    feed_io::Importer {
        user_id: Some(ctx.user.user_id),
        email: Some(ctx.user.email.clone()),
        label: ctx.user.email.clone(),
    }
}

/// A seed of feed `g` (the feed the zip names when `None`): its report, or with
/// `background` a job that will have it (section 18.15).
async fn seed_import(
    st: &Data,
    ctx: &auth::Ctx,
    body: web::Bytes,
    g: Option<String>,
    dry_run: bool,
    background: bool,
) -> EditorResult<HttpResponse> {
    let who = importer(ctx);
    if !background {
        let report = feed_io::import_zip(&st.pool, &body, g.as_deref(), dry_run, &who).await?;
        return ok(json!(report));
    }
    let job_g = g.clone();
    let work: import_jobs::Work = Box::new(move |pool| {
        Box::pin(async move {
            let report = feed_io::import_zip(&pool, &body, job_g.as_deref(), dry_run, &who).await?;
            Ok(json!(report))
        })
    });
    let job_id = import_jobs::start(
        &st.pool,
        g.as_deref(),
        "seed",
        dry_run,
        ctx.user.user_id,
        work,
    )
    .await?;
    accepted(job_id)
}

/// `202`: the import runs in the background as job `job_id`.
fn accepted(job_id: Uuid) -> EditorResult<HttpResponse> {
    Ok(HttpResponse::Accepted().json(json!({"job_id": job_id, "status": "running"})))
}

// ---------------------------------------------------------------- migrations (section 23)

fn download(file: super::migration::ExportFile) -> HttpResponse {
    HttpResponse::Ok()
        .content_type("application/zip")
        .insert_header((
            "Content-Disposition",
            format!("attachment; filename=\"{}\"", file.name),
        ))
        .body(file.bytes)
}

/// A committed draft as a migration file, for prod to read in. Admin.
pub async fn change_set_migration(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    let file = super::migration::export_change_set(&st, &ctx, path.into_inner()).await?;
    Ok(download(file))
}

#[derive(Deserialize)]
pub struct MigrationExportQuery {
    /// Comma separated, of stops, routes, stages and timetables; all if none.
    pub scopes: Option<String>,
}

/// The whole feed as a migration file, for prod to read in. Admin.
pub async fn feed_migration(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<MigrationExportQuery>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    let ctx = auth::require_admin(&req, &st).await?;
    let scopes = super::migration::parse_scopes(q.scopes.as_deref())?;
    let file = super::migration::export_feed(&st, &ctx, &g, &scopes).await?;
    Ok(download(file))
}

#[derive(Deserialize)]
pub struct MigrationImportQuery {
    /// `false` drafts; a dry run otherwise.
    pub dry_run: Option<bool>,
    /// A full migration: from which prod version on prod's changes are its own.
    pub since_version: Option<i64>,
    /// Conflicts to take master's side of, by id, comma separated; `all` for
    /// every one.
    pub take: Option<String>,
    /// `true`: answer at once with a job to poll (section 18.15).
    pub background: Option<bool>,
}

/// Read a migration file from master into feed `g` (the body): its report, and
/// with `dry_run=false` the prod drafts it makes. Never on master. One draft's
/// file is an editor's of the feed, as a draft made by hand is; the whole
/// feed's an admin's (`migration::import` says which once it has the file).
pub async fn migration_import(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<MigrationImportQuery>,
    body: web::Bytes,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let take: Vec<String> = q
        .take
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let opts = super::migration::ImportOpts {
        dry_run: q.dry_run.unwrap_or(true),
        since_version: q.since_version,
        take_all: take.iter().any(|t| t == "all"),
        take: take.into_iter().collect(),
    };
    let is_master = st.is_master;
    if !q.background.unwrap_or(false) {
        let report = super::migration::import(&st.pool, is_master, &ctx, &g, &body, &opts).await?;
        return ok(json!(report));
    }
    let (user_id, dry_run, job_g) = (ctx.user.user_id, opts.dry_run, g.clone());
    let work: import_jobs::Work = Box::new(move |pool| {
        Box::pin(async move {
            let report =
                super::migration::import(&pool, is_master, &ctx, &job_g, &body, &opts).await?;
            Ok(json!(report))
        })
    });
    let job_id =
        import_jobs::start(&st.pool, Some(&g), "migration", dry_run, user_id, work).await?;
    accepted(job_id)
}

/// The migrations read into feed `g`, newest first. Editor of the feed: who
/// may read a file in sees what was read in before.
pub async fn migration_imports(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Editor).await?;
    ok(super::migration::list_imports(&st.pool, &ctx, &g).await?)
}

/// The header a reload's authenticator code comes in: the body is the zip.
pub const CODE_HEADER: &str = "x-editor-code";
/// How long a checked reload waits for its second confirmation.
const RELOAD_CONFIRM_MINUTES: i64 = 10;
const RELOAD_AAD: &[u8] = b"gtfs-editor feed reload";

/// What the first of a reload's two confirmations checked, sealed with the
/// editor's key so only this server can have made it. The second confirmation
/// brings it back with the same zip and a newer code.
#[derive(Serialize, Deserialize)]
struct ReloadTicket {
    gtfs_id: String,
    user_id: Uuid,
    zip_sha256: String,
    /// The feed's version when it was checked: anything committed since
    /// makes the check stale.
    version: i64,
    /// The step of the first code: the second must be newer.
    step: i64,
    expires_at: i64,
}

impl ReloadTicket {
    fn seal(&self, st: &EditorState) -> String {
        let plain = serde_json::to_vec(self).expect("a ticket serialises");
        URL_SAFE_NO_PAD.encode(st.secrets.seal(&plain, RELOAD_AAD))
    }

    fn open(st: &EditorState, token: &str) -> EditorResult<Self> {
        URL_SAFE_NO_PAD
            .decode(token.trim())
            .ok()
            .and_then(|sealed| st.secrets.open(&sealed, RELOAD_AAD))
            .and_then(|plain| serde_json::from_slice(&plain).ok())
            .ok_or_else(|| {
                EditorError::bad_request(
                    "invalid_confirm_token",
                    "this confirmation is not one the editor gave; check the zip again",
                )
            })
    }
}

#[derive(Deserialize)]
pub struct ReloadQuery {
    /// The token the check answered with: present, this is the reload itself.
    pub confirm: Option<String>,
    /// `true`: answer at once with a job to poll (section 18.15).
    pub background: Option<bool>,
}

/// Reload feed `g` fresh from a GTFS zip, the request's body (section 18.16):
/// every row of its GTFS tables is deleted and the zip loaded in their place.
/// Admin only, and confirmed twice with the authenticator, each time with a
/// code in [`CODE_HEADER`]:
///
/// 1. without `confirm`, the zip is checked: the whole reload runs and is
///    rolled back. When it would load, the report carries `confirm_token`,
///    good for [`RELOAD_CONFIRM_MINUTES`] for this admin, this feed, this zip
///    and the feed as it is now;
/// 2. with `confirm`, the same zip and a newer code - the first is used up -
///    reload the feed, audited `reload`.
pub async fn feed_reload(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<ReloadQuery>,
    body: web::Bytes,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    let ctx = auth::require_admin(&req, &st).await?;
    let code = req
        .headers()
        .get(CODE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if code.is_empty() {
        return Err(EditorError::bad_request(
            "code_required",
            "a reload is confirmed with a code from your authenticator app",
        ));
    }
    let version: Option<i64> =
        sqlx::query_scalar("SELECT version FROM gtfs_feed WHERE gtfs_id = $1")
            .bind(&g)
            .fetch_optional(&st.pool)
            .await?;
    let Some(version) = version else {
        return Err(EditorError::not_found(
            "feed_not_found",
            format!("there is no feed {g} to reload; make it from its zip as a new feed"),
        ));
    };
    let zip_sha256 = crypto::sha256_hex(&body);
    let now = chrono::Utc::now().timestamp();
    let (dry_run, expect, confirm) = match q.confirm.as_deref() {
        // 1 of 2: the check
        None => {
            let step = use_code(&st, &ctx.user, code, false).await?;
            let ticket = ReloadTicket {
                gtfs_id: g.clone(),
                user_id: ctx.user.user_id,
                zip_sha256: zip_sha256.clone(),
                version,
                step,
                expires_at: now + RELOAD_CONFIRM_MINUTES * 60,
            };
            (true, None, Some((ticket.seal(&st), ticket.expires_at)))
        }
        // 2 of 2: the reload
        Some(token) => {
            let t = ReloadTicket::open(&st, token)?;
            if t.user_id != ctx.user.user_id || t.gtfs_id != g {
                return Err(EditorError::forbidden(
                    "invalid_confirm_token",
                    format!("this confirmation was not given to you for feed {g}"),
                ));
            }
            if now > t.expires_at {
                return Err(EditorError::conflict(
                    "confirm_expired",
                    format!(
                        "the check was more than {RELOAD_CONFIRM_MINUTES} minutes ago; check the zip again"
                    ),
                ));
            }
            if t.zip_sha256 != zip_sha256 {
                return Err(EditorError::conflict(
                    "zip_changed",
                    "this is not the zip that was checked; check it again",
                ));
            }
            if t.version != version {
                return Err(EditorError::conflict(
                    "feed_changed",
                    format!(
                        "feed {g} changed since the reload was checked (version {} then, {version} now); check it again",
                        t.version
                    ),
                ));
            }
            // a newer code than the first: the replay guard has used that one up
            use_code(&st, &ctx.user, code, false).await?;
            (false, Some(t.version), None)
        }
    };
    let who = importer(&ctx);
    let job_g = g.clone();
    let work: import_jobs::Work = Box::new(move |pool| {
        Box::pin(async move {
            let report = feed_io::reload_zip(&pool, &body, &job_g, dry_run, &who, expect).await?;
            let loads = report.errors == 0 && report.round_trip.is_empty();
            let mut out = json!(report);
            if let (true, Some((token, expires_at))) = (loads, confirm) {
                out["confirm_token"] = json!(token);
                out["confirm_expires_at"] =
                    json!(chrono::DateTime::from_timestamp(expires_at, 0).map(|t| t.to_rfc3339()));
            }
            Ok(out)
        })
    });
    if !q.background.unwrap_or(false) {
        return ok(work(st.pool.clone()).await?);
    }
    let job_id =
        import_jobs::start(&st.pool, Some(&g), "seed", dry_run, ctx.user.user_id, work).await?;
    accepted(job_id)
}

/// An import running in the background (section 18.15): whether it is still
/// running, and its report once done or its error once failed. An admin reads
/// any; anyone else only a job they started, on a feed they still edit (an
/// editor reading in a draft from master, section 23). Someone else's job is
/// the same 404 as no job, so a job id says nothing to whoever guesses it.
pub async fn import_job(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::signed_in(&req, &st).await?;
    let job_id = path.into_inner();
    if !ctx.is_admin() {
        let theirs = match import_jobs::owner(&st.pool, job_id).await? {
            Some((Some(by), Some(g))) => {
                by == ctx.user.user_id && ctx.require_feed_role(&g, Role::Editor).is_ok()
            }
            _ => false,
        };
        if !theirs {
            return Err(EditorError::not_found(
                "job_not_found",
                format!("no job {job_id}"),
            ));
        }
    }
    ok(import_jobs::get(&st.pool, job_id).await?)
}

#[derive(Deserialize)]
pub struct FeedCreateQuery {
    /// For a zip whose feed_info.txt names no feed_id.
    pub gtfs_id: Option<String>,
    /// `true` makes the feed; anything else is a dry run.
    pub seed: Option<bool>,
    /// `true`: answer at once with a job to poll (section 18.15).
    pub background: Option<bool>,
}

/// A new feed from its GTFS zip, the request's body (section 18.14): the feed
/// the zip's feed_info.txt names (`gtfs_id` for one that names none), made and
/// seeded as `POST /feeds/{g}/import` seeds. Admin only; a feed that already
/// has rows is refused, as the seed refuses it.
pub async fn feed_create(
    req: HttpRequest,
    st: Data,
    q: web::Query<FeedCreateQuery>,
    body: web::Bytes,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    let g = q
        .gtfs_id
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(str::to_string);
    let dry_run = !q.seed.unwrap_or(false);
    seed_import(&st, &ctx, body, g, dry_run, q.background.unwrap_or(false)).await
}

pub async fn feed_config(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(svc::feed_config(&st, &path).await?)
}

#[derive(Deserialize)]
pub struct StopsQuery {
    q: Option<String>,
    bbox: Option<String>,
    station: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

fn parse_bbox(s: &str) -> EditorResult<(f64, f64, f64, f64)> {
    let v: Vec<f64> = s
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|_| {
            EditorError::bad_request("invalid_bbox", "bbox is minLat,minLon,maxLat,maxLon")
        })?;
    match v.as_slice() {
        [a, b, c, d] if a <= c && b <= d => Ok((*a, *b, *c, *d)),
        _ => Err(EditorError::bad_request(
            "invalid_bbox",
            "bbox is minLat,minLon,maxLat,maxLon",
        )),
    }
}

pub async fn stops(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<StopsQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    let query = StopQuery {
        q: q.q.clone(),
        bbox: q.bbox.as_deref().map(parse_bbox).transpose()?,
        station: q.station.clone().filter(|s| !s.is_empty()),
    };
    ok(svc::list_stops(&st, &path, &query, &page).await?)
}

pub async fn stop(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(svc::stop_detail(&mut conn, &g, &id).await?)
}

#[derive(Deserialize)]
pub struct RoutesQuery {
    q: Option<String>,
    /// `false`: only the inactive routes; `true`: only the active ones.
    active: Option<bool>,
    limit: Option<i64>,
    cursor: Option<String>,
    /// The routes as this draft makes the feed (section 34).
    change_set: Option<Uuid>,
}

/// `GET /feeds/{g}/routes`. Each item carries `served`: what GIMS serves
/// passengers for it, from its loaded data (section 35).
pub async fn routes(
    req: HttpRequest,
    st: Data,
    app: Option<web::Data<AppState>>,
    path: web::Path<String>,
    q: web::Query<RoutesQuery>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    let mut out = match q.change_set {
        Some(id) => {
            also_on_set(&st, &ctx, id, Role::Viewer).await?;
            route_copy::list_routes_in_draft(&st, &ctx, id, &path, q.q.as_deref(), q.active, &page)
                .await?
        }
        None => svc::list_routes(&st, &path, q.q.as_deref(), q.active, &page).await?,
    };
    served::add_to_items(app.as_ref().map(|a| a.get_ref()), &path, &mut out).await;
    ok(out)
}

/// `?change_set=` on a read or a write about a route: the draft it is about.
#[derive(Deserialize)]
pub struct DraftQuery {
    change_set: Option<Uuid>,
}

/// `POST /feeds/{g}/routes/{route_id}:clone?change_set=` (section 34): a new
/// route made from this one, as the draft has it, added to the draft. Editor.
pub async fn route_clone(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
    q: web::Query<DraftQuery>,
    body: web::Json<route_copy::CloneRequest>,
) -> EditorResult<HttpResponse> {
    let (g, from) = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let Some(id) = q.change_set else {
        return Err(EditorError::bad_request(
            "change_set_required",
            "a clone is added to a draft: name it with ?change_set=",
        ));
    };
    also_on_set(&st, &ctx, id, Role::Editor).await?;
    let mut out = route_copy::clone_route(&st, &ctx, id, &g, &from, body.into_inner()).await?;
    out["change_set"] = svc::set_detail(&st, &ctx, id).await?;
    Ok(HttpResponse::Created().json(out))
}

/// `GET /feeds/{g}/routes:export?route_ids=&action=&change_set=`.
#[derive(Deserialize)]
pub struct ExportQuery {
    /// Comma separated; none: every live route of the feed.
    route_ids: Option<String>,
    /// `add` (the default) or `update`: what every row of the files says.
    action: Option<String>,
    change_set: Option<Uuid>,
}

/// The body of `POST /feeds/{g}/routes:export`, for more ids than an address
/// holds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportBody {
    #[serde(default)]
    route_ids: Option<Vec<String>>,
    #[serde(default)]
    action: Option<String>,
}

async fn routes_export_run(
    req: &HttpRequest,
    st: &Data,
    g: &str,
    route_ids: Option<Vec<String>>,
    action: Option<&str>,
    change_set: Option<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(req, st, g, Role::Viewer).await?;
    if let Some(id) = change_set {
        also_on_set(st, &ctx, id, Role::Viewer).await?;
    }
    let action = route_copy::ExportAction::parse(action)?;
    let file =
        route_copy::export_routes(st, &ctx, g, route_ids.as_deref(), action, change_set).await?;
    Ok(HttpResponse::Ok()
        .content_type("application/zip")
        .insert_header((
            "Content-Disposition",
            format!("attachment; filename=\"{}\"", file.name),
        ))
        .insert_header(("X-Routes-Exported", file.routes.to_string()))
        .body(file.bytes))
}

/// Routes as a zip of the CSV files the bulk import reads (section 34). Viewer.
pub async fn routes_export(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<ExportQuery>,
) -> EditorResult<HttpResponse> {
    let ids = q.route_ids.as_deref().map(|ids| {
        ids.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    });
    routes_export_run(&req, &st, &path, ids, q.action.as_deref(), q.change_set).await
}

pub async fn routes_export_post(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<DraftQuery>,
    body: web::Json<ExportBody>,
) -> EditorResult<HttpResponse> {
    let b = body.into_inner();
    routes_export_run(
        &req,
        &st,
        &path,
        b.route_ids,
        b.action.as_deref(),
        q.change_set,
    )
    .await
}

/// `GET /feeds/{g}/routes/{route_id}`, with `served` (section 35).
pub async fn route(
    req: HttpRequest,
    st: Data,
    app: Option<web::Data<AppState>>,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    let mut out = svc::route_detail(&mut conn, &g, &id).await?;
    out["served"] = served::route(app.as_ref().map(|a| a.get_ref()), &g, &id).await;
    ok(out)
}

#[derive(Deserialize)]
pub struct StagesQuery {
    q: Option<String>,
    stop_id: Option<String>,
    route_id: Option<String>,
    /// "up" or "down" (section 19)
    direction: Option<String>,
    #[serde(default)]
    unused: bool,
    /// `any`, `none`, or one review reason (section 19.1)
    review: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn stages(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<StagesQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    let query = stages::StageQuery {
        q: q.q.clone(),
        stop_id: q.stop_id.clone(),
        route_id: q.route_id.clone(),
        direction: q.direction.clone(),
        unused: q.unused,
        review: q.review.clone(),
    };
    ok(stages::list_stages(&st, &path, &query, &page).await?)
}

pub async fn stage(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    let key = stages::resolve_key(&mut conn, &g, &id).await?;
    ok(stages::stage_detail(&mut conn, &g, &key).await?)
}

/// Stages going the same way that may be the same place as this one.
pub async fn stage_similar(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    let key = stages::resolve_key(&mut conn, &g, &id).await?;
    ok(stages::similar_stages(&mut conn, &g, &key, None).await?)
}

/// Stages named after themselves with exactly one MTC stage of their name.
pub async fn stage_twins(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(stages::stage_twins(&mut conn, &path).await?)
}

#[derive(Debug, Deserialize)]
pub struct OpenReviewsQuery {
    /// stage keys, comma separated
    stages: Option<String>,
}

/// The open stage reviews and routes to review that stages touch.
pub async fn open_reviews(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<OpenReviewsQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let keys: Vec<stages::StageKey> = q
        .stages
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(stages::StageKey::parse)
        .collect();
    let mut conn = st.pool.acquire().await?;
    ok(stage_reviews::open_about_stages(&mut conn, &path, &keys).await?)
}

pub async fn route_stages(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(stages::route_stages_detail(&mut conn, &g, &id).await?)
}

/// A route's temporary routes, and which one it is running (docs section 19).
pub async fn route_variants(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(variants::route_variants(&mut conn, &g, &id).await?)
}

/// Every route running a temporary route right now: the list that stops one
/// quietly becoming permanent.
/// GET /feeds/{gtfs_id}/unserviceable-stops
pub async fn unserviceable_stops(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    let items = svc::unserviceable_stops(&mut conn, &path).await?;
    ok(serde_json::json!({"items": items}))
}

pub async fn diversions(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    let items = variants::diverted_routes(&mut conn, &path).await?;
    ok(serde_json::json!({"items": items}))
}

pub async fn change_set_preview_route_variants(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let (id, route_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(stages::preview_route_variants(&st, &ctx, id, &route_id).await?)
}

/// What a person cleaning up a stop wants beside it (docs section 9).
pub async fn stop_context(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(context::stop(&mut conn, &g, &id).await?)
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    /// A stop list's stop order (section 16); 1 when left out.
    pub pattern_key: Option<i16>,
}

/// A node's versions (section 26): the committed changes that touched it,
/// newest first, and which of them it can be put back to. Viewer of the feed.
pub async fn node_history(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String, String)>,
    q: web::Query<HistoryQuery>,
) -> EditorResult<HttpResponse> {
    let (g, entity, key) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    ok(super::history::history(&st, &g, &entity, &key, q.pattern_key).await?)
}

/// Put a node back as one of its versions had it (section 26): one change into
/// a draft - the one named, or a new one - that a second person approves and
/// commits like any other. Editor of the feed. `201`.
pub async fn node_rollback(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String, String)>,
    body: web::Json<super::history::RollbackRequest>,
) -> EditorResult<HttpResponse> {
    let (g, entity, key) = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let out = super::history::rollback(&st, &ctx, &g, &entity, &key, body.into_inner()).await?;
    Ok(HttpResponse::Created().json(out))
}

pub async fn route_context(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(context::route(&mut conn, &g, &id).await?)
}

#[derive(Deserialize)]
pub struct PolylineQuery {
    change_set: Option<Uuid>,
    /// `polyline:gps` only: `true` answers at once with a job to poll
    /// (section 17.10), which reads for as long as the cluster needs.
    background: Option<bool>,
}

/// How long a suggestion through the stops may take, all chunks together.
const OSRM_ROUTE_BUDGET: std::time::Duration = std::time::Duration::from_secs(25);

async fn route_for_line(
    st: &EditorState,
    ctx: &auth::Ctx,
    g: &str,
    route_id: &str,
    change_set: Option<Uuid>,
) -> EditorResult<serde_json::Value> {
    match change_set {
        Some(id) => {
            also_on_set(st, ctx, id, Role::Editor).await?;
            svc::preview_route(st, ctx, id, route_id).await
        }
        None => {
            let mut conn = st.pool.acquire().await?;
            svc::route_detail(&mut conn, g, route_id).await
        }
    }
}

/// "KOYAMBEDU (stop ab12, row 7)" - a waypoint as a person finds it.
fn describe_waypoint(w: &svc::Waypoint) -> String {
    let row = w.sequence.map(|q| format!(", row {q}")).unwrap_or_default();
    let id = w.id.as_deref().unwrap_or("?");
    match (w.marker, w.name.as_deref().filter(|n| !n.is_empty())) {
        (true, Some(n)) => format!("the shaping marker {n} ({id}{row})"),
        (true, None) => format!("a shaping marker ({id}{row})"),
        (false, Some(n)) => format!("{n} (stop {id}{row})"),
        (false, None) => format!("stop {id}{row}"),
    }
}

/// The 502 for a road route OSRM would not give, saying why and where.
pub(super) fn osrm_failure(f: &osrm::RouteFailure, waypoints: &[svc::Waypoint]) -> EditorError {
    use osrm::FailReason as R;
    let wp = |i: Option<usize>| i.and_then(|i| waypoints.get(i));
    let (from, to) = match (f.leg, f.waypoint) {
        (Some(l), _) => (wp(Some(l)), wp(Some(l + 1))),
        _ => (None, None),
    };
    let snapped = wp(f.waypoint);
    let why = match (f.reason, snapped, from, to) {
        (R::NoSegment, Some(w), _, _) => format!("there is no road near {}", describe_waypoint(w)),
        (R::NoSegment, None, _, _) => "one of the stops is not near any road".to_string(),
        (R::NoRoute, _, Some(a), Some(b)) => format!(
            "there is no road route from {} to {}",
            describe_waypoint(a),
            describe_waypoint(b)
        ),
        (R::NoRoute, _, _, _) => "there is no road route through them".to_string(),
        (R::Timeout, _, _, _) => "OSRM did not answer in time".to_string(),
        (R::Unreachable, _, _, _) => "OSRM could not be reached".to_string(),
        (R::HttpError, _, _, _) => format!("OSRM refused the request ({})", f.message),
    };
    let id = |w: Option<&svc::Waypoint>| w.and_then(|w| w.id.clone());
    EditorError::new(
        StatusCode::BAD_GATEWAY,
        "osrm_failed",
        format!("OSRM could not route through these stops: {why}"),
    )
    .with_details(json!({
        "reason": f.reason,
        "osrm_code": f.osrm_code,
        "message": f.message,
        "leg": f.leg,
        "from_stop_id": id(from),
        "to_stop_id": id(to),
        "from_sequence": from.and_then(|w| w.sequence),
        "to_sequence": to.and_then(|w| w.sequence),
        "from_name": from.and_then(|w| w.name.clone()),
        "to_name": to.and_then(|w| w.name.clone()),
        "waypoint": f.waypoint,
        "stop_id": id(snapped),
        "sequence": snapped.and_then(|w| w.sequence),
        "stop_name": snapped.and_then(|w| w.name.clone()),
    }))
}

pub async fn polyline_osrm(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
    q: web::Query<PolylineQuery>,
) -> EditorResult<HttpResponse> {
    let (g, route_id) = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let detail = route_for_line(&st, &ctx, &g, &route_id, q.change_set).await?;
    let waypoints = svc::polyline_waypoint_rows(&detail);
    let Some(base) = st.osrm_url.as_deref().filter(|u| !u.is_empty()) else {
        return Err(EditorError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "osrm_unavailable",
            "no OSRM server is configured",
        ));
    };
    let points: Vec<(f64, f64)> = waypoints.iter().map(|w| (w.lat, w.lon)).collect();
    let line = osrm::route_through(&st.http, base, &points, OSRM_ROUTE_BUDGET)
        .await
        .map_err(|f| osrm_failure(&f, &waypoints))?;
    let distance: f64 = line.legs.iter().map(|(d, _)| d).sum();
    ok(json!({
        "route_id": route_id,
        "encoded_polyline": osrm::encode_polyline(&line.points),
        "polyline_source": "osrm",
        "waypoints": points.len(),
        "distance_m": distance.round(),
        "saved": false,
    }))
}

/// `GET /map-tiles` - the dashboard's base map (section 30): which one a person
/// sees first, and the Maps JavaScript API's key and script when Google is
/// configured. Anyone signed in: the key goes no further than the people who
/// use the map. GIMS itself calls nothing.
pub async fn map_tiles(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    auth::signed_in(&req, &st).await?;
    ok(st.map_tiles.describe())
}

/// The points a stretch of a map line is routed through: where the stretch
/// starts and ends on the line, and the points clicked between (section 28).
#[derive(Deserialize)]
pub struct RoadBody {
    points: Vec<LatLon>,
}

#[derive(Deserialize)]
pub struct LatLon {
    lat: f64,
    lon: f64,
}

/// At most one OSRM request: a stretch is its two ends and a few points
/// between, never a whole route (that is `polyline:osrm`).
pub const ROAD_MAX_POINTS: usize = osrm::ROUTE_CHUNK;
const ROAD_BUDGET: std::time::Duration = std::time::Duration::from_secs(12);

/// `POST /feeds/{g}/polyline:road` - a road route through the points given, in
/// order: the dashboard's "Follow the roads" for a stretch of a line edited by
/// hand (section 28). Nothing is read from the feed and nothing is saved; the
/// dashboard splices the answer into its line.
pub async fn polyline_road(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<RoadBody>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let pts = &body.points;
    if pts.len() < 2 || pts.len() > ROAD_MAX_POINTS {
        return Err(EditorError::bad_request(
            "invalid_payload",
            format!(
                "points: between 2 and {ROAD_MAX_POINTS} points, the stretch's start, any points between, its end ({} given)",
                pts.len()
            ),
        ));
    }
    if let Some(i) = pts
        .iter()
        .position(|p| !((-90.0..=90.0).contains(&p.lat) && (-180.0..=180.0).contains(&p.lon)))
    {
        return Err(EditorError::bad_request(
            "invalid_payload",
            format!("points[{i}]: lat is -90 to 90 and lon -180 to 180"),
        ));
    }
    let Some(base) = st.osrm_url.as_deref().filter(|u| !u.is_empty()) else {
        return Err(EditorError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "osrm_unavailable",
            "no OSRM server is configured",
        ));
    };
    let points: Vec<(f64, f64)> = pts.iter().map(|p| (p.lat, p.lon)).collect();
    // named as the person placed them: the start, "point 2", ..., the end
    let waypoints: Vec<svc::Waypoint> = (0..points.len())
        .map(|i| svc::Waypoint {
            lat: points[i].0,
            lon: points[i].1,
            sequence: None,
            id: None,
            name: Some(match i {
                0 => "the start of the stretch".to_string(),
                i if i == points.len() - 1 => "the end of the stretch".to_string(),
                i => format!("point {i} you placed"),
            }),
            marker: true,
        })
        .collect();
    let line = osrm::route_through(&st.http, base, &points, ROAD_BUDGET)
        .await
        .map_err(|f| road_failure(&f, &waypoints))?;
    let distance: f64 = line.legs.iter().map(|(d, _)| d).sum();
    ok(json!({
        "encoded_polyline": osrm::encode_polyline(&line.points),
        "points": points.len(),
        "distance_m": distance.round(),
    }))
}

/// A line to snap to the roads (section 31): the line as it is drawn.
#[derive(Deserialize)]
pub struct SnapBody {
    encoded_polyline: String,
}

/// The most of a line `polyline:snap` takes: a long GPS line, not a feed.
pub const SNAP_MAX_POINTS: usize = 20_000;
const SNAP_MAX_M: f64 = 300_000.0;
const SNAP_BUDGET: std::time::Duration = std::time::Duration::from_secs(25);

/// `POST /feeds/{g}/polyline:snap` - the line given, fitted to the roads it
/// follows with OSRM's map matching: the dashboard's "Snap to the roads" for a
/// line traced by hand (section 31). What OSRM cannot match, or matches onto
/// another road than the one drawn (more than 40 m away), stays as drawn, and
/// the answer says how much was snapped. Nothing is read or saved.
pub async fn polyline_snap(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<SnapBody>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let Some(points) = osrm::decode_polyline(&body.encoded_polyline).filter(|p| p.len() >= 2)
    else {
        return Err(EditorError::bad_request(
            "invalid_polyline",
            "encoded_polyline does not decode to at least two points",
        ));
    };
    let length = osrm::length_m(&points);
    if points.len() > SNAP_MAX_POINTS || length > SNAP_MAX_M {
        return Err(EditorError::bad_request(
            "invalid_polyline",
            format!(
                "a line to snap has at most {SNAP_MAX_POINTS} points and {} km ({} points, {} km given)",
                SNAP_MAX_M / 1000.0,
                points.len(),
                (length / 1000.0).round()
            ),
        ));
    }
    let Some(base) = st.osrm_url.as_deref().filter(|u| !u.is_empty()) else {
        return Err(EditorError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "osrm_unavailable",
            "no OSRM server is configured",
        ));
    };
    // points a click apart: closer samples, and a little more room to a road
    // than a GPS ping gets
    let opts = osrm::MatchOptions {
        step_m: 25.0,
        radius_m: 35.0,
        ..Default::default()
    };
    let m = osrm::match_path(&st.http, Some(base), &points, &opts, SNAP_BUDGET).await;
    ok(json!({
        "encoded_polyline": osrm::encode_polyline(&m.points),
        "quality": m.quality,
        "matched_share": (m.matched_share * 1000.0).round() / 1000.0,
        "kept_as_drawn": m.detours + m.off_path,
        "error": m.error,
    }))
}

/// The 502 for a stretch OSRM would not route: as [`osrm_failure`], but the
/// waypoints are points on a map, not a route's stops.
fn road_failure(f: &osrm::RouteFailure, waypoints: &[svc::Waypoint]) -> EditorError {
    use osrm::FailReason as R;
    let name = |i: Option<usize>| {
        i.and_then(|i| waypoints.get(i))
            .and_then(|w| w.name.clone())
            .unwrap_or_else(|| "a point".to_string())
    };
    let why = match f.reason {
        R::NoSegment => format!("there is no road near {}", name(f.waypoint)),
        R::NoRoute => match f.leg {
            Some(l) => format!(
                "there is no road from {} to {}",
                name(Some(l)),
                name(Some(l + 1))
            ),
            None => "there is no road route through these points".to_string(),
        },
        R::Timeout => "OSRM did not answer in time".to_string(),
        R::Unreachable => "OSRM could not be reached".to_string(),
        R::HttpError => format!("OSRM refused the request ({})", f.message),
    };
    EditorError::new(
        StatusCode::BAD_GATEWAY,
        "osrm_failed",
        format!("OSRM could not route this stretch: {why}"),
    )
    .with_details(json!({
        "reason": f.reason,
        "osrm_code": f.osrm_code,
        "message": f.message,
        "leg": f.leg,
        "waypoint": f.waypoint,
    }))
}

/// A map line from the buses' own GPS (docs section 17): not saved, like the
/// OSRM one - the dashboard adds it to the draft as a `route` change.
pub async fn polyline_gps(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
    q: web::Query<PolylineQuery>,
) -> EditorResult<HttpResponse> {
    let (g, route_id) = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let gps = gps_for(&st, &g)?;
    let detail = route_for_line(&st, &ctx, &g, &route_id, q.change_set).await?;
    let stops = gps_line::served_stops(&detail);
    let short_name = detail["short_name"].as_str().unwrap_or("").to_string();
    if q.background.unwrap_or(false) {
        return gps_line_job(&st, &ctx, gps, g, route_id, short_name, stops).await;
    }
    let asked = gps_line::RouteQuery {
        gtfs_id: &g,
        route_id: &route_id,
        short_name: &short_name,
        stops: &stops,
    };
    match gps.suggest(st.osrm_url.as_deref(), asked).await {
        Ok(v) => ok(v),
        Err(f) => Err(gps_error(f, &route_id)),
    }
}

pub async fn gps_polyline_sync(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    let g = path.into_inner();
    auth::require_admin(&req, &st).await?;
    let Some(settings) = st.gps_polyline_sync.clone() else {
        return Err(EditorError::bad_request(
            "gps_polyline_sync_off",
            "the weekly GPS polyline sync is not configured",
        ));
    };
    if !settings.feeds.contains(&g) {
        return Err(EditorError::bad_request(
            "gps_polyline_sync_feed",
            format!("the weekly GPS polyline sync does not cover {g}"),
        ));
    }
    let state = st.into_inner();
    actix_web::rt::spawn(async move {
        let run =
            gps_polyline_sync::run_once(&state, &settings, &g, gps_polyline_sync::Trigger::Manual);
        match run.await {
            Ok(outcome) => tracing::info!("gps polyline sync {g} (manual): {outcome:?}"),
            Err(e) => tracing::error!("gps polyline sync {g} (manual): {e:?}"),
        }
    });
    Ok(HttpResponse::Accepted().json(json!({"started": true})))
}

/// A map line from GPS as a background job (section 17.10): `202 {job_id}` at
/// once, and the suggestion read with [`gps_line::background_budget`] - minutes,
/// not the request's 25 s - its answer, or the error it would have answered,
/// written to `gtfs_import_job` for [`gps_job`]. It runs on this worker's
/// runtime, where the GPS reader's connections live.
async fn gps_line_job(
    st: &Data,
    ctx: &auth::Ctx,
    gps: std::sync::Arc<gps_line::GpsLine>,
    g: String,
    route_id: String,
    short_name: String,
    stops: Vec<gps_line::Stop>,
) -> EditorResult<HttpResponse> {
    let job_id =
        import_jobs::record(&st.pool, Some(&g), "gps_line", true, ctx.user.user_id).await?;
    let pool = st.pool.clone();
    let osrm = st.osrm_url.clone();
    actix_web::rt::spawn(async move {
        let started = std::time::Instant::now();
        let asked = gps_line::RouteQuery {
            gtfs_id: &g,
            route_id: &route_id,
            short_name: &short_name,
            stops: &stops,
        };
        let outcome = gps
            .suggest_within(osrm.as_deref(), asked, gps_line::background_budget())
            .await
            .map_err(|f| gps_error(f, &short_name));
        let evidence = outcome
            .as_ref()
            .map_or_else(|e| e.details.clone(), |v| v["evidence"].clone());
        tracing::info!(
            tag = "[GTFS EDITOR GPS]",
            job = %job_id,
            feed = %g,
            route = %route_id,
            outcome = outcome.as_ref().err().map_or("line", |e| e.code),
            seconds = started.elapsed().as_secs(),
            days_read = %evidence["days_read"],
            stopped = %evidence["stopped"],
            read_seconds = %evidence["read_seconds"],
        );
        if let Err(e) = import_jobs::finish(&pool, job_id, outcome).await {
            tracing::error!(tag = "[GTFS EDITOR GPS]", job = %job_id, "its outcome was not recorded: {e}");
        }
    });
    accepted(job_id)
}

/// A map line from GPS being read in the background (section 17.10):
/// `running`, `done` with the line as `polyline:gps` answers it, `failed` with
/// the error it would have answered, or `lost`. Any editor of the feed.
pub async fn gps_job(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, Uuid)>,
) -> EditorResult<HttpResponse> {
    let (g, job_id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Editor).await?;
    let job = import_jobs::get(&st.pool, job_id).await?;
    if job["kind"] != "gps_line" || job["gtfs_id"] != g.as_str() {
        return Err(EditorError::not_found(
            "job_not_found",
            format!("no map line job {job_id} for feed {g}"),
        ));
    }
    ok(job)
}

#[derive(Deserialize)]
pub struct GpsTripsQuery {
    /// `YYYY-MM-DD`, an Indian service day; today when left out.
    date: Option<String>,
}

/// The trips the buses made along a route on one day, from their GPS (docs
/// section 17.8): every run that passed its live stops in order, with when,
/// which bus and its line. Reads only; nothing is saved.
pub async fn route_gps_trips(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
    q: web::Query<GpsTripsQuery>,
) -> EditorResult<HttpResponse> {
    let (g, route_id) = path.into_inner();
    let ctx = auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let gps = gps_for(&st, &g)?;
    let today = gps_line::service_today();
    let earliest = today - chrono::Duration::days(gps_line::TRIPS_LOOKBACK_DAYS - 1);
    let date = match q.date.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        None => today,
        Some(d) => chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").map_err(|_| {
            EditorError::bad_request("invalid_date", format!("{d:?} is not a date (YYYY-MM-DD)"))
        })?,
    };
    if date > today || date < earliest {
        return Err(EditorError::bad_request(
            "invalid_date",
            format!("the trips of a day from {earliest} to {today} can be read"),
        ));
    }
    let detail = route_for_line(&st, &ctx, &g, &route_id, None).await?;
    let stops = gps_line::served_stops(&detail);
    let short_name = detail["short_name"].as_str().unwrap_or("").to_string();
    let asked = gps_line::RouteQuery {
        gtfs_id: &g,
        route_id: &route_id,
        short_name: &short_name,
        stops: &stops,
    };
    match gps.trips_on(asked, date).await {
        Ok(v) => ok(v),
        Err(f) => Err(gps_error(f, &route_id)),
    }
}

/// The feed's GPS reader, or why there is none.
fn gps_for(st: &Data, g: &str) -> EditorResult<std::sync::Arc<gps_line::GpsLine>> {
    let unavailable =
        |why: String| EditorError::new(StatusCode::SERVICE_UNAVAILABLE, "gps_unavailable", why);
    let Some(gps) = st.gps_line.clone() else {
        return Err(unavailable(
            "map lines from GPS are not set up on this server".into(),
        ));
    };
    if !gps.serves(g) {
        return Err(unavailable(format!("there are no GPS pings for feed {g}")));
    }
    Ok(gps)
}

/// What a reading of the GPS that gave nothing answers.
fn gps_error(failure: GpsFailure, route_id: &str) -> EditorError {
    match failure {
        GpsFailure::BadRouteId => EditorError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "gps_bad_route_id",
            "this route's id cannot be used to find its buses",
        ),
        GpsFailure::NotEnoughStops(n) => EditorError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "gps_not_enough_stops",
            format!("the route has {n} stop(s) with a position; a line from GPS needs two"),
        )
        .with_details(json!({"stops": n})),
        GpsFailure::NotEnoughRuns(counts) => {
            let used = counts["runs_used"].as_u64().unwrap_or(0);
            let seen = counts["runs_seen"].as_u64().unwrap_or(0);
            let need = counts["min_runs"].as_u64().unwrap_or(0);
            let days = counts["days_read"].as_u64().unwrap_or(0);
            let mut message = format!(
                "in the last {days} day(s) {used} of {seen} bus runs on route id {} passed its \
                 stops in order; a line needs at least {need}",
                route_id.trim()
            );
            if counts["stopped"] == "budget" {
                message.push_str(
                    ". Reading stopped at its time limit before every day was read; the GPS store may be slow",
                );
            }
            EditorError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "gps_not_enough_runs",
                message,
            )
            .with_details(counts)
        }
        GpsFailure::Timeout => EditorError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "gps_timeout",
            "reading the GPS pings took too long; try again in a minute",
        ),
        GpsFailure::Query(why) => {
            tracing::error!(tag = "[GTFS EDITOR GPS]", error = %why);
            EditorError::new(
                StatusCode::BAD_GATEWAY,
                "gps_query_failed",
                format!("the GPS pings could not be read: {why}"),
            )
        }
        GpsFailure::Internal(why) => {
            tracing::error!(tag = "[GTFS EDITOR GPS]", error = %why);
            EditorError::internal("the GPS query was refused")
        }
    }
}

#[derive(Deserialize)]
pub struct AuditQuery {
    change_set: Option<Uuid>,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn audit(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<AuditQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    ok(svc::audit_list(&st, &path, q.change_set, &page).await?)
}

// ---------------------------------------------------------------- drafts

#[derive(Deserialize)]
pub struct SetsQuery {
    status: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn change_sets(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<SetsQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    ok(svc::list_sets(
        &st,
        &path,
        q.status.as_deref().filter(|s| !s.is_empty()),
        &page,
    )
    .await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewSet {
    title: String,
    #[serde(default)]
    description: Option<String>,
}

pub async fn change_set_create(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<NewSet>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(&req, &st, &path, Role::Editor).await?;
    let set = svc::create_set(&st, &ctx, &path, &body.title, body.description.as_deref()).await?;
    Ok(HttpResponse::Created().json(set))
}

/// A change set's changes come a page at a time (section 16.5, "Big drafts").
#[derive(Deserialize)]
pub struct ChangesQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn change_set(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    q: web::Query<ChangesQuery>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Viewer).await?;
    let first = q.cursor.as_deref().is_none_or(str::is_empty);
    let page = Page::parse(
        Some(q.limit.unwrap_or(svc::CHANGES_PAGE)),
        q.cursor.as_deref(),
    )?;
    ok(svc::set_detail_page(&st, &ctx, *path, &page, first).await?)
}

/// `replay=false` on a single-change write (section 22): answer with the ids
/// alone instead of the set's first page. That page replays the whole draft
/// under the feed's lock, so a script adding changes one at a time paid for
/// every change already in the draft on every call.
#[derive(Deserialize)]
pub struct ChangeWriteQuery {
    replay: Option<bool>,
}

impl ChangeWriteQuery {
    fn replay(&self) -> bool {
        self.replay.unwrap_or(true)
    }
}

pub async fn change_add(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    q: web::Query<ChangeWriteQuery>,
    body: web::Json<svc::NewChange>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Editor).await?;
    let change_id = svc::add_change(&st, &ctx, *path, body.into_inner()).await?;
    if !q.replay() {
        return Ok(
            HttpResponse::Created().json(json!({"change_set_id": *path, "change_id": change_id}))
        );
    }
    let mut detail = svc::set_detail(&st, &ctx, *path).await?;
    detail["change_id"] = json!(change_id);
    Ok(HttpResponse::Created().json(detail))
}

pub async fn change_update(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, i64)>,
    q: web::Query<ChangeWriteQuery>,
    body: web::Json<svc::ChangeUpdate>,
) -> EditorResult<HttpResponse> {
    let (id, change_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Editor).await?;
    svc::update_change(&st, &ctx, id, change_id, body.into_inner()).await?;
    if !q.replay() {
        return ok(json!({"change_set_id": id, "change_id": change_id}));
    }
    ok(svc::set_detail(&st, &ctx, id).await?)
}

pub async fn change_delete(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, i64)>,
    q: web::Query<ChangeWriteQuery>,
) -> EditorResult<HttpResponse> {
    let (id, change_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Editor).await?;
    svc::delete_change(&st, &ctx, id, change_id).await?;
    if !q.replay() {
        return ok(json!({"change_set_id": id, "removed_change_id": change_id}));
    }
    ok(svc::set_detail(&st, &ctx, id).await?)
}

pub async fn change_set_preview_route(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let (id, route_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(svc::preview_route(&st, &ctx, id, &route_id).await?)
}

pub async fn change_set_preview_stage(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let (id, stage_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(stages::preview_stage(&st, &ctx, id, &stage_id).await?)
}

pub async fn change_set_preview_stage_similar(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let (id, stage_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(stages::preview_stage_similar(&st, &ctx, id, &stage_id).await?)
}

#[derive(Debug, Deserialize)]
pub struct MergeCheckQuery {
    /// the stage to keep
    into: String,
}

/// What merging a stage into another would do, with the draft applied.
pub async fn change_set_preview_stage_merge(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
    q: web::Query<MergeCheckQuery>,
) -> EditorResult<HttpResponse> {
    let (id, stage_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(stages::preview_stage_merge(&st, &ctx, id, &stage_id, &q.into).await?)
}

pub async fn change_set_preview_route_stages(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let (id, route_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(stages::preview_route_stages(&st, &ctx, id, &route_id).await?)
}

pub async fn submit(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Editor).await?;
    svc::submit(&st, &ctx, *path).await?;
    ok(svc::set_detail(&st, &ctx, *path).await?)
}

pub async fn reopen(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Editor).await?;
    svc::reopen(&st, &ctx, *path).await?;
    ok(svc::set_detail(&st, &ctx, *path).await?)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ReviewBody {
    #[serde(default)]
    comment: Option<String>,
    /// Approve only: an admin approving a set they submitted says so here.
    #[serde(default)]
    self_approve: bool,
}

pub async fn approve(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    body: Option<web::Json<ReviewBody>>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Approver).await?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();
    svc::review(
        &st,
        &ctx,
        *path,
        true,
        body.comment.as_deref(),
        body.self_approve,
    )
    .await?;
    ok(svc::set_detail(&st, &ctx, *path).await?)
}

pub async fn reject(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    body: web::Json<ReviewBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Approver).await?;
    svc::review(&st, &ctx, *path, false, body.comment.as_deref(), false).await?;
    ok(svc::set_detail(&st, &ctx, *path).await?)
}

pub async fn commit(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Approver).await?;
    ok(svc::commit(&st, &ctx, *path).await?)
}

/// Several drafts of one feed at once: `POST /feeds/{g}/change-sets/submit`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchSubmitBody {
    change_set_ids: Vec<Uuid>,
}

pub async fn change_sets_submit(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<BatchSubmitBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(&req, &st, &path, Role::Editor).await?;
    ok(svc::submit_many(&st, &ctx, &path, &body.into_inner().change_set_ids).await?)
}

/// Several drafts of one feed at once: `POST /feeds/{g}/change-sets/approve`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchApproveBody {
    change_set_ids: Vec<Uuid>,
    #[serde(default)]
    comment: Option<String>,
    /// An admin approving the sets among these that they submitted says so here.
    #[serde(default)]
    self_approve: bool,
}

pub async fn change_sets_approve(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<BatchApproveBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(&req, &st, &path, Role::Approver).await?;
    let b = body.into_inner();
    ok(svc::approve_many(
        &st,
        &ctx,
        &path,
        &b.change_set_ids,
        b.comment.as_deref(),
        b.self_approve,
    )
    .await?)
}

/// `POST /feeds/{g}/change-sets/commit`: the sets go live as one feed version.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCommitBody {
    change_set_ids: Vec<Uuid>,
    /// Approve the submitted sets first, in the same transaction.
    #[serde(default)]
    approve: bool,
    #[serde(default)]
    self_approve: bool,
}

pub async fn change_sets_commit(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<BatchCommitBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(&req, &st, &path, Role::Approver).await?;
    let b = body.into_inner();
    ok(svc::commit_many(
        &st,
        &ctx,
        &path,
        &b.change_set_ids,
        b.approve,
        b.self_approve,
    )
    .await?)
}

pub async fn discard(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Editor).await?;
    svc::discard(&st, &ctx, *path).await?;
    ok(svc::set_detail(&st, &ctx, *path).await?)
}

pub async fn bulk_import(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    body: web::Json<bulk::BulkRequest>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(*path), Role::Editor).await?;
    ok(bulk::run(&st, &ctx, *path, body.into_inner()).await?)
}

// ---------------------------------------------------------------- timetable (section 16)

/// A route's other stop orders read like its stop list: the route detail with
/// pattern `k`'s rows.
pub async fn route_pattern(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String, i16)>,
) -> EditorResult<HttpResponse> {
    let (g, id, pattern) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(svc::route_pattern_detail(&mut conn, &g, &id, pattern).await?)
}

pub async fn route_trips(
    req: HttpRequest,
    st: Data,
    path: web::Path<(String, String)>,
) -> EditorResult<HttpResponse> {
    let (g, id) = path.into_inner();
    auth::require_feed(&req, &st, &g, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(trips::route_trips_detail(&mut conn, &g, &id).await?)
}

pub async fn services(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(trips::list_services(&mut conn, &path).await?)
}

pub async fn geofences(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(geofence::list_geofences(&mut conn, &path).await?)
}

pub async fn change_set_preview_pattern(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String, i16)>,
) -> EditorResult<HttpResponse> {
    let (id, route_id, pattern) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(svc::preview_route_as(
        &st,
        &ctx,
        id,
        &route_id,
        svc::RoutePreview::Pattern(pattern),
    )
    .await?)
}

pub async fn change_set_preview_trips(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let (id, route_id) = path.into_inner();
    let ctx = auth::require_object(&req, &st, Object::ChangeSet(id), Role::Viewer).await?;
    ok(svc::preview_route_as(&st, &ctx, id, &route_id, svc::RoutePreview::Trips).await?)
}

// ---------------------------------------------------------------- station proposals

/// The query of a review list: station proposals and position reviews.
#[derive(Deserialize)]
pub struct ProposalsQuery {
    status: Option<String>,
    bbox: Option<String>,
    q: Option<String>,
    /// position reviews only: what the advisory tool suggests (section 8.2)
    auto_fix: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

impl ProposalsQuery {
    fn filters(&self) -> EditorResult<proposals::ListQuery> {
        Ok(proposals::ListQuery {
            status: self.status.clone(),
            bbox: self
                .bbox
                .as_deref()
                .filter(|b| !b.is_empty())
                .map(parse_bbox)
                .transpose()?,
            q: self.q.clone(),
        })
    }
}

pub async fn station_proposals(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<ProposalsQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    ok(proposals::list(&st, &path, &q.filters()?, &page).await?)
}

pub async fn station_proposal_summary(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(proposals::summary(&st, &path).await?)
}

pub async fn station_proposal(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    auth::require_object(&req, &st, Object::StationProposal(*path), Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(proposals::detail(&mut conn, *path).await?)
}

pub async fn station_proposal_approve(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: web::Json<proposals::ApproveBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::StationProposal(*path), Role::Editor).await?;
    also_on_set(&st, &ctx, body.change_set_id, Role::Editor).await?;
    ok(proposals::approve(&st, &ctx, *path, body.into_inner()).await?)
}

pub async fn station_proposals_approve(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<proposals::BulkApproveBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_feed(&req, &st, &path, Role::Editor).await?;
    also_on_set(&st, &ctx, body.change_set_id, Role::Editor).await?;
    ok(proposals::approve_many(&st, &ctx, &path, body.into_inner()).await?)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct NoteBody {
    #[serde(default)]
    note: Option<String>,
}

pub async fn station_proposal_reject(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: Option<web::Json<NoteBody>>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::StationProposal(*path), Role::Editor).await?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();
    ok(proposals::reject(&st, &ctx, *path, body.note.as_deref()).await?)
}

pub async fn station_proposal_reopen(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::StationProposal(*path), Role::Editor).await?;
    ok(proposals::reopen(&st, &ctx, *path).await?)
}

// ---------------------------------------------------------------- position reviews

pub async fn position_reviews(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<ProposalsQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    ok(position_reviews::list(&st, &path, &q.filters()?, q.auto_fix.as_deref(), &page).await?)
}

pub async fn position_review_summary(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(position_reviews::summary(&st, &path).await?)
}

/// `lat` and `lon` ask what detour a point would give, over the routes in
/// `route_ids` (a comma list) or over every route. `stop_id` asks instead what
/// merging the reviewed stop into that stop would give, and what the merge's
/// validation says - on top of draft `change_set`, when given.
#[derive(Deserialize)]
pub struct ReviewDetailQuery {
    lat: Option<f64>,
    lon: Option<f64>,
    route_ids: Option<String>,
    stop_id: Option<String>,
    change_set: Option<Uuid>,
}

pub async fn position_review(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    q: web::Query<ReviewDetailQuery>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::PositionReview(*path), Role::Viewer).await?;
    if let Some(id) = q.change_set {
        also_on_set(&st, &ctx, id, Role::Viewer).await?;
    }
    let route_ids = q.route_ids.as_deref().map(|ids| {
        ids.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    });
    let into = q
        .stop_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let what_if = match (q.lat, q.lon, into) {
        (None, None, Some(stop_id)) if route_ids.is_none() => {
            Some(position_reviews::WhatIf::MergeInto {
                stop_id: stop_id.to_string(),
                change_set: q.change_set,
            })
        }
        (_, _, Some(_)) => {
            return Err(EditorError::bad_request(
                "invalid_query",
                "stop_id asks about a merge and is sent without lat, lon or route_ids",
            ))
        }
        (None, None, None) if route_ids.is_none() && q.change_set.is_none() => None,
        (Some(lat), Some(lon), None)
            if valid_lat_lon(lat, lon) && (lat, lon) != (0.0, 0.0) && q.change_set.is_none() =>
        {
            Some(position_reviews::WhatIf::Point {
                at: (lat, lon),
                route_ids,
            })
        }
        _ => return Err(EditorError::bad_request(
            "invalid_position",
            "lat and lon are sent together, with route_ids if any, and must be a valid position",
        )),
    };
    // a what-if merge replays the draft in a transaction: retried like every
    // other replay should that transaction hit a serialization failure
    let detail = feed_lock::retry_transient(|| async {
        let mut conn = st.pool.acquire().await?;
        position_reviews::detail(&mut conn, *path, what_if.as_ref(), &ctx.user.email).await
    })
    .await?;
    ok(detail)
}

// ------------------------------------------------------------- stage reviews

/// The stage review list's query: the proposal filters plus `reason`.
#[derive(Deserialize)]
pub struct StageReviewsQuery {
    status: Option<String>,
    q: Option<String>,
    /// one of stage_reviews::REASONS (section 19.1)
    reason: Option<String>,
    /// `settle` (every reason but agreed) or `verify` (agreed only)
    side: Option<String>,
    /// only the reviews changing at least this many stop calls
    min_impact: Option<i32>,
    /// `stage` groups the list one row per stage id, its directions inside
    group: Option<String>,
    /// only the ones closed as fixed naming a draft that was then discarded
    /// or rejected
    lost: Option<bool>,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn stage_reviews(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<StageReviewsQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    let filters = proposals::ListQuery {
        status: q.status.clone(),
        bbox: None,
        q: q.q.clone(),
    };
    let side = stage_reviews::parse_side(q.side.as_deref())?;
    if matches!(q.group.as_deref(), Some("stage") | Some("name")) {
        return ok(stage_reviews::list_by_stage(
            &st,
            &path,
            &filters,
            q.reason.as_deref(),
            side,
            q.min_impact,
            q.lost.unwrap_or(false),
            &page,
        )
        .await?);
    }
    ok(stage_reviews::list(
        &st,
        &path,
        &filters,
        q.reason.as_deref(),
        side,
        q.min_impact,
        q.lost.unwrap_or(false),
        &page,
    )
    .await?)
}

pub async fn stage_review_summary(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(stage_reviews::summary(&st, &path).await?)
}

pub async fn stage_review(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    auth::require_object(&req, &st, Object::StageReview(*path), Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(stage_reviews::detail(&mut conn, *path).await?)
}

pub async fn stage_review_close(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: web::Json<stage_reviews::CloseBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::StageReview(*path), Role::Editor).await?;
    ok(stage_reviews::close(&st, &ctx, *path, &body).await?)
}

pub async fn stage_review_reopen(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::StageReview(*path), Role::Editor).await?;
    ok(stage_reviews::reopen(&st, &ctx, *path).await?)
}

// ------------------------------------------------------- routes to review

/// The route-issue list's query: the proposal filters plus `issue`.
#[derive(Deserialize)]
pub struct RouteIssuesQuery {
    status: Option<String>,
    q: Option<String>,
    /// one of route_issues::ISSUES (section 19.2)
    issue: Option<String>,
    /// only the ones closed as fixed naming a draft that was then discarded
    /// or rejected
    lost: Option<bool>,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub async fn route_issues(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<RouteIssuesQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    let page = Page::parse(q.limit, q.cursor.as_deref())?;
    let filters = proposals::ListQuery {
        status: q.status.clone(),
        bbox: None,
        q: q.q.clone(),
    };
    ok(route_issues::list(
        &st,
        &path,
        &filters,
        q.issue.as_deref(),
        q.lost.unwrap_or(false),
        &page,
    )
    .await?)
}

pub async fn route_issue_summary(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(route_issues::summary(&st, &path).await?)
}

pub async fn route_issue(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    auth::require_object(&req, &st, Object::RouteIssue(*path), Role::Viewer).await?;
    let mut conn = st.pool.acquire().await?;
    ok(route_issues::detail(&mut conn, *path).await?)
}

pub async fn route_issue_close(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: web::Json<route_issues::CloseBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::RouteIssue(*path), Role::Editor).await?;
    ok(route_issues::close(&st, &ctx, *path, &body).await?)
}

pub async fn route_issue_reopen(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::RouteIssue(*path), Role::Editor).await?;
    ok(route_issues::reopen(&st, &ctx, *path).await?)
}

pub async fn position_review_move(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: web::Json<position_reviews::MoveBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::PositionReview(*path), Role::Editor).await?;
    also_on_set(&st, &ctx, body.change_set_id, Role::Editor).await?;
    ok(position_reviews::move_stop(&st, &ctx, *path, body.into_inner()).await?)
}

pub async fn position_review_split(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: web::Json<position_reviews::SplitBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::PositionReview(*path), Role::Editor).await?;
    also_on_set(&st, &ctx, body.change_set_id, Role::Editor).await?;
    ok(position_reviews::split(&st, &ctx, *path, body.into_inner()).await?)
}

pub async fn position_review_merge(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: web::Json<position_reviews::MergeBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::PositionReview(*path), Role::Editor).await?;
    also_on_set(&st, &ctx, body.change_set_id, Role::Editor).await?;
    ok(position_reviews::merge(&st, &ctx, *path, body.into_inner()).await?)
}

pub async fn position_review_confirm(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
    body: Option<web::Json<NoteBody>>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::PositionReview(*path), Role::Editor).await?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();
    ok(position_reviews::confirm(&st, &ctx, *path, body.note.as_deref()).await?)
}

pub async fn position_review_reopen(
    req: HttpRequest,
    st: Data,
    path: web::Path<i64>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::PositionReview(*path), Role::Editor).await?;
    ok(position_reviews::reopen(&st, &ctx, *path).await?)
}

// ---------------------------------------------------------------- admin

pub async fn users(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    auth::require_admin(&req, &st).await?;
    ok(svc::users(&st).await?)
}

/// `admin` makes an admin, `feeds` lets a member into feeds at once. The older
/// `{role}` body still works: `role: "admin"` is `admin: true`, any other role a
/// member with no grants (docs/gtfs-editor.md section 15.3).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewUser {
    email: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    admin: Option<bool>,
    #[serde(default)]
    feeds: Vec<svc::NewGrant>,
    #[serde(default)]
    role: Option<String>,
}

pub async fn user_create(
    req: HttpRequest,
    st: Data,
    body: web::Json<NewUser>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    let user = svc::create_user(
        &st,
        &ctx,
        &body.email,
        body.display_name.as_deref(),
        body.admin,
        body.role.as_deref(),
        &body.feeds,
    )
    .await?;
    Ok(HttpResponse::Created().json(user))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPatch {
    #[serde(default)]
    admin: Option<bool>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

pub async fn user_update(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    body: web::Json<UserPatch>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    svc::update_user(
        &st,
        &ctx,
        *path,
        body.admin,
        body.role.as_deref(),
        body.status.as_deref(),
    )
    .await?;
    ok(svc::user_item(&st, *path).await?)
}

pub async fn user_reset_totp(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    svc::reset_totp(&st, &ctx, *path).await?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    role: String,
}

/// Create or change a member's grant on a feed; takes effect on their next
/// request.
pub async fn user_feed_put(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
    body: web::Json<GrantBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    let (user_id, g) = path.into_inner();
    svc::set_feed_access(&st, &ctx, user_id, &g, &body.role).await?;
    ok(svc::user_item(&st, user_id).await?)
}

pub async fn user_feed_delete(
    req: HttpRequest,
    st: Data,
    path: web::Path<(Uuid, String)>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    let (user_id, g) = path.into_inner();
    svc::revoke_feed_access(&st, &ctx, user_id, &g).await?;
    Ok(HttpResponse::NoContent().finish())
}

/// A change set named in a body or a query beside the object of the path: the
/// caller needs `min` on its feed as well, so an id from a feed they cannot see
/// answers `no_feed_access` - never a `feed_mismatch` that names that feed.
async fn also_on_set(st: &EditorState, ctx: &auth::Ctx, id: Uuid, min: Role) -> EditorResult<()> {
    let g = auth::feed_of(&st.pool, Object::ChangeSet(id)).await?;
    ctx.require_feed_role(&g, min)
}

// ---------------------------------------------------------------- webhooks

/// Which version of the feed each pod is serving, and whether the fleet has
/// caught up with the committed one (docs/gtfs-editor.md section 12). Readable
/// by anyone who can sign in: it answers "is my edit live yet".
pub async fn cache_state(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(webhooks::cache_state(&st, &path).await?)
}

/// The webhook policy in force. Readable by anyone who can sign in: the
/// allow-list is the reason a URL is refused, and a viewer already sees that
/// refusal.
pub async fn webhook_settings(req: HttpRequest, st: Data) -> EditorResult<HttpResponse> {
    auth::signed_in(&req, &st).await?;
    ok(webhooks::settings_get(&st).await?)
}

pub async fn webhook_settings_update(
    req: HttpRequest,
    st: Data,
    body: web::Json<webhooks::SettingsBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_admin(&req, &st).await?;
    ok(webhooks::settings_update(&st, &ctx, body.into_inner()).await?)
}

pub async fn webhook_list(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(webhooks::list(&st, &path).await?)
}

pub async fn webhook_create(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    body: web::Json<webhooks::WebhookBody>,
) -> EditorResult<HttpResponse> {
    // a webhook calls out of the cluster: an admin's, on whichever feed
    let ctx = auth::require_feed(&req, &st, &path, Role::Admin).await?;
    let out = webhooks::create(&st, &ctx, &path, body.into_inner()).await?;
    Ok(HttpResponse::Created().json(out))
}

pub async fn webhook_update(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
    body: web::Json<webhooks::WebhookBody>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::Webhook(*path), Role::Admin).await?;
    ok(webhooks::update(&st, &ctx, *path, body.into_inner()).await?)
}

pub async fn webhook_delete(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::Webhook(*path), Role::Admin).await?;
    ok(webhooks::delete(&st, &ctx, *path).await?)
}

pub async fn webhook_test(
    req: HttpRequest,
    st: Data,
    path: web::Path<Uuid>,
) -> EditorResult<HttpResponse> {
    let ctx = auth::require_object(&req, &st, Object::Webhook(*path), Role::Admin).await?;
    ok(webhooks::test(&st, &ctx, *path).await?)
}

/// The Release to Nandi button (docs/gtfs-editor.md section 12.6).
pub async fn feed_release(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
) -> EditorResult<HttpResponse> {
    // an approver on the feed, or an admin (section 15)
    let ctx = auth::require_feed(&req, &st, &path, Role::Approver).await?;
    ok(webhooks::release(&st, &ctx, &path).await?)
}

#[derive(Deserialize)]
pub struct DeliveriesQuery {
    #[serde(default)]
    limit: Option<i64>,
}

pub async fn webhook_deliveries(
    req: HttpRequest,
    st: Data,
    path: web::Path<String>,
    q: web::Query<DeliveriesQuery>,
) -> EditorResult<HttpResponse> {
    auth::require_feed(&req, &st, &path, Role::Viewer).await?;
    ok(webhooks::deliveries(&st, &path, q.limit.unwrap_or(50)).await?)
}
