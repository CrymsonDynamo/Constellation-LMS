use std::fs;
use std::path::{Path, PathBuf};

use crate::models::{Assignment, ConceptsFile, CourseConfig, Quiz, DropGrade, Student};
use crate::validate::{Problem, Severity};

#[derive(Debug)]
pub enum Directive {
    Quiz { arg: String, line: usize },
    Embed { src: String, bridge: bool, line: usize },
    Include { path: String, line: usize },
    Lab { url: String, cred: Option<String>, param: Option<String>, line: usize },
    /// Static site hosted by the LMS itself: sites/<name>/ served at /sites/<name>/
    Site { name: String, line: usize },
    Unknown { name: String, line: usize },
}

#[derive(Debug)]
pub struct Page {
    pub path: PathBuf,
    pub title: String,
    pub frontmatter: serde_yaml::Mapping,
    pub directives: Vec<Directive>,
}

#[derive(Debug)]
pub enum Item {
    Page(Page),
    Quiz { file: PathBuf, parsed: Quiz },
    Assignment { file: PathBuf, parsed: Assignment },
}

#[derive(Debug)]
pub struct ModuleDir {
    pub name: String,
    pub order: Option<u32>,
    pub path: PathBuf,
    pub items: Vec<Item>,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Default)]
pub struct LoadOutcome {
    pub config: Option<CourseConfig>,
    pub concepts: Option<ConceptsFile>,
    pub students: Vec<Student>,
    pub drop_grades: Vec<DropGrade>,
    pub config_problems: Vec<Problem>,
    pub modules: Vec<ModuleDir>,
}

pub fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

fn parse_order_prefix(name: &str) -> Option<u32> {
    let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

pub fn load_course(root: &Path) -> LoadOutcome {
    let mut out = LoadOutcome::default();

    let course_path = root.join("config/course.yaml");
    if course_path.exists() {
        match fs::read_to_string(&course_path) {
            Ok(text) => match serde_yaml::from_str::<CourseConfig>(&text) {
                Ok(cfg) => out.config = Some(cfg),
                Err(e) => out.config_problems.push(Problem {
                    file: rel(root, &course_path),
                    severity: Severity::Error,
                    message: format!("could not parse course.yaml: {e}"),
                }),
            },
            Err(e) => out.config_problems.push(Problem {
                file: rel(root, &course_path),
                severity: Severity::Error,
                message: format!("unreadable: {e}"),
            }),
        }
    } else {
        out.config_problems.push(Problem {
            file: "config/course.yaml".into(),
            severity: Severity::Error,
            message: "missing config/course.yaml".into(),
        });
    }

    let students_path = root.join("config/students.yaml");
    if students_path.exists() {
        let parsed = fs::read_to_string(&students_path)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_yaml::from_str::<Vec<Student>>(&text).map_err(|e| e.to_string()));
        match parsed {
            Ok(students) => out.students = students,
            Err(e) => out.config_problems.push(Problem {
                file: rel(root, &students_path),
                severity: Severity::Error,
                message: format!("could not parse students.yaml (expected a top-level list of students): {e}"),
            }),
        }
    } else {
        out.config_problems.push(Problem {
            file: "config/students.yaml".into(),
            severity: Severity::Warning,
            message: "config/students.yaml absent — single-student mode: one implicit 'guest' learner (informational, not a misconfiguration)".into(),
        });
    }

    // config/concepts.json — optional learning constellation authored by the agent.
    let concepts_path = root.join("config/concepts.json");
    if concepts_path.is_file() {
        match fs::read_to_string(&concepts_path)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<ConceptsFile>(&t).map_err(|e| e.to_string()))
        {
            Ok(c) => out.concepts = Some(c),
            Err(e) => out.config_problems.push(Problem {
                file: "config/concepts.json".into(),
                severity: Severity::Error,
                message: format!(
                    "concepts.json must be an object with 'concepts' (id,label,blurb?,items?,x?,y?) and optional 'links' ([from,to] pairs): {e}"
                ),
            }),
        }
    }

    // grades/*.json — grade drop files written by agents/backends (e.g. notebook watchers).
    let grades_dir = root.join("grades");
    if grades_dir.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(&grades_dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect())
            .unwrap_or_default();
        files.sort();
        for f in files {
            if f.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let name = rel(root, &f);
            match fs::read_to_string(&f)
                .map_err(|e| e.to_string())
                .and_then(|t| serde_json::from_str::<DropGrade>(&t).map_err(|e| e.to_string()))
            {
                Ok(g) => out.drop_grades.push(g),
                Err(e) => out.config_problems.push(Problem {
                    file: name,
                    severity: Severity::Error,
                    message: format!("grade file must be one JSON object {{id, student, score, max, fields?, note?}}: {e}"),
                }),
            }
        }
    }

    let courses_dir = root.join("courses");
    if courses_dir.is_dir() {
        let mut dirs: Vec<PathBuf> = fs::read_dir(&courses_dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect())
            .unwrap_or_default();
        dirs.sort();
        for dir in dirs {
            let name = dir.file_name().unwrap().to_string_lossy().to_string();
            if name.starts_with('_') || name.starts_with('.') {
                continue; // _snippets and hidden dirs are not modules
            }
            out.modules.push(load_module(root, &dir, &name));
        }
    } else {
        out.config_problems.push(Problem {
            file: "courses".into(),
            severity: Severity::Error,
            message: "missing courses/ directory".into(),
        });
    }

    out.modules
        .sort_by_key(|m| (m.order.unwrap_or(u32::MAX), m.name.clone()));
    out
}

fn load_module(root: &Path, dir: &Path, name: &str) -> ModuleDir {
    let mut m = ModuleDir {
        name: name.to_string(),
        order: parse_order_prefix(name),
        path: dir.to_path_buf(),
        items: Vec::new(),
        problems: Vec::new(),
    };

    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    files.sort();

    for path in files {
        let fname = path.file_name().unwrap().to_string_lossy().to_string();
        if fname == "module.md" {
            match parse_page(&path) {
                Ok(page) => m.items.push(Item::Page(page)),
                Err(message) => m.problems.push(Problem {
                    file: rel(root, &path),
                    severity: Severity::Error,
                    message,
                }),
            }
        } else if fname.ends_with(".md") {
            m.problems.push(Problem {
                file: rel(root, &path),
                severity: Severity::Warning,
                message: "extra .md file ignored — only module.md becomes a page (shared fragments go in courses/_snippets/)".into(),
            });
        } else if fname.ends_with(".json") {
            let text = match fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    m.problems.push(Problem {
                        file: rel(root, &path),
                        severity: Severity::Error,
                        message: format!("unreadable json: {e}"),
                    });
                    continue;
                }
            };
            if fname.starts_with("quiz-") {
                match serde_json::from_str::<Quiz>(&text) {
                    Ok(q) => m.items.push(Item::Quiz { file: path, parsed: q }),
                    Err(e) => m.problems.push(Problem {
                        file: rel(root, &path),
                        severity: Severity::Error,
                        message: format!("invalid quiz json: {e}"),
                    }),
                }
            } else if fname.starts_with("assignment-") {
                match serde_json::from_str::<Assignment>(&text) {
                    Ok(a) => m.items.push(Item::Assignment { file: path, parsed: a }),
                    Err(e) => m.problems.push(Problem {
                        file: rel(root, &path),
                        severity: Severity::Error,
                        message: format!("invalid assignment json: {e}"),
                    }),
                }
            } else {
                let kind_hint = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(String::from));
                match kind_hint.as_deref() {
                    Some("quiz") => match serde_json::from_str::<Quiz>(&text) {
                        Ok(q) => m.items.push(Item::Quiz { file: path, parsed: q }),
                        Err(e) => m.problems.push(Problem {
                            file: rel(root, &path),
                            severity: Severity::Error,
                            message: format!("invalid quiz json: {e}"),
                        }),
                    },
                    Some("assignment") => match serde_json::from_str::<Assignment>(&text) {
                        Ok(a) => m.items.push(Item::Assignment { file: path, parsed: a }),
                        Err(e) => m.problems.push(Problem {
                            file: rel(root, &path),
                            severity: Severity::Error,
                            message: format!("invalid assignment json: {e}"),
                        }),
                    },
                    _ => m.problems.push(Problem {
                        file: rel(root, &path),
                        severity: Severity::Error,
                        message: "unrecognized .json file — name it quiz-*.json or assignment-*.json, or set \"kind\": \"quiz\"|\"assignment\"".into(),
                    }),
                }
            }
        }
    }
    m
}

fn parse_page(path: &Path) -> Result<Page, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let lines: Vec<&str> = text.lines().collect();

    let mut frontmatter = serde_yaml::Mapping::new();
    let body_start: usize;

    if !lines.is_empty() && lines[0].trim() == "---" {
        let end = lines[1..].iter().position(|l| l.trim() == "---");
        match end {
            Some(idx) => {
                let fm_text = lines[1..=idx].join("\n");
                match serde_yaml::from_str::<serde_yaml::Mapping>(&fm_text) {
                    Ok(map) => frontmatter = map,
                    Err(e) => return Err(format!("invalid frontmatter: {e}")),
                }
                body_start = idx + 2;
            }
            None => return Err("frontmatter opened with '---' but never closed".into()),
        }
    } else {
        body_start = 0;
    }

    let title = lines[body_start..]
        .iter()
        .find_map(|l| l.trim().strip_prefix("# ").map(|t| t.trim().to_string()))
        .or_else(|| {
            frontmatter
                .get("title")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "Untitled".into())
        });

    let mut directives = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if i < body_start {
            continue;
        }
        let t = line.trim();
        if t.starts_with("::") {
            directives.push(parse_directive(t, i + 1));
        }
    }

    Ok(Page {
        path: path.to_path_buf(),
        title,
        frontmatter,
        directives,
    })
}

fn parse_directive(t: &str, line: usize) -> Directive {
    let rest = &t[2..];
    // bare form: ::name arg [extra]   |   brace form: ::name{arg, key=value, bridge}
    let (name, args) = match rest.find('{') {
        Some(i) => {
            let name = rest[..i].trim().to_string();
            let inner = rest[i + 1..].trim().trim_end_matches('}');
            let tokens: Vec<String> = inner
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            (name, tokens)
        }
        None => {
            let mut it = rest.split_whitespace();
            let name = it.next().unwrap_or_default().to_string();
            let tokens: Vec<String> = it.map(String::from).collect();
            (name, tokens)
        }
    };

    let bridge = args.iter().any(|a| a == "bridge");
    let keyed = |k: &str| {
        args.iter().find_map(|a| {
            a.split_once('=')
                .filter(|(kk, _)| *kk == k)
                .map(|(_, v)| v.trim_matches('"').to_string())
        })
    };
    let arg = args
        .iter()
        .find(|a| !a.contains('=') && *a != "bridge")
        .cloned()
        .or_else(|| keyed("src").or_else(|| keyed("id")).or_else(|| keyed("url")))
        .unwrap_or_default();

    match name.as_str() {
        "quiz" => Directive::Quiz { arg, line },
        "embed" => Directive::Embed { src: arg, bridge, line },
        "include" => Directive::Include { path: arg, line },
        "lab" => Directive::Lab { url: arg, cred: keyed("cred"), param: keyed("param"), line },
        "site" => Directive::Site { name: arg, line },
        _ => Directive::Unknown { name, line },
    }
}
