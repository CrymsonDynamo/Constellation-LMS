//! v0.2.37 integration tests: submission handlers exercised through the real
//! router (tower oneshot) — the old test suite covered validation only, which
//! is exactly how the answer-mode 415 wall shipped.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use constellation_server::{build_router, build_state};
use http_body_util::BodyExt;
use serde_json::{json, Value as JValue};
use std::fs;
use std::path::PathBuf;
use tower::ServiceExt;

const TOKEN: &str = "integration-test-token";

fn scratch(name: &str) -> PathBuf {
    std::env::set_var("CONSTELLATION_AGENT_TOKEN", TOKEN);
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("courses/lab1")).unwrap();
    fs::write(
        root.join("config/course.yaml"),
        "course:\n  id: itest\n  title: Integration Test\nfeatures:\n  uploads: true\n  login: off\ncompetency_fields:\n  - { id: lab, label: Lab Work }\n",
    )
    .unwrap();
    fs::write(
        root.join("courses/lab1/module.md"),
        "---\nfields: [lab]\n---\n\n# Lab 1\n\nHands-on lab week.\n",
    )
    .unwrap();
    fs::write(
        root.join("courses/lab1/assignment-answer.json"),
        json!({"id": "answer-lab", "title": "Typed answer lab", "review": "agent",
               "submission": {"mode": "answer"}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        root.join("courses/lab1/assignment-upload.json"),
        json!({"id": "upload-lab", "title": "File upload lab", "review": "agent",
               "submission": {"mode": "upload", "accept": [".txt"], "max_mb": 5, "max_files": 3}})
            .to_string(),
    )
    .unwrap();
    root
}

async fn body_json(resp: Response) -> JValue {
    let bytes = BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"_raw": String::from_utf8_lossy(&bytes).to_string()}))
}

async fn submissions(app: axum::Router) -> Vec<JValue> {
    let req = Request::builder()
        .uri("/api/v1/submissions")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["submissions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn answer_mode_submit_end_to_end() {
    let root = scratch("answer_mode");
    let app = build_router(build_state(root).unwrap());

    // The historical failure: urlencoded POST to the assignment URL used to
    // hit the Multipart extractor and 415 with "Invalid `boundary`".
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-answer")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("answer=The+titration+endpoint+turned+pink"))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "urlencoded answer submit");

    // Dedicated /answer URL works too.
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-answer/answer")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("answer=second+submission"))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "dedicated /answer submit");

    // Both rows are visible to the agent API.
    let subs = submissions(app.clone()).await;
    let answers: Vec<&JValue> = subs
        .iter()
        .filter(|s| s["assignment"] == json!("answer-lab"))
        .collect();
    assert_eq!(answers.len(), 2, "answer submissions visible in /api/v1/submissions");
    assert!(answers.iter().all(|s| s["status"] == json!("pending")));
}

#[tokio::test]
async fn rejections_name_the_offending_field() {
    let root = scratch("reject_fields");
    let app = build_router(build_state(root).unwrap());

    // Empty answer.
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-answer")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("answer="))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["field"], json!("answer"));
    assert!(body["error"].as_str().unwrap().contains("answer"));

    // Missing answer entirely.
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-answer")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("something=else"))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["field"], json!("answer"));

    // Text answer against an upload-mode assignment.
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-upload")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("answer=wrong+mode"))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["field"], json!("submission.mode"));

    // Browser form POST (Accept: text/html) gets the same message via redirect banner.
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-answer")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "text/html")
        .body(Body::from("answer="))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let loc = resp.headers().get("location").unwrap().to_str().unwrap().to_string();
    assert!(loc.contains("err="), "browser reject carries ?err banner: {loc}");
}

#[tokio::test]
async fn upload_mode_still_works() {
    let root = scratch("upload_mode");
    let app = build_router(build_state(root).unwrap());

    let boundary = "----clmtestboundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n\
         Content-Type: text/plain\r\n\r\nlab notes here\r\n--{boundary}--\r\n"
    );
    let req = Request::builder()
        .method("POST")
        .uri("/m/lab1/assignment/assignment-upload")
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "multipart upload submit");

    let subs = submissions(app).await;
    let up: Vec<&JValue> = subs.iter().filter(|s| s["assignment"] == json!("upload-lab")).collect();
    assert_eq!(up.len(), 1);
    let files = up[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], json!("note.txt"));
}

#[tokio::test]
async fn validation_route_reports_live_problems() {
    let root = scratch("validation_route");
    // Break a quiz: mcq without an answer must surface as an error problem.
    fs::write(
        root.join("courses/lab1/quiz-bad.json"),
        json!({"id": "bad-quiz", "questions": [{"kind": "mcq", "q": "no answer here", "options": ["a", "b"]}]})
            .to_string(),
    )
    .unwrap();
    let app = build_router(build_state(root).unwrap());

    let req = Request::builder()
        .uri("/api/v1/validation")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET /api/v1/validation routed");
    let body = body_json(resp).await;
    assert_eq!(body["ok"], json!(false));
    assert!(body["error_count"].as_u64().unwrap() >= 1);
    let hit = body["problems"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["message"].as_str().unwrap_or("").contains("mcq answer") && p["file"].as_str().unwrap().contains("quiz-bad"));
    assert!(hit, "mcq-without-answer rejected with file + message");

    // No token: rejected like every other agent API.
    let req = Request::builder().uri("/api/v1/validation").body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
