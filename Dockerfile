# pg_loro for PostgreSQL 19 (CloudNativePG base).
#   docker build -t pg-loro:pg19 .                           runtime image (stock CNPG PG19 + pg_loro + tests)
#   docker build --target artifacts -o out .                 just the .so, control and SQL files
#   docker build --build-arg RUNTIME_BASE=aether-postgres:19.0 -t aether-postgres:19.0-loro .
ARG PG_MAJOR=19
ARG PG_DEV_BASE=ghcr.io/cloudnative-pg/postgresql:19.0-standard-trixie@sha256:9955fe9f9b675c4c4ac3891b96ea58a69dc7e029211c9d6a6cd1b2b68deb57c9
ARG RUNTIME_BASE=${PG_DEV_BASE}

FROM rust:1.100-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS rust

FROM ${PG_DEV_BASE} AS builder
ARG PG_MAJOR=19
USER root
ENV PATH=/usr/lib/postgresql/${PG_MAJOR}/bin:/usr/local/cargo/bin:$PATH \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup \
    PGRX_PG_CONFIG_PATH=/usr/lib/postgresql/${PG_MAJOR}/bin/pg_config
RUN apt-get update && apt-get install -y --no-install-recommends \
    "postgresql-server-dev-${PG_MAJOR}=$(dpkg-query -W -f='${Version}' postgresql-${PG_MAJOR})" \
    build-essential pkg-config libclang-dev clang && \
    rm -rf /var/lib/apt/lists/*
COPY --from=rust /usr/local/cargo /usr/local/cargo
COPY --from=rust /usr/local/rustup /usr/local/rustup

WORKDIR /src
COPY Cargo.toml Cargo.lock pg_loro.control ./
# Dependency layer: build against a stub so source edits do not rebuild Loro and pgrx.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    mkdir src && echo 'pgrx::pg_module_magic!();' > src/lib.rs && cargo build --release --locked
COPY src/ src/
COPY sql/ sql/
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    touch src/lib.rs && rustup component add clippy && cargo clippy --release --locked -- -D warnings && \
    cargo build --release --locked && \
    cp target/release/libpg_loro.so /tmp/pg_loro.so && strip --strip-debug /tmp/pg_loro.so

FROM scratch AS artifacts
ARG PG_MAJOR=19
COPY --from=builder /tmp/pg_loro.so /usr/lib/postgresql/${PG_MAJOR}/lib/pg_loro.so
COPY --from=builder /src/pg_loro.control /usr/share/postgresql/${PG_MAJOR}/extension/
COPY --from=builder /src/sql/ /usr/share/postgresql/${PG_MAJOR}/extension/

FROM ${RUNTIME_BASE} AS runtime
ARG PG_MAJOR=19
USER root
COPY --from=artifacts / /
COPY tests/ /usr/local/share/pg-loro/tests/
RUN chmod -R a+rX /usr/local/share/pg-loro && chmod +x /usr/local/share/pg-loro/tests/*.sh
USER 26
# Qualify the image itself: the build fails unless every suite passes on this exact image.
ARG SKIP_TESTS=
RUN [ -n "$SKIP_TESTS" ] || sh /usr/local/share/pg-loro/tests/run_all.sh full
