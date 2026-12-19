use serde::{Deserialize, Serialize};

pub type Json = serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub struct CourseConfig {
    pub course: CourseMeta,
    #[serde(default)]
    pub features: Features,
    #[serde(default)]
    pub late_policy: Option<Json>,
    #[serde(default)]
    pub competency_fields: Vec<CompetencyField>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CourseMeta {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub term: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Features {
    #[serde(default)]
    pub deadlines: bool,
    #[serde(default)]
    pub uploads: bool,
    #[serde(default)]
    pub attempts: Option<u32>,
    #[serde(default)]
    pub dashboard_order: Option<String>, // syllabus | due_date
    #[serde(default)]
    pub login: Option<String>, // off | pin | password (default: password if students.yaml present)
    #[serde(default)]
    pub reveal_answers: Option<String>, // quiz review default: always | after_last | never
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompetencyField {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Student {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub pin: Option<String>,
}

/// config/concepts.json — the learning constellation the agent draws:
/// concepts (stars) + prerequisite links (lines). `items` tie a concept to
/// quiz/assignment ids so student progress lights the star.
#[derive(Debug, Clone, Deserialize)]
pub struct Concept {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub blurb: Option<String>,
    #[serde(default)]
    pub items: Vec<String>,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
}

/// Prerequisite edge: from -> to ("learn from before to").
#[derive(Debug, Clone, Deserialize)]
pub struct ConceptLink(pub String, pub String);

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ConceptsFile {
    pub concepts: Vec<Concept>,
    #[serde(default)]
    pub links: Vec<ConceptLink>,
}

/// A grade written by an agent/backend (e.g. a notebook watcher script) into the
/// course's grades/ directory. Hot-ingested: id is the dedupe key.
#[derive(Debug, Clone, Deserialize)]
pub struct DropGrade {
    pub id: String,
    pub student: String,
    pub score: f64,
    pub max: f64,
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionKind {
    #[serde(rename = "mcq", alias = "multiple_choice")]
    Mcq,
    #[serde(rename = "tf", alias = "true_false")]
    Tf,
    #[serde(rename = "num", alias = "numeric")]
    Num,
    #[serde(rename = "text", alias = "free_text")]
    Text,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Question {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: QuestionKind,
    #[serde(rename = "q", alias = "prompt")]
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub answer: Option<Json>,
    #[serde(default)]
    pub tol: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub review: Option<String>,
    /// v0.2.39 keyword-group auto-pass for text questions: list of groups; a
    /// group matches when ANY of its keywords appears (case-insensitive).
    /// All groups matched → auto full credit; partial → provisional per-group
    /// credit, still queued for agent review.
    #[serde(default)]
    pub pass_if_any: Option<Vec<Vec<String>>>,
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// Optional explanation shown in attempt review (paired with reveal_answers).
    #[serde(default)]
    pub explain: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Quiz {
    pub id: String,
    #[serde(default)]
    pub attempts: Option<u32>,
    /// v0.2.38 retake policy: strict (default — attempts:N means N) |
    /// agent (agent grants via Bearer POST /retake) | open (learner button).
    #[serde(default)]
    pub retakes: Option<String>,
    #[serde(default)]
    pub questions: Vec<Question>,
    /// Seconds allowed per attempt; server stamps the deadline, client counts down.
    #[serde(default)]
    pub time_limit_min: Option<u32>,
    /// Reveal selected vs correct answers in attempt review: always | after_last | never.
    #[serde(default)]
    pub reveal_answers: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Submission {
    #[serde(default = "default_mode")]
    pub mode: String, // upload | answer | none
    #[serde(default)]
    pub accept: Vec<String>,
    #[serde(default)]
    pub max_mb: Option<u64>,
    #[serde(default)]
    pub max_files: Option<u32>,
}

fn default_mode() -> String {
    "upload".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Assignment {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// v0.2.38 handout: markdown prose rendered as the assignment page body.
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub due: Option<String>,
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    #[serde(default)]
    pub submission: Option<Submission>,
    #[serde(default)]
    pub review: Option<String>, // agent | auto | none
    #[serde(default)]
    pub late_policy: Option<Json>,
}
