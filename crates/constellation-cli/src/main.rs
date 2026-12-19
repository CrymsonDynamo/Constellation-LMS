use std::fs;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use constellation_core::{load_course, validate, Severity};

#[derive(Parser)]
#[command(name = "constellation", version, about = "Constellation LMS — course authoring toolkit")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Validate a course root (expects config/ and courses/ subdirectories)
    Validate {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Scaffold a minimal valid file inside a module directory
    New {
        /// page | quiz | assignment
        kind: String,
        /// Module directory relative to root, e.g. courses/03-energy
        module: PathBuf,
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    /// Validate and print a short course summary
    Status {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    /// Wipe learner state (data/ + uploads/) for a clean student handoff.
    /// Course content is never touched. Stop the server first — a running
    /// server re-persists its in-memory state, so a live wipe does not stick.
    Reset {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Proceed even if a constellation-server seems to be running against this root
        #[arg(long)]
        force: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Validate { root, json } => {
            let outcome = load_course(&root);
            let report = validate(&outcome, &root);
            if json {
                let problems: Vec<serde_json::Value> = report
                    .problems
                    .iter()
                    .map(|p| {
                        serde_json::json!({
                            "file": p.file,
                            "severity": if p.severity == Severity::Error { "error" } else { "warning" },
                            "message": p.message,
                        })
                    })
                    .collect();
                let s = &report.summary;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "errors": report.error_count(),
                        "warnings": report.warning_count(),
                        "summary": {
                            "modules": s.modules,
                            "pages": s.pages,
                            "quizzes": s.quizzes,
                            "questions": s.questions,
                            "assignments": s.assignments,
                            "upload_assignments": s.upload_assignments,
                            "embeds": s.embeds,
                            "labs": s.labs,
                            "students": s.students,
                            "grade_files": s.drop_grades,
                            "sites": s.sites,
                            "concepts": s.concepts
                        },
                        "problems": problems
                    }))
                    .unwrap()
                );
            } else {
                for p in &report.problems {
                    let sev = if p.severity == Severity::Error { "ERROR" } else { "WARN " };
                    println!("{sev}  {}: {}", p.file, p.message);
                }
                let s = &report.summary;
                println!(
                    "{} modules · {} pages · {} quizzes ({} questions) · {} assignments · {} embeds · {} students · {} grade files · {} sites · {} concepts",
                    s.modules, s.pages, s.quizzes, s.questions, s.assignments, s.embeds, s.students, s.drop_grades, s.sites, s.concepts
                );
                println!("{} errors, {} warnings", report.error_count(), report.warning_count());
            }
            if report.error_count() > 0 {
                std::process::exit(1);
            }
        }
        Commands::New { kind, module, root } => {
            let dir = root.join(&module);
            if let Err(e) = fs::create_dir_all(&dir) {
                eprintln!("cannot create {}: {e}", dir.display());
                std::process::exit(2);
            }
            let slug = {
                let name = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "module".into());
                let trimmed = name.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-');
                trimmed.replace(|c: char| !c.is_ascii_alphanumeric(), "-")
            };

            let (created, template) = match kind.as_str() {
                "page" => {
                    let path = dir.join("module.md");
                    if path.exists() {
                        eprintln!("module.md already exists in {}", dir.display());
                        std::process::exit(2);
                    }
                    (
                        path,
                        format!("# {}\n\nProse goes here.\n", slug),
                    )
                }
                "quiz" => {
                    let n = next_index(&dir, "quiz");
                    let path = dir.join(format!("quiz-{n}.json"));
                    let body = serde_json::json!({
                        "id": format!("{slug}-quiz-{n}"),
                        "questions": [
                            { "kind": "mcq", "q": "Example question?", "options": ["yes", "no"], "answer": 0, "max": 1 }
                        ]
                    });
                    (path, serde_json::to_string_pretty(&body).unwrap())
                }
                "assignment" => {
                    let n = next_index(&dir, "assignment");
                    let path = dir.join(format!("assignment-{n}.json"));
                    let body = serde_json::json!({
                        "id": format!("{slug}-hw-{n}"),
                        "title": "New assignment",
                        "review": "agent",
                        "submission": { "mode": "upload", "accept": [".pdf"], "max_mb": 20 }
                    });
                    (path, serde_json::to_string_pretty(&body).unwrap())
                }
                other => {
                    eprintln!("unknown kind '{other}' (expected page | quiz | assignment)");
                    std::process::exit(2);
                }
            };

            if let Err(e) = fs::write(&created, format!("{template}\n")) {
                eprintln!("cannot write {}: {e}", created.display());
                std::process::exit(2);
            }
            println!(
                "created {}",
                created.strip_prefix(&root).unwrap_or(&created).display()
            );
        }
        Commands::Status { root } => {
            let outcome = load_course(&root);
            let report = validate(&outcome, &root);
            let s = &report.summary;
            println!(
                "{} modules · {} pages · {} quizzes ({} questions) · {} assignments · {} embeds · {} students · {} grade files · {} sites · {} concepts",
                s.modules, s.pages, s.quizzes, s.questions, s.assignments, s.embeds, s.students, s.drop_grades, s.sites, s.concepts
            );
            if let Some(cfg) = &outcome.config {
                println!(
                    "course '{}' · deadlines {} · uploads {} · dashboard_order {}",
                    cfg.course.id,
                    cfg.features.deadlines,
                    cfg.features.uploads,
                    cfg.features.dashboard_order.as_deref().unwrap_or("syllabus")
                );
            }
            println!("{} errors, {} warnings", report.error_count(), report.warning_count());
            if report.error_count() > 0 {
                std::process::exit(1);
            }
        }
        Commands::Reset { root, force } => {
            let root = match root.canonicalize() {
                Ok(r) => r,
                Err(_) => {
                    eprintln!("reset: root does not exist: {}", root.display());
                    std::process::exit(2);
                }
            };
            // Guard against wiping a non-course directory by accident.
            if !root.join("config").is_dir() && !root.join("courses").is_dir() {
                eprintln!("reset: {} has no config/ or courses/ — refusing (is this a course root?)", root.display());
                std::process::exit(2);
            }
            // A running server re-persists its in-memory state on the next
            // request, so a live wipe silently un-wipes itself.
            if !force && server_running_at(&root) {
                eprintln!(
                    "reset: a constellation-server appears to be running against this root — stop it first, then re-run (or pass --force if you know better)."
                );
                std::process::exit(1);
            }
            for d in ["data", "uploads"] {
                let p = root.join(d);
                if p.is_dir() {
                    match fs::remove_dir_all(&p) {
                        Ok(()) => println!("reset: removed {d}/"),
                        Err(e) => {
                            eprintln!("reset: failed to remove {}: {e}", p.display());
                            std::process::exit(1);
                        }
                    }
                } else {
                    println!("reset: {d}/ absent (nothing to do)");
                }
            }
            println!("reset: learner state cleared for {} — content untouched", root.display());
        }
    }
}

/// Best-effort: does a constellation-server process reference this root?
/// (pgrep scan; servers launched through wrappers or with relative --root
/// may slip through — that's why --force exists.)
fn server_running_at(root: &Path) -> bool {
    let Ok(out) = std::process::Command::new("pgrep").args(["-fl", "constellation-server"]).output() else {
        return false;
    };
    if !out.status.success() {
        return false; // pgrep exit 1 = no matches
    }
    let root_s = root.to_string_lossy();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| line.contains("constellation-server") && line.contains(root_s.as_ref()))
}

fn next_index(dir: &Path, prefix: &str) -> u32 {
    let mut max = 0;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix(&format!("{prefix}-")) {
                if let Some(num) = rest.strip_suffix(".json") {
                    if let Ok(n) = num.parse::<u32>() {
                        max = max.max(n);
                    }
                }
            }
        }
    }
    max + 1
}
