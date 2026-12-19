# Constellation authoring cheatsheet (~1 page)

Files placed correctly with correct names **are** the coursework. Everything else is optional.
Shortest valid form is always the valid form.

## Drop-in rules (no frontmatter required)

```
/courses/<NN-name>/module.md           → a page  (NN = syllabus order, title = first H1)
/courses/<NN-name>/quiz-*.json         → quiz
/courses/<NN-name>/assignment-*.json   → assignment
/courses/<NN-name>/assets/…            → static files (served sandboxed, any content)
/courses/_snippets/…                   → shared fragments (not items)
```

Frontmatter only when deviating from defaults:

```markdown
---
due: 2026-03-02T23:59        # only when features.deadlines: true
fields: [energy]             # only when competency_fields configured
---
```

## Directives (one line, inside module.md)

```
::quiz quiz-1.json               inline embedded quiz
::embed sims/pendulum.html       CUSTOM ELEMENT — any html/js asset, sandboxed iframe
::embed sims/sim.html bridge     …with grading bridge granted (below)
::lab http://localhost:8888      sidecar/Jupyter link on dashboard
::lab http://host:8888 cred=KEY param=token
                                 …dashboard shows a copy-paste key chip, and KEY is
                                 appended as ?token=KEY so query-auth sidecars auto-login
::include _snippets/units.md     paste shared fragment
```

Bare `::name arg` is canonical. Full `::name{arg, key=val}` only when overriding a choice.

## Minimal quiz JSON

```json
{"id":"quiz-1","questions":[
 {"kind":"mcq","q":"…","options":["a","b"],"answer":1,"max":1,"fields":["energy"]},
 {"kind":"num","q":"…","answer":9.8,"tol":0.02,"max":2},
 {"kind":"tf","q":"…","answer":true,"max":1},
 {"kind":"text","q":"…","review":"agent","max":5,"fields":["lab_skills"]}
]}
```

`mcq|tf|num` auto-graded; `text` → agent review queue. `attempts` inherits course.yaml.
Question ids auto-assigned (`q1`…). `fields` inherit the page's when omitted.

Per-question `explain` (string): shown in attempt review under the question, gated by `reveal_answers` — the honest "why it was wrong" channel.

Quiz behavior knobs (top-level, all optional):

```json
{"id":"quiz-1",
 "attempts": 2,
 "time_limit_min": 12,          // countdown starts at "Start attempt"; auto-submits at 0;
                                // late submissions are flagged server-side (limit + 60s grace)
 "reveal_answers": "after_last", // review table shows your vs correct answers:
                                // always | after_last (default) | never
 "retakes": "strict",            // attempt-exhaustion policy (v0.2.38):
                                // strict (default) = attempts:N means N, full stop
                                // agent = no learner button; the reviewing agent grants retakes via
                                //         Bearer POST /m/{module}/quiz/{stem}/retake?student={id}
                                // open = legacy learner-side retake button (max 3 extras)
 "questions": [ … ]}
```

`reveal_answers` can also be set course-wide via `features: {reveal_answers: …}`
in course.yaml; the quiz's own value wins.

Per-question `pass_if_any` (v0.2.39, text questions): keyword groups
`[["kw-a","kw-b"],["kw-c"],…]`. A group matches when ANY of its keywords
appears in the answer (case-insensitive). All groups matched → auto full
credit and the answer never enters the review queue; partial match →
provisional per-group credit, still queued so the reviewing agent can
override it with `POST /api/v1/review-queue/{id}/grade`. The review-queue
payload carries `groups_matched` so the agent sees what the keywords caught.

## Minimal assignment JSON

```json
{"id":"hw-3","title":"Report","review":"agent",
 "body":"## Handout\n\nThree runs minimum. Report **uncertainty** in a table.",
 "submission":{"mode":"upload","accept":[".ipynb",".pdf"],"max_mb":20}}
```

`body` (v0.2.38, optional): markdown prose rendered as the assignment page's
handout — lab instructions live in the assignment JSON, no module.md gymnastics.
Omitted → the page shows only chips, due date, and the submission form.

Typed-answer assignments (no files): `"submission":{"mode":"answer"}` — the
learner submits a textarea; agents POST `answer=…` urlencoded to the assignment
URL or the dedicated `…/answer` endpoint. `mode:none` omits the form.
Rejections return `{"error": …, "field": …}` (API) or a banner on the page (browser).

Omit `submission` → no upload. Omit `due` → no deadline (default).

## course.yaml essentials

```yaml
features: {uploads: true, dashboard_order: due_date}
late_policy: {allowed: true, penalty_per_day: 0.05}
competency_fields: [{id: energy, label: "Energy"}]   # omit → no radar
```

There is no login or authentication: the container is the learner's own machine,
so every page, endpoint, and grade acts for one local learner. `students.yaml`
and `features.login` are legacy knobs and are ignored by the server.

## Bridge API (inside `::embed … bridge` iframes)

```js
constellation.user()                          // {id, name}
constellation.complete()                      // mark item complete
constellation.grade("q1", score, max)         // submit auto-gradable result
constellation.review(payload)                 // push payload to agent review queue
```

`constellation.*` is injected into the iframe's `<head>` before your code runs.
Students take quizzes at `/m/{module}/quiz/{stem}`; results, attempt counts and
best scores show on the dashboard. Text answers queue in `review_queue` (kind
`text_answer`); bridge calls land as `complete`/`bridge grade`/`bridge review` rows.

- `GET /spec` — entire course as JSON: module list with quiz/assignment stems, question counts, time limits, competencies, feature flags, plus your per-quiz best scores overlaid.
- `GET /agent` — in-container reference page listing every endpoint above plus the bridge write API.

## Machine-readable views (for agents)

- `GET /m/{module}/quiz/{stem}/spec` → compact JSON: question list (kind, prompt,
  options, max, auto_graded), attempt policy (limit/used/left incl. granted retakes,
  retake_policy, retake_credit, time_limit_min, reveal state) and full attempt
  history with durations + time-limit flags. (`duration_seconds` is client-stamped
  by the timed form; null means the attempt was POSTed without a browser start stamp.)
- `GET /m/{module}/assignment/{stem}/spec` → mode, accept list, limits, due, fields, and your submission statuses/grades.
- `GET /me/progress` → learner summary: best quiz scores, latest submission
  status per assignment, completed interactives, bridge lab grades.

Both are cookie-scoped to the current learner session — parse JSON instead of
scraping HTML.

## No sessions, no accounts

Constellation has no login, no accounts, no cookies, and no social surfaces
(no boards, no chat). The container *is* the learner's machine: one local
learner (`guest`), everywhere, automatically — `students.yaml` is optional and
its absence is a single-student-mode signal, not a misconfiguration (the
validation warning about it is informational by design). The agent bridge
(`/api/bridge/{dir}` with a Bearer agent token) is the write path — grades,
reviews, lab state — and is the only credentialed surface in the system
(agent-side, not student-side).


## Static sites hosted by the LMS (`::site`)

`::site lab-handout` puts a link on the dashboard and serves the course's
`sites/lab-handout/**` at `/sites/lab-handout/**`:

- `index.html` fallback for directories; any HTML/CSS/JS/images, relative links work.
- Normal pages (not iframe-sandboxed) — agent-authored, agent-trusted code.
- Use for assignment handouts, tool pages, mini web apps written in plain JS.
  Anything needing a real backend (Jupyter, solvers) stays a `::lab` sidecar.

## Grade drop files (backend/notebook → LMS, no API needed)

Drop one JSON per grade into `grades/`:

```json
{"id": "pendulum-period", "student": "alice",
 "score": 9, "max": 10, "fields": ["lab_skills"], "note": "period 2.01 s"}
```

`id` is the dedupe key — re-dropping updates, deleting removes. Hot-ingested on
reload; feeds the radar, `/radar` table and `GET /api/v1/grades → drop_grades`.
From a notebook cell or sidecar watcher: `from clm_grade import drop_grade, watch`
(`tools/clm_grade.py`; set `CLM_GRADES_DIR` when in another container).

## Learning constellation (`config/concepts.json`)

```json
{"concepts": [
  {"id": "newton", "label": "Newton's Laws",
   "blurb": "Force, mass, acceleration: F = ma.",
   "items": ["quiz-forces-1"], "x": 50, "y": 40}
],
"links": [["units", "newton"], ["newton", "work"]]}
```

Each concept is a star; `links` are prerequisite edges (`from → to`, "this is
needed to then learn that"). `items` lists quiz/assignment ids covering the
concept — the student's actual scores decide whether the star is lit (white =
mastered, dark = not yet). `x`/`y` optional (viewBox units); omit and the
server lays the map out. Hovering a star shows its blurb + % lit and
highlights the matching coursework rows; clicking opens the first covered item.

## Agent API (Bearer token = CONSTELLATION_AGENT_TOKEN env var)

```
GET  /api/v1/review-queue?status=pending    text/bridge answers awaiting review
POST /api/v1/review-queue/{id}/grade        {"score","max"?,"feedback"?}
GET  /api/v1/submissions?status=pending     uploads + files[{name,size,path}]
POST /api/v1/submissions/{id}/grade         {"score","max"?,"feedback"?}
GET  /api/v1/radar/{student}                per-field {field,score,max,mastery}
GET  /api/v1/grades                         full snapshot
GET  /api/v1/validation                     live file-validation report (v0.2.37):
                                          {ok,error_count,warning_count,problems[{severity,file,message}]}
POST /m/{module}/quiz/{stem}/retake         retake grant (v0.2.38): needs Bearer token when retakes:"agent";
                                          403 under retakes:"strict" (default)
POST /m/{module}/assignment/{stem}          learner-side submits: urlencoded answer=… (mode:answer)
                                          or multipart file(s) (mode:upload); API rejects name the field
```

Uploads land in `uploads/{assignment-id}/{submission-token}/` on the uploads volume.
Late policy (`late_policy` in course.yaml, per-assignment `late_policy` overrides):
`allowed` (default true), `penalty_per_day` (default 0.05), `grace_hours` (default 0).
A past-due submission is graded with the penalty applied and a note appended to feedback.

## Recipes

- **In-page check** → write `module.md` + `quiz-1.json`, add `::quiz quiz-1.json`. Done.
- **Interactive sim** → write `assets/sims/x.html` however you want (three.js via CDN import
  is fine), embed with `::embed sims/x.html bridge`, report via `constellation.grade(...)`.
- **Upload reviewed by agent** → assignment json with `submission.upload` + `review:"agent"`;
  agent grades via `POST /api/v1/submissions/{id}/grade`.
- **Clean handoff to a new student (v0.2.41)** → `constellation reset --root <course>`:
  removes `data/` (SQLite learner state) + `uploads/`, content never touched.
  Stop the server first — a *running* server re-persists its in-memory state, so a
  live wipe silently un-wipes itself. The CLI refuses when it spots a
  `constellation-server` process on that root (`--force` to override; detection is
  best-effort). Manual equivalent: stop → `rm -rf data uploads` → start.

Anything not covered here: `schemas/` holds the strict contract; `constellation validate`
reports exactly what is wrong, line by line.
