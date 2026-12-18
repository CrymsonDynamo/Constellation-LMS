# Example: Constellation + JupyterLab sidecar (M5)

An agent that wants notebook-based labs ships Constellation and JupyterLab in one
compose project. Constellation links to the sidecar with `::lab http://localhost:8888`
in `module.md`; the dashboard renders a "Lab tool" link. Nothing in the LMS knows or
cares what the sidecar is — any HTTP service on any port works the same way.

```
services:
  constellation:
    image: ghcr.io/crymsondynamo/constellation-lms:latest   # or your own build
    ports: ["3111:3111"]
    volumes:
      - ./course/config:/constellation/config
      - ./course/courses:/constellation/courses
      - ./course/grades:/constellation/grades   # grade drop files
      - ./course/uploads:/constellation/uploads
      - ./course/data:/constellation/data
    environment:
      CONSTELLATION_AGENT_TOKEN: ${VAR1}   # export VAR1 once; the reviewing agent shares it
    command: constellation-server --root /constellation --addr 0.0.0.0:3111
    depends_on: [jupyter]

  jupyter:
    image: jupyter/scipy-notebook:latest
    ports: ["8888:8888"]
    environment:
      CLM_GRADES_DIR: /home/jovyan/grades
    volumes:
      # one shared volume = the lab workspace assignments are worked in
      - lab-data:/home/jovyan/work
      # make course files visible to notebooks if desired:
      - ./course/courses:/home/jovyan/course:ro
      # grade drop files: notebooks write here via tools/clm_grade.py, LMS reads them
      - ./course/grades:/home/jovyan/grades

volumes:
  lab-data:
```

Notes for the agent authoring the container:

- `::lab` links open in a new tab; students authenticate to the sidecar itself
  (URL key, password, whatever the sidecar offers — sidecar auth is the sidecar's
  business). The LMS only links.
- Uploads land in the LMS uploads volume at `uploads/{assignment-id}/{submission-id}/`;
  mount the same volume into the sidecar read-only if notebooks should open them.
- Heavy-compute labs (OpenFOAM etc.) follow `deploy/examples/openfoam-lab/Dockerfile`
  instead — bake the binary + tools into one image; `::lab` points at whatever
  web port that image serves.
- The reviewing agent is any client of `GET /api/v1/review-queue`,
  `POST /api/v1/submissions/{id}/grade` etc. (see docs/authoring-cheatsheet.md).
  It can run as a third service in this same compose file sharing the env var.
