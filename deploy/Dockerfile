# Multi-stage: static musl binary → distroless-quiet scratch image.
# M0 ships the authoring/validate CLI; the server binary lands in M1 alongside it.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release

FROM scratch
COPY --from=build /src/target/release/constellation /usr/local/bin/constellation
COPY --from=build /src/target/release/constellation-server /usr/local/bin/constellation-server
COPY schemas /opt/constellation/schemas
ENTRYPOINT ["/usr/local/bin/constellation"]
CMD ["--help"]
