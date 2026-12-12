# DeepSeek Infra

<!-- docs-language-switcher:start -->
[中文](README.md) / [English](README.en.md)
<!-- docs-language-switcher:end -->


![Version](https://img.shields.io/badge/version-5.0.0-blue)
![Offline Python tooling](https://img.shields.io/badge/python-3.10%2B-green)
![Coverage Gate](https://img.shields.io/badge/coverage%20gate-95%25-brightgreen)
![License](https://img.shields.io/badge/license-MIT-black)

DeepSeek Infra is a local-first Agentic AI infrastructure platform that combines an LLM gateway, persistent Agent DAG runtime, MCP-native tool hub, A2A-style agent mesh, local RAG, automation, workspace data, and end-to-end observability in one private runtime.

> **5.0.0 GA — Native Rust/Go Runtime Ownership Inversion.** All 82 production and client runtime domains are formally owned by the Rust data plane, Go control plane (`CGO_ENABLED=0`), and React/Vite frontend, with zero Python interpreter, service, or fallback in production runtime and native release bundles. Exact-head 5.0.0 GA (`v5.0.0` @ `ebd3b5be`) passed 65/65 cloud CI jobs, 6/6 platforms (including physical Android `arm64-v8a`), and fail-closed Evidence Assembly (`status: "DELIVERED"`, `blockerCount: 0`). Python remains strictly for offline compatibility verification, evals, and migration tooling. See [5.0.0 release notes](docs/releases/5.0.0.md) and [ADR-0049](docs/adr/ADR-0049-native-runtime-ownership-inversion.md).

## 5.0.0 at a glance

- All 82 production and client domains in `release/native_runtime_ownership_v1.json` are formally owned by Rust, Go (`CGO_ENABLED=0`), and React/Vite (`current_production_authority: "rust_go"`).
- Production runtimes and release bundles carry zero Python interpreter, service, or fallback; Python remains strictly for offline compatibility verification, evals, and migration tooling.
- The ownership inventory assigns 21 control domains to Go and 40 durable data stores to Rust. The release evidence covers native full-stack workloads, real MinIO provider recovery and two-fleet signed federation.

## Historical baseline 4.8.0

- Gate A was completed before Federation writes: schedule identity and long-running
  runner ownership are proven under a real process kill.
- Fleet signing keys are separate from Age and Control Authority identities.
- Peer trust is operator-pinned and explicitly rejects TOFU.
- Receiver-issued, transfer-bound grants authorize ciphertext custody without
  exposing long-lived Receiver storage credentials.
- Federated copies never reduce local copies or local failure-domain requirements.
- Existing `object-set-v1`, Receipt v4, Commit v4, FastCDC v3, randomized Age,
  Control Authority, and Evidence envelope contracts stay frozen.

See the historical [4.8.0 release notes](docs/releases/4.8.0.en.md), the
[operations runbook](docs/runbooks/SIGNED_FEDERATION_DR.md), and the
[Evidence index](docs/EVIDENCE_INDEX.md). DeepSeek and Tavily credentials stay in memory in the React application.

Historical baseline: [4.3.6](docs/releases/4.3.6.md), [4.3.7](docs/releases/4.3.7.md), [4.4.0](docs/releases/4.4.0.md), [4.4.1](docs/releases/4.4.1.md), [4.4.2](docs/releases/4.4.2.md), [4.4.3](docs/releases/4.4.3.md), [4.4.4](docs/releases/4.4.4.md), [4.4.5](docs/releases/4.4.5.md), [4.4.6](docs/releases/4.4.6.md), [4.4.7](docs/releases/4.4.7.md), [4.4.8](docs/releases/4.4.8.md), [4.4.9](docs/releases/4.4.9.md), [4.4.10](docs/releases/4.4.10.md), [4.4.11](docs/releases/4.4.11.md), [4.4.12](docs/releases/4.4.12.md), [4.4.13](docs/releases/4.4.13.md), [4.5.0](docs/releases/4.5.0.md), [4.5.1](docs/releases/4.5.1.md), [4.5.2](docs/releases/4.5.2.md), [4.5.3](docs/releases/4.5.3.md), [4.5.4](docs/releases/4.5.4.md), [4.5.5](docs/releases/4.5.5.md), [4.5.6](docs/releases/4.5.6.md), [4.5.7](docs/releases/4.5.7.md), [4.5.8](docs/releases/4.5.8.md), [4.5.9](docs/releases/4.5.9.md), [4.6.0](docs/releases/4.6.0.md), [4.6.2](docs/releases/4.6.2.md), [4.6.3](docs/releases/4.6.3.md), [4.6.4](docs/releases/4.6.4.md), [4.6.5](docs/releases/4.6.5.md), [4.6.6](docs/releases/4.6.6.md), [4.6.7](docs/releases/4.6.7.md), [4.6.8](docs/releases/4.6.8.md), [4.6.9](docs/releases/4.6.9.md), [4.7.0](docs/releases/4.7.0.md), [4.7.1](docs/releases/4.7.1.md), [4.7.2](docs/releases/4.7.2.md), [4.7.3](docs/releases/4.7.3.md), [4.7.4](docs/releases/4.7.4.md), [4.7.5](docs/releases/4.7.5.md), [4.7.6](docs/releases/4.7.6.en.md).

## Architecture

<details>
<summary><strong>中文架构图</strong></summary>

![DeepSeek Infra Chinese architecture](docs/assets/architecture.zh-CN.svg)

</details>

<details open>
<summary><strong>English architecture</strong></summary>

![DeepSeek Infra architecture overview](docs/assets/architecture.svg)

</details>

[Runtime and data ownership](docs/ARCHITECTURE.md) · [Editable Mermaid source](docs/assets/architecture.mmd)

## Quick start

```bash
cp .env.example .env
docker compose up -d --build
curl http://127.0.0.1:8000/healthz
```

Open the native workspace at `http://127.0.0.1:8000/`. Desktop and Android
startup and packaging use the native binaries. [Deployment](docs/DEPLOYMENT.md) · [Android](docs/APK.md)

The standalone MCP stack uses its own Compose file.

```bash
docker compose -f docker-compose.stateless-mcp.yml up -d
curl http://127.0.0.1:8010/healthz
```

Run the offline evaluation and tooling checks from the repository root.

```bash
python -m pip install -r requirements-dev.txt
python evals/runners/run_offline_eval_suite.py --include-agent --strict
pytest --cov --cov-fail-under=95
```

See the [archive instructions](scripts/archive/README.md) for historical Python checks.
