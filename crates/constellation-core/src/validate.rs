use std::collections::HashSet;
use std::path::Path;

use crate::loader::{rel, Directive, Item, LoadOutcome};
use crate::models::{Assignment, ConceptLink, QuestionKind, Quiz};

#[derive(Debug, Clone, PartialEq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone)]
pub struct Problem {
    pub file: String,
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub modules: usize,
    pub pages: usize,
    pub quizzes: usize,
    pub questions: usize,
    pub assignments: usize,
    pub upload_assignments: usize,
    pub embeds: usize,
    pub labs: usize,
    pub students: usize,
    pub drop_grades: usize,
    pub sites: usize,
    pub concepts: usize,
}

pub struct ValidationReport {
    pub problems: Vec<Problem>,
    pub summary: Summary,
}

impl ValidationReport {
    pub fn error_count(&self) -> usize {
        self.problems
            .iter()
            .filter(|p| p.severity == Severity::Error)
            .count()
    }
    pub fn warning_count(&self) -> usize {
        self.problems
            .iter()
            .filter(|p| p.severity == Severity::Warning)
            .count()
    }
}

fn push(problems: &mut Vec<Problem>, file: String, severity: Severity, message: String) {
    problems.push(Problem {
        file,
        severity,
        message,
    });
}

pub fn validate(outcome: &LoadOutcome, root: &Path) -> ValidationReport {
    let mut problems: Vec<Problem> = outcome.config_problems.clone();
    let courses_root = root.join("courses");

    let config = outcome.config.as_ref();
    let field_ids: HashSet<String> = config
        .map(|c| c.competency_fields.iter().map(|f| f.id.clone()).collect())
        .unwrap_or_default();
    let deadlines_on = config.map_or(false, |c| c.features.deadlines);
    let uploads_on = config.map_or(false, |c| c.features.uploads);

    let mut summary = Summary {
        students: outcome.students.len(),
        ..Default::default()
    };

    if let Some(cfg) = config {
        if let Some(lg) = &cfg.features.login {
            if lg != "off" && lg != "pin" && lg != "password" {
                push(&mut problems, "config/course.yaml".into(), Severity::Error, format!(
                    "features.login must be 'off', 'pin' or 'password', got '{lg}'"
                ));
            }
        }
        if let Some(order) = &cfg.features.dashboard_order {
            if order != "syllabus" && order != "due_date" {
                push(&mut problems, "config/course.yaml".into(), Severity::Error, format!(
                    "features.dashboard_order must be 'syllabus' or 'due_date', got '{order}'"
                ));
            }
        }
        let mut seen = HashSet::new();
        for field in &cfg.competency_fields {
            if !seen.insert(field.id.clone()) {
                push(&mut problems, "config/course.yaml".into(), Severity::Error, format!(
                    "duplicate competency field id '{}'",
                    field.id
                ));
            }
        }
    }

    let mut student_ids = HashSet::new();
    for s in &outcome.students {
        if !student_ids.insert(s.id.clone()) {
            push(&mut problems, "config/students.yaml".into(), Severity::Error, format!(
                "duplicate student id '{}'",
                s.id
            ));
        }
        if s.password.is_none() {
            push(&mut problems, "config/students.yaml".into(), Severity::Warning, format!(
                "student '{}' has no password set",
                s.id
            ));
        }
    }

    let mut quiz_ids: HashSet<String> = HashSet::new();
    let mut assignment_ids: HashSet<String> = HashSet::new();
    let mut orders: HashSet<u32> = HashSet::new();

    if let Some(cf) = &outcome.concepts {
        let mut ids: Vec<&str> = Vec::new();
        let known_items: Vec<String> = outcome
            .modules
            .iter()
            .flat_map(|m| {
                m.items.iter().filter_map(|i| match i {
                    Item::Quiz { parsed, .. } => Some(parsed.id.clone()),
                    Item::Assignment { parsed, .. } => Some(parsed.id.clone()),
                    Item::Page(_) => None,
                })
            })
            .collect();
        for c in &cf.concepts {
            summary.concepts += 1;
            if ids.contains(&c.id.as_str()) {
                push(&mut problems, "config/concepts.json".into(), Severity::Error, format!("duplicate concept id '{}'", c.id));
            }
            ids.push(&c.id);
            for it in &c.items {
                if !known_items.contains(it) {
                    push(&mut problems, "config/concepts.json".into(), Severity::Warning, format!(
                        "concept '{}': item '{it}' is not a quiz/assignment id in this course", c.id
                    ));
                }
            }
        }
        for ConceptLink(a, b) in &cf.links {
            for end in [a, b] {
                if !ids.contains(&end.as_str()) {
                    push(&mut problems, "config/concepts.json".into(), Severity::Error, format!(
                        "link endpoint '{end}' is not a concept id"
                    ));
                }
            }
        }
    }
    for g in &outcome.drop_grades {
        summary.drop_grades += 1;
        if g.id.trim().is_empty() {
            push(&mut problems, "grades/".into(), Severity::Error, "grade file has empty id".into());
        }
        if g.max <= 0.0 {
            push(&mut problems, "grades/".into(), Severity::Error, format!("grade '{}': max must be > 0", g.id));
        }
        if g.score < 0.0 {
            push(&mut problems, "grades/".into(), Severity::Error, format!("grade '{}': score must be >= 0", g.id));
        }
        if g.score > g.max {
            push(&mut problems, "grades/".into(), Severity::Warning, format!("grade '{}': score {} exceeds max {}", g.id, g.score, g.max));
        }
    }
    for m in &outcome.modules {
        problems.extend(m.problems.iter().cloned());

        match m.order {
            None => push(&mut problems, m.name.clone(), Severity::Warning,
                "module directory should start with an NN- order prefix (sorting last)".into()),
            Some(o) => {
                if !orders.insert(o) {
                    push(&mut problems, m.name.clone(), Severity::Warning, format!(
                        "duplicate module order {o} — syllabus position ambiguous"
                    ));
                }
            }
        }
        if m.items.is_empty() {
            push(&mut problems, m.name.clone(), Severity::Warning,
                "module directory contains no coursework".into());
        }
        summary.modules += 1;

        let mut quiz_file_names: HashSet<String> = HashSet::new();
        let mut module_quiz_ids: HashSet<String> = HashSet::new();

        for item in &m.items {
            match item {
                Item::Page(_) => summary.pages += 1,
                Item::Quiz { file, parsed } => {
                    summary.quizzes += 1;
                    summary.questions += parsed.questions.len();
                    quiz_file_names.insert(file.file_name().unwrap().to_string_lossy().to_string());
                    if !quiz_ids.insert(parsed.id.clone()) {
                        push(&mut problems, rel(root, file), Severity::Error, format!(
                            "duplicate quiz id '{}'",
                            parsed.id
                        ));
                    }
                    module_quiz_ids.insert(parsed.id.clone());
                    validate_quiz(root, file, parsed, &field_ids, &mut problems);
                }
                Item::Assignment { file, parsed } => {
                    summary.assignments += 1;
                    if !assignment_ids.insert(parsed.id.clone()) {
                        push(&mut problems, rel(root, file), Severity::Error, format!(
                            "duplicate assignment id '{}'",
                            parsed.id
                        ));
                    }
                    if parsed
                        .submission
                        .as_ref()
                        .map_or(false, |s| s.mode == "upload")
                    {
                        summary.upload_assignments += 1;
                    }
                    validate_assignment(
                        root,
                        file,
                        parsed,
                        &field_ids,
                        deadlines_on,
                        uploads_on,
                        &mut problems,
                    );
                }
            }
        }

        for item in &m.items {
            let page = match item {
                Item::Page(p) => p,
                _ => continue,
            };
            let pfile = rel(root, &page.path);

            const ALLOWED: [&str; 5] = ["due", "fields", "title", "order", "id"];
            for (k, _) in &page.frontmatter {
                if let Some(k) = k.as_str() {
                    if !ALLOWED.contains(&k) {
                        push(&mut problems, pfile.clone(), Severity::Warning, format!(
                            "unknown frontmatter key '{k}' ignored"
                        ));
                    }
                }
            }

            if let Some(due) = page.frontmatter.get("due").and_then(|v| v.as_str()) {
                match parse_due(due) {
                    Ok(()) if !deadlines_on => push(&mut problems, pfile.clone(), Severity::Warning,
                        "frontmatter 'due' is ignored because features.deadlines is false".into()),
                    Ok(()) => {}
                    Err(e) => push(&mut problems, pfile.clone(), Severity::Error, format!("frontmatter due: {e}")),
                }
            }

            if let Some(fields) = page.frontmatter.get("fields").and_then(|v| v.as_sequence()) {
                for v in fields {
                    match v.as_str() {
                        Some(id) if field_ids.contains(id) => {}
                        Some(id) => push(&mut problems, pfile.clone(), Severity::Error, format!(
                            "field label '{id}' is not in course.yaml competency_fields"
                        )),
                        None => push(&mut problems, pfile.clone(), Severity::Error,
                            "fields entries must be strings".into()),
                    }
                }
                if !fields.is_empty() && field_ids.is_empty() {
                    push(&mut problems, pfile.clone(), Severity::Warning,
                        "field labels used but competency_fields is not configured in course.yaml".into());
                }
            }

            for d in &page.directives {
                match d {
                    Directive::Quiz { arg, line } => {
                        if arg.is_empty() {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error,
                                "::quiz: missing quiz file or id argument".into());
                        } else if !quiz_file_names.contains(arg) && !module_quiz_ids.contains(arg) {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                                "::quiz {arg}: no quiz file or quiz id '{arg}' in module {}",
                                m.name
                            ));
                        }
                    }
                    Directive::Embed { src, line, .. } => {
                        if src.is_empty() {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error,
                                "::embed: missing asset path argument".into());
                        } else if src.starts_with('/') || src.split('/').any(|c| c == "..") {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                                "::embed {src}: path must stay inside the module directory"
                            ));
                        } else if !m.path.join(src).exists() {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                                "::embed {src}: asset not found"
                            ));
                        } else {
                            summary.embeds += 1;
                            let lower = src.to_lowercase();
                            if !(lower.ends_with(".html") || lower.ends_with(".htm")) {
                                push(&mut problems, format!("{pfile}:{line}"), Severity::Warning, format!(
                                    "::embed {src}: expected an .html asset"
                                ));
                            }
                        }
                    }
                    Directive::Include { path: inc, line } => {
                        if inc.is_empty() {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error,
                                "::include: missing fragment path argument".into());
                        } else if !courses_root.join(inc).exists() {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                                "::include {inc}: fragment not found (paths are relative to courses/)"
                            ));
                        }
                    }
                    Directive::Site { name, line } => {
                        let site_dir = root.join("sites").join(name);
                        if !site_dir.join("index.html").is_file() {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                                "::site {name}: expected sites/{name}/index.html"
                            ));
                        } else {
                            summary.sites += 1;
                        }
                    }
                    Directive::Lab { url, cred, param, line } => {
                        let scheme_ok = url.starts_with("http://")
                            || url.starts_with("https://")
                            || url.starts_with('/'); // course-asset tool page
                        if !scheme_ok {
                            push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                                "::lab {url}: expected an http(s) URL or a /-rooted asset path"
                            ));
                        } else {
                            if cred.is_some() && param.is_none() && !url.starts_with('/') {
                                push(&mut problems, format!("{pfile}:{line}"), Severity::Warning,
                                    "::lab cred shown as copy chip only; add param=<query-name> to auto-fill the link".into());
                            }
                            summary.labs += 1;
                        }
                    }
                    Directive::Unknown { name, line } => {
                        push(&mut problems, format!("{pfile}:{line}"), Severity::Error, format!(
                            "unknown directive ::{name} (vocabulary: quiz, embed, include, lab, site)"
                        ));
                    }
                }
            }
        }
    }

    ValidationReport {
        problems,
        summary,
    }
}

fn validate_quiz(
    root: &Path,
    file: &Path,
    quiz: &Quiz,
    field_ids: &HashSet<String>,
    problems: &mut Vec<Problem>,
) {
    let name = rel(root, file);
    if quiz.questions.is_empty() {
        push(problems, name.clone(), Severity::Error, "quiz has no questions".into());
    }
    if quiz.attempts == Some(0) {
        push(problems, name.clone(), Severity::Error, "attempts must be >= 1".into());
    }
    match quiz.retakes.as_deref() {
        None | Some("strict") | Some("agent") | Some("open") => {}
        Some(other) => push(
            problems,
            name.clone(),
            Severity::Error,
            format!("retakes must be 'strict', 'agent', or 'open', got '{other}'"),
        ),
    }

    let mut qids: HashSet<String> = HashSet::new();
    for (i, q) in quiz.questions.iter().enumerate() {
        let label = q.id.clone().unwrap_or_else(|| format!("q{}", i + 1));
        if !qids.insert(label.clone()) {
            push(problems, name.clone(), Severity::Error, format!(
                "duplicate question id '{label}'"
            ));
        }
        if q.prompt.trim().is_empty() {
            push(problems, name.clone(), Severity::Error, format!("{}: question text 'q' is empty", label));
        }
        match q.kind {
            QuestionKind::Mcq => {
                if q.options.len() < 2 {
                    push(problems, name.clone(), Severity::Error, format!(
                        "{}: mcq needs at least 2 options", label
                    ));
                }
                let idx = q.answer.as_ref().and_then(|a| a.as_i64());
                if idx.is_none() || idx.unwrap() < 0 || idx.unwrap() as usize >= q.options.len() {
                    push(problems, name.clone(), Severity::Error, format!(
                        "{}: mcq answer must be an integer index into options (0..{})",
                        label,
                        q.options.len().saturating_sub(1)
                    ));
                }
            }
            QuestionKind::Tf => {
                if q.answer.as_ref().and_then(|a| a.as_bool()).is_none() {
                    push(problems, name.clone(), Severity::Error, format!(
                        "{}: tf answer must be true/false", label
                    ));
                }
            }
            QuestionKind::Num => {
                if q.answer.as_ref().and_then(|a| a.as_f64()).is_none() {
                    push(problems, name.clone(), Severity::Error, format!(
                        "{}: num answer must be numeric", label
                    ));
                }
                if q.tol.map_or(false, |t| t < 0.0) {
                    push(problems, name.clone(), Severity::Error, format!("{}: tol must be >= 0", label));
                }
            }
            QuestionKind::Text => {
                if let Some(r) = &q.review {
                    if r != "agent" && r != "auto" {
                        push(problems, name.clone(), Severity::Error, format!(
                            "{}: text review must be 'agent' or 'auto', got '{r}'", label
                        ));
                    }
                }
            }
        }
        if let Some(gs) = &q.pass_if_any {
            if !matches!(q.kind, QuestionKind::Text) {
                push(problems, name.clone(), Severity::Error, format!(
                    "{}: pass_if_any applies to text questions only", label
                ));
            }
            if gs.is_empty() || gs.iter().any(|g| g.is_empty() || g.iter().any(|k| k.trim().is_empty())) {
                push(problems, name.clone(), Severity::Error, format!(
                    "{}: pass_if_any needs at least one group of non-empty keywords", label
                ));
            }
        }
        if q.max.map_or(false, |m| m <= 0.0) {
            push(problems, name.clone(), Severity::Error, format!("{}: max must be > 0", label));
        }
        if let Some(fields) = &q.fields {
            for f in fields {
                if !field_ids.contains(f) {
                    push(problems, name.clone(), Severity::Error, format!(
                        "{}: field label '{f}' is not in course.yaml competency_fields", label
                    ));
                }
            }
        }
    }
}

fn validate_assignment(
    root: &Path,
    file: &Path,
    a: &Assignment,
    field_ids: &HashSet<String>,
    deadlines_on: bool,
    uploads_on: bool,
    problems: &mut Vec<Problem>,
) {
    let name = rel(root, file);
    if let Some(due) = &a.due {
        match parse_due(due) {
            Ok(()) if !deadlines_on => push(problems, name.clone(), Severity::Warning,
                "assignment 'due' is ignored because features.deadlines is false".into()),
            Ok(()) => {}
            Err(e) => push(problems, name.clone(), Severity::Error, format!("due: {e}")),
        }
    }
    if let Some(fields) = &a.fields {
        for f in fields {
            if !field_ids.contains(f) {
                push(problems, name.clone(), Severity::Error, format!(
                    "field label '{f}' is not in course.yaml competency_fields"
                ));
            }
        }
    }
    if let Some(sub) = &a.submission {
        match sub.mode.as_str() {
            "upload" => {
                if !uploads_on {
                    push(problems, name.clone(), Severity::Warning,
                        "assignment expects uploads but features.uploads is false".into());
                }
            }
            "answer" | "none" => {}
            other => push(problems, name.clone(), Severity::Error, format!(
                "submission.mode must be 'upload', 'answer', or 'none', got '{other}'"
            )),
        }
        for ext in &sub.accept {
            if !ext.starts_with('.') {
                push(problems, name.clone(), Severity::Error, format!(
                    "submission.accept extension '{ext}' must start with '.'"
                ));
            }
        }
    }
    if let Some(r) = &a.review {
        if r != "agent" && r != "auto" && r != "none" {
            push(problems, name.clone(), Severity::Error, format!(
                "review must be 'agent', 'auto', or 'none', got '{r}'"
            ));
        }
    } else if a.submission.is_some() {
        push(problems, name.clone(), Severity::Warning,
            "no review set for an assignment with a submission — defaulting to 'agent'".into());
    }
}

fn parse_due(s: &str) -> Result<(), String> {
    let (d, t) = s
        .split_once('T')
        .ok_or_else(|| format!("expected YYYY-MM-DDTHH:MM[:SS], got '{s}'"))?;
    let dp: Vec<&str> = d.split('-').collect();
    if dp.len() != 3 || dp[0].len() != 4 {
        return Err(format!("bad date '{d}' (expected YYYY-MM-DD)"));
    }
    let month: u32 = dp[1].parse().map_err(|_| format!("bad month in '{d}'"))?;
    let day: u32 = dp[2].parse().map_err(|_| format!("bad day in '{d}'"))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("date out of range '{d}'"));
    }
    let tp: Vec<&str> = t.split(':').collect();
    if tp.len() < 2 || tp.len() > 3 {
        return Err(format!("bad time '{t}' (expected HH:MM[:SS])"));
    }
    let h: u32 = tp[0].parse().map_err(|_| format!("bad hour in '{t}'"))?;
    let m: u32 = tp[1].parse().map_err(|_| format!("bad minute in '{t}'"))?;
    let sec: u32 = if tp.len() == 3 {
        tp[2].parse().map_err(|_| format!("bad second in '{t}'"))?
    } else {
        0
    };
    if h > 23 || m > 59 || sec > 59 {
        return Err(format!("time out of range '{t}'"));
    }
    Ok(())
}
