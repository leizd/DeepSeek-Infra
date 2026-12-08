# Handoff — DeepSeek Infra 5.0.0 GA Native Runtime & Post-Migration De-bloating (2026-12-08)

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

**Overall status: 5.0.0 GA DELIVERED (`v5.0.0` @ `ebd3b5be296cc03719e2e28da290c56c6242f5e1`).** All 82 production and client runtime domains in `release/native_runtime_ownership_v1.json` are formally owned by Rust (60), Go (21, `CGO_ENABLED=0`), and TypeScript/React (1), with `current_production_authority: "rust_go"` and zero Python in production runtimes or release artifacts.

## 1. Release & branch state

| Item | Value |
| :--- | :--- |
| Primary checkout | `D:/deepseek` |
| GA Release & Tag | [`v5.0.0`](https://github.com/leizd/DeepSeek-Infra/releases/tag/v5.0.0) @ `ebd3b5be296cc03719e2e28da290c56c6242f5e1` (merged to `main` via [PR #203](https://github.com/leizd/DeepSeek-Infra/pull/203)) |
| Post-GA closure branch | `chore/5.0-ga-closure-debloat` (checked-in `DELIVERED` evidence, PR latency gate fix, 11 obsolete workflows removed, unified docs, Python de-bloating plan) |
| Preserved workspace items | `.local/`, `ai-digest-2026-10-17.md`, `.secrets.baseline`, `tasks/native-runtime/CONTINUATION-PROMPT.md`, and `stash@{0}` on `a7ca1ce0` — **do not touch** |
| Evidence artifacts rule | Keep large downloaded CI trees outside tracked directories (only the 17 small pure JSON GA proof files totaling 111.5 KiB are committed under `release/native-runtime-evidence-5.0/ga-v5.0.0/`) |

## 2. Verified 5.0.0 GA baseline (`v5.0.0` @ `ebd3b5be`)

All 4 cloud workflows (**65/65 jobs PASS**, `0` failed, `0` skipped) plus real physical Android `arm64-v8a` device verification passed on exact commit `ebd3b5be296cc03719e2e28da290c56c6242f5e1`:

| Gate / Surface | Verified Result | Floor / Target |
| :--- | :--- | :--- |
| `ci.yml` (`47986869534`) | **51/51 PASS** (`0` fail, `0` skip) | All jobs green |
| `rust-cloud.yml` (`47986874512`) | **2/2 PASS** | Workspace checks + Rust coverage |
| `native-windows-cloud.yml` (`47986879099`) | **6/6 PASS** | Windows WebView2 + macOS `amd64` / `arm64` |
| `native-android-cloud.yml` (`47986863098`) | **6/6 PASS** | Dual-ABI zero-Python APK + API 24/26/28/30/34 emulators |
| Physical Android `arm64-v8a` (`V2505A`, Android 16 / API 36) | **PASS** (14/14 instrumentation + 5/5 app-UID custody, `zeroPythonVerified: true`) | Physical ARM64 device |
| Go default coverage | `95.049054%` | `>= 95.0%` |
| Go Android coverage (`deepseek_android,sqlite3_flock`) | `95.042761%` | `>= 95.0%` |
| Rust workspace line coverage | `81.228992%` | `>= 80.0%` |
| Python offline/compat coverage | `95.537870%` | `>= 95.0%` |
| Zero-Python production invariants | **7/7 = 0** (5 samples / 141 workload operations) | All 7 strictly `0` |
| Fail-closed Evidence Assembly (`release/native_runtime_5_0_evidence_v1.json`) | **`DELIVERED`** (`15/15` gates, `7/7` measurements, `6/6` platforms, `0` blockers) | `DELIVERED`, `0` blockers |

## 3. Post-GA cleanup completed in Step 1 (`chore/5.0-ga-closure-debloat`)

1. **GitHub Latest Release `v5.0.0`** published with attached `assembled-5.0-evidence.json` (`SHA-256: 4288a587bae45719d974f2995141af8eab682a5d42019ed4f977da5c1a51f651`) and PR #203 updated.
2. **`release/native_runtime_5_0_evidence_v1.json` promoted to `DELIVERED`**: backed by 17 content-addressed pure JSON proof files in `release/native-runtime-evidence-5.0/ga-v5.0.0/` and fail-closed `provenance.release_tag: "v5.0.0"` verification in `scripts/native_runtime_evidence.py`.
3. **`rust-sidecar-performance` PR flake fixed**: bumped `--iterations 12 -> 25` in `.github/workflows/ci.yml` and calibrated `rag_document_preparation/small` HTTP p95 budget to `1800.0us` (`~4.3x` measured CI p95 `418.7us`).
4. **CI workflow de-bloating (16 -> 5 core workflows)**: removed 11 obsolete migration/one-shot development workflows (`control-rpc-development.yml`, `native-mcp-windows-custody.yml`, `native-media-*.yml`, `native-proto-codegen-report.yml`, `stateless-mcp-*.yml`) and limited PR `test` matrix to Python `3.12` (keeping `3.10`/`3.11`/`3.12` on `push` to `main` and `workflow_dispatch`).
5. **Documentation unified**: aligned `README.md`, `README.en.md`, `docs/ARCHITECTURE.md`, `docs/releases/5.0.0.md`, `AGENTS.md`, and this handoff to 5.0.0 GA Rust/Go authority.

## 4. Next step — Step 2 Python De-bloating

Execute the staged 3-wave pruning plan documented in [docs/plans/5.0-python-debloating-plan.md](../../docs/plans/5.0-python-debloating-plan.md) to retire legacy Python production entrypoints (`launcher/`, `desktop_app.py`, `android_entry.py`, `web/`) and the 76.4k-line legacy Python `infra/workspace` backup/DR/federation stack while preserving offline `evals/`, `compat/`, and `scripts/` release tooling.

## 5. Host constraints & local verification gates (Windows 11 / PowerShell)

- **Cloud-only**: Do **not** run local Cargo builds/tests, Go `-race` tests, or Docker verification stacks on this host; dispatch the 5 core workflows (`ci.yml`, `rust-cloud.yml`, `native-windows-cloud.yml`, `native-android-cloud.yml`).
- **Local fast gates**:
  ```powershell
  ruff check .
  mypy .
  python scripts/check_release_version.py
  python scripts/native_runtime_evidence.py
  python scripts/native_runtime_contract.py --check
  python scripts/production_runtime_inventory.py --check
  python scripts/update_docs_language_nav.py --check
  python scripts/check_doc_links.py
  pytest -m "not integration and not slow" -p no:cacheprovider
  ```

## 6. Key references

| File | Purpose |
| :--- | :--- |
| `AGENTS.md` | Repo-wide 5.0 GA architectural invariants, local/cloud gates, Windows PowerShell rules |
| `release/native_runtime_ownership_v1.json` | 84-domain ownership contract (`current_production_authority: "rust_go"`, 0 production domains on Python) |
| `release/native_runtime_5_0_evidence_v1.json` | 5.0.0 GA release evidence (`DELIVERED`, 15/15 gates, 7/7 measurements, 6/6 platforms, 0 blockers) |
| `docs/plans/5.0-python-debloating-plan.md` | Dependency-verified 3-wave Python code & test pruning plan |
| `docs/releases/5.0.0.md` | Official 5.0.0 GA release notes |
