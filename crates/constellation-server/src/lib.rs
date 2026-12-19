//! Constellation server (M2): auth, ordered dashboard, rendered coursework,
//! sandboxed assets, hot-reload, **quiz engine** (attempts, auto-grading,
//! text→review queue) and the **bridge API** (`constellation.user/complete/grade/review`)
//! for embedded custom elements.
//!
//! The agent contract is unchanged: edit files under `--root`; only valid
//! versions ever go live, and the last valid snapshot keeps serving through
//! broken edits.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::body::Body;
use axum::extract::{Form, FromRequest, Json, Multipart, Path as AxPath, Query as AxQuery, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::cookie::CookieJar;
use clap::Parser;
use pulldown_cmark::{html, Options, Parser as MdParser};
use rand::RngCore;
use rusqlite::Connection;
use serde_json::{json, Value as JValue};
use tokio::sync::RwLock;

use constellation_core::models::{Assignment, ConceptLink, Question, QuestionKind, Quiz};
use constellation_core::{load_course, validate, Directive, Item, LoadOutcome, ModuleDir, Page};

#[derive(Parser)]
#[command(name = "constellation-server", about = "Serve a Constellation course (single class per instance)")]
struct Cli {
    /// Course root containing config/ and courses/
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(long, default_value = "127.0.0.1:3000")]
    addr: String,
}

struct Snapshot {
    outcome: LoadOutcome,
}

struct Inner {
    root: PathBuf,
    db: Mutex<Connection>,
    snap: RwLock<Option<Arc<Snapshot>>>,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn ensure_column(db: &rusqlite::Connection, table: &str, column: &str) {
    let has: bool = db
        .prepare(&format!("PRAGMA table_info({table})"))
        .and_then(|mut s| {
            let names: Vec<String> = s.query_map([], |r| r.get::<_, String>(1))?.flatten().collect();
            Ok(names.iter().any(|n| n == column))
        })
        .unwrap_or(false);
    if !has {
        db.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"), []).ok();
    }
}

/// Open (and migrate) the course database for a course root.
pub fn open_db(root: &Path) -> anyhow::Result<Connection> {
    fs::create_dir_all(root.join("data"))?;
    let conn = Connection::open(root.join("data/constellation.db"))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS students(
             id TEXT PRIMARY KEY, name TEXT, pw_hash TEXT
           );
           CREATE TABLE IF NOT EXISTS sessions(
             token TEXT PRIMARY KEY, student_id TEXT NOT NULL
           );
           CREATE TABLE IF NOT EXISTS quiz_retakes(
               quiz_id TEXT NOT NULL,
               student_id TEXT NOT NULL,
               extra INTEGER NOT NULL,
               at INTEGER NOT NULL
           );
           CREATE TABLE IF NOT EXISTS quiz_attempts(
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             quiz_id TEXT NOT NULL, student_id TEXT NOT NULL,
             attempt_no INTEGER NOT NULL, score REAL NOT NULL,
             auto_max REAL NOT NULL, submitted_at INTEGER NOT NULL
           );
           CREATE TABLE IF NOT EXISTS question_scores(
             attempt_id INTEGER NOT NULL, q_index INTEGER NOT NULL,
             qid TEXT NOT NULL, kind TEXT NOT NULL, answer_json TEXT,
             score REAL, max REAL NOT NULL, needs_review INTEGER NOT NULL DEFAULT 0,
             fields_json TEXT
           );
           CREATE TABLE IF NOT EXISTS review_queue(
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             kind TEXT NOT NULL, student_id TEXT NOT NULL, ref_ TEXT NOT NULL,
             payload_json TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
             created_at INTEGER NOT NULL
           );
           CREATE TABLE IF NOT EXISTS embed_completions(
             student_id TEXT NOT NULL, dir TEXT NOT NULL, src TEXT NOT NULL,
             completed_at INTEGER NOT NULL, UNIQUE(student_id, dir, src)
           );
           CREATE TABLE IF NOT EXISTS bridge_grades(
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             student_id TEXT NOT NULL, dir TEXT NOT NULL, src TEXT NOT NULL,
             qid TEXT NOT NULL, score REAL NOT NULL, max REAL NOT NULL,
             created_at INTEGER NOT NULL
           );
           CREATE TABLE IF NOT EXISTS submissions(
             id TEXT PRIMARY KEY, assignment_id TEXT NOT NULL, student_id TEXT NOT NULL,
             created_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
             score REAL, max REAL, feedback TEXT, payload_json TEXT
           );
           CREATE TABLE IF NOT EXISTS submission_files(
             sub_id TEXT NOT NULL, name TEXT NOT NULL, size INTEGER NOT NULL, rel_path TEXT NOT NULL
           );
           CREATE TABLE IF NOT EXISTS drop_grades(
             id TEXT PRIMARY KEY, student_id TEXT NOT NULL,
             score REAL NOT NULL, max REAL NOT NULL,
             fields_json TEXT, note TEXT, source TEXT NOT NULL,
             ingested_at INTEGER NOT NULL
           );",
    )?;
    ensure_column(&conn, "review_queue", "feedback");
    Ok(conn)
}

/// Load the course snapshot, seed students, and build the server state.
pub fn build_state(root: PathBuf) -> anyhow::Result<AppState> {
    let conn = open_db(&root)?;
    let outcome = load_course(&root);
    let report = validate(&outcome, &root);
    for p in &report.problems {
        eprintln!("{:?} {}: {}", p.severity, p.file, p.message);
    }
    // Seed/refresh student credentials from config/students.yaml at startup.
    if outcome.config.is_some() {
        for s in &outcome.students {
            let hash = hash_password(s.password.as_deref().unwrap_or(""));
            conn.execute(
                "INSERT INTO students(id, name, pw_hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET name = ?2, pw_hash = ?3",
                rusqlite::params![s.id, s.name.clone().unwrap_or_else(|| s.id.clone()), hash],
            )?;
        }
    }

    set_login_mode(
        outcome.config.as_ref().and_then(|c| c.features.login.as_deref()),
        !outcome.students.is_empty(),
    );
    set_course_name(outcome.config.as_ref());
    let initial = if report.error_count() == 0 {
        Some(Arc::new(Snapshot { outcome }))
    } else {
        eprintln!("course has {} errors; serving nothing until fixed", report.error_count());
        None
    };

    let state = AppState(Arc::new(Inner {
        root,
        db: Mutex::new(conn),
        snap: RwLock::new(initial),
    }));

    {
        let db = state.0.db.lock().unwrap();
        ensure_column(&db, "quiz_attempts", "duration_seconds");
        ensure_column(&db, "quiz_attempts", "flagged");
    }
    Ok(state)
}

/// The full route table, shared by the server binary and the integration tests.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/", get(dashboard))
        .route("/m/{dir}", get(module_page))
        .route("/m/{dir}/quiz/{stem}", get(quiz_show).post(quiz_submit))
        .route("/m/{dir}/quiz/{stem}/retake", post(quiz_retake))
        .route("/m/{dir}/assignment/{stem}", get(assignment_show).post(submission_post))
        .route("/m/{dir}/assignment/{stem}/answer", post(answer_post))
        .route("/radar", get(radar_page))
        .route("/api/v1/review-queue", get(api_review_queue))
        .route("/api/v1/review-queue/{id}/grade", post(api_review_grade))
        .route("/api/v1/submissions", get(api_submissions))
        .route("/api/v1/submissions/{id}/grade", post(api_submission_grade))
        .route("/api/v1/radar/{sid}", get(api_radar))
        .route("/api/v1/grades", get(api_grades))
        .route("/api/v1/validation", get(api_validation))
        .route("/assets/{dir}/{*rest}", get(asset))
        .route("/sites/{name}", get(site_root))
        .route("/sites/{name}/", get(site_root))
        .route("/sites/{name}/{*rest}", get(site_host))
        .route("/bridge/{dir}/{*rest}", get(bridge_asset))
        .route("/api/bridge/{dir}", post(api_bridge))
        .route("/agent", get(agent_reference))
        .route("/spec", get(course_spec))
        .route("/modules", get(modules_page))
        .route("/m/{dir}/quiz/{stem}/spec", get(quiz_spec))
        .route("/me/progress", get(me_progress))
        .route("/m/{dir}/assignment/{stem}/spec", get(assignment_spec))
        .layer(tower_http::compression::CompressionLayer::new())
        .with_state(state)
}

pub fn run_cli() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let root = cli.root.canonicalize()?;
    let state = build_state(root)?;
    let app = build_router(state);

    println!("constellation-server on http://{}", cli.addr);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&cli.addr).await?;
        axum::serve(listener, app).await
    })?;
    Ok(())
}

// ---------- hot reload ----------

async fn maybe_reload(st: &AppState) -> Option<Arc<Snapshot>> {
    let outcome = load_course(&st.0.root);
    let report = validate(&outcome, &st.0.root);
    if report.error_count() == 0 {
        let snap = Arc::new(Snapshot { outcome });
        set_login_mode(
            snap.outcome.config.as_ref().and_then(|c| c.features.login.as_deref()),
            !snap.outcome.students.is_empty(),
        );
        set_course_name(snap.outcome.config.as_ref());
        // Sync grade drop files (grades/*.json) into the DB; id is the dedupe key.
        {
            let db = st.0.db.lock().unwrap();
            let ids: Vec<String> = snap.outcome.drop_grades.iter().map(|g| g.id.clone()).collect();
            let existing: Vec<String> = db
                .prepare("SELECT id FROM drop_grades")
                .and_then(|mut q| Ok(q.query_map([], |r| r.get::<_, String>(0))?.flatten().collect()))
                .unwrap_or_default();
            for gone in existing.iter().filter(|e| !ids.contains(e)) {
                db.execute("DELETE FROM drop_grades WHERE id = ?1", [&gone]).ok();
            }
            for g in &snap.outcome.drop_grades {
                let fields_json = serde_json::to_string(&g.fields.clone().unwrap_or_default()).unwrap_or_else(|_| "[]".into());
                db.execute(
                    "INSERT INTO drop_grades(id, student_id, score, max, fields_json, note, source, ingested_at) \
                     VALUES(?1,?2,?3,?4,?5,?6,'grades/',?7) \
                     ON CONFLICT(id) DO UPDATE SET student_id=?2, score=?3, max=?4, fields_json=?5, note=?6",
                    rusqlite::params![g.id, g.student, g.score, g.max, fields_json, g.note, now_ts()],
                ).ok();
            }
        }
        *st.0.snap.write().await = Some(snap.clone());
        return Some(snap);
    }
    // Invalid edits never go live: keep serving the last valid snapshot.
    st.0.snap.read().await.clone()
}

// ---------- auth ----------

// Access mode, refreshed with every snapshot: off | pin | password.
static AUTH_OPEN: AtomicBool = AtomicBool::new(false);
static COURSE_NAME: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn set_course_name(cfg: Option<&constellation_core::models::CourseConfig>) {
    let n = cfg.map(|c| c.course.title.clone()).unwrap_or_else(|| "Class".to_string());
    *COURSE_NAME.lock().unwrap() = n;
}
fn nav_title() -> String {
    let n = COURSE_NAME.lock().unwrap();
    if n.is_empty() { "Class".to_string() } else { n.clone() }
}
static PIN_MODE: AtomicBool = AtomicBool::new(false);

fn login_mode_for(login: Option<&str>, has_students: bool) -> &'static str {
    match login {
        Some("off") => "off",
        Some("pin") => "pin",
        Some("password") => "password",
        _ => if has_students { "password" } else { "off" },
    }
}

fn set_login_mode(cfg_login: Option<&str>, has_students: bool) {
    let mode = login_mode_for(cfg_login, has_students);
    AUTH_OPEN.store(mode == "off", Ordering::Relaxed);
    PIN_MODE.store(mode == "pin", Ordering::Relaxed);
}

fn hash_password(pw: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .expect("hash")
        .to_string()
}

#[allow(dead_code)]
fn verify_password(pw: &str, stored: &str) -> bool {
    match PasswordHash::new(stored) {
        Ok(parsed) => Argon2::default()
            .verify_password(pw.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

fn retake_credit(db: &rusqlite::Connection, quiz_id: &str, sid: &str) -> u32 {
    db.query_row(
        "SELECT COALESCE(SUM(extra),0) FROM quiz_retakes WHERE quiz_id=?1 AND student_id=?2",
        rusqlite::params![quiz_id, sid],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// v0.2.38 attempt-exhaustion policy. strict (default): attempts:N means N,
/// full stop. agent: no learner-side button; the reviewing agent grants
/// retakes via Bearer POST …/retake. open: legacy learner button (max 3 extras).
fn retake_policy(quiz: &Quiz) -> &'static str {
    match quiz.retakes.as_deref() {
        Some("open") => "open",
        Some("agent") => "agent",
        _ => "strict",
    }
}

fn student_of(_st: &AppState, _jar: &CookieJar) -> Option<(String, String)> {
    // Single local learner model: the container IS the student's machine.
    // No login, no sessions, no cookies — every page acts for one learner.
    Some(("guest".to_string(), "Class".to_string()))
}

#[allow(dead_code)]
fn legacy_student_lookup(st: &AppState, jar: &CookieJar) -> Option<(String, String)> {
    let token = jar.get("sid")?.value().to_string();
    let db = st.0.db.lock().unwrap();
    db.query_row(
        "SELECT s.id, s.name FROM sessions sess JOIN students s ON s.id = sess.student_id WHERE sess.token = ?1",
        rusqlite::params![token],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1).unwrap_or_default())),
    )
    .ok()
}

async fn agent_reference(State(st): State<AppState>, jar: CookieJar) -> Response {
    let learner = student_of(&st, &jar).map(|(id, _)| id).unwrap_or_else(|| "—".into());

    let body = format!(
        "<h1>Agent reference</h1><div class=meta><span class=mchip>SESSION: {}</span><span class=mchip>{}</span></div>         <div class=agentcols><div><h2>Identity</h2><ul>         <li>No login, no accounts, no cookies: the container <em>is</em> the learner&rsquo;s machine — every page and endpoint acts for that one local learner.</li>         <li>Agents act on the learner&rsquo;s behalf through the bridge API below; there is no student-side authentication.</li></ul>         <h2>Read (JSON)</h2><ul>         <li><code>GET /spec</code> — whole-course map: modules, quizzes/assignments, competencies, feature flags, your best scores.</li>
         <li><code>GET /me/progress</code> — best quiz scores, submission statuses, completed interactives, lab grades.</li>         <li><code>GET /m/{{module}}/quiz/{{stem}}/spec</code> — questions, attempt policy, attempt history.</li>         <li><code>GET /m/{{module}}/assignment/{{stem}}/spec</code> — submission policy, limits, your submissions.</li></ul></div>         <div><h2>Write (bridge API)</h2><ul>         <li><code>POST /api/bridge/{{module}}</code> with <code>Authorization: Bearer &lt;agent token&gt;</code>: grade, review, lab state.</li>         <li><code>POST /m/{{module}}/assignment/{{stem}}</code> (or the dedicated <code>…/answer</code> URL): urlencoded <code>answer</code> field for mode=answer, multipart <code>file</code>(s) for mode=upload; rejections return the offending <code>field</code> and message in the body.</li>         <li>Grade-drop files: <code>grades/*.json</code> picked up on reload (see tools/clm_grade.py).</li></ul>         <h2>Authoring</h2><ul><li>Course content is plain files under the course root — markdown modules, JSON quizzes/assignments, sandboxed assets. See docs/authoring-cheatsheet.md.</li>         <li>Quiz knobs: <code>attempts</code>, <code>retakes</code> (strict|agent|open), <code>time_limit_min</code>, <code>reveal_answers</code>; per-question <code>explain</code> shown on review, <code>pass_if_any</code> keyword groups auto-grade short answers.</li></ul>         <h2>Rules</h2><ul><li>One course per container. No human accounts, no boards, no chat — grading flows agent-to-learner only.</li></ul></div></div><p class=note>Constellation build {} — full authoring manual: docs/authoring-cheatsheet.md</p>",
        esc(&learner),
        "LOCAL LEARNER",
        env!("CARGO_PKG_VERSION")
    );
    Html(page_shell("Agent reference", None, &format!("<i data-nk=agent></i>{}", body))).into_response()
}

async fn dashboard(State(st): State<AppState>, jar: CookieJar) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return Html(page_shell("Course", Some(&name), "<p class=bad>Course files are currently invalid — an agent must fix them before anything is served.</p>")).into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();

    // Per-quiz best/latest scores for the dashboard line.
    let scores: HashMap<String, (u32, f64, f64)> = {
        let db = st.0.db.lock().unwrap();
        let mut map = HashMap::new();
        let mut stmt = db
            .prepare(
                "SELECT quiz_id, COUNT(*), MAX(score), (SELECT auto_max FROM quiz_attempts qa2 WHERE qa2.quiz_id=qa.quiz_id AND qa2.student_id=qa.student_id ORDER BY score DESC LIMIT 1)
                 FROM quiz_attempts qa WHERE student_id=?1 GROUP BY quiz_id",
            )
            .unwrap();
        let rows = stmt.query_map([&sid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u32>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
            ))
        });
        if let Ok(rows) = rows {
            for row in rows.flatten() {
                map.insert(row.0, (row.1, row.2, row.3));
            }
        }
        map
    };

    let now = now_iso();
    let completions: Vec<(String, String)> = {
        let db = st.0.db.lock().unwrap();
        let mut s = db.prepare("SELECT dir, src FROM embed_completions WHERE student_id=?1").unwrap();
        s.query_map([&sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };

    let sites_of = |m: &ModuleDir| -> Vec<String> {
        m.items
            .iter()
            .find_map(|i| {
                if let Item::Page(p) = i {
                    Some(
                        p.directives
                            .iter()
                            .filter_map(|d| if let Directive::Site { name, .. } = d { Some(name.clone()) } else { None })
                            .collect(),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default()
    };
    let labs_of = |m: &ModuleDir| -> Vec<(String, Option<String>, Option<String>)> {
        m.items
            .iter()
            .find_map(|i| {
                if let Item::Page(p) = i {
                    Some(
                        p.directives
                            .iter()
                            .filter_map(|d| if let Directive::Lab { url, cred, param, .. } = d { Some((url.clone(), cred.clone(), param.clone())) } else { None })
                            .collect(),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default()
    };

    let mut body = String::new();

    // ---------- submission status map for feed chips ----------
    let submissions: HashMap<String, (String, Option<f64>, Option<f64>)> = {
        let db = st.0.db.lock().unwrap();
        let mut m = HashMap::new();
        let mut q = db
            .prepare("SELECT assignment_id, status, score, max FROM submissions WHERE student_id=?1")
            .unwrap();
        if let Ok(rows) = q.query_map([&sid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, Option<f64>>(3)?))
        }) {
            for row in rows.flatten() {
                m.insert(row.0, (row.1, row.2, row.3));
            }
        }
        m
    };

    // ---------- learning constellation data ----------
    let mut item_ratio: HashMap<String, f64> = HashMap::new();
    let mut item_href: HashMap<String, String> = HashMap::new();
    for m in &snap.outcome.modules {
        for item in &m.items {
            match item {
                Item::Quiz { file, parsed } => {
                    let stem = file.file_stem().and_then(|x| x.to_str()).unwrap_or(&parsed.id);
                    item_href.insert(parsed.id.clone(), format!("/m/{}/quiz/{}", esc(&m.name), esc(stem)));
                    if let Some((_, best, max)) = scores.get(&parsed.id) {
                        if *max > 0.0 {
                            item_ratio.insert(parsed.id.clone(), (*best / *max).clamp(0.0, 1.0));
                        }
                    }
                }
                Item::Assignment { file, parsed } => {
                    let stem = file.file_stem().and_then(|x| x.to_str()).unwrap_or(&parsed.id);
                    item_href.insert(parsed.id.clone(), format!("/m/{}/assignment/{}", esc(&m.name), esc(stem)));
                    if let Some((_, Some(sc), Some(mx))) = submissions.get(&parsed.id) {
                        if *mx > 0.0 {
                            item_ratio.insert(parsed.id.clone(), (sc / mx).clamp(0.0, 1.0));
                        }
                    }
                }
                Item::Page(_) => {}
            }
        }
    }
    let mut payload: Option<serde_json::Value> = None;
    if let Some(cf) = &snap.outcome.concepts {
        let mut out_c = Vec::new();
        for c in &cf.concepts {
            let ratios: Vec<f64> = c.items.iter().filter_map(|i| item_ratio.get(i).copied()).collect();
            let progress = if ratios.is_empty() {
                0.0
            } else {
                ratios.iter().sum::<f64>() / ratios.len() as f64
            };
            let href = c.items.iter().find_map(|i| item_href.get(i)).cloned();
            out_c.push(serde_json::json!({
                "id": c.id, "label": c.label, "blurb": c.blurb, "items": c.items,
                "progress": (progress * 100.0).round() / 100.0,
                "href": href, "x": c.x, "y": c.y,
            }));
        }
        let out_l: Vec<[String; 2]> = cf.links.iter().map(|ConceptLink(a, b)| [a.clone(), b.clone()]).collect();
        payload = Some(serde_json::json!({"concepts": out_c, "links": out_l}));
    }

    // ---------- hero: full-bleed night sky (outside main) ----------
    body.insert_str(0, "</main>");
    body.push_str("<section class=sky aria-label=\"learning constellation\">");
    body.push_str("<div class=stars id=stars></div><div class=shooters id=shooters></div><div class=forest id=forest></div><div class=grain></div>");
    body.push_str(&format!(
        "<div class=sky-head>{}</div>",
        match student_of(&st, &jar) {
            Some((_, n)) if !n.is_empty() && n != "Class" => format!("<span class=\"lchip onsky\">{}</span>", esc(&n)),
            _ => String::new(),
        }
    ));
    body.push_str("<div id=constel></div>");
    if payload.is_none() {
        body.push_str("<p class=empty-map>The agent has not plotted the concept map yet — add <code>config/concepts.json</code>.</p>");
    }
    // ---------- lower grid: coursework feed (left) + radar (right) ----------
    body.push_str("</section><main class=hasrail><aside class=rail>");
    body.push_str(&course_rail("home"));
    body.push_str("</aside><div class=content>");
    body.push_str("<div class=dashgrid><section class=feedwrap>");
    body.push_str("<div class=sec-label>COURSEWORK</div>");

    let mut past: Vec<(String, String)> = Vec::new();
    let mut future: Vec<(String, String)> = Vec::new();
    let mut now_undated: Vec<String> = Vec::new();
    let entry = |badge: &str, href: &str, title: &str, meta: String, module: Option<&str>| -> String {
        let chip = match module {
            Some(mm) => format!("<span class=chip>{}</span>", esc(mm)),
            None => String::new(),
        };
        format!(
            "<div class=entry><a class=item href=\"{}\">{}</a><span class=badge>{}</span>{}<span class=meta>{}</span></div>",
            href, esc(title), badge, chip, meta
        )
    };
    for m in &snap.outcome.modules {
        for item in &m.items {
            match item {
                Item::Page(_) => {}
                Item::Quiz { file, parsed } => {
                    let stem = file.file_stem().and_then(|x| x.to_str()).unwrap_or(&parsed.id);
                    let meta = match scores.get(&parsed.id) {
                        Some((used, best, max)) => format!(
                            "{} attempt{} · best {:.1}/{:.0}",
                            used,
                            if *used == 1 { "" } else { "s" },
                            best,
                            max
                        ),
                        None => "not attempted".to_string(),
                    };
                    now_undated.push(entry(
                        "quiz",
                        &format!("/m/{}/quiz/{}", esc(&m.name), esc(stem)),
                        &humanize_slug(&parsed.id),
                        meta,
                        Some(&m.name),
                    ).replace("<div class=entry>", &format!("<div class=\"entry{}\" data-item=\"{}\">", esc(if scores.contains_key(&parsed.id) { " lit" } else { "" }), esc(&parsed.id))));
                }
                Item::Assignment { file, parsed: a } => {
                    let stem = file.file_stem().and_then(|x| x.to_str()).unwrap_or(&a.id);
                    let title = a.title.as_deref().unwrap_or(&a.id);
                    let href = format!("/m/{}/assignment/{}", esc(&m.name), esc(stem));
                    let mut meta_bits: Vec<String> = Vec::new();
                    if a.submission.as_ref().is_some_and(|s| s.mode == "upload") {
                        meta_bits.push("upload".into());
                    }
                    match submissions.get(&a.id) {
                        Some((_, Some(sc), Some(mx))) => meta_bits.push(format!("graded {:.1}/{:.0}", sc, mx)),
                        Some((status, _, _)) => meta_bits.push(format!("submitted — {status}")),
                        None => meta_bits.push("no submission".into()),
                    }
                    let meta = meta_bits.join(" · ");
                    let html_base = |extra: String| -> String {
                        let chip = format!("<span class=chip>{}</span>", esc(&m.name));
                        format!(
                            "<div class=\"entry\" data-item=\"{id}\"><a class=item href=\"{href}\">{title}</a><span class=badge>assignment</span>{chip}<span class=meta>{extra}{meta}</span></div>",
                            id = esc(&a.id), href = href, title = esc(title), chip = chip, extra = extra, meta = meta
                        )
                    };
                    match (cfg.features.deadlines, &a.due) {
                        (true, Some(d)) => {
                            if d.as_str() < now.as_str() {
                                past.push((d.clone(), html_base(format!("<span class=overdue>overdue · was due {} · </span>", fmt_due(d)))));
                            } else {
                                future.push((d.clone(), html_base(format!("<span class=due>due {} · </span>", fmt_due(d)))));
                            }
                        }
                        _ => now_undated.push(html_base(String::new())),
                    }
                }
            }
        }
        let done = completions.iter().filter(|(d, _)| *d == m.name).count();
        if done > 0 {
            now_undated.push(entry(
                "interactive",
                &format!("/m/{}", esc(&m.name)),
                &format!("{} interactive{} completed", m.name, if done == 1 { "" } else { "s" }),
                "&#10003; lit".to_string(),
                Some(&m.name),
            ));
        }
        for name in sites_of(m) {
            now_undated.push(entry("site", &format!("/sites/{}", esc(&name)), &name, "course site".into(), Some(&m.name)));
        }
        for (url, cred, param) in labs_of(m) {
            let href = match (&cred, &param) {
                (Some(c), Some(p)) => format!("{}{}{}={}", url, if url.contains('?') { "&" } else { "?" }, p, c),
                _ => url.clone(),
            };
            let key_html = match &cred {
                Some(c) => {
                    let safe = c.replace('\'', "").replace('"', "");
                    format!(
                        " <span class=chip>key {} <button class=copybtn onclick=\"navigator.clipboard.writeText('{}')\">copy</button></span>",
                        esc(c), safe
                    )
                }
                None => String::new(),
            };
            now_undated.push(entry("lab", &href, "Lab tool", format!("sidecar{}", key_html), Some(&m.name)));
        }
    }
    past.sort_by(|a, b| a.0.cmp(&b.0));
    future.sort_by(|a, b| a.0.cmp(&b.0));

    body.push_str("<div class=feed id=feed>");
    body.push_str("<div class=group-label>earlier</div>");
    for (_, html) in &past {
        body.push_str(html);
    }
    if past.is_empty() {
        body.push_str("<div class=meta>nothing behind you yet</div>");
    }
    body.push_str("<div class=nowmark id=nowmark><span>NOW</span></div>");
    if let Some((d, html)) = future.first() {
        body.push_str(&html.replace("<div class=entry>", &format!("<div class=\"entry next\" data-due=\"{}\">", esc(d))));
        for (_, html) in future.iter().skip(1) {
            body.push_str(html);
        }
    }
    for html in &now_undated {
        body.push_str(html);
    }
    body.push_str("</div>");
    body.push_str("<div class=scroll-hint>scroll up for past · down for upcoming</div>");
    body.push_str("</section>");

    body.push_str("<aside class=radarcol>");
    body.push_str("<div class=sec-label>GRADES</div>");
    if !cfg.competency_fields.is_empty() {
        let axes = field_aggregates(&st, &snap, &sid);
        let svg = radar_svg(
            &axes
                .iter()
                .map(|(_, label, sc, mx)| (label.clone(), if *mx > 0.0 { sc / mx } else { 0.0 }))
                .collect::<Vec<_>>(),
        );
        body.push_str(&svg);
        body.push_str("<p class=note><a href=/radar#rollup>field table &rarr;</a></p>");
    } else {
        body.push_str("<p class=note>No competency fields configured.</p>");
    }
    body.push_str("</aside></div></div>");

    // ---------- dashboard script: sky + constellation + feed anchor ----------
    if let Some(pj) = &payload {
        body.push_str(&format!("<script>window.CLM_C={};</script>", pj));
    }
    body.push_str(CONSTELLATION_JS);
    Html(page_shell("Dashboard", Some(&name), &body)).into_response()
}

// ---------- coursework pages ----------

async fn module_page(State(st): State<AppState>, jar: CookieJar, AxPath(dir): AxPath<String>) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return Redirect::to("/").into_response();
    };
    let Some(module) = snap.outcome.modules.iter().find(|m| m.name == dir) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such module").into_response();
    };
    let Some(Item::Page(page)) = module.items.iter().find(|i| matches!(i, Item::Page(_))) else {
        return (axum::http::StatusCode::NOT_FOUND, "module has no page").into_response();
    };

    let raw = fs::read_to_string(&page.path).unwrap_or_default();
    let mut body_html = render_page(&st.0.root, &dir, &raw);
    // Completion chips for this module's bridge embeds.
    let done: Vec<String> = {
        let db = st.0.db.lock().unwrap();
        let mut s = db.prepare("SELECT src FROM embed_completions WHERE student_id=?1 AND dir=?2").unwrap();
        s.query_map(rusqlite::params![sid, dir], |r| r.get(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    for src in done {
        body_html.push_str(&format!("<p class=ok>✓ Interactive completed: {}</p>", esc(&src)));
    }
    // Bridge listener: relays sandboxed-embed postMessage to /api/bridge.
    if body_html.contains("data-bridge-src") {
        body_html.push_str(BRIDGE_LISTENER_SCRIPT);
    }
    let title = if page.title.is_empty() { humanize_slug(&module.name) } else { page.title.clone() };
    let mods: Vec<&constellation_core::loader::ModuleDir> = snap.outcome.modules.iter().collect();
    let idx = mods.iter().position(|m| m.name == dir).unwrap_or(0);
    let total = mods.len();
    let words = raw.split_whitespace().count();
    let mins = ((words as f64 / 220.0).ceil() as usize).max(1);
    let mut head = crumbs(&[
        (nav_title().as_str(), Some("/")),
        (title.as_str(), None),
    ]);
    head.push_str(&format!(
        "<div class=meta><span class=mchip>MODULE {:02}/{:02}</span><span class=mchip>~{} MIN READ</span><span class=mchip>QUIZ AUTO-GRADED ON THIS PAGE</span></div>",
        idx + 1,
        total,
        mins
    ));
    let body_html = format!("{}<div class=prose>{}</div>", head, body_html);
    let mut pager = String::from("<div class=pager>");
    if idx > 0 {
        let pm = mods[idx - 1];
        let pt = module_title(&snap, &pm.name);
        pager.push_str(&format!(
            "<a href=\"/m/{}\"><span class=dir>&larr; Previous</span>{}</a><span class=spacer></span>",
            esc(&pm.name), esc(&pt)
        ));
    } else {
        pager.push_str("<span class=spacer></span>");
    }
    if idx + 1 < total {
        let nm = mods[idx + 1];
        let nt = module_title(&snap, &nm.name);
        pager.push_str(&format!(
            "<a href=\"/m/{}\"><span class=dir>Next &rarr;</span>{}</a>",
            esc(&nm.name), esc(&nt)
        ));
    }
    pager.push_str("</div>");
    // surface per-module authoring problems to the acting agent
    let warn = {
        let m = snap.outcome.modules.iter().find(|m| m.name == dir);
        match m.map(|m| &m.problems) {
            Some(ps) if !ps.is_empty() => {
                let mut w = String::from("<div class=warnbox><strong>Authoring issues in this module</strong><ul>");
                for p in ps {
                    let sev = match p.severity {
                        constellation_core::validate::Severity::Error => "error",
                        constellation_core::validate::Severity::Warning => "warn",
                    };
                    w.push_str(&format!(
                        "<li><span class=sev{}>{}</span> <code>{}</code> — {}</li>",
                        if sev == "error" { "err" } else { "" },
                        sev,
                        esc(&p.file),
                        esc(&p.message)
                    ));
                }
                w.push_str("</ul></div>");
                w
            }
            _ => String::new(),
        }
    };
    let help = "<div class=helpbox><strong>Where answers come from:</strong> auto-graded questions check themselves instantly; free-text answers and uploads are graded by the course agent, which sees every submission. There is no class board — the agent reviews you directly.</div>";
    Html(page_shell(&title, Some(&name), &format!("<i data-nk=modules></i>{}{}{}{}", body_html, warn, help, pager))).into_response()
}

/// Split module.md on `::directive` lines; Markdown chunks render through
/// pulldown-cmark, directives become their components.
fn render_page(root: &Path, dir: &str, raw: &str) -> String {
    let mut out = String::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut lines = raw.lines().peekable();

    // Skip optional frontmatter.
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        while let Some(l) = lines.next() {
            if l.trim() == "---" {
                break;
            }
        }
    }

    let flush = |buf: &mut Vec<&str>, out: &mut String| {
        if !buf.is_empty() {
            let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
            let joined = buf.join("\n");
            let parser = MdParser::new_ext(&joined, opts);
            html::push_html(out, parser);
            buf.clear();
        }
    };

    for line in lines {
        let t = line.trim();
        if !t.starts_with("::") {
            buf.push(line);
            continue;
        }
        flush(&mut buf, &mut out);
        let mut it = t[2..].split_whitespace();
        let name = it.next().unwrap_or("");
        let arg = it.next().unwrap_or("");
        match name {
            "include" => {
                let frag = root.join("courses").join(arg);
                if let Ok(text) = fs::read_to_string(&frag) {
                    let opts = Options::ENABLE_TABLES;
                    html::push_html(&mut out, MdParser::new_ext(&text, opts));
                }
            }
            "embed" => {
                let bridge = it.next().is_some_and(|t| t == "bridge");
                if bridge {
                    out.push_str(&format!(
                        "<iframe class=embed data-bridge-src=\"{}\" src=\"/bridge/{}/{}\" sandbox=\"allow-scripts allow-modals\" loading=lazy></iframe>",
                        esc(arg),
                        esc(dir),
                        esc(arg)
                    ));
                } else {
                    out.push_str(&format!(
                        "<iframe class=embed src=\"/assets/{}/{}\" sandbox=\"allow-scripts allow-modals\" loading=lazy></iframe>",
                        esc(dir),
                        esc(arg)
                    ));
                }
            }
            "quiz" => out.push_str(&format!(
                "<p class=quizrow><a class=\"btnprimary ghost\" href=\"/m/{}/quiz/{}\">Take the quiz</a> <span class=note>auto-graded, instant feedback</span></p>",
                esc(dir),
                esc(arg.trim_end_matches(".json"))
            )),
            "lab" => out.push_str(&format!("<p><a class=lab href=\"{}\" target=_blank>Open lab tool</a></p>", esc(arg))),
            _ => out.push_str(&format!("<p class=bad>unknown directive <code>::{}</code></p>", esc(name))),
        }
    }
    flush(&mut buf, &mut out);
    out
}

// ---------- quiz engine ----------

fn fm_fields(p: &Page) -> Vec<String> {
    match p.frontmatter.get(&serde_yaml::Value::String("fields".into())) {
        Some(serde_yaml::Value::Sequence(sq)) => sq.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => vec![],
    }
}

fn find_quiz(snap: &Snapshot, dir: &str, stem: &str) -> Option<(PathBuf, constellation_core::models::Quiz, Vec<String>)> {
    let module = snap.outcome.modules.iter().find(|m| m.name == dir)?;
    let page_fields: Vec<String> = module
        .items
        .iter()
        .find_map(|i| if let Item::Page(p) = i { Some(fm_fields(p)) } else { None })
        .unwrap_or_default();
    for item in &module.items {
        if let Item::Quiz { file, parsed } = item {
            if file.file_stem().and_then(|s| s.to_str()) == Some(stem) {
                return Some((file.clone(), parsed.clone(), page_fields));
            }
        }
    }
    None
}

fn kind_name(k: &QuestionKind) -> &'static str {
    match k {
        QuestionKind::Mcq => "mcq",
        QuestionKind::Tf => "tf",
        QuestionKind::Num => "num",
        QuestionKind::Text => "text",
    }
}

/// Auto-grade mcq/tf/num. Returns (score, stored answer).
fn answer_display(kind: &QuestionKind, val: Option<&JValue>, options: &[String]) -> String {
    let Some(v) = val else { return "<span class=noneed>&mdash;</span>".to_string() };
    // submissions may arrive as raw strings ("1", "false") or native JSON values; accept both
    let as_num = || v.as_f64().or_else(|| v.as_str().and_then(|t| t.trim().parse::<f64>().ok()));
    let as_idx = || v.as_u64().or_else(|| v.as_str().and_then(|t| t.trim().parse::<u64>().ok()));
    let as_bool = || {
        v.as_bool().or_else(|| match v.as_str().map(|t| t.trim().to_lowercase()) {
            Some(t) if t == "true" => Some(true),
            Some(t) if t == "false" => Some(false),
            _ => None,
        })
    };
    match kind {
        QuestionKind::Mcq => as_idx().and_then(|i| options.get(i as usize)).map(|o| esc(o)).unwrap_or_else(|| "<span class=noneed>&mdash;</span>".to_string()),
        QuestionKind::Tf => match as_bool() { Some(true) => "True".to_string(), Some(false) => "False".to_string(), None => "<span class=noneed>&mdash;</span>".to_string() },
        QuestionKind::Num => as_num().map(|x| format!("{x}")).unwrap_or_else(|| "<span class=noneed>&mdash;</span>".to_string()),
        QuestionKind::Text => v.as_str().map(|t| format!("<em>{}</em>", esc(&t.chars().take(140).collect::<String>()))).unwrap_or_else(|| "<span class=noneed>&mdash;</span>".to_string()),
    }
}

fn reveal_open(quiz: &Quiz, cfg_default: Option<&str>, exhausted: bool) -> bool {
    match quiz.reveal_answers.as_deref().or(cfg_default).unwrap_or("after_last") {
        "always" => true,
        "never" => false,
        _ => exhausted,
    }
}

fn grade(q: &Question, sub: Option<&String>) -> (f64, JValue) {
    let maxv = q.max.unwrap_or(1.0);
    let stored = json!(sub.cloned());
    match q.kind {
        QuestionKind::Mcq => {
            let given = sub.and_then(|s| s.trim().parse::<u64>().ok());
            let want = q.answer.as_ref().and_then(|a| a.as_u64());
            let score = match (given, want) {
                (Some(g), Some(w)) if g == w => maxv,
                _ => 0.0,
            };
            (score, stored)
        }
        QuestionKind::Tf => {
            let given = sub.map(|s| s.trim() == "true");
            let want = q.answer.as_ref().and_then(|a| a.as_bool());
            let score = match (given, want) {
                (g, Some(w)) if g == Some(w) => maxv,
                _ => 0.0,
            };
            (score, stored)
        }
        QuestionKind::Num => {
            let given = sub.and_then(|s| s.trim().parse::<f64>().ok());
            let want = q.answer.as_ref().and_then(|a| a.as_f64());
            let tol = q.tol.unwrap_or(1e-6);
            let score = match (given, want) {
                (Some(g), Some(w)) if (g - w).abs() <= tol => maxv,
                _ => 0.0,
            };
            (score, stored)
        }
        QuestionKind::Text => (0.0, stored), // scored by the reviewing agent via the queue
    }
}

async fn modules_page(State(st): State<AppState>, jar: CookieJar) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "loading").into_response();
    };
    let quiz_stats: std::collections::HashMap<String, (u32, f64, f64)> = {
        let rows: Vec<(String, u32, f64, f64)> = {
            let db = st.0.db.lock().unwrap();
            let mut s = db
                .prepare("SELECT quiz_id, COUNT(*), MAX(score), MAX(auto_max) FROM quiz_attempts WHERE student_id=?1 GROUP BY quiz_id")
                .unwrap();
            s.query_map([&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        rows.into_iter().map(|(q, n, sc, mx)| (q, (n, sc, mx))).collect()
    };
    let sub_stats: std::collections::HashMap<String, (String, Option<f64>, Option<f64>)> = {
        let rows: Vec<(String, String, Option<f64>, Option<f64>)> = {
            let db = st.0.db.lock().unwrap();
            let mut s = db
                .prepare("SELECT assignment_id, status, score, max FROM (SELECT assignment_id, status, score, max FROM submissions WHERE student_id=?1 ORDER BY id DESC) GROUP BY assignment_id")
                .unwrap();
            s.query_map([&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        rows.into_iter().map(|(a, status, sc, mx)| (a, (status, sc, mx))).collect()
    };
    let jump: String = snap
        .outcome
        .modules
        .iter()
        .enumerate()
        .map(|(i, _m)| format!("<a href=\"#mod-{}\">Module {}</a>", i + 1, i + 1))
        .collect::<Vec<_>>()
        .join(" &middot; ");
    let mut body = String::from(&format!(
        "<i data-nk=modules></i><div class=modtop><h1>Modules</h1><div class=jump>Jump to: {}</div></div>",
        jump
    ));
    const IC_QUIZ: &str = "<svg viewBox=\"0 0 16 16\" width=17 height=17 aria-hidden=true><path d=\"M2.5 1.5h8l3 3v10h-11z\" fill=none stroke=currentColor stroke-width=1.6/><path d=\"M10.5 1.5v3h3\" fill=none stroke=currentColor stroke-width=1.6/><path d=\"M5 9.5l2 2 4-4.5\" fill=none stroke=currentColor stroke-width=1.9/></svg>";
    const IC_HW: &str = "<svg viewBox=\"0 0 16 16\" width=17 height=17 aria-hidden=true><rect x=2.5 y=2.5 width=11 height=12 fill=none stroke=currentColor stroke-width=1.6/><path d=\"M5.5 1.5h5v2.5h-5z\" fill=currentColor/><path d=\"M5 8.5h6M5 11.5h6\" stroke=currentColor stroke-width=1.5/><path d=\"M5 5.5h2\" stroke=currentColor stroke-width=1.5/></svg>";
    const IC_PAGE: &str = "<svg viewBox=\"0 0 16 16\" width=17 height=17 aria-hidden=true><path d=\"M3 1.5h7L13 4.5v10H3z\" fill=none stroke=currentColor stroke-width=1.6/><path d=\"M10 1.5V4.5H13\" fill=none stroke=currentColor stroke-width=1.6/></svg>";
    const IC_LAB: &str = "<svg viewBox=\"0 0 16 16\" width=17 height=17 aria-hidden=true><path d=\"M8 1.5l6 6.5-6 6.5-6-6.5z\" fill=none stroke=currentColor stroke-width=1.6/></svg>";
    for (mi, m) in snap.outcome.modules.iter().enumerate() {
        let title = module_title(&snap, &m.name);
        let n_items = m.items.len();
        body.push_str(&format!(
            "<section class=modrow id=mod-{}><div class=mhead><span class=modic>{}</span><div class=mheadtxt>\
             <a class=modt href=\"/m/{}\">Module {}</a>\
             <span class=modsub>{} &middot; {} item{}</span></div></div><div class=moditems>",
            mi + 1,
            IC_LAB,
            esc(&m.name),
            mi + 1,
            esc(&title),
            n_items,
            if n_items == 1 { "" } else { "s" }
        ));
        for (ii, item) in m.items.iter().enumerate() {
            let num = format!("{}.{}", mi + 1, ii + 1);
            match item {
                Item::Quiz { file, parsed } => {
                    let stem = file.file_stem().and_then(|x| x.to_str()).unwrap_or(&parsed.id);
                    let pts: f64 = parsed.questions.iter().map(|q| q.max.unwrap_or(1.0)).sum();
                    let stat = match quiz_stats.get(&parsed.id) {
                        Some((n, sc, mx)) => {
                            let cls = if *sc <= 0.0 { "zero" } else { "done" };
                            format!("<span class=\"rstat {}\">{} attempt{} &middot; {:.1}/{:.0}</span>", cls, n, if *n == 1 { "" } else { "s" }, sc, mx)
                        }
                        None => "<span class=rstat>not attempted</span>".to_string(),
                    };
                    body.push_str(&format!(
                        "<div class=modi><span class=ritem>{}</span><span class=\"ic icq\">{}</span>\
                         <a href=\"/m/{}/quiz/{}\">{} quiz</a>\
                         <span class=rdue></span><span class=rpts>{} pts</span>{}</div>",
                        num,
                        IC_QUIZ,
                        esc(&m.name),
                        esc(stem),
                        esc(&humanize_slug(&parsed.id)),
                        format!("{:.0}", pts),
                        stat
                    ));
                }
                Item::Assignment { file, parsed } => {
                    let stem = file.file_stem().and_then(|x| x.to_str()).unwrap_or(&parsed.id);
                    let (due_text, overdue_flag) = match parsed.due.as_deref() {
                        Some(d) => {
                            let f = fmt_due(d);
                            (format!("Due {}", esc(&f)), iso_to_epoch(d).map(|t| t < now_ts()).unwrap_or(false))
                        }
                        None => (String::new(), false),
                    };
                    let stat = match sub_stats.get(&parsed.id) {
                        Some((_status, Some(sc), Some(mx))) => format!("<span class=rstat done>graded {:.1}/{:.0}</span>", sc, mx),
                        // (fallthrough handles status-only rows below)
                        Some((status, _, _)) => format!("<span class=rstat pend>{}</span>", esc(status)),
                        None => "<span class=rstat>no submission</span>".to_string(),
                    };
                    body.push_str(&format!(
                        "<div class=modi><span class=ritem>{}</span><span class=\"ic ich\">{}</span>\
                         <a href=\"/m/{}/assignment/{}\">{}</a>\
                         <span class=\"rdue{}\">{}</span><span class=rpts>{}</span>{}</div>",
                        num,
                        IC_HW,
                        esc(&m.name),
                        esc(stem),
                        esc(parsed.title.as_deref().unwrap_or(&parsed.id)),
                        if overdue_flag { " overdue" } else { "" },
                        due_text,
                        sub_stats.get(&parsed.id).and_then(|(_, _, mx)| *mx).map(|mx| format!("{:.0} pts", mx)).unwrap_or_default(),
                        stat
                    ));
                }
                Item::Page(pg) => {
                    body.push_str(&format!(
                        "<div class=modi><span class=ritem>{}</span><span class=\"ic icp\">{}</span><a href=\"/m/{}\">{}</a></div>",
                        num,
                        IC_PAGE,
                        esc(&m.name),
                        esc(&pg.title)
                    ));
                }
            }
        }
        body.push_str("</div></section>");
    }
    Html(page_shell("Modules", Some(&name), &body)).into_response()
}

async fn course_spec(State(st): State<AppState>, jar: CookieJar) -> Response {
    let Some(snap) = maybe_reload(&st).await else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "loading").into_response();
    };
    let Some(cfg) = snap.outcome.config.as_ref() else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "config unavailable").into_response();
    };
    let learner = student_of(&st, &jar).map(|(id, _)| id);
    let best: std::collections::HashMap<String, f64> = {
        let mut m = std::collections::HashMap::new();
        if let Some(sid) = &learner {
            let rows: Vec<(String, f64)> = {
                let db = st.0.db.lock().unwrap();
                let mut s = db
                    .prepare("SELECT quiz_id, MAX(score) FROM quiz_attempts WHERE student_id=?1 GROUP BY quiz_id")
                    .unwrap();
                s.query_map([&sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
                    .map(|rows| rows.flatten().collect())
                    .unwrap_or_default()
            };
            for (q, sc) in rows {
                m.insert(q, sc);
            }
        }
        m
    };
    let modules: Vec<JValue> = snap
        .outcome
        .modules
        .iter()
        .map(|m| {
            let page_fields: Vec<String> = m
                .items
                .iter()
                .find_map(|i| if let Item::Page(p) = i { Some(fm_fields(p)) } else { None })
                .unwrap_or_default();
            let competencies = page_fields
                .iter()
                .find_map(|f| f.strip_prefix("competencies:").map(|v| v.split(',').map(|c| c.trim().to_string()).collect::<Vec<_>>()))
                .unwrap_or_default();
            let quizzes: Vec<JValue> = m
                .items
                .iter()
                .filter_map(|i| if let Item::Quiz { file, parsed } = i { Some((file, parsed)) } else { None })
                .map(|(file, q)| serde_json::json!({
                    "stem": file.file_stem().and_then(|s| s.to_str()).unwrap_or("?"),
                    "id": q.id,
                    "questions": q.questions.len(),
                    "time_limit_min": q.time_limit_min,
                    "best_score": best.get(&q.id).copied(),
                }))
                .collect();
            let assignments: Vec<JValue> = m
                .items
                .iter()
                .filter_map(|i| if let Item::Assignment { file, parsed } = i { Some((file, parsed)) } else { None })
                .map(|(file, a)| serde_json::json!({
                    "stem": file.file_stem().and_then(|s| s.to_str()).unwrap_or("?"),
                    "id": a.id,
                    "mode": a.submission.as_ref().map(|x| x.mode.clone()).unwrap_or_else(|| "none".into()),
                    "due": a.due,
                }))
                .collect();
            let problems: Vec<JValue> = m
                .problems
                .iter()
                .map(|p| serde_json::json!({
                    "file": p.file,
                    "severity": format!("{:?}", p.severity).to_lowercase(),
                    "message": p.message,
                }))
                .collect();
            serde_json::json!({
                "dir": m.name,
                "title": module_title(&snap, &m.name),
                "order": m.order,
                "competencies": competencies,
                "quizzes": quizzes,
                "assignments": assignments,
                "problems": problems,
            })
        })
        .collect();
    let body = serde_json::json!({
        "course": cfg.course.id,
        "title": cfg.course.title,
        "access": "none — single local learner",
        "learner": learner,
        "competency_fields": cfg.competency_fields,
        "features": {
            "uploads": cfg.features.uploads,
            "attempts_default": cfg.features.attempts,
            "reveal_answers_default": cfg.features.reveal_answers,
            "deadlines": cfg.features.deadlines,
            "login_mode": cfg.features.login.clone(),
        },
        "modules": modules,
        "agent_endpoints": [
            "GET /me/progress",
            "GET /m/{module}/quiz/{stem}/spec",
            "GET /m/{module}/assignment/{stem}/spec",
            "GET /switch/{learner_id} (open mode)",
            "POST /api/bridge/{module} (Bearer agent token)",
            "POST /m/{module}/assignment/{stem} (urlencoded answer | multipart file)",
            "GET /api/v1/validation (Bearer agent token)",
            "GET /agent",
        ],
    });
    axum::Json(body).into_response()
}

async fn quiz_spec(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>) -> Response {
    let Some((sid, _)) = student_of(&st, &jar) else {
        return (axum::http::StatusCode::UNAUTHORIZED, "no session").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "loading").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    let Some((_, quiz, _)) = find_quiz(&snap, &dir, &stem) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such quiz").into_response();
    };
    let limit = quiz.attempts.or(cfg.features.attempts).unwrap_or(0);
    let show_answers = reveal_open(&quiz, cfg.features.reveal_answers.as_deref(), limit > 0);
    let questions: Vec<JValue> = quiz
        .questions
        .iter()
        .enumerate()
        .map(|(i, q)| serde_json::json!({
            "index": i,
            "kind": format!("{:?}", q.kind).to_lowercase(),
            "prompt": q.prompt,
            "options": q.options,
            "max": q.max.unwrap_or(1.0),
            "auto_graded": !matches!(q.kind, QuestionKind::Text),
        }))
        .collect();
    let (attempts, used, credit) = {
        let db = st.0.db.lock().unwrap();
        let used: u32 = db
            .query_row("SELECT COUNT(*) FROM quiz_attempts WHERE quiz_id=?1 AND student_id=?2", rusqlite::params![quiz.id, sid], |r| r.get(0))
            .unwrap_or(0);
        let mut s = db
            .prepare("SELECT attempt_no, score, auto_max, submitted_at, duration_seconds, CAST(COALESCE(flagged,0) AS INTEGER) FROM quiz_attempts WHERE quiz_id=?1 AND student_id=?2 ORDER BY id DESC")
            .unwrap();
        let attempts: Vec<JValue> = s
            .query_map(rusqlite::params![quiz.id, sid], |r| {
                Ok(serde_json::json!({
                    "attempt": r.get::<_, i64>(0)?,
                    "score": r.get::<_, f64>(1)?,
                    "auto_max": r.get::<_, f64>(2)?,
                    "submitted_at": r.get::<_, i64>(3)?,
                    "submitted_label": fmt_epoch(r.get::<_, i64>(3)?),
                    "duration_seconds": r.get::<_, Option<f64>>(4)?,
                    "flagged_over_time": r.get::<_, i64>(5)? == 1,
                }))
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        (attempts, used, retake_credit(&db, &quiz.id, &sid))
    };
    let body = serde_json::json!({
        "quiz": quiz.id,
        "title": format!("{} quiz", humanize_slug(&quiz.id)),
        "module": dir,
        "time_limit_min": quiz.time_limit_min,
        "attempts_allowed": limit,
        "attempts_used": used,
        "retake_policy": retake_policy(&quiz),
        "retake_credit": credit,
        "attempts_left": if limit > 0 { (limit as i64 + credit as i64 - used as i64).max(0) } else { -1 },
        "reveal_answers": show_answers,
        "questions": questions,
        "history": attempts,
    });
    axum::Json(body).into_response()
}

async fn assignment_spec(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>) -> Response {
    let Some((sid, _)) = student_of(&st, &jar) else {
        return (axum::http::StatusCode::UNAUTHORIZED, "no session").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "loading").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    let Some(a) = find_assignment(&snap, &dir, &stem) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such assignment").into_response();
    };
    let mode = a.submission.as_ref().map(|s| s.mode.clone()).unwrap_or_else(|| "none".into());
    let subs: Vec<JValue> = {
        let db = st.0.db.lock().unwrap();
        let mut s = db
            .prepare("SELECT id, status, score, max, feedback, created_at FROM submissions WHERE assignment_id=?1 AND student_id=?2 ORDER BY id DESC")
            .unwrap();
        s.query_map(rusqlite::params![a.id, sid], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "status": r.get::<_, String>(1)?,
                "score": r.get::<_, Option<f64>>(2)?,
                "max": r.get::<_, Option<f64>>(3)?,
                "feedback": r.get::<_, Option<String>>(4)?,
                "submitted_at": r.get::<_, i64>(5)?,
                "submitted_label": fmt_epoch(r.get::<_, i64>(5)?),
            }))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    };
    let body = serde_json::json!({
        "assignment": a.id,
        "title": a.title.clone().unwrap_or_else(|| humanize_slug(&a.id)),
        "body": a.body.clone(),
        "module": dir,
        "mode": mode,
        "review": a.review.clone().unwrap_or_else(|| "none".into()),
        "uploads_enabled": cfg.features.uploads,
        "accept": a.submission.as_ref().and_then(|s| if s.accept.is_empty() { None } else { Some(s.accept.clone()) }),
        "max_files": a.submission.as_ref().and_then(|s| s.max_files),
        "max_mb": a.submission.as_ref().and_then(|s| s.max_mb),
        "due": a.due,
        "fields": a.fields,
        "submissions": subs,
    });
    axum::Json(body).into_response()
}

async fn me_progress(State(st): State<AppState>, jar: CookieJar) -> Response {
    let Some((sid, _)) = student_of(&st, &jar) else {
        return (axum::http::StatusCode::UNAUTHORIZED, "no session").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "loading").into_response();
    };
    let out = {
        let db = st.0.db.lock().unwrap();
        let _ = &snap;
        let quizzes: Vec<(String, String, Option<f64>)> = {
            let mut s = db
                .prepare("SELECT quiz_id, student_id, MAX(score) FROM quiz_attempts WHERE student_id=?1 GROUP BY quiz_id")
                .unwrap();
            s.query_map([&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        let subs: Vec<(String, String, Option<f64>, Option<f64>)> = {
            let mut s = db
                .prepare("SELECT assignment_id, status, score, max FROM (SELECT assignment_id, status, score, max FROM submissions WHERE student_id=?1 ORDER BY id DESC) GROUP BY assignment_id")
                .unwrap();
            s.query_map([&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        let done: Vec<String> = {
            let mut s = db
                .prepare("SELECT DISTINCT dir || '/' || src FROM embed_completions WHERE student_id=?1")
                .unwrap();
            s.query_map([&sid], |r| r.get::<_, String>(0))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        let labs: Vec<JValue> = {
            let mut s = db
                .prepare("SELECT dir, src, SUM(score), SUM(max) FROM bridge_grades WHERE student_id=?1 GROUP BY dir, src")
                .unwrap();
            s.query_map([&sid], |r| Ok(serde_json::json!({"item": r.get::<_, String>(0)? + "/" + &r.get::<_, String>(1)?, "score": r.get::<_, f64>(2)?, "max": r.get::<_, f64>(3)?})))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        serde_json::json!({
            "learner": sid,
            "quizzes": quizzes.iter().map(|(q, _, best)| serde_json::json!({"quiz": q, "best_score": best})).collect::<Vec<_>>(),
            "submissions": subs.iter().map(|(r, status, score, max)| serde_json::json!({"ref": r, "status": status, "score": score, "max": max})).collect::<Vec<_>>(),
            "completed_interactives": done,
            "bridge_lab_grades": labs,
        })
    };
    axum::Json(out).into_response()
}

async fn quiz_show(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return Redirect::to("/").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    let Some((_, quiz, page_fields)) = find_quiz(&snap, &dir, &stem) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such quiz").into_response();
    };
    let limit = quiz.attempts.or(cfg.features.attempts);

    let db = st.0.db.lock().unwrap();
    let used: u32 = db
        .query_row(
            "SELECT COUNT(*) FROM quiz_attempts WHERE quiz_id=?1 AND student_id=?2",
            rusqlite::params![quiz.id, sid],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let extra_credit = retake_credit(&db, &quiz.id, &sid);
    let blocked = limit.is_some_and(|l| used >= l + extra_credit);

    // Attempts, newest first; newest attempt gets the per-question detail.
    let mut attempts_html = String::new();
    let mut stmt = db
        .prepare("SELECT id, attempt_no, score, auto_max, CAST(COALESCE(flagged,0) AS INTEGER) FROM quiz_attempts WHERE quiz_id=?1 AND student_id=?2 ORDER BY id DESC")
        .unwrap();
    let show_answers = reveal_open(&quiz, cfg.features.reveal_answers.as_deref(), blocked);
    let attempts: Vec<(i64, i64, f64, f64, i64)> = stmt
        .query_map(rusqlite::params![quiz.id, sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, i64>(4)?)))
        .map(|rows| {
            let mut v = Vec::new();
            for row in rows {
                match row {
                    Ok(t) => v.push(t),
                    Err(e) => eprintln!("attempt row read error: {e}"),
                }
            }
            v
        })
        .unwrap_or_default();
    for (i, (aid, no, score, amax, flagged)) in attempts.iter().enumerate() {
        attempts_html.push_str(&format!(
            "<details class=attempt{}><summary>attempt {no} · <strong>{score:.1} / {amax:.0}</strong> auto-graded{}</summary>",
            if i == 0 { " open" } else { "" },
            if *flagged == 1 { " &middot; <span class=overdue>after time limit &mdash; flagged</span>" } else { "" }
        ));
        {
            let reveal_cols = if show_answers { "<th>your answer</th><th>correct answer</th>" } else { "" };
            attempts_html.push_str(&format!("<table class=qdetail><tr><th>q</th><th>question</th>{}<th style=\"text-align:right\">result</th></tr>", reveal_cols));
            let mut ds = db
                .prepare("SELECT q_index, score, max, needs_review, answer_json FROM question_scores WHERE attempt_id=?1 ORDER BY q_index")
                .unwrap();
            let details = ds
                .query_map([aid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<String>>(4)?)))
                .map(|rows| rows.flatten().collect::<Vec<_>>())
                .unwrap_or_default();
            for (qi, score, max, review, ans_json) in details {
                let label = match quiz.questions.get(qi as usize) {
                    Some(q) => esc(&q.prompt),
                    None => String::from("(question removed from quiz)"),
                };
                let qdef = quiz.questions.get(qi as usize);
                let (kind, options) = match &qdef { Some(q) => (q.kind.clone(), q.options.clone()), None => (QuestionKind::Text, Vec::new()) };
                let yours_val: Option<JValue> = ans_json.as_deref().and_then(|j| serde_json::from_str(j).ok());
                let why = if show_answers {
                    qdef
                        .as_ref()
                        .and_then(|q| q.explain.clone())
                        .map(|e| format!("<div class=why><span class=whytag>WHY</span>{}</div>", esc(&e)))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let ans_cols = if show_answers {
                    format!("<td class=\"ans yours\">{}</td><td class=\"ans corr\">{}</td>",
                        answer_display(&kind, yours_val.as_ref(), &options),
                        answer_display(&kind, qdef.and_then(|q| q.answer.as_ref()), &options))
                } else { String::new() };
                let res = if review == 1 {
                    format!("<span class=pending>pending review</span>")
                } else {
                    let s = score.unwrap_or(0.0);
                    let word = if s >= max - 1e-9 { "<span class=ok>correct</span>" } else { "<span class=wrong>incorrect</span>" };
                    format!("{} <span class=scnum>{:.1}/{:.1}</span>", word, s, max)
                };
                attempts_html.push_str(&format!("<tr><td><span class=qnum>Q{}</span></td><td>{}{}</td>{}<td class=\"sc\">{}</td></tr>", qi + 1, label, why, ans_cols, res));
            }
            attempts_html.push_str("</table></details>");
        }
    }

    // Attempt form.
    let mut form = String::new();
    if blocked {
        // v0.2.38: learner-side retake button exists only under retakes:open;
        // strict says no, agent defers to the reviewing agent.
        form.push_str(&match retake_policy(&quiz) {
            "open" => format!(
            "<div class=retakebar><form method=post action=\"/m/{}/quiz/{}/retake\"><button type=submit class=btnprimary>Retake — new attempt</button></form>\
             <p class=limitnote>Attempt limit reached ({}). Your results stand; a retake adds one new attempt (max 3 per quiz).</p></div>",
            esc(&dir), esc(&stem),
            limit.unwrap_or(0)
            ),
            "agent" => format!(
                "<p class=limitnote>Attempt limit reached ({}). Your results stand — a retake must be granted by the reviewing agent.</p>",
                limit.unwrap_or(0)
            ),
            _ => format!(
                "<p class=limitnote>Attempt limit reached ({}). Your results stand — this quiz is retakes: strict.</p>",
                limit.unwrap_or(0)
            ),
        });
    } else {
        let chips: String = (0..quiz.questions.len())
            .map(|k| format!("<button type=button class=qchip data-i={k}>Q{}</button>", k + 1))
            .collect();
        let tlimit = quiz.time_limit_min.unwrap_or(0);
        form.push_str(&format!(
            "<div class=gate id=gatebox><button id=startbtn type=button class=btnprimary>Start attempt {}{}</button><span class=note>{}Answers save only when you submit.</span></div><nav class=qnav id=qnav hidden>{}</nav><form method=post id=quizform data-limit={} hidden><input type=hidden name=_started id=startedat>",
            used + 1,
            if tlimit > 0 { format!(" &middot; {} min limit", tlimit) } else { String::new() },
            if tlimit > 0 { format!("A {}-minute timer starts when you begin; the quiz auto-submits at zero. ", tlimit) } else { String::new() },
            chips,
            tlimit
        ));
        for (i, q) in quiz.questions.iter().enumerate() {
            let maxv = q.max.unwrap_or(1.0);
            let fields: Vec<String> = q.fields.clone().unwrap_or_else(|| page_fields.clone());
            let field_badges: String = fields
                .iter()
                .map(|f| format!("<span class=badge>{}</span>", esc(f)))
                .collect();
            form.push_str(&format!(
                "<fieldset class=qcard id=qcard{}><legend><span class=qnum>Q{}</span>{} <span class=max>{:.1} pt{}</span></legend>",
                i,
                i + 1,
                esc(&q.prompt),
                maxv,
                if fields.is_empty() { String::new() } else { format!(" · {}", field_badges) }
            ));
            match q.kind {
                QuestionKind::Mcq => {
                    form.push_str("<div class=opts>");
                    for (oi, opt) in q.options.iter().enumerate() {
                        form.push_str(&format!(
                            "<label><input type=radio name=q{i} value=\"{oi}\"> {}</label>",
                            esc(opt)
                        ));
                    }
                    form.push_str("</div>");
                }
                QuestionKind::Tf => form.push_str(&format!(
                    "<label><input type=radio name=q{i} value=true> True</label>\
                     <label><input type=radio name=q{i} value=false> False</label>"
                )),
                QuestionKind::Num => form.push_str(&format!(
                    "<input type=number step=any name=q{i}> {}",
                    q.tol.map(|t| format!("(within ±{t})")).unwrap_or_default()
                )),
                QuestionKind::Text => {
                    form.push_str(&format!("<textarea name=q{i} rows=4 placeholder=\"Type your answer\"></textarea>",));
                    form.push_str("<p class=note>Free-text answers go to the reviewing agent, not instant grading.</p>");
                }
            }
            form.push_str("</fieldset>");
        }
        form.push_str(&format!(
            "<div class=submitbar><button id=subbtn disabled>Submit answers</button><span class=attemptstate>answer a question to enable &nbsp;·&nbsp; {} &nbsp;·&nbsp; <span id=answered>0/{}</span> answered</span><span class=mchip id=quiztime></span></div>",
            match limit {
                Some(l) => format!("attempt {} of {}", used + 1, l),
                None => "unlimited attempts".to_string(),
            },
            quiz.questions.len()
        ));
        form.push_str("</form>");
    }

    let qname = format!("{} quiz", humanize_slug(&quiz.id));
    if !attempts_html.is_empty() {
        let total: f64 = quiz.questions.iter().map(|q| q.max.unwrap_or(1.0)).sum();
        let best = attempts.iter().fold(0f64, |acc, (_, _, sc, _, _)| if *sc > acc { *sc } else { acc });
        let grade_class = if total > 0.0 && best / total >= 0.85 { "g-hi" } else if total > 0.0 && best / total >= 0.5 { "g-mid" } else { "g-lo" };
        attempts_html = format!("<div class=past><div class=pasthead>final grade: <strong class={grade_class}>{:.1} / {:.1}</strong> · best of {} attempt(s)</div>{}</div>", best, total, attempts.len(), attempts_html);
    }
    let live_heading = if blocked { String::new() } else { format!("<h3 class=livehead>Attempt {} — ready to start</h3>", used + 1) };
    let body = format!(
        "{}<h1>{}</h1><div class=meta><span class=mchip>AUTO-GRADED</span><span class=mchip>{} QUESTIONS</span><a class=mchip href=\"/m/{}\">&larr; back to module</a></div>{}{}{}<script>(function(){{var b=document.getElementById('subbtn');if(!b)return;var f=b.closest('form');var st=document.getElementById('answered');var N={};
var chips=[].slice.call(document.querySelectorAll('.qchip'));
var fs=function(){{return [].slice.call(document.querySelectorAll('.qcard'));}};
function upd(){{var n=0;fs().forEach(function(c,k){{var a=c.querySelector('input[type=radio]:checked,textarea:not(:placeholder-shown),input[type=number]:not(:placeholder-shown)');if(a){{n++;if(chips[k])chips[k].classList.add('done');}}else{{if(chips[k])chips[k].classList.remove('done');}}}});st.textContent=n+'/'+N;b.disabled=(n===0);}}
f.addEventListener('change',upd);f.addEventListener('input',upd);
var start=document.getElementById('startbtn');var nav=document.getElementById('qnav');var tEl=document.getElementById('quiztime');
var L=+f.getAttribute('data-limit')||0;
if(start){{start.onclick=function(){{document.getElementById('gatebox').remove();nav.hidden=false;f.hidden=false;document.getElementById('startedat').value=Date.now();f.scrollIntoView({{behavior:'smooth',block:'start'}});
 if(L>0){{var dl=Date.now()+L*60000;tEl.textContent='TIME '+L+':00';var iv=setInterval(function(){{var sec=Math.max(0,Math.round((dl-Date.now())/1000));tEl.textContent='TIME '+Math.floor(sec/60)+':'+('0'+(sec%60)).slice(-2);if(sec<=0){{clearInterval(iv);b.textContent='Time up — submitting…';f.submit();}}}},250);}}
}};}}
chips.forEach(function(c){{c.onclick=function(){{var el=document.getElementById('qcard'+c.getAttribute('data-i'));if(el)el.scrollIntoView({{behavior:'smooth',block:'center'}});}};}});
upd();}})();</script>",
        crumbs(&[
            (nav_title().as_str(), Some("/")),
            (module_title(&snap, &dir).as_str(), Some(&format!("/m/{}", dir))),
            (qname.as_str(), None),
        ]),
        esc(&qname),
        quiz.questions.len(),
        esc(&dir),
        attempts_html,
        live_heading,
        form,
        quiz.questions.len()
    );
    Html(page_shell(&qname, Some(&name), &format!("<i data-nk=modules></i>{}", body))).into_response()
}

// v0.2.38: retake grants are policy-gated. strict (default) blocks; agent
// requires the Bearer agent token (optional ?student=ID); open keeps the
// legacy learner-side button with the 3-extra cap.
async fn quiz_retake(
    State(st): State<AppState>,
    AxPath((dir, stem)): AxPath<(String, String)>,
    headers: HeaderMap,
    AxQuery(q): AxQuery<HashMap<String, String>>,
) -> Response {
    let Some(snap) = maybe_reload(&st).await else {
        return Redirect::to("/").into_response();
    };
    let Some((_, quiz, _)) = find_quiz(&snap, &dir, &stem) else {
        return (StatusCode::NOT_FOUND, "no such quiz").into_response();
    };
    let back = format!("/m/{}/quiz/{}", dir, stem);
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .contains("text/html");
    let sid = match retake_policy(&quiz) {
        "strict" => {
            return retake_denied(
                wants_html,
                &back,
                StatusCode::FORBIDDEN,
                &format!("'{}' has retakes: strict — attempts are final. Set retakes:'agent' or 'open' in the quiz JSON to allow more.", quiz.id),
            );
        }
        "agent" => {
            if !agent_ok(&headers) {
                return retake_denied(
                    wants_html,
                    &back,
                    StatusCode::UNAUTHORIZED,
                    &format!("'{}' has retakes: agent — POST .../retake must carry the Bearer agent token (optional ?student=ID; defaults to the local learner).", quiz.id),
                );
            }
            q.get("student").cloned().unwrap_or_else(|| "guest".to_string())
        }
        _ => "guest".to_string(),
    };
    let db = st.0.db.lock().unwrap();
    let credit = retake_credit(&db, &quiz.id, &sid);
    if credit >= 3 {
        return retake_denied(wants_html, &back, StatusCode::FORBIDDEN, &format!("retake cap reached ({credit}/3) for '{}'.", quiz.id));
    }
    db.execute(
        "INSERT INTO quiz_retakes(quiz_id, student_id, extra, at) VALUES (?1, ?2, 1, ?3)",
        rusqlite::params![quiz.id, sid, now_ts()],
    )
    .ok();
    if wants_html {
        Redirect::to(&back).into_response()
    } else {
        Json(json!({ "ok": true, "quiz": quiz.id, "student": sid, "retakes_granted": credit + 1 })).into_response()
    }
}

fn retake_denied(wants_html: bool, back: &str, status: StatusCode, msg: &str) -> Response {
    if wants_html {
        // The quiz page's blocked-policy note already explains the situation.
        Redirect::to(back).into_response()
    } else {
        (status, Json(json!({ "error": msg, "field": "retakes" }))).into_response()
    }
}

async fn quiz_submit(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>, Form(answers): Form<HashMap<String, String>>) -> Response {
    let Some((sid, _)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return Redirect::to("/").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    let Some((_, quiz, page_fields)) = find_quiz(&snap, &dir, &stem) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such quiz").into_response();
    };
    let limit = quiz.attempts.or(cfg.features.attempts);

    let db = st.0.db.lock().unwrap();
    let used: u32 = db
        .query_row(
            "SELECT COUNT(*) FROM quiz_attempts WHERE quiz_id=?1 AND student_id=?2",
            rusqlite::params![quiz.id, sid],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let extra_credit = retake_credit(&db, &quiz.id, &sid);
    if limit.is_some_and(|l| used >= l + extra_credit) {
        return Redirect::to(&format!("/m/{}/quiz/{}", dir, stem)).into_response();
    }

    // Create the attempt row first so question scores hang off its id.
    db.execute(
        "INSERT INTO quiz_attempts(quiz_id, student_id, attempt_no, score, auto_max, submitted_at) VALUES (?1, ?2, ?3, 0, 0, ?4)",
        rusqlite::params![quiz.id, sid, used + 1, now_ts()],
    )
    .ok();
    let attempt_id = db.last_insert_rowid();

    // client-reported start stamp -> duration + time-limit flag (server-side guard)
    let started_ms: Option<i64> = answers.get("_started").and_then(|v| v.trim().parse::<i64>().ok());
    let (dur, flagged) = match (quiz.time_limit_min, started_ms) {
        (Some(lim), Some(ms)) => {
            let d = (now_ts() as f64) - (ms as f64) / 1000.0;
            (Some(d.max(0.0)), if d > (lim as f64) * 60.0 + 60.0 { 1 } else { 0 })
        }
        _ => (None, 0),
    };
    db.execute(
        "UPDATE quiz_attempts SET duration_seconds=?1, flagged=?2 WHERE id=?3",
        rusqlite::params![dur, flagged, attempt_id],
    )
    .ok();

    let mut total = 0.0f64;
    let mut auto_max = 0.0f64;

    for (i, q) in quiz.questions.iter().enumerate() {
        let qid = q.id.clone().unwrap_or_else(|| format!("q{}", i + 1));
        let maxv = q.max.unwrap_or(1.0);
        let fields: Vec<String> = q.fields.clone().unwrap_or_else(|| page_fields.clone());
        let fields_json = serde_json::to_string(&fields).unwrap_or_else(|_| "[]".into());
        let sub = answers.get(&format!("q{i}"));

        if matches!(q.kind, QuestionKind::Text) {
            // v0.2.39 keyword-group auto-pass (pass_if_any): cuts agent review
            // load on questions whose grading is keyword coverage. Full match is
            // auto-graded outright; a partial match banks provisional
            // per-group credit but stays queued so the reviewing agent can
            // override via the normal review grade.
            let (score_cell, needs_review, matched_groups, groups_total) = match q.pass_if_any.as_deref() {
                Some(gs) if !gs.is_empty() => {
                    let text = sub.map(|s| s.to_lowercase()).unwrap_or_default();
                    let matched = gs
                        .iter()
                        .filter(|g| g.iter().any(|k| text.contains(&k.to_lowercase())))
                        .count();
                    let total = gs.len();
                    let provisional = maxv * (matched as f64) / (total as f64);
                    if matched == total {
                        (Some(provisional), 0, matched, total)
                    } else {
                        (Some(provisional), 1, matched, total)
                    }
                }
                _ => (None, 1, 0, 0),
            };
            db.execute(
                "INSERT INTO question_scores(attempt_id, q_index, qid, kind, answer_json, score, max, needs_review, fields_json) VALUES (?1, ?2, ?3, 'text', ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![attempt_id, i as i64, qid, json!(sub.cloned()).to_string(), score_cell, maxv, needs_review, fields_json],
            )
            .ok();
            if needs_review == 1 {
                db.execute(
                    "INSERT INTO review_queue(kind, student_id, ref_, payload_json, created_at) VALUES ('text_answer', ?1, ?2, ?3, ?4)",
                    rusqlite::params![
                        sid,
                        format!("{}#{}", quiz.id, qid),
                        json!({ "q_index": i, "qid": qid, "prompt": q.prompt, "answer": sub.cloned(), "max": maxv, "fields": fields,
                                "pass_if_any": q.pass_if_any,
                                "groups_matched": if groups_total > 0 { Some(matched_groups) } else { None } }).to_string(),
                        now_ts()
                    ],
                )
                .ok();
            }
            if let Some(s) = score_cell {
                total += s;
                auto_max += maxv;
            }
            continue;
        }

        let (score, answer_json) = grade(q, sub);
        total += score;
        auto_max += maxv;
        db.execute(
            "INSERT INTO question_scores(attempt_id, q_index, qid, kind, answer_json, score, max, needs_review, fields_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            rusqlite::params![attempt_id, i as i64, qid, kind_name(&q.kind), answer_json.to_string(), score, maxv, fields_json],
        )
        .ok();
    }
    db.execute(
        "UPDATE quiz_attempts SET score=?1, auto_max=?2 WHERE id=?3",
        rusqlite::params![total, auto_max, attempt_id],
    )
    .ok();
    Redirect::to(&format!("/m/{}/quiz/{}", dir, stem)).into_response()
}

// ---------- bridge (custom elements participate in grading/review) ----------

const BRIDGE_LISTENER_SCRIPT: &str = r#"<script>
(function(){
  window.addEventListener('message', function(e){
    var d = e.data;
    if (!d || d.constellation !== 1) return;
    var src = '';
    var frames = document.querySelectorAll('iframe[data-bridge-src]');
    for (var i = 0; i < frames.length; i++) {
      if (frames[i].contentWindow === e.source) { src = frames[i].getAttribute('data-bridge-src'); break; }
    }
    d._src = src;
    fetch(location.pathname.replace(/^\/m\//, '/api/bridge/'), {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify(d)
    });
  });
})();
</script>"#;

fn resolve_asset(root: &Path, dir: &str, rest: &str) -> Option<PathBuf> {
    let courses = root.join("courses").canonicalize().ok()?;
    let candidate = courses.join(dir).join(rest).canonicalize().ok()?;
    if !candidate.starts_with(&courses) || candidate.is_dir() {
        return None;
    }
    Some(candidate)
}

fn resolve_site(root: &Path, name: &str, rest: &str) -> Option<PathBuf> {
    let sites = root.join("sites").canonicalize().ok()?;
    let rest = rest.trim_start_matches('/'); // trailing-slash routes hand us "/"
    let mut candidate = sites.join(name);
    if !rest.is_empty() {
        candidate = candidate.join(rest);
    }
    if candidate.is_dir() {
        candidate = candidate.join("index.html");
    }
    let candidate = candidate.canonicalize().ok()?;
    if !candidate.starts_with(&sites) || candidate.is_dir() {
        return None;
    }
    Some(candidate)
}

async fn serve_site(
    st: &AppState,
    name: &str,
    rest: &str,
    jar: &CookieJar,
) -> Response {
    let _snap = maybe_reload(st).await;
    if student_of(st, jar).is_none() {
        return (axum::http::StatusCode::SEE_OTHER, [(header::LOCATION, "/login")], "").into_response();
    }
    let candidate = match resolve_site(&st.0.root, name, rest) {
        Some(c) => c,
        None => return (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    };
    match fs::read(&candidate) {
        Ok(bytes) => ([(header::CONTENT_TYPE, content_type(&candidate))], bytes).into_response(),
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn site_root(
    State(st): State<AppState>,
    AxPath(name): AxPath<String>,
    jar: CookieJar,
) -> Response {
    serve_site(&st, &name, "", &jar).await
}

async fn site_host(
    State(st): State<AppState>,
    AxPath((name, rest)): AxPath<(String, String)>,
    jar: CookieJar,
) -> Response {
    serve_site(&st, &name, &rest, &jar).await
}

async fn asset(State(st): State<AppState>, AxPath((dir, rest)): AxPath<(String, String)>) -> Response {
    let candidate = match resolve_asset(&st.0.root, &dir, &rest) {
        Some(c) => c,
        None => return (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    };
    match fs::read(&candidate) {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, content_type(&candidate)),
                // Second sandbox layer on top of the iframe attribute.
                (header::CONTENT_SECURITY_POLICY, "sandbox allow-scripts allow-modals"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Same as `/assets/...` but appends the frozen bridge API script so the
/// embedded element gets `constellation.user/complete/grade/review`.
async fn bridge_asset(State(st): State<AppState>, jar: CookieJar, AxPath((dir, rest)): AxPath<(String, String)>) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let candidate = match resolve_asset(&st.0.root, &dir, &rest) {
        Some(c) => c,
        None => return (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let is_html = matches!(candidate.extension().and_then(|e| e.to_str()), Some("html") | Some("htm"));
    if !is_html {
        return asset(State(st), AxPath((dir, rest))).await;
    }
    match fs::read_to_string(&candidate) {
        Ok(text) => {
            let user_json = serde_json::to_string(&json!({ "id": sid, "name": name, "dir": dir }))
                .unwrap_or_else(|_| "{}".into())
                .replace('<', "\\u003c");
            let script = format!(
                r#"<script>
(function(){{
  var U = {user_json};
  function send(m) {{ parent.postMessage(Object.assign(m, {{ constellation: 1 }}), '*'); }}
  window.constellation = {{
    user:  function() {{ return U; }},
    complete: function() {{ send({{ op: 'complete' }}); }},
    grade:  function(qid, score, max) {{ send({{ op: 'grade', qid: qid, score: score, max: max }}); }},
    review: function(payload) {{ send({{ op: 'review', payload: payload }}); }}
  }};
}})();
</script>"#
            );
            // Inject into <head> so window.constellation exists BEFORE any
            // script in the agent-authored element runs.
            let lower = text.to_lowercase();
            let html_out = match lower.find("<head").map(|p| p + text[p..].find('>').unwrap_or(0) + 1) {
                Some(gt) if lower.contains("<head") => format!("{}{}{}", &text[..gt], script, &text[gt..]),
                _ => format!("{script}\n{text}"),
            };
            (
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CONTENT_SECURITY_POLICY, "sandbox allow-scripts allow-modals"),
                ],
                html_out,
            )
                .into_response()
        }
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn api_bridge(State(st): State<AppState>, jar: CookieJar, AxPath(dir): AxPath<String>, Json(body): Json<JValue>) -> Response {
    let Some((sid, _)) = student_of(&st, &jar) else {
        return (axum::http::StatusCode::UNAUTHORIZED, "sign in").into_response();
    };
    let Some(snap) = st.0.snap.read().await.clone() else {
        return (axum::http::StatusCode::NOT_FOUND, "no course").into_response();
    };
    if !snap.outcome.modules.iter().any(|m| m.name == dir) {
        return (axum::http::StatusCode::NOT_FOUND, "no such module").into_response();
    }
    let src = body.get("_src").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let op = body.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let db = st.0.db.lock().unwrap();
    match op {
        "complete" => {
            db.execute(
                "INSERT OR IGNORE INTO embed_completions(student_id, dir, src, completed_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![sid, dir, src, now_ts()],
            )
            .ok();
            "ok".into_response()
        }
        "grade" => {
            let qid = body.get("qid").and_then(|v| v.as_str()).unwrap_or("q");
            let score = body.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let max = body.get("max").and_then(|v| v.as_f64()).unwrap_or(1.0);
            db.execute(
                "INSERT INTO bridge_grades(student_id, dir, src, qid, score, max, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![sid, dir, src, qid, score, max, now_ts()],
            )
            .ok();
            "ok".into_response()
        }
        "review" => {
            let payload = body.get("payload").cloned().unwrap_or_else(|| json!({}));
            db.execute(
                "INSERT INTO review_queue(kind, student_id, ref_, payload_json, created_at) VALUES ('bridge', ?1, ?2, ?3, ?4)",
                rusqlite::params![sid, format!("{dir}/{src}"), payload.to_string(), now_ts()],
            )
            .ok();
            "ok".into_response()
        }
        _ => (axum::http::StatusCode::BAD_REQUEST, "unknown op").into_response(),
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

// ---------- deadlines + competency radar ----------

/// Current UTC time as "YYYY-MM-DDTHH:MM" — same shape as agent-authored `due`
/// values, so deadline comparison is a plain lexicographic string compare.
fn now_iso() -> String {
    let secs = now_ts();
    let days = secs.div_euclid(86400) as i64;
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y0 = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y0 + 1 } else { y0 };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}", y, m, d, rem / 3600, (rem % 3600) / 60)
}

/// "YYYY-MM-DDTHH:MM" (or date-only) -> epoch seconds. Bad strings -> None.
fn iso_to_epoch(s: &str) -> Option<i64> {
    let date = &s[..10.min(s.len())];
    let mut it = date.split('-');
    let y = it.next()?.parse::<i64>().ok()?;
    let m = it.next()?.parse::<i64>().ok()?;
    let d = it.next()?.parse::<i64>().ok()?;
    let (hh, mm) = match s.get(11..) {
        Some(t) => {
            let mut t = t.split(':');
            (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?)
        }
        None => (0, 0),
    };
    let y0 = if m <= 2 { y - 1 } else { y };
    let era = if y0 >= 0 { y0 } else { y0 - 399 } / 400;
    let yoe = y0 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400 + hh * 3600 + mm * 60)
}

fn module_page_fields(snap: &Snapshot, dir: &str) -> Vec<String> {
    snap.outcome.modules
        .iter()
        .find(|m| m.name == dir)
        .and_then(|m| {
            m.items.iter().find_map(|i| {
                if let Item::Page(p) = i {
                    Some(fm_fields(p))
                } else {
                    None
                }
            })
        })
        .unwrap_or_default()
}

fn assignment_fields(snap: &Snapshot, aid: &str) -> Vec<String> {
    snap.outcome
        .modules
        .iter()
        .flat_map(|m| m.items.iter())
        .find_map(|i| {
            if let Item::Assignment { parsed, .. } = i {
                if parsed.id == aid {
                    return Some(parsed.fields.clone().unwrap_or_default());
                }
            }
            None
        })
        .unwrap_or_default()
}

/// All graded sources for a student, grouped by competency field:
/// graded quiz questions (per-question fields), bridge-graded embeds (page fields),
/// graded submissions (assignment fields). Mastery = sum(score)/sum(max).
fn field_aggregates(st: &AppState, snap: &Snapshot, sid: &str) -> Vec<(String, String, f64, f64)> {
    let cfg = snap.outcome.config.as_ref().unwrap();
    let mut agg: HashMap<String, (f64, f64)> = HashMap::new();
    {
        let db = st.0.db.lock().unwrap();
        let mut s = db
            .prepare("SELECT qs.fields_json, qs.score, qs.max FROM question_scores qs JOIN quiz_attempts qa ON qa.id = qs.attempt_id WHERE qa.student_id=?1 AND qs.score IS NOT NULL")
            .unwrap();
        let rows = s
            .query_map([sid], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, f64>(2)?)))
            .map(|rows| rows.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        for (fj, score, max) in rows {
            let fields: Vec<String> = fj
                .as_deref()
                .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
                .unwrap_or_default();
            for f in fields {
                let e = agg.entry(f).or_insert((0.0, 0.0));
                e.0 += score.unwrap_or(0.0);
                e.1 += max;
            }
        }
        let mut s2 = db.prepare("SELECT dir, score, max FROM bridge_grades WHERE student_id=?1").unwrap();
        let bg = s2
            .query_map([sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?)))
            .map(|rows| rows.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        for (dir, score, max) in bg {
            let fields = module_page_fields(snap, &dir);
            if fields.is_empty() {
                continue; // unlabeled bridge grades stay out of the radar
            }
            for f in fields {
                let e = agg.entry(f).or_insert((0.0, 0.0));
                e.0 += score;
                e.1 += max;
            }
        }
        let mut s3b = db.prepare("SELECT fields_json, score, max FROM drop_grades WHERE student_id=?1").unwrap();
        let drops = s3b
            .query_map([sid], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?)))
            .map(|rows| rows.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        for (fj, score, max) in drops {
            let fields: Vec<String> = fj
                .as_deref()
                .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
                .unwrap_or_default();
            if fields.is_empty() {
                continue;
            }
            for f in fields {
                let e = agg.entry(f).or_insert((0.0, 0.0));
                e.0 += score;
                e.1 += max;
            }
        }
        let mut s3 = db.prepare("SELECT assignment_id, score, max FROM submissions WHERE student_id=?1 AND score IS NOT NULL").unwrap();
        let subs = s3
            .query_map([sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?)))
            .map(|rows| rows.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        for (aid, score, max) in subs {
            let fields = assignment_fields(snap, &aid);
            if fields.is_empty() {
                continue;
            }
            for f in fields {
                let e = agg.entry(f).or_insert((0.0, 0.0));
                e.0 += score;
                e.1 += max;
            }
        }
    }
    let mut out: Vec<(String, String, f64, f64)> = Vec::new();
    for cf in &cfg.competency_fields {
        let (sc, mx) = agg.remove(&cf.id).unwrap_or((0.0, 0.0));
        out.push((cf.id.clone(), cf.label.clone().unwrap_or_else(|| cf.id.clone()), sc, mx));
    }
    for (id, (sc, mx)) in agg {
        out.push((id.clone(), id, sc, mx));
    }
    out
}

/// Dependency-free spider chart: inline SVG, themed with the dark palette.
fn radar_svg(axes: &[(String, f64)]) -> String {
    let n = axes.len().max(1);
    let (cx, cy, r) = (230.0f64, 195.0, 140.0);
    let ang = |i: usize| std::f64::consts::PI * -0.5 + (std::f64::consts::PI * 2.0 * i as f64) / n as f64;
    let pt = |i: usize, rr: f64| (cx + rr * ang(i).cos(), cy + rr * ang(i).sin());
    let mut svg = String::from(r##"<svg viewBox="0 0 460 400" width="100%" style="max-width:520px" xmlns="http://www.w3.org/2000/svg">"##);
    for k in 1..=4 {
        let rr = r * k as f64 / 4.0;
        let pts: String = (0..n).map(|i| { let (x, y) = pt(i, rr); format!("{:.1},{:.1} ", x, y) }).collect();
        svg.push_str(&format!(r##"<polygon points="{pts}" fill="none" stroke="#4e6a94" stroke-width="1.8"/>"##));
        svg.push_str(&format!(r##"<text x="{:.1}" y="{:.1}" fill="#5d7396" font-size="10" font-family="ui-monospace,monospace" text-anchor="start">{}%</text>"##, cx + 4.0, cy - rr + 10.0, k * 25));
    }
    for (i, (label, mastery)) in axes.iter().enumerate() {
        let (x, y) = pt(i, r);
        svg.push_str(&format!(r##"<line x1="{cx}" y1="{cy}" x2="{x:.1}" y2="{y:.1}" stroke="#4e6a94" stroke-width="1.8"/>"##));
        let (lx, ly) = pt(i, r + 26.0); let ly = ly.max(14.0);
        let ly2 = ly + 15.0;
        svg.push_str(&format!(
            r##"<text x="{lx:.1}" y="{ly:.1}" fill="#cbd5e1" font-size="13" text-anchor="middle">{}</text>"##,
            esc(label)
        ));
        svg.push_str(&format!(
            r##"<text x="{lx:.1}" y="{ly2:.1}" fill="#94a3b8" font-size="11" text-anchor="middle">{:.0}%</text>"##,
            mastery * 100.0
        ));
    }
    if axes.iter().any(|(_, m)| *m > 0.015) {
        let pts: String = axes
            .iter()
            .enumerate()
            .map(|(i, (_, m))| {
                let (x, y) = pt(i, r * m.max(0.06));
                format!("{:.1},{:.1} ", x, y)
            })
            .collect();
        svg.push_str(&format!(r##"<polygon points="{pts}" fill="rgba(52,211,153,0.18)" stroke="#3ee6a6" stroke-width="2.5"/>"##));
        for (i, (_, m)) in axes.iter().enumerate() {
            if *m <= 0.015 {
                continue;
            }
            let (x, y) = pt(i, r * m);
            svg.push_str(&format!(r##"<circle cx="{x:.1}" cy="{y:.1}" r="3.5" fill="#34d399"/>"##));
        }
    }
    svg.push_str("</svg>");
    svg
}

async fn radar_page(State(st): State<AppState>, jar: CookieJar) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return Redirect::to("/").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    if cfg.competency_fields.is_empty() {
        return Html(page_shell(
            "Competency radar",
            Some(&name),
            "<h1>Competency radar</h1><p class=note>This course has no <code>competency_fields</code> configured — the radar is agent-optional. Add fields to <code>config/course.yaml</code> and label quiz questions or pages with them.</p>",
        ))
        .into_response();
    }
    let axes = field_aggregates(&st, &snap, &sid);
    let svg = radar_svg(
        &axes
            .iter()
            .map(|(_, label, sc, mx)| (label.clone(), if *mx > 0.0 { sc / mx } else { 0.0 }))
            .collect::<Vec<_>>(),
    );
    let takeaway;
    {
        let mut ranked: Vec<(&String, f64, f64, f64)> = axes.iter().map(|(_, l, sc, mx)| (l, if *mx > 0.0 { *sc / *mx } else { 0.0 }, *sc, *mx)).collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let graded: Vec<&(&String, f64, f64, f64)> = ranked.iter().filter(|r| r.3 > 0.0).collect();
        if graded.is_empty() {
            takeaway = "Nothing graded yet — quiz scores, lab grades and grade-drop files all feed this radar.".to_string();
        } else {
            let ungraded: Vec<String> = ranked.iter().filter(|r| r.3 == 0.0).map(|r| esc(r.0)).collect();
            let weak = graded.last().unwrap();
            let mut line = if weak.1 < 0.85 {
                format!("Focus next: <strong>{}</strong>, your weakest graded field at {:.0}%.", esc(weak.0), weak.1 * 100.0)
            } else {
                format!("Strong across every graded field ({:.0}% or better).", weak.1 * 100.0)
            };
            if !ungraded.is_empty() { line.push_str(&format!(" Nothing counts yet in {} — graded work there will move the radar.", ungraded.join(", "))); }
            takeaway = line;
        }
    }
    let mut body = String::new();
    body.push_str(&crumbs(&[(nav_title().as_str(), Some("/")), ("Competency radar", None)]));
    body.push_str("<h1>Competency radar</h1>");
    body.push_str(&format!("<div class=takeaway>{}</div>", takeaway));
    body.push_str(&format!("<div class=radar2col>{}<div><h2 style=\"margin-top:0\">Mastery by field</h2><table class=mastery>", svg));
    for (_, label, sc, mx) in &axes {
        let pct = if *mx > 0.0 { *sc / *mx } else { 0.0 };
        body.push_str(&format!(
            "<tr><td class=mname>{}</td><td><div class=mbar><i style=\"width:{:.0}%\"></i></div></td><td class=mscore>{:.0}% &nbsp;{:.1}/{:.1}</td></tr>",
            esc(label), pct * 100.0, pct * 100.0, sc, mx
        ));
    }
    body.push_str("</table></div></div>");

    // Canvas-style grade rollup: every graded item, one row each.
    let rollup: Vec<(String, String, String, String)> = {
        let db = st.0.db.lock().unwrap();
        let mut rows: Vec<(String, String, String, String)> = Vec::new();
        if let Ok(mut q) = db.prepare("SELECT quiz_id, COUNT(*), SUM(auto_max), MAX(score) FROM quiz_attempts WHERE student_id=?1 GROUP BY quiz_id") {
            if let Ok(rs) = q.query_map([&sid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?))
            }) {
                for (id, n, mx, best) in rs.flatten() {
                    rows.push((
                        humanize_slug(&id),
                        "quiz".into(),
                        if best >= mx { "best".into() } else { format!("best of {}", n) },
                        format!("{:.1}/{}", best, mx),
                    ));
                }
            }
        }
        if let Ok(mut q) = db.prepare("SELECT assignment_id, status, score, max FROM (SELECT assignment_id, status, score, max FROM submissions WHERE student_id=?1 ORDER BY id DESC) GROUP BY assignment_id") {
            if let Ok(rs) = q.query_map([&sid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, Option<f64>>(3)?))
            }) {
                for (id, status, sc, mx) in rs.flatten() {
                    let (tag, val) = match (sc, mx) {
                        (Some(sc), Some(mx)) => ("graded".to_string(), format!("{:.1}/{}", sc, mx)),
                        _ => (status, String::new()),
                    };
                    rows.push((humanize_slug(&id), "assignment".into(), tag, val));
                }
            }
        }
        if let Ok(mut q) = db.prepare("SELECT dir, src, SUM(score), SUM(max) FROM bridge_grades WHERE student_id=?1 GROUP BY dir, src") {
            if let Ok(rs) = q.query_map([&sid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?))
            }) {
                for (dir, src, sc, mx) in rs.flatten() {
                    rows.push((format!("{} · {}", dir, src), "lab".into(), "bridge".into(), format!("{:.1}/{}", sc, mx)));
                }
            }
        }
        rows
    };
    if !rollup.is_empty() {
        body.push_str("<h2 id=rollup>Grade rollup</h2><table class=qdetail style='max-width:760px'><tr><th>item</th><th>kind</th><th>standing</th><th style='text-align:right'>score</th></tr>");
        for (item, kind, tag, val) in &rollup {
            body.push_str(&format!(
                "<tr><td>{}</td><td><span class=mtype>{}</span></td><td class=ans>{}</td><td class=sc>{}</td></tr>",
                esc(item),
                esc(kind),
                esc(tag),
                esc(val)
            ));
        }
        body.push_str("</table>");
    }
    body.push_str("<p class=note>Sources: graded quiz questions (per-question field labels, inherited included), bridge-graded interactives, agent-graded submissions, grade drop files (grades/*.json). Fields with no graded work sit at 0.</p>");
    Html(page_shell("Competency radar", Some(&name), &format!("<i data-nk=grades></i>{}", body))).into_response()
}

// ---------- assignments ----------

fn find_assignment(snap: &Snapshot, dir: &str, stem: &str) -> Option<Assignment> {
    let module = snap.outcome.modules.iter().find(|m| m.name == dir)?;
    for item in &module.items {
        if let Item::Assignment { file, parsed } = item {
            if file.file_stem().and_then(|s| s.to_str()) == Some(stem) {
                return Some(parsed.clone());
            }
        }
    }
    None
}

async fn assignment_show(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>, AxQuery(q): AxQuery<HashMap<String, String>>) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/").into_response();
    };
    let Some(snap) = maybe_reload(&st).await else {
        return Redirect::to("/").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    let Some(a) = find_assignment(&snap, &dir, &stem) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such assignment").into_response();
    };
    let now = now_iso();
    let atitle = a.title.clone().unwrap_or_else(|| humanize_slug(&a.id));
    let mut body = format!(
        "{}<h1>{}</h1>",
        crumbs(&[
            (nav_title().as_str(), Some("/")),
            (module_title(&snap, &dir).as_str(), Some(&format!("/m/{}", dir))),
            (atitle.as_str(), None),
        ]),
        esc(&atitle)
    );
    if let Some(err) = q.get("err") {
        body.push_str(&format!("<p class=bad>Submission rejected: {}</p>", esc(err)));
    }
    let mut chips = String::from("<div class=meta>");
    if let Some(f) = &a.fields {
        for x in f {
            chips.push_str(&format!("<span class=mchip>{}</span>", esc(x)));
        }
    }
    chips.push_str(&format!("<span class=mchip>REVIEW: {}</span>", esc(a.review.as_deref().unwrap_or("none"))));
    chips.push_str(&format!("<a class=mchip href=/m/{}>&larr; back to module</a>", esc(&dir)));
    chips.push_str("</div>");
    body.push_str(&chips);
    if let (true, Some(d)) = (cfg.features.deadlines, &a.due) {
        if d.as_str() < now.as_str() {
            body.push_str(&format!("<p class=overdue>Overdue — was due {}</p>", fmt_due(d)));
        } else {
            body.push_str(&format!("<p class=due>Due {}</p>", fmt_due(d)));
        }
    }
    if let Some(md) = a.body.as_deref() {
        // v0.2.38 handout: assignment prose lives in the assignment JSON itself.
        let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        let mut rendered = String::new();
        html::push_html(&mut rendered, MdParser::new_ext(md, opts));
        body.push_str(&format!("<div class=handout>{rendered}</div>"));
    }
    let mode = a.submission.as_ref().map(|s| s.mode.clone()).unwrap_or_else(|| "none".into());
    if mode == "upload" {
        if cfg.features.uploads {
            let s = a.submission.as_ref().unwrap();
            body.push_str(&format!(
                "<form method=post enctype=multipart/form-data class=upload><div class=dropzone><input type=file name=file multiple> <button type=submit>Upload files</button></div></form><p class=note>Accepts {} · up to {} file(s) · {} MB max</p>",
                esc(&s.accept.join(", ")),
                s.max_files.unwrap_or(5),
                s.max_mb.unwrap_or(20)
            ));
        } else {
            body.push_str("<p class=bad>Uploads are disabled for this course (features.uploads).</p>");
        }
    } else if mode == "answer" {
        body.push_str("<form method=post enctype=application/x-www-form-urlencoded><textarea name=answer rows=8 placeholder='Your answer'></textarea><br><button type=submit>Submit</button></form><p class=note>Answers post as a urlencoded <code>answer</code> field — also callable as <code>POST …/answer</code>.</p>");
    }
    let rows: Vec<(String, i64, String, Option<f64>, Option<f64>, Option<String>)> = {
        let db = st.0.db.lock().unwrap();
        let mut s = db.prepare("SELECT id, created_at, status, score, max, feedback FROM submissions WHERE assignment_id=?1 AND student_id=?2 ORDER BY created_at DESC").unwrap();
        s.query_map(rusqlite::params![a.id, sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    body.push_str("<h2>My submissions</h2>");
    if rows.is_empty() {
        body.push_str("<p class=note>Nothing submitted yet. Uploads appear here with their review status.</p>");
    } else {
        body.push_str("<table class=qdetail><tr><th>submission</th><th>status</th><th>submitted</th><th style=\"text-align:right\">grade</th></tr>");
        for (id, created, status, score, max, feedback) in &rows {
            let graded = match (score, max) {
                (Some(s), Some(m)) => format!("<strong class=scnumg>{:.1} / {:.1}</strong>", s, m),
                _ => "<span class=pending>pending</span>".to_string(),
            };
            let st = match status.as_str() {
                "graded" => format!("<span class=ok>{}</span>", esc(status)),
                "pending" | "received" => format!("<span class=pending>{}</span>", esc(status)),
                _ => format!("<span class=wrong>{}</span>", esc(status)),
            };
            let fb = feedback.as_deref().map(|f| format!("<br><em class=note>{}</em>", esc(f))).unwrap_or_default();
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}{}</td><td class=note>{}</td><td class=sc>{}</td></tr>",
                esc(id),
                st,
                fb,
                &fmt_epoch(*created),
                graded
            ));
        }
        body.push_str("</table>");
    }
    body.push_str("<script>(function(){var dz=document.querySelector('.dropzone');if(!dz)return;var fi=dz.querySelector('input[type=file]');['dragover','dragenter'].forEach(function(e){dz.addEventListener(e,function(ev){ev.preventDefault();dz.classList.add('over');});});['dragleave','drop'].forEach(function(e){dz.addEventListener(e,function(ev){ev.preventDefault();dz.classList.remove('over');if(ev.dataTransfer&&ev.dataTransfer.files&&fi){fi.files=ev.dataTransfer.files;dz.dispatchEvent(new Event('change'));}});});fi&&fi.addEventListener('change',function(){var n=fi.files.length;var old=dz.querySelector('.fileinfo');if(old)old.remove();if(n){var p=document.createElement('p');p.className='note fileinfo';p.textContent=n+' file'+(n>1?'s':'')+' selected: '+[].slice.call(fi.files).map(function(f){return f.name;}).join(', ');dz.appendChild(p);}});})();</script>");
    Html(page_shell(&atitle, Some(&name), &format!("<i data-nk=modules></i>{}", body))).into_response()
}

// ---------- submissions (uploads / answers) ----------

// v0.2.37: the assignment POST URL is mode-aware. Content-Type decides the
// extractor — urlencoded goes to the answer flow (Form), multipart to the
// upload flow. Answer-mode submits no longer pass through the Multipart
// extractor (the old 415 "Invalid `boundary`" wall that broke every typed
// answer). Rejections name the offending field in the body: JSON for API
// clients, a ?err= banner for browser forms.
async fn submission_post(
    State(st): State<AppState>,
    AxPath((dir, stem)): AxPath<(String, String)>,
    req: Request<Body>,
) -> Response {
    let back = format!("/m/{}/assignment/{}", dir, stem);
    let ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let wants_html = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .contains("text/html");
    if ct.starts_with("multipart/") {
        match <Multipart as FromRequest<AppState>>::from_request(req, &st).await {
            Ok(multipart) => upload_flow(&st, &dir, &stem, multipart, wants_html).await,
            Err(_) => submit_reject(
                &back,
                "file",
                "multipart body has no parsable boundary — use the upload form (field 'file')",
                wants_html,
            ),
        }
    } else {
        match <Form<HashMap<String, String>> as FromRequest<AppState>>::from_request(req, &st).await {
            Ok(Form(form)) => answer_flow(&st, &dir, &stem, &form, wants_html).await,
            Err(_) => submit_reject(
                &back,
                "answer",
                "expected application/x-www-form-urlencoded with field 'answer' (file uploads need multipart/form-data with field 'file')",
                wants_html,
            ),
        }
    }
}

// Dedicated answer endpoint: same flow, Form extractor guaranteed.
async fn answer_post(
    State(st): State<AppState>,
    AxPath((dir, stem)): AxPath<(String, String)>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .contains("text/html");
    answer_flow(&st, &dir, &stem, &form, wants_html).await
}

/// Field-accurate rejection (v0.2.37): API clients get
/// `{"error": "...", "field": "answer"}`; browsers get a redirect to the
/// assignment page whose banner shows the same message.
fn submit_reject(back: &str, field: &str, msg: &str, wants_html: bool) -> Response {
    if wants_html {
        Redirect::to(&format!("{back}?err={}", url_encode(msg))).into_response()
    } else {
        (StatusCode::BAD_REQUEST, Json(json!({ "error": msg, "field": field }))).into_response()
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn new_submission_token() -> String {
    let mut b = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect::<String>()
}

async fn answer_flow(
    st: &AppState,
    dir: &str,
    stem: &str,
    form: &HashMap<String, String>,
    wants_html: bool,
) -> Response {
    let Some(snap) = maybe_reload(st).await else {
        return Redirect::to("/").into_response();
    };
    let Some(a) = find_assignment(&snap, dir, stem) else {
        return (StatusCode::NOT_FOUND, "no such assignment").into_response();
    };
    let back = format!("/m/{}/assignment/{}", dir, stem);
    let mode = a.submission.as_ref().map(|s| s.mode.clone()).unwrap_or_default();
    if mode != "answer" {
        return submit_reject(
            &back,
            "submission.mode",
            &format!("assignment '{}' has submission.mode '{mode}' — it does not accept typed answers", a.id),
            wants_html,
        );
    }
    match form.get("answer") {
        None => submit_reject(&back, "answer", "field 'answer' is required", wants_html),
        Some(t) if t.trim().is_empty() => {
            submit_reject(&back, "answer", "field 'answer' must not be empty", wants_html)
        }
        Some(text) => {
            let token = new_submission_token();
            let db = st.0.db.lock().unwrap();
            db.execute(
                "INSERT INTO submissions(id, assignment_id, student_id, created_at, status, payload_json) VALUES(?1,?2,?3,?4,'pending',?5)",
                rusqlite::params![token, a.id, "guest", now_ts(), json!({ "answer": text }).to_string()],
            ).ok();
            Redirect::to(&back).into_response()
        }
    }
}

async fn upload_flow(
    st: &AppState,
    dir: &str,
    stem: &str,
    mut multipart: Multipart,
    wants_html: bool,
) -> Response {
    let Some(snap) = maybe_reload(st).await else {
        return Redirect::to("/").into_response();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();
    let Some(a) = find_assignment(&snap, dir, stem) else {
        return (StatusCode::NOT_FOUND, "no such assignment").into_response();
    };
    let back = format!("/m/{}/assignment/{}", dir, stem);
    let mode = a.submission.as_ref().map(|s| s.mode.clone()).unwrap_or_default();
    if !cfg.features.uploads || mode != "upload" {
        let msg = if mode != "upload" {
            format!("assignment '{}' has submission.mode '{mode}' — file uploads require mode 'upload'", a.id)
        } else {
            "uploads are disabled for this course (features.uploads)".to_string()
        };
        return submit_reject(&back, "submission.mode", &msg, wants_html);
    }
    let sid = "guest";

    // Submission token doubles as the upload folder name.
    let token = new_submission_token();

    // Upload mode: enforce the agent's limits while reading.
    // No DB lock may be held across await points, so storage lands after the loop.
    let spec = a.submission.as_ref().unwrap();
    let max_files = spec.max_files.unwrap_or(5);
    let max_bytes = (spec.max_mb.unwrap_or(20) as i64) * 1_048_576;
    let accept: Vec<String> = spec
        .accept
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
        .collect();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total: i64 = 0;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name().unwrap_or("") != "file" {
            continue;
        }
        let raw = field.file_name().unwrap_or("file").to_string();
        let base = raw.rsplit(['/', '\\']).next().unwrap_or("file");
        let name: String = base
            .chars()
            .map(|c| if matches!(c, '"' | '<' | '>' | ':' | '|' | '?' | '*' | '\0' | '\n' | '\r') { '_' } else { c })
            .collect();
        let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
        if !accept.is_empty() && !accept.iter().any(|e| e == &ext) {
            return submit_reject(&back, "file", &format!("unsupported file type '.{ext}' — accepts: {}", if accept.is_empty() { "any".to_string() } else { accept.join(", ") }), wants_html);
        }
        if files.len() as u32 >= max_files {
            return submit_reject(&back, "file", &format!("too many files — max {max_files} per submission"), wants_html);
        }
        match field.bytes().await {
            Ok(bytes) => {
                if total + bytes.len() as i64 > max_bytes {
                    return submit_reject(&back, "file", &format!("total size over limit — max {} MB", spec.max_mb.unwrap_or(20)), wants_html);
                }
                total += bytes.len() as i64;
                files.push((name, bytes.to_vec()));
            }
            Err(_) => return submit_reject(&back, "file", "file read failed", wants_html),
        }
    }
    if files.is_empty() {
        return submit_reject(&back, "file", "no files in body — send at least one multipart field named 'file'", wants_html);
    }
    let dirp = st.0.root.join("uploads").join(&a.id).join(&token);
    if fs::create_dir_all(&dirp).is_err() {
        return submit_reject(&back, "file", "storage error — could not create upload directory", wants_html);
    }
    let db = st.0.db.lock().unwrap();
    if db
        .execute(
            "INSERT INTO submissions(id, assignment_id, student_id, created_at, status) VALUES(?1,?2,?3,?4,'pending')",
            rusqlite::params![token, a.id, sid, now_ts()],
        )
        .is_err()
    {
        return submit_reject(&back, "file", "storage error — could not record the submission", wants_html);
    }
    for (i, (name, bytes)) in files.iter().enumerate() {
        let saved = format!("{}_{name}", i + 1);
        if fs::write(dirp.join(&saved), bytes).is_err() {
            continue;
        }
        db.execute(
            "INSERT INTO submission_files(sub_id, name, size, rel_path) VALUES(?1,?2,?3,?4)",
            rusqlite::params![token, name, bytes.len() as i64, format!("uploads/{}/{}/{}", a.id, token, saved)],
        ).ok();
    }
    Redirect::to(&back).into_response()
}

// ---------- agent API (token via CONSTELLATION_AGENT_TOKEN env var) ----------

fn agent_ok(headers: &HeaderMap) -> bool {
    let token = match std::env::var("CONSTELLATION_AGENT_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => return false,
    };
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {token}"))
}

fn agent_denied() -> Response {
    (
        axum::http::StatusCode::UNAUTHORIZED,
        Json(json!({"error": "missing or invalid agent token — set CONSTELLATION_AGENT_TOKEN in the container env"})),
    )
        .into_response()
}

fn api_unavailable() -> Response {
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "course config currently invalid; fix config and retry"})),
    )
        .into_response()
}

// GET /api/v1/validation — live file-validation report (documented route,
// finally implemented in v0.2.37): re-validates the current course root and
// returns every problem with severity, file, and message.
async fn api_validation(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    let outcome = load_course(&st.0.root);
    let report = validate(&outcome, &st.0.root);
    let problems: Vec<JValue> = report
        .problems
        .iter()
        .map(|p| json!({
            "severity": format!("{:?}", p.severity).to_lowercase(),
            "file": p.file,
            "message": p.message,
        }))
        .collect();
    let s = &report.summary;
    Json(json!({
        "ok": report.error_count() == 0,
        "error_count": report.error_count(),
        "warning_count": report.warning_count(),
        "summary": {
            "modules": s.modules, "pages": s.pages, "quizzes": s.quizzes,
            "questions": s.questions, "assignments": s.assignments,
            "upload_assignments": s.upload_assignments, "embeds": s.embeds,
            "labs": s.labs, "students": s.students, "drop_grades": s.drop_grades,
            "sites": s.sites, "concepts": s.concepts,
        },
        "problems": problems,
    }))
    .into_response()
}

async fn api_review_queue(State(st): State<AppState>, headers: HeaderMap, AxQuery(q): AxQuery<HashMap<String, String>>) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    let status = q.get("status").cloned().unwrap_or_else(|| "pending".into());
    let rows: Vec<(i64, String, String, String, String, i64, Option<String>)> = {
        let db = st.0.db.lock().unwrap();
        let mut s = db.prepare("SELECT id, kind, student_id, ref_, payload_json, created_at, feedback FROM review_queue WHERE status=?1 ORDER BY id").unwrap();
        s.query_map([status.as_str()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let items: Vec<JValue> = rows
        .into_iter()
        .map(|(id, kind, student, rf, payload, created, fb)| {
            json!({
                "id": id,
                "kind": kind,
                "student": student,
                "ref": rf,
                "payload": serde_json::from_str::<JValue>(&payload).unwrap_or(JValue::String(payload)),
                "created_at": created,
                "feedback": fb,
            })
        })
        .collect();
    Json(json!({"status": status, "items": items})).into_response()
}

async fn api_review_grade(State(st): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<i64>, Json(body): Json<JValue>) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    let Some(score) = body.get("score").and_then(|v| v.as_f64()) else {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error": "score (number) required"}))).into_response();
    };
    let max = body.get("max").and_then(|v| v.as_f64());
    let feedback = body.get("feedback").and_then(|v| v.as_str()).map(|s| s.to_string());

    let db = st.0.db.lock().unwrap();
    let row: Option<(String, String, String)> = db
        .query_row("SELECT kind, student_id, ref_ FROM review_queue WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let Some((kind, student, rf)) = row else {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({"error": "no such review"}))).into_response();
    };
    match kind.as_str() {
        "text_answer" => {
            let (quiz_id, qid) = rf.split_once('#').unwrap_or((rf.as_str(), ""));
            let attempt_id: Option<i64> = db
                .query_row(
                    "SELECT qs.attempt_id FROM question_scores qs JOIN quiz_attempts qa ON qa.id = qs.attempt_id \
                     WHERE qa.student_id=?1 AND qa.quiz_id=?2 AND qs.qid=?3 AND qs.needs_review=1 ORDER BY qa.id DESC LIMIT 1",
                    rusqlite::params![student, quiz_id, qid],
                    |r| r.get(0),
                )
                .ok();
            let Some(attempt_id) = attempt_id else {
                return (axum::http::StatusCode::NOT_FOUND, Json(json!({"error": "no pending question attempt for this review"}))).into_response();
            };
            let maxv = max.unwrap_or_else(|| {
                db.query_row("SELECT max FROM question_scores WHERE attempt_id=?1 AND qid=?2", rusqlite::params![attempt_id, qid], |r| r.get::<_, f64>(0))
                    .unwrap_or(score)
            });
            db.execute("UPDATE question_scores SET score=?1, max=?2, needs_review=0 WHERE attempt_id=?3 AND qid=?4", rusqlite::params![score, maxv, attempt_id, qid]).ok();
            db.execute(
                "UPDATE quiz_attempts SET score=(SELECT COALESCE(SUM(score),0) FROM question_scores WHERE attempt_id=?1), \
                 auto_max=(SELECT COALESCE(SUM(max),0) FROM question_scores WHERE attempt_id=?1) WHERE id=?1",
                [attempt_id],
            ).ok();
            db.execute("UPDATE review_queue SET status='graded', feedback=?1 WHERE id=?2", rusqlite::params![feedback, id]).ok();
            Json(json!({"ok": true, "review_id": id, "student": student, "quiz": quiz_id, "qid": qid, "score": score, "max": maxv})).into_response()
        }
        "bridge" => {
            let (dir, src) = rf.split_once('/').unwrap_or((rf.as_str(), ""));
            db.execute(
                "INSERT INTO bridge_grades(student_id, dir, src, qid, score, max, created_at) VALUES(?1,?2,?3,'agent-review',?4,?5,?6)",
                rusqlite::params![student, dir, src, score, max.unwrap_or(score), now_ts()],
            ).ok();
            db.execute("UPDATE review_queue SET status='graded', feedback=?1 WHERE id=?2", rusqlite::params![feedback, id]).ok();
            Json(json!({"ok": true, "review_id": id, "student": student, "dir": dir, "src": src, "score": score})).into_response()
        }
        other => (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error": format!("unsupported review kind '{other}'")}))).into_response(),
    }
}

async fn api_submissions(State(st): State<AppState>, headers: HeaderMap, AxQuery(q): AxQuery<HashMap<String, String>>) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    let status = q.get("status").cloned().unwrap_or_else(|| "all".into());
    let filtered = status != "all";
    let items: Vec<JValue> = {
        let db = st.0.db.lock().unwrap();
        let sql = if filtered {
            "SELECT id, assignment_id, student_id, created_at, status, score, max, feedback FROM submissions WHERE status=?1 ORDER BY created_at DESC"
        } else {
            "SELECT id, assignment_id, student_id, created_at, status, score, max, feedback FROM submissions ORDER BY created_at DESC"
        };
        let mut s = db.prepare(sql).unwrap();
        fn row8(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String, i64, String, Option<f64>, Option<f64>, Option<String>)> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        }
        let rows: Vec<(String, String, String, i64, String, Option<f64>, Option<f64>, Option<String>)> = (if filtered {
            s.query_map([status.as_str()], row8)
        } else {
            s.query_map([], row8)
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
        let mut fs = db.prepare("SELECT name, size, rel_path FROM submission_files WHERE sub_id=?1").unwrap();
        rows.into_iter()
            .map(|(id, aid, sid, created, status, score, max, fb)| {
                let files: Vec<JValue> = fs
                    .query_map([&id], |r| Ok(json!({"name": r.get::<_, String>(0)?, "size": r.get::<_, i64>(1)?, "path": r.get::<_, String>(2)?})))
                    .map(|rows| rows.flatten().collect())
                    .unwrap_or_default();
                json!({
                    "id": id, "assignment": aid, "student": sid, "created_at": created, "status": status,
                    "score": score, "max": max, "feedback": fb, "files": files,
                })
            })
            .collect()
    };
    Json(json!({"submissions": items})).into_response()
}

async fn api_submission_grade(State(st): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>, Json(body): Json<JValue>) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    let Some(score) = body.get("score").and_then(|v| v.as_f64()) else {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error": "score (number) required"}))).into_response();
    };
    let max = body.get("max").and_then(|v| v.as_f64());
    let feedback = body.get("feedback").and_then(|v| v.as_str()).map(|s| s.to_string());
    let Some(snap) = maybe_reload(&st).await else {
        return api_unavailable();
    };
    let cfg = snap.outcome.config.as_ref().unwrap();

    let db = st.0.db.lock().unwrap();
    let sub: Option<(String, String, i64)> = db
        .query_row("SELECT assignment_id, student_id, created_at FROM submissions WHERE id=?1", [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let Some((aid, sid, created)) = sub else {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({"error": "no such submission"}))).into_response();
    };

    // Late policy: assignment override wins over course default.
    // Defaults: allowed, 5%/day, no grace. allowed=false -> late work scores 0.
    let assignment = snap
        .outcome
        .modules
        .iter()
        .flat_map(|m| m.items.iter())
        .find_map(|i| {
            if let Item::Assignment { parsed, .. } = i {
                if parsed.id == aid {
                    return Some(parsed.clone());
                }
            }
            None
        });
    let mut final_score = score;
    let mut notes: Vec<String> = Vec::new();
    let due = assignment.as_ref().and_then(|a| a.due.clone());
    if cfg.features.deadlines {
        if let (Some(d), Some(due_ts)) = (due.as_deref(), due.as_deref().and_then(iso_to_epoch)) {
            if created > due_ts {
                let lp = assignment.as_ref().and_then(|a| a.late_policy.clone()).or_else(|| cfg.late_policy.clone());
                let allowed = lp.as_ref().and_then(|j| j.get("allowed")).and_then(|v| v.as_bool()).unwrap_or(true);
                let ppd = lp.as_ref().and_then(|j| j.get("penalty_per_day")).and_then(|v| v.as_f64()).unwrap_or(0.05);
                let grace_h = lp.as_ref().and_then(|j| j.get("grace_hours")).and_then(|v| v.as_f64()).unwrap_or(0.0);
                if !allowed {
                    final_score = 0.0;
                    notes.push(format!("late submission (due {d}) rejected by late_policy.allowed=false — scored 0"));
                } else {
                    let days = (((created - due_ts) as f64 - grace_h * 3600.0) / 86400.0).ceil().max(0.0);
                    if days > 0.0 {
                        final_score = (score * (1.0 - ppd * days)).max(0.0);
                        notes.push(format!("late: {days:.0} day(s) past due, penalty {:.1}%", ppd * days * 100.0));
                    }
                }
            }
        }
    }

    let fb = match (feedback, notes.is_empty()) {
        (Some(f), false) => Some(format!("{f} [{}]", notes.join("; "))),
        (Some(f), true) => Some(f),
        (None, false) => Some(notes.join("; ")),
        (None, true) => None,
    };
    db.execute(
        "UPDATE submissions SET status='graded', score=?1, max=?2, feedback=?3 WHERE id=?4",
        rusqlite::params![final_score, max, fb, id],
    ).ok();
    Json(json!({"ok": true, "submission": id, "student": sid, "assignment": aid, "score": final_score, "max": max, "feedback": fb})).into_response()
}

async fn api_radar(State(st): State<AppState>, headers: HeaderMap, AxPath(sid): AxPath<String>) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    let Some(snap) = maybe_reload(&st).await else {
        return api_unavailable();
    };
    let axes = field_aggregates(&st, &snap, &sid);
    let fields: Vec<JValue> = axes
        .iter()
        .map(|(id, label, sc, mx)| json!({"field": id, "label": label, "score": sc, "max": mx, "mastery": if *mx > 0.0 { sc / mx } else { 0.0 }}))
        .collect();
    Json(json!({"student": sid, "fields": fields})).into_response()
}

async fn api_grades(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !agent_ok(&headers) {
        return agent_denied();
    }
    // Refresh (and with it, sync grade drop files) before the snapshot.
    let _ = maybe_reload(&st).await;
    let db = st.0.db.lock().unwrap();
    let mut s1 = db.prepare("SELECT quiz_id, student_id, attempt_no, score, auto_max, submitted_at FROM quiz_attempts ORDER BY student_id, quiz_id, attempt_no").unwrap();
    let attempts: Vec<JValue> = s1
        .query_map([], |r| {
            Ok(json!({"quiz": r.get::<_, String>(0)?, "student": r.get::<_, String>(1)?, "attempt": r.get::<_, i64>(2)?, "score": r.get::<_, f64>(3)?, "max": r.get::<_, f64>(4)?, "at": r.get::<_, i64>(5)?}))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let mut s2 = db.prepare("SELECT id, assignment_id, student_id, status, score, max, feedback FROM submissions ORDER BY created_at DESC").unwrap();
    let submissions: Vec<JValue> = s2
        .query_map([], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "assignment": r.get::<_, String>(1)?, "student": r.get::<_, String>(2)?, "status": r.get::<_, String>(3)?, "score": r.get::<_, Option<f64>>(4)?, "max": r.get::<_, Option<f64>>(5)?, "feedback": r.get::<_, Option<String>>(6)?}))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let mut s3 = db.prepare("SELECT student_id, dir, src, qid, score, max FROM bridge_grades ORDER BY created_at DESC").unwrap();
    let bridge: Vec<JValue> = s3
        .query_map([], |r| {
            Ok(json!({"student": r.get::<_, String>(0)?, "dir": r.get::<_, String>(1)?, "src": r.get::<_, String>(2)?, "qid": r.get::<_, String>(3)?, "score": r.get::<_, f64>(4)?, "max": r.get::<_, f64>(5)?}))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let mut s4 = db.prepare("SELECT id, name FROM students ORDER BY id").unwrap();
    let students: Vec<JValue> = s4
        .query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?})))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let mut s5 = db.prepare("SELECT id, student_id, score, max, fields_json, note FROM drop_grades ORDER BY ingested_at DESC").unwrap();
    let drops: Vec<JValue> = s5
        .query_map([], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "student": r.get::<_, String>(1)?, "score": r.get::<_, f64>(2)?, "max": r.get::<_, f64>(3)?, "fields": serde_json::from_str::<JValue>(&r.get::<_, Option<String>>(4)?.unwrap_or_else(|| "[]".into())).unwrap_or(JValue::Array(vec![])), "note": r.get::<_, Option<String>>(5)?}))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    Json(json!({"students": students, "quiz_attempts": attempts, "submissions": submissions, "bridge_grades": bridge, "drop_grades": drops})).into_response()
}

// ---------- shell ----------

fn fmt_epoch(ts: i64) -> String {
    // civil-from-days (Howard Hinnant) + UTC time-of-day; no chrono needed
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoy = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoy + era * 400;
    let doy = doe - (365 * yoy + yoy / 4 - yoy / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{} {}, {} {:02}:{:02}", MON[(m - 1) as usize], d, y, secs / 3600, (secs % 3600) / 60)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const SHELL_CSS: &str = r###"
:root{--bg:#f3f5f8;--panel:#ffffff;--panel2:#e9edf2;--line:#d9dfe7;--line2:#b9c3cf;
--tx:#16212e;--dim:#4b5a6b;--faint:#69788c;--gold:#c23b2c;--gold2:#a5301f;--grn:#1d7a4f;--red:#b3271e;--lnk:#275b96;
--skytx:#dbe6f2;--skydim:#93a8c4;--skyfaint:#6f83a1;--skyacc:#f5c563;--skyacc2:#e0a94b;}
body{margin:0;font:15px/1.65 system-ui,sans-serif;background:var(--bg);color:var(--tx);padding-top:56px;}
nav{position:fixed;top:0;left:0;right:0;z-index:20;border-bottom:3px solid var(--gold);background:#1d2735;}
.navin{max-width:1080px;margin:0 auto;padding:11px 22px;display:flex;align-items:center;gap:14px;}
nav strong{color:#f4f8ff;font-size:14.5px;letter-spacing:.01em}
nav .tag{font:10.5px ui-monospace,monospace;color:#8ea4c0;letter-spacing:.14em;text-transform:uppercase;border:0;border-bottom:1px solid #46586f;padding:2px 2px;}
nav form{margin-left:auto}
.linkbtn{background:none;border:0;color:#a8bdd8;font:13px system-ui,sans-serif;cursor:pointer;padding:0;}
.linkbtn:hover{color:#fff;text-decoration:underline}
main{max-width:1080px;margin:22px auto;padding:24px 22px 60px;}
main:empty{display:none}
a{color:var(--lnk);text-decoration:none}
a:hover{text-decoration:underline;text-underline-offset:3px}
a:focus-visible,button:focus-visible,input:focus-visible,textarea:focus-visible{outline:2px solid var(--gold);outline-offset:2px}
h1{color:#101a26;font-size:27px;font-weight:700;letter-spacing:-.01em;margin:6px 0 4px;}
h2{color:#16212e;font-size:17.5px;font-weight:650;margin:26px 0 6px}
h3{color:#233140;font-size:14.5px;font-weight:600;margin:20px 0 4px}
.crumbs{font-size:13px;color:var(--faint);margin:0 0 2px;display:flex;gap:8px;align-items:center;flex-wrap:wrap;}
.crumbs .sep{color:#b3becb}
.crumbs a{color:#5c6b7d}
.crumbs a:hover{color:var(--gold)}
.crumbs .here{color:var(--tx)}
.meta{display:flex;gap:16px;align-items:center;flex-wrap:wrap;margin:12px 0 26px;color:var(--dim);font-size:13px;line-height:1.7;}
.meta .mchip{font:11px ui-monospace,monospace;letter-spacing:.06em;color:var(--faint);padding:2px 2px;}
.meta .mchip:after{content:"·";margin-left:9px;color:#c2cad4}
.meta .mchip:last-child:after{content:none}
a.mchip{border:0;border-bottom:1px solid var(--gold2);color:var(--gold2);padding:0 1px}
a.mchip:hover{color:#7f2317;text-decoration:none}
.badge,.chip{background:transparent;border:0;padding:0 0 0 2px;font-size:10.5px;font-family:ui-monospace,monospace;letter-spacing:.1em;text-transform:uppercase;color:#5f6f81;letter-spacing:.05em}
.due{color:var(--gold2);font-size:12.5px}.bad{color:var(--red)}.overdue{color:var(--red);font-weight:600;font-size:12.5px}
.score{color:var(--dim);font-size:13px;font-variant-numeric:tabular-nums}
.prose{max-width:68ch}
.prose p{margin:14px 0}
.prose code{background:#eef1f5;border:1px solid #d4dbe4;padding:1px 6px;font:13.5px ui-monospace,monospace;color:#8c3524;white-space:nowrap}
.helpbox{border:0;border-left:3px solid var(--gold);background:#fff;padding:14px 18px;margin:30px 0 0;font-size:13.5px;color:var(--dim);box-shadow:0 1px 2px rgba(22,33,46,.06)}
.helpbox strong{color:var(--tx)}
.warnbox{border:0;border-left:3px solid var(--red);background:#fdf1ef;padding:12px 16px;margin:18px 0}
.warnbox strong{color:#8c231b;font-size:13px}
.warnbox ul{margin:8px 0 0;padding-left:16px;font-size:13px;color:#5c4a47}
.warnbox code{font:12px ui-monospace,monospace;color:#415062}
.sev,.severr{font:10px ui-monospace,monospace;letter-spacing:.1em;text-transform:uppercase;color:var(--gold2);border-bottom:1px solid var(--gold2)}
.severr{color:var(--red);border-bottom-color:var(--red)}
.pager{display:flex;justify-content:space-between;gap:18px;margin:52px 0 0;border-top:1px solid var(--line);padding-top:20px}
.pager a{border:1px solid var(--line2);background:#fff;padding:9px 16px;color:var(--tx);display:block;min-width:180px}
.pager a:hover{border-color:var(--gold);text-decoration:none;background:#faf6f5}
.pager .dir{font:10.5px ui-monospace,monospace;letter-spacing:.16em;text-transform:uppercase;color:var(--faint);display:block;margin-bottom:2px}
.pager .spacer{flex:1}
button{background:#223146;border:0;color:#fff;font-weight:700;font-size:13.5px;padding:9px 18px;cursor:pointer;}
button:hover{background:#16212e}
button:disabled{background:#c9d1da;color:#7c8a99;cursor:not-allowed}
.ghost{background:#fff;border:1px solid var(--line2);color:var(--tx);}
.ghost:hover{border-color:var(--gold);color:var(--gold2)}
.btnprimary{display:inline-block;background:#223146;color:#fff;font-weight:700;font-size:13.5px;padding:9px 18px;}
.btnprimary:hover{background:#16212e;text-decoration:none}
.copybtn{background:#eef1f5;border:1px solid var(--line2);color:var(--dim);font-size:11px;padding:2px 8px;cursor:pointer}
.qslug{font:11px ui-monospace,monospace;color:var(--faint)}
.radar2col{display:grid;grid-template-columns:minmax(0,520px) minmax(0,1fr);gap:36px;align-items:center;margin-top:10px}
@media (max-width:860px){.radar2col{grid-template-columns:1fr}}
fieldset.qcard{border:1px solid var(--line);border-left:3px solid #97a4b3;background:#fff;margin:20px 0;padding:18px 22px;box-shadow:0 1px 2px rgba(22,33,46,.05);}
fieldset.qcard legend{color:#101a26;font-weight:650;font-size:14.5px;padding:0 6px;}
.qnum{font:11px ui-monospace,monospace;color:var(--gold2);border:1px solid #e2b7ae;background:#fdf1ef;padding:1px 7px;margin-right:8px;}
.max{color:var(--faint);font-weight:400;font-size:12.5px;font-variant-numeric:tabular-nums}
.opts{margin-top:10px}
.opts label,.qtruefalse label{display:flex;gap:12px;align-items:center;margin:0;padding:9px 10px;cursor:pointer;color:var(--tx);font-size:14.5px;border:1px solid transparent;}
.opts label:hover,.qtruefalse label:hover{background:#f2f5f8}
input[type=radio]{appearance:none;-webkit-appearance:none;width:15px;height:15px;flex:none;border:1.5px solid #7f8d9d;background:#fff;margin:0;}
input[type=radio]:checked{background:var(--gold);border-color:var(--gold);box-shadow:inset 0 0 0 2px #fff;}
textarea{width:100%;background:#fbfcfd;border:1px solid var(--line2);color:var(--tx);padding:9px;box-sizing:border-box;font:14px ui-monospace,monospace}
.note{color:var(--dim);font-size:13px}
.submitbar{display:flex;gap:14px;align-items:center;margin:20px 0 6px;padding-top:14px;border-top:1px solid var(--line)}
.past{border:1px solid var(--line);border-left:3px solid #5b7595;background:#fff;padding:14px 18px;margin:22px 0 10px;box-shadow:0 1px 2px rgba(22,33,46,.05)}
.pasthead{font-size:13.5px;color:var(--dim);margin-bottom:4px}
.pasthead strong.g-hi{color:var(--grn)}
.pasthead strong.g-mid{color:#8a6d1a}
.pasthead strong.g-lo{color:var(--red)}
.livehead{margin:24px 0 8px;color:var(--tx);font-size:14px;font-weight:650}
.linkbtn{color:#5c6b7d}
.btnprimary{font-size:14px;padding:10px 20px}
.pager a{font-size:14.5px;border-color:var(--line2)}
.submitbar .attemptstate{font:12px ui-monospace,monospace;color:var(--dim)}
.attempt{margin:14px 0 6px;font-size:13.5px;color:var(--dim)}
details.attempt summary{cursor:pointer;padding:2px 0}
details.attempt summary:hover{color:var(--tx)}
details.attempt[open] summary{margin-bottom:6px}
.attempt strong{color:var(--tx);font-variant-numeric:tabular-nums}
table.qdetail{border-collapse:collapse;margin:12px 0 28px;width:100%;max-width:720px}
table.qdetail td.sc,table.qdetail th:last-child{text-align:right}
.qdetail th{text-align:left;color:#5f6f81;font:10.5px ui-monospace,monospace;letter-spacing:.14em;text-transform:uppercase;padding:6px 10px;border-bottom:2px solid #c3ccd7}
.qdetail td{padding:7px 10px;color:#415062;border-bottom:1px solid #e3e8ee;font-size:13.5px}
.qdetail td.sc{text-align:right;font-variant-numeric:tabular-nums;white-space:nowrap}
.qdetail td.ans{font-size:13px;color:#33414f;max-width:230px}
.qdetail th{white-space:nowrap}
.qdetail td.ans em{color:var(--tx)}
.qdetail .noneed{color:#9aa7b5}
.why{color:#415062;font-size:12.5px;margin-top:6px;border-left:2px solid var(--gold2);padding-left:8px}
.whytag{display:inline-block;font:10px ui-monospace,monospace;letter-spacing:.1em;color:var(--gold2);border:0;border-bottom:1px solid var(--gold2);padding:0 1px;margin-right:9px;vertical-align:1px}
.agentcols{display:grid;grid-template-columns:1fr 1fr;gap:30px;margin-top:14px}
.agentcols ul{margin:6px 0 16px;padding-left:18px;line-height:1.7;font-size:14px}
.agentcols code{background:#eef1f5;border:1px solid #d4dbe4;padding:1px 6px;font:13px ui-monospace,monospace;color:#8c3524}
@media (max-width:860px){.agentcols{grid-template-columns:1fr}}
@media (max-width:700px){
  main{padding:20px 14px 40px}
  .qdetail tr:first-child{display:none}
  .qdetail td.yours::before,.qdetail td.corr::before,.qdetail td.sc::before{
    display:block;font:10.5px ui-monospace,monospace;letter-spacing:.1em;color:#5f6f81;margin-bottom:2px}
  .qdetail td.yours::before{content:"YOUR ANSWER"}
  .qdetail td.corr::before{content:"ANSWER KEY"}
  .qdetail td.sc::before{content:"RESULT"}
  .qdetail,.qdetail tbody,.qdetail tr{display:block;width:100%}
  .qdetail tr{border-bottom:1px solid var(--line);padding:10px 0}
  .qdetail td{display:block;padding:2px 0;max-width:none}
  .qdetail td.sc{text-align:left}
  .qdetail td.ans{max-width:none}
  .mastery,.mastery tbody,.mastery tr{display:block;width:100%}
  .mastery tr{padding:8px 0;border-bottom:1px solid var(--line)}
  .mastery td{display:block;padding:2px 0}
  .gate .btnprimary{width:100%}
  .submitbar{flex-wrap:wrap;gap:10px}
  .quizrow{flex-wrap:wrap}
}
.overdue{color:var(--red);font-size:12px}
.gate{border:0;border-left:3px solid var(--gold);background:#fff;padding:18px 22px;margin-top:10px;box-shadow:0 1px 2px rgba(22,33,46,.05)}
.gate .btnprimary{display:inline-block;margin-bottom:8px}
.gate .note{display:block}
.qnav[hidden]{display:none}
.qnav{display:flex;gap:4px;margin:20px 0 6px;flex-wrap:wrap}
.qchip{border:0;border-bottom:2px solid transparent;background:transparent;padding:6px 8px;font-size:11.5px;font-family:ui-monospace,monospace;cursor:pointer;color:#68788c}
.qchip:hover{color:var(--tx)}
.qchip.done{border-bottom-color:var(--gold);color:var(--tx);background:#f7f2f1}
#quiztime{font-variant-numeric:tabular-nums}
.rail{position:fixed;top:56px;bottom:0;left:0;width:184px;border-right:1px solid var(--line);padding:24px 0 20px;display:flex;flex-direction:column;background:var(--bg);z-index:6;overflow-y:auto}
.rail a{display:block;padding:10px 20px;color:#4b5a6b;font-size:13.5px;border-left:2px solid transparent}
.rail a:hover{color:var(--tx);text-decoration:none;background:#e9edf2}
.rail a.on{color:#101a26;font-weight:600;border-left-color:var(--gold);background:#f6e9e7}
main.hasrail{display:block;max-width:1360px;margin:22px 18px 60px calc(210px + max(0px, (100vw - 228px - 1360px)/2));padding:24px 0 60px}
.content{min-width:0}
.modtop{display:flex;align-items:baseline;justify-content:space-between;gap:20px;flex-wrap:wrap}
.jump{font-size:12.5px;color:var(--dim);margin:14px 0 0}
.jump a{color:var(--lnk)}
.modrow{border-top:1px solid var(--line);padding:16px 0 6px;margin-top:14px}
.mhead{display:flex;align-items:flex-start;gap:12px;padding:6px 0 10px}
.modic{color:#5f6f81;margin-top:4px}
.mheadtxt{display:flex;flex-direction:column;gap:2px}
.modrow .modt{font-size:17px;font-weight:700;color:#101a26}
.modsub{font-size:12px;color:var(--faint)}
.moditems{border-left:2px solid #c9d2dc;margin-left:7px}
.modi{display:flex;align-items:center;gap:10px;padding:9px 10px;border-bottom:1px solid #e8ecf1}
.modi:last-child{border-bottom:0}
.modi:hover{background:#eef1f5}
.ritem{font:11.5px ui-monospace,monospace;color:#5f6f81;min-width:34px}
.ic{color:#415062;display:inline-flex}
.icq{color:#275b96}.ich{color:#1d7a4f}.icp{color:#68788c}.icl{color:#8a6d1a}
.modi > a{flex:1 1 auto;min-width:0;color:#1d2b3a;font-weight:500;font-size:14px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.modi > a:hover{color:var(--gold2)}
.rmeta{font-size:12px;color:#5c6b7d;white-space:nowrap}
.rdue{font-size:12px;color:#5c6b7d;min-width:158px;text-align:right;white-space:nowrap}
.rdue.overdue{color:var(--red);font-weight:600}
.rpts{font-size:12px;color:#5c6b7d;min-width:64px;text-align:right;white-space:nowrap}
.rdue.overdue{color:var(--red);font-weight:600}
.rstat{font-size:11.5px;color:#5c6b7d;white-space:nowrap;min-width:130px;text-align:right}
.modrow:first-of-type{border-top:0;margin-top:6px}
.modt{font-size:16.5px;font-weight:650;color:#101a26}
.modt:hover{text-decoration:underline;text-underline-offset:3px}
.modc{display:block;font:11px ui-monospace,monospace;letter-spacing:.08em;text-transform:uppercase;color:var(--faint);margin:3px 0 10px}
.modi{display:flex;align-items:baseline;gap:14px;padding:8px 0 8px 14px;border-left:1px solid var(--line);margin:0 0 2px}
.modi:hover{background:#eef1f5}
.mtype{font:10px ui-monospace,monospace;letter-spacing:.12em;color:#5f6f81;min-width:98px}
.modi a{color:#233140;font-size:14px}
.mstat{margin-left:auto;font:12px ui-monospace,monospace;color:#5c6b7d;font-variant-numeric:tabular-nums}
.mstat.zero{color:var(--red)}
.retakebar{margin:14px 0 4px}
.limitnote{color:#5c4a47;font-size:13px;border-left:3px solid var(--gold2);background:#fdf1ef;padding:6px 12px;margin:18px 0 4px}
.mstat.done{color:var(--grn)}.mstat.pend{color:#8a6d1a}
@media (max-width:800px){main.hasrail{grid-template-columns:1fr;gap:0}
  .rail{position:static;top:auto;z-index:15;background:var(--bg);flex-direction:row;width:auto;min-height:0;border-right:0;border-bottom:1px solid var(--line);padding:0 4px;margin-bottom:18px}
  main.hasrail{margin:22px auto}
  .rail a{border-left:0;border-bottom:2px solid transparent;padding:10px 14px}
  .rail a.on{border-left:0;border-bottom-color:var(--gold)}}
.lchip{font-size:10.5px;letter-spacing:.09em;text-transform:uppercase;color:#8ea4c0;border:0;border-bottom:1px solid #46586f;padding:3px 2px}
.lchip.onsky{border:0;border-bottom:1px solid rgba(200,216,238,.4);color:#b9c8df}
.scnum{color:var(--faint);font:12px ui-monospace,monospace;margin-left:8px}
.ok{color:var(--grn)}.wrong{color:var(--red)}.pending{color:#68788c}
iframe.embed{width:100%;height:340px;border:1px solid var(--line2);background:#000;}
form.upload label{display:block;margin:10px 0;color:var(--dim);font-size:13.5px}
input[type=text],input[type=password],input[type=number],input[type=file]{background:#fbfcfd;border:1px solid var(--line2);color:var(--tx);padding:8px 10px;font:inherit;}
input[type=number]{width:180px}
.dropzone{border:1px dashed var(--line2);background:#fff;padding:22px;margin:14px 0}
.dropzone.over{border-color:var(--gold);background:#fdf1ef}
.scnumg{color:var(--grn);font-variant-numeric:tabular-nums}
.loginbox h1{margin:0 0 4px}
.loginbox label{display:block;font-size:12px;color:var(--dim);margin:12px 0 4px}
.loginbox input{width:100%;margin:0}
.loginbox{max-width:380px;border:0;border-left:3px solid var(--gold);background:#fff;padding:24px 26px;margin:40px auto;box-shadow:0 1px 3px rgba(22,33,46,.08);}
.mastery{width:100%;border-collapse:collapse;max-width:420px}
.mastery td{padding:8px 6px;border-bottom:1px solid #e3e8ee;font-size:13.5px;vertical-align:middle}
.mastery .mname{color:var(--tx)}
.mastery .mscore{text-align:right;font:12px ui-monospace,monospace;color:var(--dim);white-space:nowrap;font-variant-numeric:tabular-nums}
.mbar{height:10px;background:#e3e8ee;border:1px solid #cdd4dd;position:relative}
.mbar i{position:absolute;inset:0 auto 0 0;background:linear-gradient(90deg,#1d7a4f,#3fa97a);}
.takeaway{border:1px solid var(--line);border-left:3px solid var(--grn);background:#fff;padding:12px 16px;margin:18px 0 26px;font-size:13.5px;color:var(--dim)}
.takeaway strong{color:var(--tx)}
/* dashboard: night sky + constellation (own tokens, stays dark) */
.sky{position:relative;overflow:hidden;box-sizing:border-box;margin:0 18px 0 calc(210px + max(0px, (100vw - 228px - 1360px)/2));min-height:470px;color:var(--skytx);background:radial-gradient(125% 95% at 50% 40%,rgba(0,0,0,0) 48%,rgba(0,0,0,0.60) 100%),radial-gradient(38% 16% at 16% 22%,rgba(122,152,228,0.035) 0%,rgba(0,0,0,0) 70%),radial-gradient(30% 13% at 74% 12%,rgba(150,130,210,0.03) 0%,rgba(0,0,0,0) 70%),linear-gradient(112deg,rgba(0,0,0,0) 32%,rgba(168,192,248,0.045) 44%,rgba(196,212,255,0.06) 50%,rgba(126,156,222,0.03) 57%,rgba(0,0,0,0) 68%),radial-gradient(46% 20% at 22% 58%,rgba(250,152,62,0.20) 0%,rgba(190,102,52,0.09) 34%,rgba(0,0,0,0) 66%),radial-gradient(38% 16% at 76% 64%,rgba(236,132,58,0.15) 0%,rgba(154,84,46,0.06) 32%,rgba(0,0,0,0) 62%),radial-gradient(78% 13% at 50% 68%,rgba(244,142,60,0.10) 0%,rgba(120,70,40,0.04) 40%,rgba(0,0,0,0) 70%),linear-gradient(180deg,#000000 0%,#02040c 38%,#050b16 64%,#081120 86%,#0a1624 100%);padding:20px 0 0;border-bottom:3px solid var(--gold);}
.forest{position:absolute;left:0;right:0;bottom:0;width:100%;height:170px;display:block;z-index:3;}
.forest svg{display:block;width:100%;height:100%;}
.grain{position:absolute;inset:0;z-index:2;pointer-events:none;opacity:.055;mix-blend-mode:screen;background-image:url('data:image/svg+xml;utf8,<svg xmlns=%27http://www.w3.org/2000/svg%27 width=%27160%27 height=%27160%27><filter id=%27n%27><feTurbulence type=%27fractalNoise%27 baseFrequency=%271.15%27 numOctaves=%273%27 stitchTiles=%27stitch%27/><feComponentTransfer><feFuncR type=%27linear%27 slope=%271.2%27 intercept=%27-0.38%27/><feFuncG type=%27linear%27 slope=%271.2%27 intercept=%27-0.38%27/><feFuncB type=%27linear%27 slope=%271.2%27 intercept=%27-0.38%27/></feComponentTransfer></filter><rect width=%27160%27 height=%27160%27 filter=%27url(%23n)%27/></svg>');}
main.onempty{margin-top:0;position:relative;z-index:2;}
.stars,.shooters{position:absolute;inset:0;pointer-events:none;}
.stars i{position:absolute;top:0;left:0;width:1px;height:1px;border-radius:50%;animation-name:tw;animation-iteration-count:infinite;animation-direction:alternate;animation-timing-function:ease-in-out;}
.starsx{position:absolute;top:0;left:0;width:1px;height:1px;border-radius:50%;animation-name:tw;animation-iteration-count:infinite;animation-direction:alternate;animation-timing-function:ease-in-out;}
.starsx[data-l='0'],.starsx[data-l='2'],.starsx[data-l='4'],.starsx[data-l='7'],.starsx[data-l='9']{animation-duration:4.5s}
.starsx[data-l='1'],.starsx[data-l='3'],.starsx[data-l='8'],.starsx[data-l='10']{animation-duration:6.5s;animation-delay:-3s}
.starsx[data-l='5']{animation-duration:5s;animation-delay:-1.2s}
.starsx[data-l='6']{animation:none}
@keyframes tw{from{opacity:.62}to{opacity:1}}
.shooters i{position:absolute;height:1px;background:linear-gradient(90deg,rgba(190,220,255,0),rgba(225,240,255,.9));transform-origin:0 50%;}
.sky-head{position:relative;z-index:2;padding:0 26px}.kicker{text-transform:uppercase;letter-spacing:.24em;font-size:11px;color:var(--skyfaint);}
.sky h1{margin:2px 0 0;color:#eef4ff;font-weight:600;font-size:21px;letter-spacing:.02em}
#constel{position:relative;z-index:2;padding:6px 14px 0}.csvg{width:100%;max-width:960px;height:auto;display:block;margin:0 auto;}
.edge{stroke:#4c648e;stroke-width:.085;opacity:.85}.edge.lit{stroke:#9dbdec;stroke-width:.12;opacity:1}
  .star{cursor:pointer}.spark{fill:#1f2939}.star.part .spark{fill:#8aa2c0}.star.lit .spark{fill:#fff;filter:drop-shadow(0 0 0.6px rgba(255,238,210,0.9)) drop-shadow(0 0 2px rgba(255,180,90,0.4))}
  .star .core{fill:#232f45}.star.part .core{fill:#a5b8d0}.star.lit .core{fill:#fff}
@keyframes scint{0%,100%{opacity:1}19%{opacity:.68}37%{opacity:.96}55%{opacity:.78}73%{opacity:1}86%{opacity:.86}}
.star.lit .spark,.star.lit .core,.star.part .spark{animation:scint var(--sd,4s) ease-in-out var(--sdl,0s) infinite}
  .lbl{fill:#e2ecf9;font-size:1.3px;letter-spacing:.05em;text-anchor:middle;font-weight:500}.star.lit .lbl{fill:#ffffff}
  .cpopup{position:fixed;z-index:30;background:#0e1728;border:1px solid #2c3f63;border-left:2px solid #f5c563;padding:8px 12px;max-width:280px;font-size:13px;line-height:1.5;color:#cfe0f5;pointer-events:none;box-shadow:0 10px 26px rgba(0,0,0,.55);display:none}
  .ppmeta{color:#7f92ad;font-size:11.5px;letter-spacing:.1em;text-transform:uppercase}
  .empty-map{position:relative;z-index:2;color:var(--skydim);padding:10px 26px 0}
.dashwrap{background:var(--bg);}
.dashgrid{display:grid;grid-template-columns:minmax(0,560px) minmax(300px,360px);gap:30px;align-items:start;margin-top:22px;}
.sec-label{margin-top:0;font-size:11px;letter-spacing:.24em;text-transform:uppercase;color:#415062;border-bottom:1px solid #c3ccd7;padding-bottom:6px;margin-bottom:10px;}
.feed{max-height:330px;overflow-y:auto;scrollbar-color:#c3ccd7 #eef1f5;scrollbar-width:thin;padding-right:6px;}
.group-label{font-size:10px;letter-spacing:.22em;text-transform:uppercase;color:#68788c;margin:12px 0 4px;}
.nowmark{display:flex;align-items:center;gap:10px;margin:14px 0 8px;color:var(--gold);font-size:11px;font-weight:700;letter-spacing:.3em;}
.nowmark:before,.nowmark:after{content:"";height:2px;flex:1}.nowmark:before{background:linear-gradient(90deg,rgba(194,59,44,.15),var(--gold))}.nowmark:after{background:linear-gradient(90deg,var(--gold),rgba(194,59,44,.15))}
.entry{border:0;border-left:2px solid #a9b6c4;background:#fff;padding:9px 12px;margin:10px 0;box-shadow:0 1px 2px rgba(22,33,46,.05);}
.entry.next{border-left-color:var(--gold);background:#fdf1ef}
.entry.lit{border-left-color:#5b7595}.entry .item{color:#101a26;font-weight:600;text-decoration:none;margin-right:8px;}
.entry .item:hover{text-decoration:underline}.feed .meta{color:#5c6b7d;font-size:12.5px}
.scroll-hint{color:#68788c;font-size:11px;margin-top:8px;letter-spacing:.08em}
.radarcol{border:1px solid #ccd4de;background:#fff;padding:14px 16px;box-shadow:0 1px 3px rgba(22,33,46,.07)}.radarcol svg{width:100%;height:auto}
@media (max-width:860px){.dashgrid{grid-template-columns:1fr}.feed{max-height:none}}
@media (max-width:800px){.sky{margin:0}}
@media (prefers-reduced-motion:reduce){.stars i,.starsx,.shooters i,.star .spark,.star .core{animation:none}}
  .entry.litlink{border-left-color:#275b96;background:#eef4fb;box-shadow:inset 0 0 0 1px #b9d0e8}
"###;

const CONSTELLATION_JS: &str = r###"<script>
(function(){
  var stars=document.getElementById('stars');
  if(stars){var sky=stars.parentNode;
    var L=[];for(var q=0;q<11;q++)L.push([]);
    var RGB={'#e8effc':'232,239,252','#cddcff':'205,220,255','#ffe7cf':'255,231,207','#ffd9a8':'255,217,168'};
    function st(x,y,s,o,li){var r=Math.random();
      var rgb=RGB[r<0.84?'#e8effc':(r<0.91?'#cddcff':(r<0.96?'#ffe7cf':'#ffd9a8'))];
      var Wp=sky.clientWidth,Hp=sky.clientHeight;
      L[li].push((x/100*Wp).toFixed(1)+'px '+(y/100*Hp).toFixed(1)+'px 0 '+(s/2).toFixed(2)+'px rgba('+rgb+','+o.toFixed(2)+')');}
    function build(){var i;q0: for(var q=0;q<11;q++)L[q].length=0;
    var i2;
    for(i2=0;i2<900;i2++)st(Math.random()*100,(1-Math.pow(Math.random(),0.65))*100,0.5,0.16+Math.random()*0.40,i2%2);
    for(i2=0;i2<560;i2++)st(Math.random()*100,(1-Math.pow(Math.random(),0.7))*100,0.7,0.24+Math.random()*0.44,2+i2%2);
    for(i2=0;i2<110;i2++)st(Math.random()*100,(1-Math.pow(Math.random(),0.8))*100,1.0,0.4+Math.random()*0.45,4+(i2&1));
    for(i2=0;i2<16;i2++)st(Math.random()*100,3+Math.random()*50,1.4,0.65+Math.random()*0.3,6);
    for(i2=0;i2<220;i2++)st(Math.random()*100,4+Math.random()*34,0.55,0.26+Math.random()*0.48,7+i2%2);
    for(var cl=0;cl<7;cl++){var cx=Math.random()*100,cy=4+Math.random()*44;
      for(i2=0;i2<95;i2++){var gx=cx+(Math.random()+Math.random()-1)*9,gy=cy+(Math.random()+Math.random()-1)*7;
        if(gx<0||gx>100||gy<0||gy>100)continue;
        st(gx,gy,Math.random()<0.8?0.5:0.8,0.15+Math.random()*0.4,9+(i2&1));}}
    var h='';for(q=0;q<11;q++)if(L[q].length)h+='<i class=starsx data-l='+q+' style="box-shadow:'+L[q].join(',')+'"></i>';
    stars.innerHTML=h;}
    build();
    var rz=null;window.addEventListener('resize',function(){if(rz)clearTimeout(rz);rz=setTimeout(build,250);});}
  var forest=document.getElementById('forest');
  if(forest){var seed=1337;function rnd(){seed=(seed*1664525+1013904223)%4294967296;return seed/4294967296;}
    var W=1200,H=210;
function circ(cx,cy,r){return 'M '+(cx-r).toFixed(1)+' '+cy.toFixed(1)+' a '+r.toFixed(1)+' '+r.toFixed(1)+' 0 1 0 '+(2*r).toFixed(1)+' 0 a '+r.toFixed(1)+' '+r.toFixed(1)+' 0 1 0 '+(-2*r).toFixed(1)+' 0 Z ';}
function douglas(base,h,w,droop,off){
  var x=off+w/2+0.5,top=base-h,T=7+Math.floor(rnd()*4);
  var lean=(rnd()-0.5)*w*0.30,ph=Math.max(3.2,h*(0.13+rnd()*0.06)),tp0=0.04+rnd()*0.14,dr0=0.42+rnd()*0.28,d='';
  
  for(var k=1;k<=T;k++){var t=k/T,ty=top+h*(tp0+0.80*t)+rnd()*h*0.06;
    var blL=w*(0.32+0.68*t)*(0.66+rnd()*0.62),blR=w*(0.32+0.68*t)*(0.66+rnd()*0.62),droop=dr0+(rnd()-0.5)*0.2;
    for(var side=-1;side<=1;side+=2){var s=side,bl=s<0?blL:blR,tipy=ty+bl*droop;
      d+='M '+(x+s*w*0.09).toFixed(1)+' '+(ty-ph*0.35).toFixed(1);
      d+=' L '+(x+s*bl*0.45).toFixed(1)+' '+(ty+bl*droop*0.30-ph*0.15).toFixed(1);
      d+=' L '+(x+s*bl*0.8).toFixed(1)+' '+(ty+bl*droop*0.75-ph*0.1).toFixed(1);
      d+=' L '+(x+s*bl).toFixed(1)+' '+tipy.toFixed(1);
      d+=' L '+(x+s*bl*0.88).toFixed(1)+' '+(tipy+ph*0.85).toFixed(1);
      d+=' L '+(x+s*bl*0.62).toFixed(1)+' '+(ty+bl*droop*0.62+ph*0.62).toFixed(1);
      d+=' L '+(x+s*bl*0.4).toFixed(1)+' '+(ty+bl*droop*0.3+ph*0.9).toFixed(1);
      d+=' L '+(x+s*bl*0.2).toFixed(1)+' '+(ty+ph*0.8).toFixed(1);
      d+=' L '+(x+s*w*0.09).toFixed(1)+' '+(ty+ph*0.75).toFixed(1)+' Z ';
    }}
  return d;}
function cedar(base,h,w,off){
  var x=off+w/2,n=9+Math.floor(rnd()*4),d='';
  d+='M '+(x-w*0.07).toFixed(1)+' '+(base-h+h*0.02).toFixed(1)+' L '+(x+w*0.07).toFixed(1)+' '+(base-h+h*0.015).toFixed(1)+' ';
  for(var k=1;k<=n;k++){var t=k/n,r=w*0.5*(0.30+0.70*t)*(0.80+rnd()*0.40);
    d+='L '+(x+r).toFixed(1)+' '+(base-h*(1-t)-h*0.035*rnd()).toFixed(1)+' L '+(x+r*0.78).toFixed(1)+' '+(base-h*(1-(t+0.5/n))).toFixed(1)+' ';}
  for(var k=n;k>=1;k--){var t=k/n,r=w*0.5*(0.30+0.70*t)*(0.80+rnd()*0.40);
    d+='L '+(x-r*0.78).toFixed(1)+' '+(base-h*(1-(t+0.5/n))).toFixed(1)+' L '+(x-r).toFixed(1)+' '+(base-h*(1-t)-h*0.035*rnd()).toFixed(1)+' ';}
  d+='Z';return d;}
function hardwood(base,r,off){
  var cx=off+r+1,cy=base-r*1.12,d='';
  d+=circ(cx,cy,r*0.72);
  for(var k=0;k<11;k++){var a=k/11*Math.PI*2+rnd()*0.5;
    d+=circ(cx+Math.cos(a)*r*0.85,cy+Math.sin(a)*r*0.72,r*(0.30+rnd()*0.22));}
  d+='M '+(cx-r*0.2).toFixed(1)+' '+base.toFixed(1)+' L '+(cx-r*0.09).toFixed(1)+' '+(cy+r*0.75).toFixed(1)+' L '+(cx+r*0.09).toFixed(1)+' '+(cy+r*0.75).toFixed(1)+' L '+(cx+r*0.22).toFixed(1)+' '+base.toFixed(1)+' Z';
  return d;}
function leanNudge(){return (rnd()-0.5)*3;}
function scrub(base){var d='',x=0;
  while(x<W){var w=9+rnd()*15,h=8+rnd()*16;
    d+='M '+x.toFixed(1)+' '+base.toFixed(1)+' Q '+(x+w*0.5).toFixed(1)+' '+(base-h).toFixed(1)+' '+(x+w).toFixed(1)+' '+base.toFixed(1)+' Z ';
    x+=w*(0.42+rnd()*0.35);}
  return d;}
function ferns(base){var d='',x=0;
  while(x<W){var w=6+rnd()*14,h=4+rnd()*15,n=3+Math.floor(rnd()*4);
    d+='M '+x.toFixed(1)+' '+base.toFixed(1)+' ';
    for(var k=0;k<n;k++){d+='Q '+(x+w*(k+0.5)/n).toFixed(1)+' '+(base-h*(0.6+rnd()*0.55)).toFixed(1)+' '+(x+w*(k+1)/n).toFixed(1)+' '+base.toFixed(1)+' ';}
    x+=w*(0.8+rnd()*1.4);}
  return d;}
function row(base,h0,h1){var d='',x=-10;
  while(x<W){var b=base-rnd()*6,sp=rnd(),room=W-x;
    if(room<60||sp<0.44){var h=(h0+rnd()*(h1-h0))*(rnd()<0.015?1.28:1),w=h*(0.45+rnd()*0.22);d+=douglas(b,h,w,0,x);x+=w*(0.55+rnd()*0.40);}
    else if(sp<0.68){var h2=Math.min(h0*(0.9+rnd()*0.6),room*0.8),w2=h2*(0.30+rnd()*0.12);d+=cedar(b,h2,w2,x);x+=w2*(1.3+rnd()*0.55);}
    else if(sp<0.94){var r=Math.min(h0*(0.24+rnd()*0.20),room*0.35);d+=hardwood(b,r,x);x+=r*(2.2+rnd()*0.9);}
    else{x+=5+rnd()*12;}}
  return d;}
var far='M 0 '+H+' L 0 112 ';
for(var x=0;x<W;x+=150){var hy=104+rnd()*26,hy2=104+rnd()*26;
  far+='Q '+(x+75).toFixed(1)+' '+hy.toFixed(1)+' '+(x+150).toFixed(1)+' '+hy2.toFixed(1)+' ';}
far+='L '+W+' '+H+' Z';
        forest.innerHTML='<svg viewBox="0 0 '+W+' '+H+'" preserveAspectRatio="none"><defs><linearGradient id="haze" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="rgba(96,128,190,0)"/><stop offset="0.28" stop-color="rgba(96,128,190,0.11)"/><stop offset="0.62" stop-color="rgba(96,128,190,0)"/></linearGradient><linearGradient id="warmg" x1="0" y1="0" x2="0" y2="1"><stop offset="0.12" stop-color="rgba(255,132,46,0)"/><stop offset="0.80" stop-color="rgba(255,130,46,0.05)"/><stop offset="1" stop-color="rgba(255,124,40,0.10)"/></linearGradient></defs><rect width="'+W+'" height="'+H+'" fill="url(#warmg)"/><path d="'+far+'" fill="#000000"/><path d="'+row(118,18,48)+'" fill="#000000"/><path d="'+row(140,42,85)+'" fill="#000000"/><path d="'+row(158,60,108)+'" fill="#000000"/><path d="'+row(176,88,140)+'" fill="#000"/><rect x="0" y="180" width="'+W+'" height="30" fill="#000"/><path d="'+scrub(181)+'" fill="#000"/><rect x="0" y="162" width="'+W+'" height="48" fill="#000"/><path d="'+ferns(179)+'" fill="#000"/><path d="'+ferns(189)+'" fill="#000"/></svg>';
  }
  var wrap=document.getElementById('shooters');
  var sched=null,active=0;
  function schedule(){if(sched)clearTimeout(sched);
    sched=setTimeout(function(){sched=null;if(!document.hidden&&active<2)shoot();},4500+Math.random()*13000);}
  document.addEventListener('visibilitychange',function(){if(document.hidden){if(sched){clearTimeout(sched);sched=null;}}else schedule();});
  function shoot(){if(!wrap)return;active++;
    var el=document.createElement('i');
    var dir=Math.random()<0.72?1:-1;
    var ang=dir>0?(6+Math.random()*24):-(6+Math.random()*24);
    var w=90+Math.random()*160,dur=1900+Math.random()*1300;
    var skyH=wrap.clientHeight||420;
    var y0=(4+Math.random()*34)/100*skyH;
    el.style.width=w.toFixed(0)+'px';
    el.style.left='0px';el.style.top=y0.toFixed(1)+'px';
    var flip=dir<0?'scaleX(-1) ':'';
    el.style.transform=flip+'rotate('+ang+'deg)';
    wrap.appendChild(el);
    var rad=Math.abs(ang)*Math.PI/180;
    var horizon=skyH*0.62;
    var travel=window.innerWidth+2*w+80;
    if(ang>0){var room=horizon-y0;travel=Math.min(travel,Math.max(120,room/Math.tan(rad)));}
    var anim=el.animate([
      {transform:flip+'rotate('+ang+'deg) translateX(0px)',opacity:0},
      {transform:flip+'rotate('+ang+'deg) translateX('+(travel*0.16).toFixed(0)+'px)',opacity:0.9},
      {transform:flip+'rotate('+ang+'deg) translateX('+(travel*0.62).toFixed(0)+'px)',opacity:0.6},
      {transform:flip+'rotate('+ang+'deg) translateX('+travel.toFixed(0)+'px) scaleX(0.55)',opacity:0}
    ],{duration:dur,easing:'cubic-bezier(.25,.55,.45,1)'});
    anim.onfinish=function(){active--;el.remove();schedule();};
    setTimeout(function(){if(active>0){}},dur+400);}
  schedule();
  var feed=document.getElementById('feed'),nm=document.getElementById('nowmark');
  if(feed&&nm)feed.scrollTop=Math.max(0,nm.offsetTop-6);
  var C=window.CLM_C,host=document.getElementById('constel');
  if(!C||!C.concepts.length){return;}
  var W=100,H=44,P=15,BTOP=5,BBOT=19,byId={};C.concepts.forEach(function(c){byId[c.id]=c;});
  var depth={},vis={};
  function dep(id){if(id in depth)return depth[id];if(vis[id])return 0;vis[id]=1;
    var ins=C.links.filter(function(l){return l[1]===id;});
    var d=ins.length?Math.max.apply(null,ins.map(function(l){return dep(l[0]);}))+1:0;
    vis[id]=0;depth[id]=d;return d;}
  C.concepts.forEach(function(c){dep(c.id);});
  var maxD=0;C.concepts.forEach(function(c){maxD=Math.max(maxD,depth[c.id]);});
  function hash(s){var h=2166136261;for(var i=0;i<s.length;i++){h^=s.charCodeAt(i);h=Math.imul(h,16777619);}return ((h>>>0)%1000)/1000;}
  var layers={};C.concepts.forEach(function(c){(layers[depth[c.id]]=layers[depth[c.id]]||[]).push(c);});
  Object.keys(layers).forEach(function(d){var arr=layers[d],k=arr.length;
    arr.forEach(function(c,i){
      if(c.x!=null&&c.y!=null){c._x=c.x*(W-2*P)+P;c._y=BTOP+c.y*(BBOT-BTOP);return;}
      var x=maxD===0?W/2:P+(parseInt(d,10)/maxD)*(W-2*P);
      var y=BTOP+(i+0.5)*(BBOT-BTOP)/k+(hash(c.id)-0.5)*4;
      c._x=x+(hash(c.id+'x')-0.5)*4;c._y=Math.max(4,Math.min(BBOT,y));});});
  var s='';
  C.links.forEach(function(l){var a=byId[l[0]],b=byId[l[1]];if(!a||!b)return;
    var lit=(a.progress>=0.6&&b.progress>=0.25)?' lit':'';
    s+='<line class="edge'+lit+'" x1="'+a._x+'" y1="'+a._y+'" x2="'+b._x+'" y2="'+b._y+'"></line>';});
  C.concepts.forEach(function(c){var p=c.progress,R=1.3+p*0.95,h=R*0.115,kk=R*0.14,cls=p>=0.6?'star lit':(p>0?'star part':'star dim');
    var open=c.href?('onclick="location.href=\''+c.href+'\'"'):'';
    var x=c._x,y=c._y;
    var d='M '+x+' '+(y-R).toFixed(2)+' L '+(x+h).toFixed(2)+' '+(y-h).toFixed(2)+' L '+(x+R).toFixed(2)+' '+y+' L '+(x+h).toFixed(2)+' '+(y+h).toFixed(2)+' L '+x+' '+(y+R).toFixed(2)+' L '+(x-h).toFixed(2)+' '+(y+h).toFixed(2)+' L '+(x-R).toFixed(2)+' '+y+' L '+(x-h).toFixed(2)+' '+(y-h).toFixed(2)+' Z';
    var d2=d.replace('M '+x+' ','M '),d3=d;
    var rr=(R*0.58).toFixed(2),r3=(R*0.32).toFixed(2);
    var mk=function(rad,rot,op,cls2,ad,adl){var dx=x,dy=y,r2=rad,hh=r2*0.115;
      var p='M '+dx+' '+(dy-r2).toFixed(2)+' L '+(dx+hh).toFixed(2)+' '+(dy-hh).toFixed(2)+' L '+(dx+r2).toFixed(2)+' '+dy+' L '+(dx+hh).toFixed(2)+' '+(dy+hh).toFixed(2)+' L '+dx+' '+(dy+r2).toFixed(2)+' L '+(dx-hh).toFixed(2)+' '+(dy+hh).toFixed(2)+' L '+(dx-r2).toFixed(2)+' '+dy+' L '+(dx-hh).toFixed(2)+' '+(dy-hh).toFixed(2)+' Z';
      return '<path class=\"'+cls2+'\" d=\"'+p+'\" transform=\"rotate('+rot.toFixed(1)+' '+x+' '+y+')\" opacity=\"'+op+'\"'+(ad?(' style=\"animation-duration:'+ad+'s;animation-delay:'+adl+'s\"'):'')+'></path>';};
    var sd=(2.6+Math.random()*3.8).toFixed(2),sdl=(-Math.random()*6).toFixed(2);
    var h1=hash(c.id),h2=hash(c.id+'#');
    var r0=h1*90-45,r1=r0+25+h2*22,r2=r0-20-h1*17;
    s+='<g class=\"'+cls+'\" data-cid=\"'+c.id+'\" '+open+' style=\"--sd:'+sd+'s;--sdl:'+sdl+'s\">'+mk(R,r0,1,'spark',0,0)+mk(R*0.62,r1,.5,'spark',(+sd*1.3).toFixed(2),(parseFloat(sdl)-0.9).toFixed(2))+mk(R*0.36,r2,.32,'spark',(+sd*1.6).toFixed(2),(parseFloat(sdl)-1.8).toFixed(2))+'<path class="core" d="'+x+' '+(y-kk).toFixed(2)+' L '+(x+kk).toFixed(2)+' '+y+' L '+x+' '+(y+kk).toFixed(2)+' L '+(x-kk).toFixed(2)+' '+y+' Z"></path>'
      +'<text x="'+x+'" y="'+(y+R+1.9).toFixed(2)+'" class="lbl">'+c.label+'</text>'+'</g>';});
  host.innerHTML='<svg class="csvg" viewBox="0 0 '+W+' '+H+'" preserveAspectRatio="xMidYMid meet">'+s+'</svg>';
  var pop=document.createElement('div');pop.className='cpopup';document.body.appendChild(pop);
  var gs=host.querySelectorAll('g.star');
  for(var gi=0;gi<gs.length;gi++){(function(g){var c=byId[g.getAttribute('data-cid')];if(!c)return;
    g.addEventListener('mouseenter',function(){
      var b=g.getBoundingClientRect();
      pop.innerHTML='<strong>'+c.label+'</strong><br>'+(c.blurb||'')+'<br><span class=ppmeta>'+Math.round(c.progress*100)+'% lit</span>';
      pop.style.display='block';
      var left=Math.max(8,Math.min(b.left,window.innerWidth-300));
      var pr=document.getElementById('constel').getBoundingClientRect();
      var top=b.bottom+10;if(top+pop.offsetHeight>pr.bottom)top=b.top-pop.offsetHeight-8;
      pop.style.left=left+'px';pop.style.top=top+'px';
      var its={};(c.items||[]).forEach(function(i){its[i]=1;});
      var es=document.querySelectorAll('.entry[data-item]');
      for(var ei=0;ei<es.length;ei++){if(its[es[ei].getAttribute('data-item')])es[ei].classList.add('litlink');}
    });
    g.addEventListener('mouseleave',function(){pop.style.display='none';
      var es=document.querySelectorAll('.entry.litlink');for(var ei=0;ei<es.length;ei++)es[ei].classList.remove('litlink');});
  })(gs[gi]);}
})();
</script>"###;

fn fmt_due(d: &str) -> String {
    // 2026-12-27T23:59 -> "Dec 27, 2026 23:59"
    let parts: Vec<&str> = d.split(['T', ' ']).collect();
    let ymd: Vec<&str> = parts[0].split('-').collect();
    if ymd.len() == 3 {
        let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let mo: usize = ymd[1].parse().unwrap_or(0);
        let mon = months.get(mo.saturating_sub(1)).copied().unwrap_or(ymd[1]);
        let time = parts.get(1).map(|t| format!(" {}", t.get(..5).unwrap_or(t))).unwrap_or_default();
        return format!("{} {}, {}{}", mon, ymd[2].trim_start_matches('0'), ymd[0], time);
    }
    d.to_string()
}

fn humanize_slug(s: &str) -> String {
    let mut t = s.to_lowercase();
    for pre in ["quiz-", "q-", "assignment-", "lab-"] {
        if t.starts_with(pre) { t = t[pre.len()..].to_string(); }
    }
    while t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        t = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-' || c == '_').to_string();
    }
    if t.ends_with(|c: char| c.is_ascii_digit()) && t.contains('-') {
        if let Some(i) = t.rfind('-') {
            if t[i + 1..].chars().all(|c| c.is_ascii_digit()) { t.truncate(i); }
        }
    }
    let words: Vec<String> = t
        .split(|c| c == '-' || c == '_')
        .filter(|w| !w.is_empty())
        .map(|w| { let mut ch = w.chars(); match ch.next() { Some(c) => c.to_uppercase().collect::<String>() + ch.as_str(), None => String::new() } })
        .collect();
    if words.is_empty() { s.to_string() } else { words.join(" ") }
}

fn crumbs(parts: &[(&str, Option<&str>)]) -> String {
    let mut out = String::from("<div class=crumbs>");
    for (i, (label, href)) in parts.iter().enumerate() {
        if i > 0 { out.push_str("<span class=sep>/</span>"); }
        match href {
            Some(h) => out.push_str(&format!("<a href=\"{}\">{}</a>", h, esc(label))),
            None => out.push_str(&format!("<span class=here>{}</span>", esc(label))),
        }
    }
    out.push_str("</div>");
    out
}

fn module_title(snap: &Snapshot, dir: &str) -> String {
    snap.outcome.modules.iter().find(|m| m.name == dir).map(|m| {
        m.items
            .iter()
            .find_map(|i| match i {
                Item::Page(pg) if !pg.title.is_empty() => Some(pg.title.clone()),
                _ => None,
            })
            .unwrap_or_else(|| humanize_slug(&m.name))
    }).unwrap_or_else(|| dir.to_string())
}

fn course_rail(navkey: &str) -> String {
    let link = |href: &str, key: &str, label: &str| -> String {
        let on = if navkey == key { " class=on" } else { "" };
        format!("<a{} href={}>{}</a>", on, href, label)
    };
    link("/", "home", "Home")
        + &link("/modules", "modules", "Modules")
        + &link("/radar", "grades", "Grades")
}

fn page_shell(title: &str, student: Option<&str>, body: &str) -> String {
    let navkey = body
        .find("<i data-nk=")
        .map(|i| {
            let rest = &body[i + 11..];
            match rest.find('>').map(|j| &rest[..j]) { Some(k) => k.trim().to_string(), None => String::new() }
        })
        .unwrap_or_default();
    let rail_links = if body.starts_with("</main>") || student.is_none() {
        String::new()
    } else {
        course_rail(&navkey)
    };
    let main_open = if rail_links.is_empty() { "<main>".to_string() } else { "<main class=hasrail>".to_string() };
    let nav = {
    let learner_chip = match student {
        Some(n) if !n.is_empty() && n != "Class" => format!("<span class=lchip>{}</span>", esc(n)),
        _ => String::new(),
    };
    match student {
        Some(_) if AUTH_OPEN.load(Ordering::Relaxed) => format!(
            "<nav><div class=navin><strong>{}</strong>{}</div></nav>",
            esc(&nav_title()),
            learner_chip
        ),
        Some(_) => format!(
            "<nav><div class=navin><strong>{}</strong>{}</div></nav>",
            esc(&nav_title()),
            learner_chip
        ),
        None => format!("<nav><div class=navin><strong>{}</strong></div></nav>", esc(&nav_title())),
    }
    };
    format!(
        "<!doctype html><html><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{}</style></head><body>{}{}{}</main></body></html>",
        esc(title),
        SHELL_CSS,
        nav,
        main_open,
        if rail_links.is_empty() { body.to_string() } else { format!("<aside class=rail>{}</aside><div class=content>{}</div>", rail_links, body) }
    )
}
