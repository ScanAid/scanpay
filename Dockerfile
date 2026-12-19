# One image holding the three binaries: api, worker and migrate (05 §1).
# Compose picks the binary per service (compose.yaml, profile "staging").
#
# The image never contains a .env (.dockerignore): every setting comes from
# the container environment, and each binary gets only its own database URL
# (ADR-017 A6).
#
# Reproducible inputs: both base images are pinned by digest (the tag is only
# a label), crates by Cargo.lock (--locked), and nothing is installed with a
# package manager. To update a base image, change tag and digest together
# (`docker buildx imagetools inspect <image>:<tag>` prints the digest).
# Builds are not bit-for-bit identical (timestamps differ); the inputs are.

FROM rust:1.99.1-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS build
WORKDIR /src
COPY . .
# Migrations are embedded at compile time (scanpay_db::MIGRATOR); no database
# is needed to build.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p api -p worker -p migrate \
    && mkdir -p /out \
    && cp target/release/api target/release/worker target/release/migrate /out/

# Debian 12 (bookworm), as the build stage, so glibc matches. Holds glibc,
# libgcc and CA certificates (OTLP export over https), with no shell and no
# package manager. Runs as the image's nonroot user (uid 65532).
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /out/ /usr/local/bin/
# An empty working directory: the binaries read ./.env from here, and there is none.
WORKDIR /app
