FROM node:24-bookworm-slim AS frontend-builder

WORKDIR /build/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend ./
RUN npm run build
RUN test -f /build/static/ui/index.html

FROM rust:1.85-bookworm AS builder

WORKDIR /app
COPY rust ./rust
COPY proto ./proto
# `deepseek-policy`'s skills catalog embeds the release version with
# `include_str!("../../../../../VERSION")`, which resolves from
# `crates/deepseek-policy/src/skills/` to `/app/VERSION`. Copying the file by name keeps the root
# `VERSION` the single source of truth and keeps this build context as narrow as the two lines
# above; without it the whole workspace compiles and then the last crate fails to read it.
COPY VERSION ./VERSION
# Compile-time inputs of the bundled-resource workspace regression.
COPY skills/builtin/study_tutor.json ./skills/builtin/study_tutor.json
COPY skills/packs/study.json ./skills/packs/study.json
COPY evals/golden/skills/skill_eval_cases.jsonl ./evals/golden/skills/skill_eval_cases.jsonl

RUN cargo build \
    --locked \
    --manifest-path rust/Cargo.toml \
    --release \
    -p deepseek-gateway \
    -p deepseek-worker \
    -p deepseek-browser

FROM debian:bookworm-slim AS runtime

ARG VCS_REF=unknown
LABEL org.opencontainers.image.version="5.0.0" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.description="DeepSeek Infra native Rust runtime binaries"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home deepseek

WORKDIR /app

FROM runtime AS worker

LABEL org.opencontainers.image.title="DeepSeek Infra Rust Worker"

COPY --from=builder \
    /app/rust/target/release/deepseek-worker \
    /usr/local/bin/deepseek-worker
COPY --from=builder \
    /app/rust/target/release/deepseek-control-signer-init \
    /usr/local/bin/deepseek-control-signer-init
COPY --from=builder \
    /app/rust/target/release/deepseek-federation-node \
    /usr/local/bin/deepseek-federation-node

ENV DEEPSEEK_WORKER_LISTEN=127.0.0.1:50052

USER deepseek

CMD ["deepseek-worker"]

FROM runtime AS gateway

LABEL org.opencontainers.image.title="DeepSeek Infra Rust Gateway"

COPY --from=builder \
    /app/rust/target/release/deepseek-gateway \
    /usr/local/bin/deepseek-gateway
COPY static ./static
COPY skills /app/bundle/skills
COPY evals/golden/skills/skill_eval_cases.jsonl /app/bundle/evals/golden/skills/skill_eval_cases.jsonl
COPY --from=frontend-builder /build/static/ui ./static/ui
RUN test -f /app/static/ui/index.html \
    && mkdir -p /data \
    && chown deepseek:deepseek /data

ENV GATEWAY_BIND_ADDR=0.0.0.0:8787 \
    DEEPSEEK_INFRA_STATIC_DIR=/app/static \
    DEEPSEEK_INFRA_ROOT=/data \
    DEEPSEEK_INFRA_BUNDLE_ROOT=/app/bundle \
    DEEPSEEK_RUNTIME_MODE=python_disabled

USER deepseek

VOLUME ["/data"]

EXPOSE 8787

HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=5 \
    CMD ["curl", "--fail", "--silent", "--show-error", "http://127.0.0.1:8787/healthz"]

CMD ["deepseek-gateway"]

# The browser engine is its own image on purpose (ADR-0050): it carries a Chromium and
# the shared libraries a browser needs, which the gateway and worker stages must not.
# Opt-in by deployment — a sidecar that is absent is the static controller, not a
# failure.
FROM debian:bookworm-slim AS browser-runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates chromium \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home deepseek

WORKDIR /app

FROM browser-runtime AS browser

LABEL org.opencontainers.image.title="DeepSeek Infra Browser Engine"
LABEL org.opencontainers.image.description="DeepSeek Infra CDP browser engine sidecar"

COPY --from=builder \
    /app/rust/target/release/deepseek-browser \
    /usr/local/bin/deepseek-browser

# Loopback only: the gateway reaches this process on the compose network, and the
# engine refuses to bind anywhere else.
ENV DEEPSEEK_BROWSER_ENGINE_LISTEN=127.0.0.1:50053 \
    DEEPSEEK_BROWSER_CHROMIUM=/usr/bin/chromium \
    DEEPSEEK_BROWSER_PROFILE_ROOT=/data/browser-profiles \
    DEEPSEEK_BROWSER_DOWNLOAD_ROOT=/data/browser-downloads

# Chromium keeps its sandbox by default. A container without user namespaces has to
# opt out with DEEPSEEK_BROWSER_NO_SANDBOX=1, which is a deliberate operator decision
# rather than an image default: see ADR-0050's open review item.
USER deepseek

CMD ["deepseek-browser"]

