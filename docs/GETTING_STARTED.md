# Getting Started

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

DeepSeek Infra 5.0.0 serves the React workspace through the Rust gateway. The Go launcher supervises the gateway, Go control plane and Rust worker. Use a separate data directory for each installation. [Architecture](ARCHITECTURE.md)

## Start with Docker Compose

Prepare `.env` from `.env.example` and set `DEEPSEEK_API_KEY` if you use DeepSeek as the model provider. The default Compose publishes the gateway on loopback.

```bash
cp .env.example .env
docker compose up -d --build
curl --fail http://127.0.0.1:8000/healthz
```

Open `http://127.0.0.1:8000/`. Set `AUTH_TOKEN` in `.env` or retrieve the generated local token from the data volume.

```bash
docker compose exec deepseek-infra cat /data/.auth-token
```

The gateway serves the workspace at `/`, the OpenAI-compatible API at `/v1`, MCP at `/mcp` and A2A at `/a2a`. [Deployment and native packages](DEPLOYMENT.md) · [Android APK](APK.md) · [API reference](API.md)

## Data and verification

Docker mounts the `deepseek-data` volume at `/data`. For a native host install, set `DEEPSEEK_INFRA_ROOT` to the intended writable profile. The Rust runtime owns workspace data and the Go control plane owns its SQLite state under `go-control/`. Start upgrades with a verified backup of the profile. [Managed native bootstrap](NATIVE_MANAGED_BOOTSTRAP.md)

From a source checkout, Python runs the offline evaluation and release tools.

```bash
python -m pip install -r requirements.txt -r requirements-dev.txt
python evals/runners/run_offline_eval_suite.py --include-agent --strict
python scripts/production_runtime_inventory.py --check
```

[Offline evaluations](../evals/README.md) · [Release checklist](RELEASE_CHECKLIST.md)
