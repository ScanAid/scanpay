# One image holding the three binaries: api, worker and migrate (05 §1).
# Compose picks the binary per service (compose.yaml, profile "staging").
#
# The image never contains a .env (.dockerignore): every setting comes from
# the container environment, and each binary gets only its own database URL
# (ADR-017 A6).

ARG RUST_VERSION=1.99.1
ARG DEBIAN_RELEASE=bookworm

FROM rust:${RUST_VERSION}-slim-${DEBIAN_RELEASE} AS build
WORKDIR /src
COPY . .
# Migrations are embedded at compile time (scanpay_db::MIGRATOR); no database
# is needed to build.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p api -p worker -p migrate \
    && mkdir -p /out \
    && cp target/release/api target/release/worker target/release/migrate /out/

FROM debian:${DEBIAN_RELEASE}-slim
# ca-certificates: OTLP export over https. curl: the API healthcheck only.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin scanpay
COPY --from=build /out/ /usr/local/bin/
# An empty working directory: the binaries read ./.env from here, and there is none.
WORKDIR /app
USER scanpay
