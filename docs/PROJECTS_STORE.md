# The projects store, read path (slice E1)

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

> The Rust gateway owns project data in the 5.0 production profile. The read and migration measurements below describe the earlier checkpoint. [Workspace](WORKSPACE.md) · [Ownership](../release/native_runtime_ownership_v1.json)


Status: **E1/E2 reads are wired into native tool dispatch; Workspace project
reads are also wired into the native public HTTP router.** This document records
the read-path migration slices (2026-09-20). At the time of those slices,
project mutation ownership, upload and deletion cleanup had not yet been cut
over; later 5.0.0 work wired project metadata writes into the native router
behind the `project_metadata_store` writer gate (see the 5.0.0 release notes
and `release/native_runtime_5_0_evidence_v1.json`).

This is the last data-layer domain, and it is split in two because the measurement
showed the two halves have very different dependencies.

| | Scope | State |
| --- | --- | --- |
| **E1** | the projects store: id validation, the `normalize_*` family, `read_project`, `public_project`, `list_projects` | **ported, byte-verified** |
| **E2** | `load_cached_file` (the file-cache read path) and the two branch wrappers `list_project_files_tool` / `read_file_chunk_tool` | **ported, byte-verified** |
| **E3** | Workspace 2.0 project, conversation, saved-item and artifact read projections plus public HTTP routes | **wired, locally verified against Python storage fixtures and a real Rust gateway process** |

## Public project reads (2026-09-20)

`deepseek-gateway::project_routes` registers these authenticated paths before the
general Go `/api/*` proxy:

- `POST /api/projects`, actions `list` and `get`;
- `GET /api/workspace/projects` and `GET /api/workspace/projects/{project_id}`;
- `GET /api/workspace/projects/{project_id}/conversations`;
- `GET /api/workspace/projects/{project_id}/saved-items`, including type/tag filters;
- `GET /api/workspace/projects/{project_id}/artifacts`.

The legacy list retains its legacy shape and numeric timestamps. Workspace 2.0
returns ISO timestamps, millisecond companions, child counts and (for details)
the normalized children. Saved items and artifacts come from their separate
JSON stores, and memories are filtered by project scope. Aggregate project
reads tolerate invalid children as the Python facade does; direct child reads
retain validation errors. Reads never persist normalized values or enter a
mutation scope. Blocking filesystem work runs outside the async executor.

`workspace_projects_oracle.py` imports the current Python implementation only in
an isolated offline harness. Its 14 storage fixtures cover 98 comparisons across
legacy lists, Workspace lists/details, conversations, saved-item filters and
artifacts. They include malformed child data, type coercion, stable ordering and
the conversation/message limits. The full-child fixture explicitly requires
nonzero file, saved-item, artifact, conversation and memory counts. This exposed
and fixed the shared Rust schema's handling of Python falsey values such as a
`False` title; source-reference booleans remain booleans.

Five additional production-router tests bring `tests/data_routes.rs` to 24 tests:
they cover envelopes, authentication, body validation and the 2,000,000-byte
limit, missing/invalid IDs, child errors, no writes, and mutation refusal in all
three runtime modes. Invalid JSON uses the stable code and message prefix;
parser-specific diagnostic text is not asserted byte-for-byte.

`workspace_projects_read_e2e.py` launches the actual Rust executable twice in
`python_disabled` mode without a Go proxy. The recorded local run passes 23
checks, including HTTP results, auth, mutation refusal, process restart, unchanged
file/directory snapshots and an unchanged executable hash. Python is only the
offline HTTP harness. Evidence is in the gitignored
`artifacts/workspace-projects-read-e2e.json` with the base HEAD, dirty-worktree
flag, executable/fixture hashes and process IDs. It is not exact-head CI proof.

Reproduce the qualification with the pinned Rust toolchain:

```powershell
python tasks/native-runtime/workspace_projects_oracle.py
Push-Location rust
cargo +1.85.0-x86_64-pc-windows-gnu test -p deepseek-policy -p deepseek-gateway
cargo +1.85.0-x86_64-pc-windows-gnu build -p deepseek-gateway --bin deepseek-gateway
Pop-Location
python tasks/native-runtime/workspace_projects_read_e2e.py --binary rust/target/debug/deepseek-gateway.exe
```

## Why the split

The two branches are small — about 45 lines together. Their dependency surface is not:

- `read_project` re-normalises **six** collection fields on every read, so the whole
  `normalize_*` family is on the critical path even for a branch that only looks at
  `documents`. That includes `normalize_skill_run`, which has **thirty fields**.
- `read_file_chunk_tool` needs `load_cached_file` from `rag/files.py`.

The good news from the measurement: `load_cached_file` is nearly self-contained —
an id-shape check, a path derivation, a JSON read, and an `lru_cache(64)` keyed on
`(file_id, mtime_ns)`. It does **not** need the RAG chunking/embedding pipeline, so
E2 is a small slice rather than the whole 1,494-line module.

## A real finding: the read path mints random ids

```python
"skillRunId": str(item.get("skillRunId") or item.get("runId") or f"run-{secrets.token_hex(8)}")
```

`normalize_skill_run` and `normalize_saved_items` generate a fresh id whenever a
stored entry has none. Since `read_project` calls them, **reading the same malformed
project twice returns different values**. Measured:

```text
read 1 -> run-d9d3e527ae4f29df
read 2 -> run-5acb6344a2c0e2bf
```

It is not persisted — `read_project` never writes back — so this is a phantom id
rather than data corruption. But it is observable through `public_project`, which is
what `list_projects` returns to the model. This port keeps the behaviour (the ids
belong to a schema the oracle owns) and takes the source through the shared
`entropy::Entropy` trait, so the probe can pin it and compare a stable value.

That is also why `Entropy` moved out of `reminders` into its own module: a *second*
user appeared, and both need the same "no weak fallback" guarantee.

## `OrderedJson` had a real bug, found here

The store records ported so far were flat, so the renderer's flaw never showed.
A project record is not flat, and the comparison exposed it: nested containers were
being written **compactly** where Python's `indent=2` indents at every level. Fixed
by converting nested values into real nodes. This mattered beyond the probe — the
memory store can hold a `source` object, so a write there would have produced
different bytes from the oracle.

The residual limit is stated rather than hidden: nested object **keys** come out
sorted, because `serde_json` here has no `preserve_order` and a nested dict's
insertion order is therefore not recoverable. An explicit order is accepted at the
top level only.

## Two error-shape details

- **`unique_strings(None)` raises.** Python does `list(values)` for a non-list, so
  `None` is a `TypeError`, not an empty result. The port reproduces that — and
  restores the `or []` guard at all six call sites, which is what makes the raise
  unreachable from the ported code, exactly as in the oracle.
- **The `TypeError` has no code.** The oracle raises a bare `TypeError` for a
  non-iterable, so there is no `AppError` code. This port's error type is
  `AppError`, so it reports `invalid_payload` — a **documented** mapping with a
  matching message, not an invented code pretending to be the oracle's. The probe
  compares the message and deliberately does not compare the code, because the
  oracle cannot produce one.

## Detail worth knowing

- `normalize_documents` **drops** a document whose `fileId` is not exactly 32
  lowercase hex characters or whose `projectId` is empty. It does not repair it.
- `_safe_int` goes through `int(str(value))`, so `"12"` is 12 but `"12.7"` and
  `"True"` fall back to the default while `"1_0"` and `"  8  "` parse.
- `public_project` slices `skillRuns`, `savedItems` and `artifacts` to 20 but leaves
  `documents` unsliced.
- `list_projects` reads every valid-named **directory**, so a directory whose name
  is not a valid project id is skipped rather than raising.

## Evidence

- Byte-level parity: **identical MD5 `787f519d69e6b4a295732891fa84777b`**, 76 keys,
  no differences — 11 id shapes, 7 name shapes, 8 document shapes, 13 `_safe_int`
  shapes, 5 `unique_strings` shapes including both raises, 9 skills shapes, 6 skill
  runs (one with all thirty fields), saved items and artifacts with their generated
  ids, 5 tolerant/malformed reads, `require_project` hit and miss, and the
  `list_projects` ordering with an invalid directory and a loose file present.
- `cargo test -p deepseek-policy` → 206 tests, all pass (no new ones yet; E1's
  verification is the probe).
- `cargo clippy -p deepseek-policy --all-targets --all-features -- -D warnings` →
  clean; `cargo fmt` applied.

## E2: the file-cache read path

`load_cached_file` turned out to be what the measurement promised — an id-shape check,
a path derivation, a JSON read and a cache — so `file_cache.rs` is small and the rest
of that 1,494-line module stays untouched.

Three details that are easy to get wrong, and were:

- **The `lru_cache(64)` only applies without a project id.** A project-scoped read
  always re-reads. The cache key is `(file_id, mtime_ns)`, which is what stops a
  changed file hitting a stale entry, and `FileCache` reproduces both the bound and the
  move-to-front-on-hit behaviour because the whole point of this migration is that a
  difference is stated rather than assumed harmless.
- **`if project_id` tests the raw value, not the stripped one.** A whitespace-only
  project id is *truthy*, so it reaches `project_file_cache_dir`'s shape check and
  fails with a 400 — it does **not** fall back to the global cache. The wrapper
  (`read_file_chunk`) strips before calling and passes `None`, so a blank id from the
  tool *does* use the global path. Two different behaviours for a blank id, one call
  apart; the probe caught my first version collapsing them.
- **`int()` here is the bare one, not the store's `_safe_int`.** So `"3.7"` and `"abc"`
  **raise** rather than falling back, a float truncates toward zero, and `"1_0"` and
  `"  8  "` parse. `python_int` is deliberately a separate function from `safe_int`,
  with the same documented mapping as the projects `TypeError`: a bare Python exception
  becomes `internal`/500 with a matching message rather than an invented code.

Also faithful: `preview` is capped at **500** in the tool projection but **1800** in
the store; `count` is the sum of the *emitted* files, so it is the count after both
caps; and `chunks[index]` that is not an object is a 404, not a skip.

## The intermittent gate failure, and the fidelity gap behind it

`mutation_gate::tests::concurrent_scopes_serialize_and_count_exactly` failed **once**
during slice E2 and passed on every other run: in isolation, ten-plus full serial runs
(214 tests each). The symptom is a thread panicking inside its scope.

It did not reproduce on demand, so rather than shrug I looked for a failure mode this
port has and the oracle does not. There was one:

**`std::sync::Mutex` poisons; Python's `threading.RLock` does not.**

`exclusive_gate` acquired `PROCESS_LOCK` with `.lock().map_err(...)?`, so once *any*
thread panicked while holding that mutex, every later acquisition in the process
returned an error — and `mutation_scope(...).unwrap()` in the test would panic with
exactly the observed shape. That is a failure mode the oracle cannot have, which makes
it a fidelity gap regardless of whether it explains this particular failure.

Fixed by **recovering** from poisoning instead of reporting it. The same reasoning
applies to `MEMORY_LOCK` and `STORE_LOCK`; those call sites already bound the whole
`LockResult` rather than unwrapping it, so they were tolerant by accident of style —
now documented as intentional, because it is load-bearing.

**This does not prove it was the cause.** Eleven subsequent full runs pass, which is
evidence, not proof, so the honest status is "narrowed, not closed". If it recurs, the
remaining candidate is the gate's `lock_exclusive` retry budget (ten attempts a second
apart, faithful to `msvcrt.LK_LOCK`, but it means the gate *errors* under sustained
contention where a plain blocking lock would wait) — in which case the fix belongs in
the test, not in the lock semantics.

## What is left (migration-period record)

At the time of the E1/E2/E3 read slices, project writes remained a separate
unfinished migration step: the native routes then returned
`501 NATIVE_PROJECTS_MUTATIONS_NOT_READY` for create/rename/delete and child
creation, including in `python_disabled` mode. Existing low-level Rust write
helpers were not sufficient to open those routes: project metadata needed an
explicit writer domain and mechanical Python denial, serialized/fenced
read-modify-write, and deletion had to handle RAG/media cleanup. Upload/extraction,
artifact preview/download and the remaining workspace APIs were also unfinished
at that checkpoint.

Current tree: `deepseek-gateway::project_routes` serves project metadata writes
(`POST /api/workspace/projects`, `PATCH`/`DELETE /api/workspace/projects/{id}`,
conversations, saved-items, artifacts) only when `project_metadata_store` is
declared and `DEEPSEEK_RUNTIME_MODE=python_disabled`; every other mode returns
`409 NATIVE_PROJECT_METADATA_WRITE_NOT_OWNED`. The 5.0.0 GA assessment in
`release/native_runtime_5_0_evidence_v1.json` is `DELIVERED` (15/15 gates, 7/7
zero-Python measurements, 0 blockers); see the [5.0.0 release notes](releases/5.0.0.md).
