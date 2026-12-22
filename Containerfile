# OCI Container image for IronHypervisor API server
# Uses multi-stage build for minimal image size
#
# Build: podman build -f Containerfile -t ghcr.io/nervosys/ironhypervisor:latest .
#    or: buildah bud -f Containerfile -t ghcr.io/nervosys/ironhypervisor:latest .
#
# This wanted a BuildKit secret until 2026-09-22, because ih2-core and ih2-api
# reached IronCrypto through a private git URL. The `ic-*` crates are on
# crates.io now, so the build needs no credential and the `# syntax` directive
# that `--mount=type=secret` required is gone with it.

# --- Build stage ---
FROM rust:1.100-bookworm AS builder

# Install protobuf compiler (required for ih2-api gRPC codegen)
# `libprotobuf-dev` as well as `protobuf-compiler`, because the compiler alone
# does not ship the well-known types. `envd`'s filesystem.proto imports
# `google/protobuf/timestamp.proto`, and Debian puts those `.proto` files in
# the -dev package, so the build script failed with "File not found" on an
# import that is part of protobuf itself. Verified in this image: with
# protobuf-compiler alone `/usr/include/google/protobuf/timestamp.proto` is
# absent, and adding libprotobuf-dev is what puts it there.
RUN apt-get update && apt-get install -y --no-install-recommends \
    protobuf-compiler libprotobuf-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy manifests first for dependency caching. `.cargo/config.toml` comes too
# so the build inside the image resolves the same way one outside it does.
COPY Cargo.toml Cargo.lock ./
COPY .cargo/ .cargo/
COPY crates/ crates/

# Build only the binaries needed for the container (ih2-cli → ih2, ih-cli → ih)
RUN cargo build --release \
    -p ih2-cli \
    -p ih-cli \
    && strip target/release/ih2 target/release/ih || true

# --- Runtime stage ---
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Non-root user
RUN groupadd -r ironhypervisor && useradd -r -g ironhypervisor -d /app ironhypervisor

WORKDIR /app

# Copy binaries from build stage
COPY --from=builder /build/target/release/ih2 /usr/local/bin/ih2
COPY --from=builder /build/target/release/ih /usr/local/bin/ih

USER ironhypervisor

EXPOSE 8080 50051 9090

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -f http://localhost:8080/health/live || exit 1

ENTRYPOINT ["ih2"]
