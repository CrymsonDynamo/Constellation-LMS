//! M1 server: login, syllabus-ordered dashboard, rendered coursework pages,
//! sandboxed asset serving, hot-reload of agent-authored files.
//!
//! The agent contract is unchanged from the CLI: edit files under `--root`,
//! the server picks up valid versions automatically. Quiz *taking* (auto-grading,
//! attempts, radar) lands in M2; this milestone browses and authenticates.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::extract::{Form, Path as AxPath, State};
use axum::http::header;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use clap::Parser;
use pulldown_cmark::{html, Options, Parser as MdParser};
use rand::RngCore;
use rusqlite::Connection;
use tokio::sync::RwLock;

use constellation_core::{load_course, validate, Item, LoadOutcome};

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
           );",
    )?;

    let outcome = load_course(&root);
    let report = validate(&outcome, &root);
    for p in &report.problems {
        eprintln!("{:?} {}: {}", p.severity, p.file, p.message);
    }
    // Seed/refresh student credentials from config/students.yaml at startup.
    if let Some(config) = &outcome.config {
        for s in &outcome.students {
            let hash = hash_password(s.password.as_deref().unwrap_or(""));
            conn.execute(
                "INSERT INTO students(id, name, pw_hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET name = ?2, pw_hash = ?3",
                rusqlite::params![s.id, s.name.clone().unwrap_or_else(|| s.id.clone()), hash],
            )?;
        }
        let _ = config;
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
        .route("/assets/{dir}/{*rest}", get(asset))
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
                Item::Quiz { parsed: q, .. } => body.push_str(&format!(
                    "<li><span class=badge>quiz</span> {} <em>(engine lands in M2)</em></li>",
                    esc(&q.id)
                )),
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
    let _ = sid;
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
    let body_html = render_page(&st.0.root, &dir, &raw);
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
            "embed" => out.push_str(&format!(
                "<iframe class=embed src=\"/assets/{}/{}\" sandbox=\"allow-scripts allow-modals\" loading=lazy></iframe>",
                esc(dir),
                esc(arg)
            )),
            "quiz" => out.push_str(&format!(
                "<div class=quiz-placeholder>&#128221; quiz <code>{}</code> — quiz engine lands in M2</div>",
                esc(arg)
            )),
            "lab" => out.push_str(&format!("<p><a class=lab href=\"{}\" target=_blank>Open lab tool</a></p>", esc(arg))),
            _ => out.push_str(&format!("<p class=bad>unknown directive <code>::{}</code></p>", esc(name))),
        }
    }
    flush(&mut buf, &mut out);
    out
}

// ---------- assets (sandboxed) ----------

async fn asset(State(st): State<AppState>, AxPath((dir, rest)): AxPath<(String, String)>) -> Response {
    let courses = match st.0.root.join("courses").canonicalize() {
        Ok(c) => c,
        Err(_) => return (axum::http::StatusCode::NOT_FOUND, "no courses").into_response(),
    };
    let candidate = match courses.join(&dir).join(&rest).canonicalize() {
        Ok(c) => c,
        Err(_) => return (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    };
    if !candidate.starts_with(&courses) || candidate.is_dir() {
        return (axum::http::StatusCode::NOT_FOUND, "not found").into_response();
    }
    match fs::read(&candidate) {
        Ok(bytes) => {
            let ct = match candidate.extension().and_then(|e| e.to_str()) {
                Some("html" | "htm") => "text/html; charset=utf-8",
                Some("js") => "text/javascript",
                Some("css") => "text/css",
                Some("json") => "application/json",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                _ => "application/octet-stream",
            };
            (
                [
                    (header::CONTENT_TYPE, ct),
                    // Second sandbox layer on top of the iframe attribute.
                    (header::CONTENT_SECURITY_POLICY, "sandbox allow-scripts allow-modals"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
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
           .quiz-placeholder{{border:1px dashed #334155;border-radius:10px;padding:14px;margin:14px 0;color:#94a3b8}}\
           iframe.embed{{width:100%;height:340px;border:1px solid #1e293b;border-radius:10px;background:#000}}\
           form label{{display:block;margin:10px 0}}input{{background:#1e293b;border:1px solid #334155;border-radius:8px;color:#e2e8f0;padding:8px;width:260px}}\
           button{{background:#34d399;border:0;border-radius:8px;color:#06281c;font-weight:600;padding:8px 16px;cursor:pointer}}\
         </style></head><body>{nav}<main>{body}</main></body></html>",
        esc(title)
    )
}
