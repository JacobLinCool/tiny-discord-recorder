# Multi-stage, multi-arch build producing a tiny scratch image containing only
# the stripped static musl binary, CA certificates and a non-root user.
#
#   docker buildx build --platform linux/arm64,linux/amd64 -t recorder:latest .
#
# The builder uses the native musl toolchain for each TARGETPLATFORM (Alpine's
# Rust defaults to the *-unknown-linux-musl target), so the result matches the
# binary the Linux 3 MiB gate (scripts/bench-linux.sh) expects.

# --- builder ---------------------------------------------------------------
# Builds natively for each requested TARGETPLATFORM (buildx default), so Alpine's
# Rust uses the matching *-unknown-linux-musl target.
FROM rust:alpine AS builder
RUN apk add --no-cache build-base ca-certificates
WORKDIR /src
COPY . .
# `live` enables the real Discord TLS/WebSocket/UDP transport (rustls + ring).
RUN cargo build --release --features live -p recorder
RUN echo 'nonroot:x:65532:65532::/nonexistent:/sbin/nologin' > /etc/passwd.min

# --- final (scratch) -------------------------------------------------------
FROM scratch
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /etc/passwd.min /etc/passwd
COPY --from=builder /src/target/release/recorder /recorder

USER 65532:65532
# In a container the loopback default is unreachable; bind all interfaces and
# rely on the mandatory bearer auth + your network policy / allowlist.
ENV RECORDER_BIND=0.0.0.0:7700
EXPOSE 7700
ENTRYPOINT ["/recorder"]
