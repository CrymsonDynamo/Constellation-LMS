# Example: an agent-authored custom class container with OpenFOAM for
# interactive homework. The core contract is unchanged — constellation is just
# a static binary plus mounted volumes; everything else is the agent's choice.
#
# Build:  docker build -t phy-201-openfoam .
# Run:    docker run --rm -p 8888:8888 -v ./config:/constellation/config \
#             -v ./courses:/constellation/courses phy-201-openfoam validate --root /constellation

FROM ghcr.io/crymsondynamo/constellation-lms:latest AS constellation

# Pick whatever OpenFOAM base the agent's coursework needs (update the version).
FROM openfoam/openfoam12

# 1. The Constellation binary + published schemas come straight from the release.
COPY --from=constellation /usr/local/bin/constellation /usr/local/bin/constellation
COPY --from=constellation /opt/constellation/schemas /opt/constellation/schemas

# 2. Agent-authored lab tooling on top — Jupyter gives students an interactive
#    surface for OpenFOAM case files, and module pages link it via ::lab.
RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 python3-pip jupyterlab \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /constellation
EXPOSE 8888

# Default entry is constellation; an agent can wrap it (jupyter + serve in one
# container) however its course needs — e.g. s6-overlay or a simple shell script.
ENTRYPOINT ["/usr/local/bin/constellation"]
CMD ["--help"]
