//! v0.2.41: `constellation reset` — handoff hygiene one-liner.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("reset-{name}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("courses/01-x")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("uploads/hw1/abc")).unwrap();
    fs::write(root.join("config/course.yaml"), "course:\n  id: r\n  title: R\n").unwrap();
    fs::write(root.join("courses/01-x/module.md"), "# X\n").unwrap();
    fs::write(root.join("data/constellation.db"), "STATE").unwrap();
    fs::write(root.join("uploads/hw1/abc/1_report.pdf"), "PDF").unwrap();
    root
}

fn run(args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_constellation"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn reset_wipes_state_keeps_content() {
    let root = scratch("basic");
    let (code, out) = run(&["reset", "--root", root.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}");
    assert!(!root.join("data").exists(), "data/ must be gone");
    assert!(!root.join("uploads").exists(), "uploads/ must be gone");
    assert!(root.join("config/course.yaml").exists(), "content survives");
    assert!(root.join("courses/01-x/module.md").exists(), "content survives");
}

#[test]
fn reset_refuses_non_course_dir() {
    let root = scratch("notcourse");
    fs::remove_dir_all(root.join("config")).unwrap();
    fs::remove_dir_all(root.join("courses")).unwrap();
    let (code, out) = run(&["reset", "--root", root.to_str().unwrap()]);
    assert_eq!(code, 2, "must refuse a directory that is not a course root: {out}");
    assert!(root.join("data").exists(), "refusal must not delete anything");
}

#[test]
fn reset_is_idempotent() {
    let root = scratch("twice");
    let (c1, _) = run(&["reset", "--root", root.to_str().unwrap()]);
    let (c2, out2) = run(&["reset", "--root", root.to_str().unwrap()]);
    assert_eq!((c1, c2), (0, 0), "{out2}");
}
