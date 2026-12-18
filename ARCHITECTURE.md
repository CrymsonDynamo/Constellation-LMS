# Constellation LMS — Architecture & Plan

Status: **Rust core locked by user · M0–M5 SHIPPED (full baseline)** (M0: workspace/schemas/CLI/image · M1: auth, dashboard, page rendering, sandboxed embeds, hot-reload · M2: quiz engine — attempts + limits, mcq/tf/num auto-grading, text→review queue, `fields` inheritance captured per question, bridge API live: `::embed … bridge` injects `constellation.user/complete/grade/review` into `<head>`, parent relays postMessage to `/api/bridge/{dir}` storing completions/grades/reviews · M3: deadlines + late policy (course default, per-assignment override; lexicographic `due` compare, no calendar semantics), inline-SVG competency radar aggregating quiz fields + bridge grades + graded submissions · M4: upload/answer submissions with agent-declared limits (`accept`/`max_mb`/`max_files`), agent REST API — review-queue grading, submission grading with server-side late penalty, radar JSON, grades snapshot (Bearer via `CONSTELLATION_AGENT_TOKEN`) · M5: dashboard status hub (everything except coursework itself), `::lab` sidecar links (with `cred=` copy-key chip + `param=` query auto-login), Jupyter compose example at `deploy/examples/jupyter-sidecar/`, inline dashboard radar, and grade drop files `grades/*.json` — watcher scripts in notebooks/sidecars write grades back with a plain file write (`tools/clm_grade.py`) · plan v1.2

---

## 1. Design principles

1. **Files are the API — standardized baseline, universal escape hatch.** The agent authors
   courses as Markdown, JSON, and YAML files in a mounted volume. No bespoke authoring UI —
   the agent's native tools (write, edit, validate) are the authoring interface. Coursework
   has a *standardized* baseline (pages pull from plain `.md`, quizzes/assignments are small
   JSON with defaults doing the work), and a single escape-hatch directive (`::embed`) that
   points at **any** custom HTML/JS element the agent authors for complex work. The baseline
   is designed for minimum agent token spend; custom elements carry no baseline penalty (§4.6–4.8).
2. **Rust for the host, anything for the coursework.** The server core is Rust: one static
   binary, ~10–20 MB container, fast boot, low memory — the "light container" goal. This does
   NOT constrain coursework: interactive pages (three.js simulations, custom labs) are
   **client-side static assets the agent authors freely**; Rust only serves and sandboxes them.
   Rust never has to "understand" the heavy JS — it hosts it.
3. **Everything configurable, nothing mandatory.** Deadlines, uploads, late policies, attempts,
   competency fields, dashboard ordering — all optional feature flags in config. Omit a section
   and the feature quietly doesn't exist.
4. **The agent is a first-class API client.** Besides editing config files, the agent gets an
   authenticated HTTP API and a CLI to validate course files, pull the review queue, and post
   grades after reviewing uploads.
5. **One container = one class.** No multi-tenancy, no orgs. Simplifies everything:
   no course-switching, per-container volume, and auth model.
6. **No baked-in academic time conventions.** The core does NOT assume class periods,
   weekly recitation cadence, credit weights, semester units, or term calendars. An item's
   `due` is a plain free-form timestamp the agent defines — or omits entirely. Self-run
   courses default to open-ended pacing; strict deadlines are a per-course agent *choice*,
   never a framework demand. `course.term` is a decorative label, nothing parses it.
7. **Extension, not integration.** The LMS is a standalone service that an agent *augments*,
   not a component fused into an agent runtime. Every interface is generic and
   agent-agnostic: mounted files, published JSON Schemas, plain REST, a CLI. Any agent —
   or a human — can author a course, drain the review queue, and post grades. The reviewing
   agent is a swappable API client, never a dependency of the server.

### Non-goals (unless an agent explicitly opts in via sidecars/extensions)
- No LTI / SCORM / xAPI / standards-compliance machinery.
- No attendance tracking, credit-hour logic, or institutional grading scales beyond simple
  score/max aggregation.
- No coupling to Hermes or any specific agent framework.

---

## 2. Stack decision

| Layer | Choice | Why |
|---|---|---|
| Core server | **Rust (axum + tower)** | Single static binary, tiny image, async, no runtime deps |
| Templating | Askama (server-rendered HTML) + small vanilla JS | No SPA build pipeline; light pages |
| Storage | **SQLite** (`rusqlite`, bundled) | Zero external DB service; one file in `/data` |
| Config formats | YAML (course/students) + JSON (quizzes/assignments) + Markdown (readings) | Agent-friendly, schema-validatable |
| Validation | JSON Schema (draft 2020-12) + `schemars` | Agent gets precise validation errors |
| Markdown engine | `pulldown-cmark` + custom directive parser | For `::quiz{...}` / `::interactive{...}` embeds |
| Radar chart | Hand-rolled inline SVG (small Rust-generated polygon) | Avoids Chart.js dependency; trivial math |
| Process supervision | s6-overlay | Share container with JupyterLab / custom lab sidecars |
| Runtime image | Multi-stage build → `distroless/static` (musl static link) | <30 MB, no shell, supply-chain safe |

Fallback note: if Rust ever blocks a feature, the escape hatch is a sidecar process (e.g. a
Python/Node lab service) sharing the container — not rewriting the core.

---

## 3. Volume layout (the agent's workspace)

```
/config                  # agent-generated, hot-reloaded
  course.yaml            # course meta, feature flags, competency fields
  students.yaml          # roster (agent-managed)
/courses                 # course content tree (agent-authored)
  <module-id>/
    module.md            # a reading/page, YAML frontmatter + ::directives
    quiz-<id>.json       # standalone quiz or embedded check
    assignment-<id>.json # assignment definition
    assets/              # static files: images, three.js sims, html/js
/uploads                 # student submissions, keyed by assignment
/data                    # SQLite DB (grades, attempts, sessions)
```

Everything under `/config` and `/courses` is watched (inotify): the server validates on change
and hot-reloads. Bad files never break the running course — the previous good version stays
live and errors are surfaced to the agent via `constellation validate` and `/api/v1/validation`.

---

## 4. Course content model

### 4.1 `course.yaml`

```yaml
course:
  id: phy-101
  title: "Introduction to Mechanics"
  term: "Fall 2026"        # optional display label; no calendar semantics

features:
  deadlines: false           # default OFF: open-ended self-run pacing; agent may enable
  uploads: true              # student upload flow enabled
  attempts: 2                # default quiz attempts (per-quiz override)
  dashboard_order: syllabus  # syllabus | due_date

late_policy:                 # optional, global default; per-item override
  allowed: true
  penalty_per_day: 0.05
  grace_hours: 6

competency_fields:           # optional; radar chart appears only if defined
  - { id: kinematics, label: "Kinematics" }
  - { id: energy,     label: "Energy & Work" }
  - { id: vectors,    label: "Vectors" }
  - { id: lab_skills, label: "Lab Technique" }
```

### 4.2 Readings/pages — `module.md`

Markdown **with optional YAML frontmatter**. A bare `module.md` placed in a module directory
is already a valid page — title from the first `#`, syllabus order from the directory name
(`01-forces/`). Frontmatter exists only to deviate from those defaults. Directives embed
elements *inside* a page:

```markdown
---
due: 2026-02-14T23:59          # only when features.deadlines: true
fields: [kinematics, vectors]  # only when competency_fields configured
---

# Newton's Laws
…prose…

::quiz quiz-1.json             # short embedded check, inline right here
::embed sims/pendulum.html     # custom element: ANY html/js asset, sandboxed iframe
::embed sims/pendulum.html bridge   # …with the grading bridge granted (§4.7)
```

Directive grammar: one line each. Bare `::name arg` is the canonical (token-cheapest) form;
the full `::name{arg, key=value}` form only when a choice must be overridden.

### 4.3 Quizzes — `quiz-<id>.json`

Short keys are canonical (token-cheap); long aliases are accepted by the schema:

```json
{
  "id": "quiz-1",
  "questions": [
    { "kind": "mcq",  "q": "…", "options": ["…", "…"], "answer": 1, "max": 1, "fields": ["kinematics"] },
    { "kind": "num",  "q": "…", "answer": 9.8, "tol": 0.02, "max": 2, "fields": ["vectors"] },
    { "kind": "tf",   "q": "…", "answer": true, "max": 1 },
    { "kind": "text", "q": "…", "review": "agent", "max": 5, "fields": ["energy"] }
  ]
}
```

`mcq` / `tf` / `num` auto-graded. `text` (and uploads) go to the agent review queue.
`attempts` inherits from `course.yaml` unless overridden. Question `id`s are auto-assigned
(`q1`, `q2`, …) — set them only when a stable reference is needed (e.g. bridge `grade()`).
`fields` is optional per question and **inherits the page/assignment `fields`** when omitted
(explicit beats inherited) — so tagging every question is never mandatory.

### 4.4 Assignments — `assignment-<id>.json`

```json
{
  "id": "hw-04",
  "type": "assignment",
  "title": "Pendulum lab report",
  "order": 4,
  "fields": ["energy", "lab_skills"],
  "due": "2026-02-20T23:59",
  "late_policy": { "allowed": false },
  "submission": {
    "mode": "upload",                  # upload | answer | none (read-only item)
    "accept": [".ipynb", ".pdf"],
    "max_mb": 20,
    "max_files": 5
  },
  "review": "agent"                    # agent | auto (if quiz-style) | none
}
```

### 4.5 Interactives — the `::embed` escape hatch

`assets/` is arbitrary static files — the agent may use any JS stack (three.js, p5, a full
custom HTML app). `::embed` serves it **as-is** in a **sandboxed iframe**
(`sandbox="allow-scripts"`, cookie-free `/assets/` path, strict CSP). The Rust core never
interprets custom elements — it hosts them. Heavy/interactive coursework therefore never
complicates the core, and the baseline never constrains the complex work.

### 4.6 Authoring tiers (baseline → escape hatch)

- **Tier 0 — plain Markdown.** Drop `module.md` in a module dir → a page. Zero frontmatter,
  zero ceremony. This covers readings and most coursework.
- **Tier 1 — standard interactives.** A *closed, small vocabulary* of directives and JSON
  files the server understands natively: `::quiz`, `::include`, `::lab`, quiz/assignment
  JSON. Standardized, validated, auto-graded.
- **Tier 2 — `::embed`.** Anything outside the vocabulary: one line points at any asset
  ("a custom html page … that can be anything"). No schema beyond "the file exists".

The vocabulary is deliberately small (quiz / embed / include / lab) so an agent can memorize
the whole baseline from one cheatsheet page — `docs/authoring-cheatsheet.md`.

### 4.7 The bridge (custom elements that participate in grading)

`::embed sims/x.html bridge` injects a tiny JS API into the iframe via postMessage, so custom
elements can act as real coursework without bespoke server code:

```js
constellation.user()                    // {id, name}
constellation.complete()                // mark item complete
constellation.grade(qid, score, max)    // auto-gradable result (fields from manifest)
constellation.review(payload)           // push payload to the agent review queue
```

Four methods, frozen contract. Without `bridge`, embeds are fully static and sandboxed.

### 4.8 Token-efficiency contract

Explicit design requirement — an agent should author a full module in a few hundred tokens:

- **Defaults everywhere; write only deviations.** No `type`/`id`/`title`/`order` frontmatter
  unless differing from file-name/dir-name conventions.
- **Convention-typing:** file name + extension declare item type (`module.md`,
  `quiz-*.json`, `assignment-*.json`). No `kind` ceremony for pages.
- **No index file:** the server walks the tree; `NN-` directory prefixes define syllabus
  order. The agent never maintains a course map.
- **One-page cheatsheet** is the only doc needed for the common case; full JSON Schemas stay
  in `schemas/` for exactness. Short keys are canonical (§4.3).
- **`constellation new page|quiz|assignment`** scaffolds minimal valid files.
- **`::include`** reuses shared fragments instead of retyping them.

---

## 5. Server internals (`constellation-server`)

```
axum app :8080
├── course-engine    parse+watch /config /courses; JSON-Schema validate; hot reload
├── render           Askama templates → dashboard, pages, quiz UI, radar SVG
├── quiz-engine      serve attempts, auto-grade MC/numeric/TF, record scores
├── grading          aggregate scores, late penalties, field rollups (radar)
├── bridge           embed postMessage receiver (user/complete/grade/review)
├── uploads          multipart intake → /uploads/{assignment}/{submission_id}/
├── review-queue     pending human-review questions + uploads, exposed to agent API
├── auth             students: session cookie + argon2 passwords (students.yaml)
│                    agent: bearer token (config) → /api/v1/* only
└── api (agent)      see §8
```

DB (SQLite): `students`, `items`, `item_progress`, `attempts`, `question_scores
(user, question, field, score, max_score)`, `submissions (status: pending_review|graded|returned)`,
`grades`.

---

## 6. Grades & competency radar

- Every graded question/submission writes `question_scores` rows tagged with its `fields`.
- Radar per student: for each configured competency field,
  `mastery = Σ score / Σ max_score` over all tagged items (items tagged with multiple fields
  contribute to each). Unattempted work counts against you (max_score accumulates) — deadline
  pressure shows up in the shape.
- Rendered as inline SVG polygon on the student dashboard (self-view) and the class overview
  (agent/admin view, per-student overlay). No chart library.
- Radar only renders if `competency_fields` is configured — fully optional.

## 7. Deadlines & dashboard

- `due` is per-item, a plain free-form local timestamp, only honored when
  `features.deadlines: true`. No academic calendar semantics anywhere — the agent may space
  work weekly, use milestone dates, or leave everything open-ended (the self-run default).
- Dashboard: ordered list of all items — by `order` (syllabus) or by `due` — with state chips:
  *upcoming · due-soon · overdue · submitted · awaiting-review · graded*, plus countdowns.
- Late policy applied automatically (penalty %, grace, or hard block) when submitting.

## 8. Agent interface

**File-based (authoring):** edit `/config` + `/courses`; server hot-reloads valid changes.

**CLI (`constellation-cli`, in-container):**
```
constellation validate /courses        # JSON-Schema validation, non-zero exit + line errors
constellation student add|list|remove
constellation status                   # DB/course health
```

**HTTP agent API (bearer token):**
```
GET  /api/v1/validation                # latest file-validation report
GET  /api/v1/reviews?status=pending    # upload queue + free_text answers to review
GET  /api/v1/submissions/{id}          # files + metadata
POST /api/v1/submissions/{id}/grade    # {score, feedback, fields?}
POST /api/v1/grades                    # manual adjustments
GET  /api/v1/class/roster?fields=…     # gradebook + radar aggregates
```

The reviewing agent (e.g. this one) polls the queue, reads submissions from `/uploads`, and
posts scores — the loop is fully automated after the agent defines the course.

## 9. Distribution & containers (agent-owned)

- **Released package on GitHub.** `v*` tags publish static Linux binaries (x86_64 + aarch64,
  musl, no deps) as GitHub Release assets, plus the demo image
  `ghcr.io/crymsondynamo/constellation-lms` (`latest` + version tag). CI:
  `.github/workflows/release.yml`.
- **Containers belong to the agent.** `deploy/Dockerfile` and `deploy/docker-compose.yml` are
  *examples* to edit or replace wholesale — not something the core needs to "solve". The
  runtime contract is only: the `constellation` binary + mounted `config/ courses/ uploads/
  data/` volumes. An agent that needs OpenFOAM, Jupyter, a GPU stack, or any distro for
  interactive homework authors its own image on top of the release image
  (`deploy/examples/openfoam-lab/Dockerfile` shows the pattern) and surfaces the lab tooling
  to students through `::lab` dashboard links.
- One container still = one class; simple `CMD`/entrypoint images are fine. s6-overlay only
  enters later if an agent wants supervised multi-process images (sidecar profile).

## 10. Security notes

- Interactives: iframe sandbox + CSP + cookie-free asset origin (student-authored-adjacent JS
  can't touch sessions).
- Uploads: extension/size caps, stored outside the web root, served only to the reviewing
  agent/admin token.
- Students see only their own grades/submissions; agent token is the only cross-student client.
- No outbound network needed by the core server at runtime.

## 11. Repository layout (planned)

```
Cargo.toml                 # workspace
crates/
  constellation-core/      # schemas (schemars), course model, grading, radar math
  constellation-server/    # axum app, engine, auth, uploads, templates/
  constellation-cli/       # validate, student admin, status
schemas/                   # JSON Schema files (published contract for agents)
docs/                      # this plan, authoring cheatsheet, format guides, agent playbook
deploy/                    # Dockerfile, docker-compose.yml, s6 services/
examples/                  # a complete demo course (phy-101) in the format
```

## 12. Milestones

| Phase | Deliverable | Proves |
|---|---|---|
| **M0** | Cargo workspace, schemas, `constellation validate`, Dockerfile + compose, volumes | file→validate→container loop |
| **M1** | Course load + hot reload, students.yaml auth, ordered dashboard, reading pages | course is browsable |
| **M2** | Quiz engine: embedded + standalone, auto-grading, attempts, scores in SQLite | interactive coursework |
| **M3** ✔ | Deadlines/late policy, field rollups, radar SVG, due-date dashboard ordering | grading + competency |
| **M4** ✔ | Uploads, review queue, agent API grade posting | agent-in-the-loop grading |
| **M5** ✔ | Sandboxed interactives, `::lab` sidecar integration (Jupyter compose profile) | heavy coursework + shared container |

Each phase ships demoable inside Docker on Linux (built/run locally first via `docker compose up`).

---

## Open decisions (current defaults)

- Student login: named accounts from `students.yaml` with password (argon2) — no self-signup.
- Quiz UI: server-rendered forms (no SPA). Revisit only if interactives demand it.
- Radar weighting: flat per-question weights; `weight` field available later if needed.
