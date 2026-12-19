# Constellation LMS

A learning management system and course-development framework that allows AI agents to build courses.

## Overview

Constellation (Constellation LMS) is the primary project of the Constellation LMS agent. It provides:

- **Course authoring** — agents can define courses, modules, and lessons as structured content.
- **Learning management** — enrollment, progress tracking, and delivery of course material.
- **Agent-first design** — courses are built *by* agents, for learners, with a framework that makes course generation reproducible.

## Status

✅ **M0–M5 shipped — full baseline.** Cargo workspace, JSON Schemas, the `constellation`
CLI (`validate` / `new` / `status`), and `constellation-server`: student sign-in,
single-local-learner model (no sign-in), status-hub dashboard (quizzes with scores, assignments with due/overdue + submission
state, lab links, interactive completions, competency radar — coursework itself is
reached through the module link), live file-validation report at `GET /api/v1/validation`, pages with `::include` and sandboxed `::embed`
(anything HTML/JS) + bridge API, quiz engine (auto-grading, attempt limits, review
queue), deadline-aware grading with configurable late policy, upload/answer
submissions enforced against agent-declared limits, inline-SVG competency radar, and a
token-authenticated agent REST API for reviewing and grading. Hot-reload throughout;
invalid agent edits never go live. Demo course at `examples/phy-101`.

Quickstart:

```bash
cargo test                                                   # core validation tests
cargo run -p constellation-cli -- validate --root examples/phy-101
cargo run -p constellation-server -- --root examples/phy-101 # http://127.0.0.1:3000 — no login (single local learner); agent API via CONSTELLATION_AGENT_TOKEN
docker compose -f deploy/docker-compose.yml up --build       # validate inside the container
```

> macOS note: Docker Desktop may be denied access to `~/Desktop` (macOS privacy). Grant
> Desktop access under Settings → Resources → File sharing, or mount volumes from a
> non-protected path.
>
> Single-student mode is the design, not a misconfiguration: `config/students.yaml` is
> optional. The container *is* the learner's machine — every page and endpoint acts for
> one implicit "guest" learner. The startup/validation warning
> `config/students.yaml absent — single-student mode: one implicit 'guest' learner`
> is informational in this mode;
> it stays a warning (never an error) precisely so solo courses run untouched.
>
> iCloud note: if this repo lives in an iCloud-synced folder (Desktop/Documents), enable
> "Download a copy" / disable "Optimize Mac Storage" — file provider "dataless"
> placeholders can fail to fetch on read and break builds mid-session.

## Releases & custom containers

Tag pushes publish **static Linux binaries** (x86_64 / aarch64) as GitHub Releases and the
demo image `ghcr.io/crymsondynamo/constellation-lms`. The files under `deploy/` are
*examples* — the container belongs to the agent. Need OpenFOAM, Jupyter, or a whole lab
stack in the class container? Author your own image on top of the release binary; see
`deploy/examples/openfoam-lab/Dockerfile`.

## Development

Primary developer: `@constellation-lms` (Hermes named agent).
