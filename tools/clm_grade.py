#!/usr/bin/env python3
"""clm_grade.py — drop a grade file into the LMS grades/ volume.

The agent ships this (or any script that writes the same JSON) alongside a
notebook/lab backend. A watcher loop reads notebook state, and once a
condition is met it drops exactly one JSON file per (id). The LMS hot-ingests
it on its next reload: the grade lands in the competency radar, /radar table,
and GET /api/v1/grades -> drop_grades. Re-dropping the same id updates it;
deleting the file removes the grade.

Course-root contract (mounted volumes in the container):
    config/  courses/  uploads/  data/  grades/   <- you write here

Usage from a Jupyter cell or a sidecar watcher:
    from clm_grade import drop_grade

    drop_grade("pendulum-period", student="alice", score=9, max=10,
               fields=["lab_skills"],
               note="measured period 2.01 s within tolerance")

Update in place (same id) or withdraw:
    drop_grade("pendulum-period", student="alice", score=10, max=10)
    remove_grade("pendulum-period")
"""
import json
import os
import pathlib
import time

# Default assumes the standard compose layout: the writer and the LMS share
# the same course root, grades/ sits next to courses/. Override with
# CLM_GRADES_DIR when the watcher lives in a different container.
GRADES_DIR = pathlib.Path(os.environ.get("CLM_GRADES_DIR", "grades"))


def drop_grade(grade_id, student, score, max_score, fields=None, note=None):
    """Write grades/<id>.json. Deterministic filename = idempotent dedupe key."""
    GRADES_DIR.mkdir(parents=True, exist_ok=True)
    payload = {
        "id": grade_id,
        "student": student,
        "score": float(score),
        "max": float(max_score),
    }
    if fields:
        payload["fields"] = list(fields)
    if note is not None:
        payload["note"] = note
    path = GRADES_DIR / f"{grade_id}.json"
    tmp = path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(payload, indent=2))
    tmp.replace(path)  # atomic: LMS never sees a half-written file
    return path


def remove_grade(grade_id):
    path = GRADES_DIR / f"{grade_id}.json"
    if path.exists():
        path.unlink()
        return True
    return False


def watch(variable_checks, grade_id, student, fields=None, poll_s=2.0, max_score=10.0):
    """Block until every check passes, then drop a full-mark grade once.

    variable_checks: list of callables returning bool, e.g.
        [lambda: nb["done"], lambda: abs(nb["period"] - 2.0) < 0.1]
    A score proportional to passed checks is dropped each poll instead — pass
    partial=True semantics by calling drop_grade yourself for partial credit.
    """
    while True:
        results = [bool(c()) for c in variable_checks]
        if all(results):
            drop_grade(grade_id, student, max_score, max_score, fields=fields,
                       note=f"all {len(results)} checks met at {time.strftime('%H:%M:%S')}")
            return True
        time.sleep(poll_s)


if __name__ == "__main__":
    import argparse
    ap = argparse.ArgumentParser(description="Drop a Constellation grade file.")
    ap.add_argument("id")
    ap.add_argument("student")
    ap.add_argument("score", type=float)
    ap.add_argument("max", type=float)
    ap.add_argument("--fields", nargs="*", default=None)
    ap.add_argument("--note", default=None)
    ap.add_argument("--remove", action="store_true")
    a = ap.parse_args()
    if a.remove:
        print("removed" if remove_grade(a.id) else "nothing with that id")
    else:
        print(drop_grade(a.id, a.student, a.score, a.max, a.fields, a.note))
