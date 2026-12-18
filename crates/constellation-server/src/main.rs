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

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::extract::{Form, Json, Path as AxPath, State};
use axum::http::header;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use clap::Parser;
use pulldown_cmark::{html, Options, Parser as MdParser};
use rand::RngCore;
use rusqlite::Connection;
use serde_json::{json, Value as JValue};
use tokio::sync::RwLock;

use constellation_core::models::{Question, QuestionKind};
use constellation_core::{load_course, validate, Item, LoadOutcome, Page};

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
struct AppState(Arc<Inner>);

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let root = cli.root.canonicalize()?;
    fs::create_dir_all(root.join("data"))?;

    let conn = Connection::open(root.join("data/constellation.db"))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS students(
             id TEXT PRIMARY KEY, name TEXT, pw_hash TEXT
           );
           CREATE TABLE IF NOT EXISTS sessions(
             token TEXT PRIMARY KEY, student_id TEXT NOT NULL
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
           );",
    )?;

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

    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/login", get(login_page).post(login_post))
        .route("/logout", post(logout))
        .route("/", get(dashboard))
        .route("/m/{dir}", get(module_page))
        .route("/m/{dir}/quiz/{stem}", get(quiz_show).post(quiz_submit))
        .route("/assets/{dir}/{*rest}", get(asset))
        .route("/bridge/{dir}/{*rest}", get(bridge_asset))
        .route("/api/bridge/{dir}", post(api_bridge))
        .with_state(state);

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
        *st.0.snap.write().await = Some(snap.clone());
        return Some(snap);
    }
    // Invalid edits never go live: keep serving the last valid snapshot.
    st.0.snap.read().await.clone()
}

// ---------- auth ----------

fn hash_password(pw: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .expect("hash")
        .to_string()
}

fn verify_password(pw: &str, stored: &str) -> bool {
    match PasswordHash::new(stored) {
        Ok(parsed) => Argon2::default()
            .verify_password(pw.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

fn student_of(st: &AppState, jar: &CookieJar) -> Option<(String, String)> {
    let token = jar.get("sid")?.value().to_string();
    let db = st.0.db.lock().unwrap();
    db.query_row(
        "SELECT s.id, s.name FROM sessions sess JOIN students s ON s.id = sess.student_id WHERE sess.token = ?1",
        rusqlite::params![token],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1).unwrap_or_default())),
    )
    .ok()
}

async fn login_page() -> Html<String> {
    Html(page_shell(
        "Sign in",
        None,
        "<form method=post>\
           <label>Student id <input name=student></label>\
           <label>Password <input name=password type=password></label>\
           <button>Sign in</button>\
         </form>",
    ))
}

async fn login_post(State(st): State<AppState>, Form(fields): Form<HashMap<String, String>>) -> Response {
    let id = fields.get("student").cloned().unwrap_or_default();
    let pw = fields.get("password").cloned().unwrap_or_default();
    let stored: Option<String> = {
        let db = st.0.db.lock().unwrap();
        db.query_row("SELECT pw_hash FROM students WHERE id = ?1", [&id], |r| r.get(0)).ok()
    };
    match stored {
        Some(hash) if verify_password(&pw, &hash) => {
            let token: String = {
                let mut rng = rand::thread_rng();
                let mut buf = [0u8; 24];
                rng.fill_bytes(&mut buf);
                buf.iter().map(|b| format!("{b:02x}")).collect()
            };
            {
                let db = st.0.db.lock().unwrap();
                db.execute("INSERT INTO sessions(token, student_id) VALUES (?1, ?2)", rusqlite::params![token, id]).ok();
            }
            let jar = CookieJar::new().add(
                Cookie::build(("sid", token))
                    .path("/")
                    .http_only(true)
                    .same_site(SameSite::Lax)
                    .build(),
            );
            (jar, Redirect::to("/")).into_response()
        }
        _ => (
            Html(page_shell("Sign in", None, "<p class=bad>Unknown student or wrong password.</p><form method=post><label>Student id <input name=student></label><label>Password <input name=password type=password></label><button>Sign in</button></form>")),
        )
            .into_response(),
    }
}

async fn logout(State(st): State<AppState>, jar: CookieJar) -> Response {
    if let Some(c) = jar.get("sid") {
        let token = c.value().to_string();
        let db = st.0.db.lock().unwrap();
        db.execute("DELETE FROM sessions WHERE token = ?1", [token]).ok();
    }
    let jar = jar.remove(Cookie::from("sid"));
    (jar, Redirect::to("/login")).into_response()
}

// ---------- dashboard ----------

async fn dashboard(State(st): State<AppState>, jar: CookieJar) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/login").into_response();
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

    let mut body = String::new();
    body.push_str(&format!("<h1>{}</h1>", esc(&cfg.course.title)));
    if let Some(term) = &cfg.course.term {
        body.push_str(&format!("<p class=term>{}</p>", esc(term)));
    }
    body.push_str("<ol class=syllabus>");
    for m in &snap.outcome.modules {
        body.push_str(&format!("<li><div class=modname>{}</div><ul>", esc(&m.name)));
        for item in &m.items {
            match item {
                Item::Page(p) => body.push_str(&format!(
                    "<li><a href=/m/{}>{}</a></li>",
                    esc(&m.name),
                    esc(&p.title)
                )),
                Item::Quiz { file, parsed } => {
                    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or(&parsed.id);
                    let score_html = match scores.get(&parsed.id) {
                        Some((used, best, max)) => format!(
                            " <span class=score>{used} attempt{} · best {:.1}/{:.0}</span>",
                            if *used == 1 { "" } else { "s" },
                            best,
                            max
                        ),
                        None => " <span class=score>not attempted</span>".to_string(),
                    };
                    body.push_str(&format!(
                        "<li><span class=badge>quiz</span> <a href=\"/m/{}/quiz/{}\">{}</a>{}</li>",
                        esc(&m.name),
                        esc(stem),
                        esc(&parsed.id),
                        score_html
                    ));
                }
                Item::Assignment { parsed: a, .. } => {
                    let title = a.title.as_deref().unwrap_or(&a.id);
                    let due_html = match (cfg.features.deadlines, &a.due) {
                        (true, Some(d)) => format!(" <span class=due>due {}</span>", esc(d)),
                        _ => String::new(),
                    };
                    let upload = if a.submission.as_ref().is_some_and(|s| s.mode == "upload") {
                        " <span class=badge>upload</span>"
                    } else {
                        ""
                    };
                    body.push_str(&format!("<li>{}{}{}</li>", esc(title), upload, due_html));
                }
            }
        }
        body.push_str("</ul></li>");
    }
    body.push_str("</ol>");
    Html(page_shell("Dashboard", Some(&name), &body)).into_response()
}

// ---------- coursework pages ----------

async fn module_page(State(st): State<AppState>, jar: CookieJar, AxPath(dir): AxPath<String>) -> Response {
    let Some((_, name)) = student_of(&st, &jar) else {
        return Redirect::to("/login").into_response();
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
    // Bridge listener: relays sandboxed-embed postMessage to /api/bridge.
    if body_html.contains("data-bridge-src") {
        body_html.push_str(BRIDGE_LISTENER_SCRIPT);
    }
    let title = if page.title.is_empty() { module.name.clone() } else { page.title.clone() };
    Html(page_shell(&title, Some(&name), &body_html)).into_response()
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
                "<div class=quiz-cta><a href=\"/m/{}/quiz/{}\">&#9997; Take quiz — {}</a></div>",
                esc(dir),
                esc(arg.trim_end_matches(".json")),
                esc(arg)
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

async fn quiz_show(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>) -> Response {
    let Some((sid, name)) = student_of(&st, &jar) else {
        return Redirect::to("/login").into_response();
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
    let blocked = limit.is_some_and(|l| used >= l);

    // Attempts, newest first; newest attempt gets the per-question detail.
    let mut attempts_html = String::new();
    let mut stmt = db
        .prepare("SELECT id, attempt_no, score, auto_max FROM quiz_attempts WHERE quiz_id=?1 AND student_id=?2 ORDER BY id DESC")
        .unwrap();
    let attempts: Vec<(i64, i64, f64, f64)> = stmt
        .query_map(rusqlite::params![quiz.id, sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    for (i, (aid, no, score, amax)) in attempts.iter().enumerate() {
        attempts_html.push_str(&format!(
            "<div class=attempt>Attempt {no} — <strong>{score:.1} / {amax:.0}</strong> auto-graded</div>"
        ));
        if i == 0 {
            attempts_html.push_str("<table class=qdetail><tr><th>#</th><th>result</th></tr>");
            let mut ds = db
                .prepare("SELECT q_index, score, max, needs_review FROM question_scores WHERE attempt_id=?1 ORDER BY q_index")
                .unwrap();
            let details = ds
                .query_map([aid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?)))
                .map(|rows| rows.flatten().collect::<Vec<_>>())
                .unwrap_or_default();
            for (qi, score, max, review) in details {
                let label = match quiz.questions.get(qi as usize) {
                    Some(q) => esc(&q.prompt),
                    None => String::from("(question removed from quiz)"),
                };
                let res = if review == 1 {
                    format!("<span class=pending>⏳ pending agent review</span>")
                } else {
                    let s = score.unwrap_or(0.0);
                    if s >= max - 1e-9 {
                        format!("<span class=ok>✓ {:.1}/{:.1}</span>", s, max)
                    } else {
                        format!("<span class=wrong>✗ {:.1}/{:.1}</span>", s, max)
                    }
                };
                attempts_html.push_str(&format!("<tr><td>{}</td><td>{}</td></tr>", qi + 1, label));
                attempts_html.push_str(&format!("<tr><td></td><td>{res}</td></tr>"));
            }
            attempts_html.push_str("</table>");
        }
    }

    // Attempt form.
    let mut form = String::new();
    if blocked {
        form.push_str(&format!(
            "<p class=bad>Attempt limit reached ({}). Your results stand.</p>",
            limit.unwrap_or(0)
        ));
    } else {
        form.push_str("<form method=post>");
        for (i, q) in quiz.questions.iter().enumerate() {
            let maxv = q.max.unwrap_or(1.0);
            let fields: Vec<String> = q.fields.clone().unwrap_or_else(|| page_fields.clone());
            let field_badges: String = fields
                .iter()
                .map(|f| format!("<span class=badge>{}</span>", esc(f)))
                .collect();
            form.push_str(&format!(
                "<fieldset><legend>{}. {} <span class=max>[{:.1} pt{}]</span></legend>",
                i + 1,
                esc(&q.prompt),
                maxv,
                if fields.is_empty() { String::new() } else { format!(" {}", field_badges) }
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
                    form.push_str(&format!("<textarea name=q{i} rows=4></textarea>",));
                    form.push_str("<p class=note>Free-text answers go to the reviewing agent.</p>");
                }
            }
            form.push_str("</fieldset>");
        }
        form.push_str(&format!(
            "<button>Submit answers</button><p class=note>{}",
            match limit {
                Some(l) => format!("Attempt {} of {}.", used + 1, l),
                None => "Unlimited attempts.".to_string(),
            }
        ));
        form.push_str("</form>");
    }

    let body = format!(
        "<h1>Quiz: {}</h1><p class=note><a href=/m/{}>← back to {}</a></p>{}{}",
        esc(&quiz.id),
        esc(&dir),
        esc(&dir),
        attempts_html,
        form
    );
    Html(page_shell(&format!("Quiz — {}", quiz.id), Some(&name), &body)).into_response()
}

async fn quiz_submit(State(st): State<AppState>, jar: CookieJar, AxPath((dir, stem)): AxPath<(String, String)>, Form(answers): Form<HashMap<String, String>>) -> Response {
    let Some((sid, _)) = student_of(&st, &jar) else {
        return Redirect::to("/login").into_response();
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
    if limit.is_some_and(|l| used >= l) {
        return Redirect::to(&format!("/m/{}/quiz/{}", dir, stem)).into_response();
    }

    // Create the attempt row first so question scores hang off its id.
    db.execute(
        "INSERT INTO quiz_attempts(quiz_id, student_id, attempt_no, score, auto_max, submitted_at) VALUES (?1, ?2, ?3, 0, 0, ?4)",
        rusqlite::params![quiz.id, sid, used + 1, now_ts()],
    )
    .ok();
    let attempt_id = db.last_insert_rowid();

    let mut total = 0.0f64;
    let mut auto_max = 0.0f64;

    for (i, q) in quiz.questions.iter().enumerate() {
        let qid = q.id.clone().unwrap_or_else(|| format!("q{}", i + 1));
        let maxv = q.max.unwrap_or(1.0);
        let fields: Vec<String> = q.fields.clone().unwrap_or_else(|| page_fields.clone());
        let fields_json = serde_json::to_string(&fields).unwrap_or_else(|_| "[]".into());
        let sub = answers.get(&format!("q{i}"));

        if matches!(q.kind, QuestionKind::Text) {
            db.execute(
                "INSERT INTO question_scores(attempt_id, q_index, qid, kind, answer_json, score, max, needs_review, fields_json) VALUES (?1, ?2, ?3, 'text', ?4, NULL, ?5, 1, ?6)",
                rusqlite::params![attempt_id, i as i64, qid, json!(sub.cloned()).to_string(), maxv, fields_json],
            )
            .ok();
            db.execute(
                "INSERT INTO review_queue(kind, student_id, ref_, payload_json, created_at) VALUES ('text_answer', ?1, ?2, ?3, ?4)",
                rusqlite::params![
                    sid,
                    format!("{}#{}", quiz.id, qid),
                    json!({ "q_index": i, "qid": qid, "prompt": q.prompt, "answer": sub.cloned(), "max": maxv, "fields": fields }).to_string(),
                    now_ts()
                ],
            )
            .ok();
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
        return Redirect::to("/login").into_response();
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

// ---------- shell ----------

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn page_shell(title: &str, student: Option<&str>, body: &str) -> String {
    let nav = match student {
        Some(name) => format!(
            "<nav><strong>{}</strong><span class=course>Constellation</span><form method=post action=/logout><button>Sign out</button></form></nav>",
            esc(name)
        ),
        None => "<nav><span class=course>Constellation</span></nav>".to_string(),
    };
    format!(
        "<!doctype html><html><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>{}</title><style>\
           body{{margin:0;font:15px/1.6 system-ui,sans-serif;background:#0b1020;color:#cbd5e1}}\
           nav{{display:flex;gap:16px;align-items:center;padding:12px 20px;border-bottom:1px solid #1e293b}}\
           nav .course{{color:#34d399;font-weight:600}}nav form{{margin-left:auto}}\
           main{{max-width:760px;margin:24px auto;padding:0 20px}}\
           a{{color:#7dd3fc}}h1{{color:#f1f5f9}}\
           .syllabus>li{{margin-bottom:18px}}.modname{{font-weight:600;color:#f1f5f9}}\
           .badge{{background:#1e293b;border-radius:6px;padding:2px 8px;font-size:12px;margin-right:6px}}\
           .due{{color:#f59e0b;font-size:13px}}.bad{{color:#f87171}}\
           .score{{color:#94a3b8;font-size:13px}}\
           .quiz-cta{{border:1px solid #1e293b;border-radius:10px;padding:14px;margin:14px 0}}\
           .attempt{{margin:12px 0 6px;color:#e2e8f0}}\
           table.qdetail{{border-collapse:collapse;margin:6px 0 14px}}\
           .qdetail th{{text-align:left;color:#64748b;font-size:12px;padding:2px 10px}}\
           .qdetail td{{padding:2px 10px;color:#94a3b8}}\
           .ok{{color:#34d399}}.wrong{{color:#f87171}}.pending{{color:#f59e0b}}\
           fieldset{{border:1px solid #1e293b;border-radius:10px;margin:12px 0;padding:12px 16px}}\
           legend{{color:#f1f5f9;font-weight:600}}.max{{color:#64748b;font-weight:400;font-size:13px}}\
           .opts label,.qtruefalse label{{display:block;margin:4px 0}}\
           textarea{{width:100%;background:#1e293b;border:1px solid #334155;border-radius:8px;color:#e2e8f0;padding:8px;box-sizing:border-box}}\
           .note{{color:#64748b;font-size:13px}}\
           iframe.embed{{width:100%;height:340px;border:1px solid #1e293b;border-radius:10px;background:#000}}\
           form label{{display:block;margin:10px 0}}input{{background:#1e293b;border:1px solid #334155;border-radius:8px;color:#e2e8f0;padding:8px;width:260px}}\
           button{{background:#34d399;border:0;border-radius:8px;color:#06281c;font-weight:600;padding:8px 16px;cursor:pointer}}\
         </style></head><body>{nav}<main>{body}</main></body></html>",
        esc(title)
    )
}
