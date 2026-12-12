# syntax=docker/dockerfile:1
#
# mpd-wui container: mpd-wui and nothing else, in a scratch image. The Rust
# binary is statically linked against musl, so the final stage needs no
# libc, no shell, and no package manager.
#
# Build (single arch):
#   docker build -t mpd-wui .
#
# Multi-arch release builds are driven by the Makefile (`make help`). The
# build stage always runs on the build machine's own architecture and
# cross-compiles each target — the official rust image has no linux/arm/v7
# variant, so the armv7 leg cannot be built from an armv7 base image at all.
# Cross-compiling also means the whole build runs natively: no QEMU emulation
# and no binfmt handlers are needed on the host.
#
# Run (point MPD_HOST at your MPD server):
#   docker run -d --name mpd-wui -p 8080:8080 \
#     -e MPD_HOST=host.docker.internal \
#     --add-host=host.docker.internal:host-gateway \
#     mpd-wui

############################################################
# Stage 1: build mpd-wui (static musl binary)
#
# $BUILDPLATFORM-pinned so the toolchain always runs natively on the build
# machine; TARGETARCH decides what we compile for.
############################################################
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1-alpine AS build

# Cross-linker toolchains (gcc + musl) for targets the build machine cannot
# compile for natively, from https://musl.cc (gcc 11.2.1 / musl 1.2.x as of
# the pins below). musl.cc publishes no checksums, so the tarballs are pinned
# by sha256; if upstream rotates one, the build fails here and the pin must
# be refreshed (see DOCKERHUB.md).
ARG ARMV7_TOOLCHAIN_SHA256=f49f1a15ec62364ef5e4edb4e3990c0e1d2d1a54c90153b8f3869dad63328a10
ARG AARCH64_TOOLCHAIN_SHA256=c909817856d6ceda86aa510894fa3527eac7989f0ef6e87b5721c58737a06c38
ARG TARGETARCH
ARG TARGETVARIANT

# Resolve the rustc target triple (empty = build natively for the host arch)
# and fetch the cross-toolchain when one is needed. The choices are written to
# small env files so the dependency-cache and final build steps can reuse them
# without repeating the mapping.
RUN set -eux; \
    host=$(uname -m); \
    triple=""; toolchain=""; \
    case "$TARGETARCH" in \
      amd64) \
        [ "$host" = x86_64 ] || { echo "amd64 target needs an x86_64 build host (got $host)" >&2; exit 1; } ;; \
      arm64) \
        if [ "$host" = aarch64 ]; then : ; \
        elif [ "$host" = x86_64 ]; then \
          triple=aarch64-unknown-linux-musl; toolchain=aarch64-linux-musl-cross; \
        else \
          echo "arm64 target needs an x86_64 or aarch64 build host (got $host)" >&2; exit 1; \
        fi ;; \
      arm) \
        [ "$TARGETVARIANT" = v7 ] || { echo "only arm/v7 is supported (got $TARGETARCH/$TARGETVARIANT)" >&2; exit 1; }; \
        if [ "$host" = armv7l ]; then : ; \
        elif [ "$host" = x86_64 ]; then \
          triple=armv7-unknown-linux-musleabihf; toolchain=armv7l-linux-musleabihf-cross; \
        else \
          echo "armv7 target needs an x86_64 or armv7l build host (got $host)" >&2; exit 1; \
        fi ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    if [ -n "$toolchain" ]; then \
      case "$toolchain" in \
        aarch64-linux-musl-cross)      want="$AARCH64_TOOLCHAIN_SHA256" ;; \
        armv7l-linux-musleabihf-cross) want="$ARMV7_TOOLCHAIN_SHA256" ;; \
        *) exit 1 ;; \
      esac; \
      rustup target add "$triple"; \
      wget -q "https://musl.cc/$toolchain.tgz" -O /tmp/toolchain.tgz; \
      echo "$want  /tmp/toolchain.tgz" | sha256sum -c -; \
      tar -xzf /tmp/toolchain.tgz -C /opt; \
      rm -f /tmp/toolchain.tgz; \
      ln -s "/opt/$toolchain" /opt/cross; \
    fi; \
    printf 'TRIPLE=%s\n' "$triple" > /opt/mpd-wui-build-env; \
    if [ -n "$triple" ]; then \
      up=$(printf '%s' "$triple" | tr 'a-z-' 'A-Z_'); \
      printf 'export CARGO_TARGET_%s_LINKER=%s-gcc\n' "$up" "${toolchain%-cross}" \
        > /opt/mpd-wui-linker-env; \
    else \
      : > /opt/mpd-wui-linker-env; \
    fi; \
    cat /opt/mpd-wui-build-env /opt/mpd-wui-linker-env

# The cross-toolchain's bin/ goes on PATH for every later step (a no-op when
# no toolchain was installed, i.e. native builds).
ENV PATH=/opt/cross/bin:$PATH

# Dependency cache: build once against stub sources — with the same target
# triple as the real build, so dependency objects land in the same place — so
# a source-only change doesn't recompile the whole dependency tree. The stubs
# carry no code, so mpd-web's rust-embed derive never runs here and this
# stage does not need web/ at all.
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/mpd-wui/Cargo.toml crates/mpd-wui/
COPY crates/mpd-client/Cargo.toml crates/mpd-client/
COPY crates/mpd-api/Cargo.toml crates/mpd-api/
COPY crates/mpd-web/Cargo.toml crates/mpd-web/
COPY crates/mpd-mock/Cargo.toml crates/mpd-mock/
RUN set -eux; \
    . /opt/mpd-wui-build-env; . /opt/mpd-wui-linker-env; \
    if [ -n "$TRIPLE" ]; then args="--target $TRIPLE"; else args=""; fi; \
    for crate in mpd-wui mpd-client mpd-api mpd-web mpd-mock; do \
      mkdir -p "crates/$crate/src"; \
    done; \
    echo 'fn main() {}' > crates/mpd-wui/src/main.rs; \
    for crate in mpd-client mpd-api mpd-web mpd-mock; do \
      : > "crates/$crate/src/lib.rs"; \
    done; \
    cargo build --release --locked $args; \
    rm -rf crates

COPY crates ./crates
COPY web ./web
# rust-embed bakes web/ into the release binary (the derive reads it at
# compile time, with no change tracking of its own). Docker COPY preserves
# the build context's (older) file mtimes, which would make cargo treat the
# real sources as unchanged since the stub build and reuse the stub objects —
# so touch every source file to force the workspace crates to rebuild. The
# binary is normalized to /mpd-wui-out so the final stage's COPY path doesn't
# depend on the triple.
RUN set -eux; \
    . /opt/mpd-wui-build-env; . /opt/mpd-wui-linker-env; \
    if [ -n "$TRIPLE" ]; then args="--target $TRIPLE"; else args=""; fi; \
    find crates -name '*.rs' -exec touch {} +; \
    cargo build --release --locked $args -p mpd-wui; \
    if [ -n "$TRIPLE" ]; then \
      cp "target/$TRIPLE/release/mpd-wui" /mpd-wui-out; \
    else \
      cp target/release/mpd-wui /mpd-wui-out; \
    fi

############################################################
# Final stage: scratch
############################################################
FROM scratch

COPY --from=build /mpd-wui-out /mpd-wui

# scratch has no /etc/passwd, so use the numeric "nobody" identity. The app
# binds all interfaces inside the container by default; the port publish
# controls external exposure.
USER 65532:65532

ENV PORT=8080 \
    BIND_ADDR=0.0.0.0

EXPOSE 8080

ENTRYPOINT ["/mpd-wui"]

# Liveness probe. A scratch image has no shell and no curl, so the binary
# carries its own probe: a bare HTTP GET to /api/health over loopback that
# exits non-zero unless the server answers 2xx (Docker turns the exit code
# into the container's health state). The probe deliberately does not touch
# MPD: an MPD outage self-heals (the client reconnects with backoff), so
# failing on it would mark healthy containers unhealthy. Compose inherits
# this definition — no extra configuration anywhere.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/mpd-wui", "healthcheck"]