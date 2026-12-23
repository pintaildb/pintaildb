# syntax=docker/dockerfile:1
# The pintaildb-server image: PintailDB over the Postgres wire protocol, with the notebook in the browser. Build it
# from the repository root:
#
#   docker build -t pintaildb-server .
#
# (add --build-arg JOBS=2 to compile on fewer cores, --build-arg X86_64_V3=0 to leave out the x86-64-v3 build) and
# see crates/pintaildb-server/docker/README.md for running it.

# The notebook's web app, which the binary carries. It is the same files on every platform, so it is built once, on the
# platform that builds the image.
FROM --platform=$BUILDPLATFORM node:22-slim AS web
WORKDIR /web
COPY crates/pintaildb-notebook/web/package.json crates/pintaildb-notebook/web/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --ignore-scripts
COPY crates/pintaildb-notebook/web/ ./
RUN npm run build

FROM rust:1.95-slim-trixie AS build
# the platform the image is for, which buildx sets
ARG TARGETARCH
# the compile jobs: all cores when empty
ARG JOBS=
# On linux/amd64, a second build of the server for x86-64-v3 processors (AVX2, BMI2, FMA: Intel since 2013, AMD since
# 2015), which docker/pintaildb-server.sh runs where the processor has all of v3. 0 leaves it out.
ARG X86_64_V3=1
# The binary's debug information: none by default, which keeps a panic's function names but not its file lines.
# --build-arg DEBUG=line-tables-only keeps the lines too, as `cargo build --release` does, for some 300 MB more.
ARG DEBUG=none
WORKDIR /src
COPY . .
COPY --from=web /web/dist crates/pintaildb-notebook/web/dist
# the notebook's build fails without the web app rather than serve the page that says how to build it
ENV PINTAILDB_NOTEBOOK_REQUIRE_WEB=1
# the caches keep the crates downloaded and the build between image builds
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    CARGO_PROFILE_RELEASE_DEBUG=$DEBUG \
    CARGO_PROFILE_RELEASE_STRIP=$([ "$DEBUG" = none ] && echo debuginfo || echo none) \
    cargo build --release --locked -p pintaildb-server ${JOBS:+-j $JOBS} \
 && mkdir -p /usr/local/lib/pintaildb \
 && cp target/release/pintaildb-server /usr/local/lib/pintaildb/pintaildb-server \
 && if [ "$TARGETARCH" = amd64 ] && [ "$X86_64_V3" != 0 ]; then \
        CARGO_PROFILE_RELEASE_DEBUG=$DEBUG \
        CARGO_PROFILE_RELEASE_STRIP=$([ "$DEBUG" = none ] && echo debuginfo || echo none) \
        RUSTFLAGS="-C target-cpu=x86-64-v3" CARGO_TARGET_DIR=target/x86-64-v3 \
        cargo build --release --locked -p pintaildb-server ${JOBS:+-j $JOBS} \
     && cp target/x86-64-v3/release/pintaildb-server /usr/local/lib/pintaildb/pintaildb-server-x86-64-v3; \
    fi

FROM debian:13-slim
RUN useradd --system --uid 10001 --user-group --home-dir /var/lib/pintaildb pintaildb \
 && mkdir -p /var/lib/pintaildb/notebooks /var/backups/pintaildb /etc/pintaildb/tls \
 && chown -R pintaildb:pintaildb /var/lib/pintaildb /var/backups/pintaildb
COPY --from=build /usr/local/lib/pintaildb/ /usr/local/lib/pintaildb/
# picks the x86-64-v3 build where it runs, and makes the default configuration (docker/pintaildb-server.sh)
COPY --chmod=755 crates/pintaildb-server/docker/pintaildb-server.sh /usr/local/bin/pintaildb-server
COPY crates/pintaildb-server/docker/pintaildb-server.toml /etc/pintaildb/pintaildb-server.example.toml
# what the server runs with when no configuration is mounted
COPY --chmod=644 crates/pintaildb-server/docker/default.toml /usr/local/lib/pintaildb/default.toml
USER pintaildb
WORKDIR /var/lib/pintaildb
VOLUME /var/lib/pintaildb
# Postgres clients, /healthz, /readyz and /metrics, Arrow Flight SQL when [flight] is on, and the notebook
EXPOSE 5432 9187 31337 8766
HEALTHCHECK --interval=10s --timeout=5s --start-period=10s --retries=3 \
    CMD ["pintaildb-server", "healthcheck", "--config", "/etc/pintaildb/pintaildb-server.toml"]
# what `docker stop` sends: the server stops taking clients, gives sessions shutdown_grace_ms, then checkpoints
STOPSIGNAL SIGTERM
ENTRYPOINT ["pintaildb-server"]
CMD ["serve", "--config", "/etc/pintaildb/pintaildb-server.toml"]
