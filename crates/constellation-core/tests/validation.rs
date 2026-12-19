use constellation_core::{load_course, validate, Severity};
use std::fs;
use std::path::{Path, PathBuf};

fn example_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/phy-101")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let p = entry.unwrap().path();
        let dest = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_dir(&p, &dest);
        } else {
            fs::copy(&p, &dest).unwrap();
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if tmp.exists() {
        fs::remove_dir_all(&tmp).unwrap();
    }
    copy_dir(&example_root(), &tmp);
    tmp
}

#[test]
fn example_course_is_valid() {
    let root = example_root();
    let outcome = load_course(&root);
    let report = validate(&outcome, &root);
    let errors: Vec<_> = report
        .problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {:?}", errors);
    assert_eq!(report.summary.modules, 2);
    assert_eq!(report.summary.pages, 2);
    assert_eq!(report.summary.quizzes, 2);
    assert_eq!(report.summary.questions, 5);
    assert_eq!(report.summary.assignments, 1);
    assert_eq!(report.summary.upload_assignments, 1);
    assert_eq!(report.summary.embeds, 1);
    assert_eq!(report.summary.students, 1);
}

#[test]
fn catches_bad_quiz_answers_and_bad_directives() {
    let tmp = scratch("bad1");
    fs::write(
        tmp.join("courses/01-forces/quiz-1.json"),
        r#"{"id":"bad-quiz","questions":[
            {"kind":"mcq","q":"out of range?","options":["a","b"],"answer":7,"max":1},
            {"kind":"text","q":"essay","max":5,"review":"wizard"}
        ]}"#,
    )
    .unwrap();
    fs::write(
        tmp.join("courses/01-forces/module.md"),
        "# Broken\n\n::quiz missing.json\n::embed nope.html\n::foo bar\n",
    )
    .unwrap();

    let outcome = load_course(&tmp);
    let report = validate(&outcome, &tmp);
    let msgs: Vec<String> = report
        .problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .map(|p| p.message.clone())
        .collect();

    assert!(msgs.iter().any(|m| m.contains("mcq answer")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("text review")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("::quiz missing.json")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("::embed nope.html")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("unknown directive")), "{:?}", msgs);
}

#[test]
fn catches_bad_config_and_unknown_json() {
    let tmp = scratch("bad2");
    fs::write(
        tmp.join("config/course.yaml"),
        "course:\n  id: bad\n  title: Bad\nfeatures:\n  dashboard_order: random\n",
    )
    .unwrap();
    fs::write(
        tmp.join("courses/01-forces/stray.json"),
        r#"{"something": true}"#,
    )
    .unwrap();
    fs::write(
        tmp.join("courses/01-forces/module.md"),
        "# X\n\n::quiz quiz-1.json\n::embed ../outside.html\n",
    )
    .unwrap();

    let outcome = load_course(&tmp);
    let report = validate(&outcome, &tmp);
    let msgs: Vec<String> = report
        .problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .map(|p| p.message.clone())
        .collect();

    assert!(msgs.iter().any(|m| m.contains("dashboard_order")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("unrecognized .json")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("stay inside the module")), "{:?}", msgs);
}

#[test]
fn catches_bad_retakes_and_pass_if_any() {
    let tmp = scratch("bad3");
    fs::write(
        tmp.join("courses/01-forces/quiz-1.json"),
        r#"{"id":"quiz-1","retakes":"sometimes","questions":[
            {"kind":"mcq","q":"knob?","options":["a","b"],"answer":0,"pass_if_any":[["x"]]},
            {"kind":"text","q":"keywords?","max":4,"pass_if_any":[[],["ok"]]}
        ]}"#,
    )
    .unwrap();

    let outcome = load_course(&tmp);
    let report = validate(&outcome, &tmp);
    let msgs: Vec<String> = report
        .problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .map(|p| p.message.clone())
        .collect();

    assert!(msgs.iter().any(|m| m.contains("retakes must be")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("pass_if_any applies to text")), "{:?}", msgs);
    assert!(msgs.iter().any(|m| m.contains("non-empty keywords")), "{:?}", msgs);
}
