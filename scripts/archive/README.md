# Archived Python compatibility reference

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

The complete legacy implementation, test suites, and fixture generators are
available at [`archive/python-oracle-v5.0.0`](https://github.com/leizd/DeepSeek-Infra/tree/archive/python-oracle-v5.0.0),
which resolves to `ebd3b5be296cc03719e2e28da290c56c6242f5e1`.

Run the archived CI on that ref to replay its original five Python jobs.

```powershell
gh workflow run ci.yml --repo leizd/DeepSeek-Infra --ref archive/python-oracle-v5.0.0
```

Those jobs check packed incremental restore, ObjectSet cache behaviour, recovery
faults, automated replica healing and failover, autonomous storage remediation,
and predictive planning. Their reports belong to the archived source revision.

Current CI requires run-bound native S3 evidence for provider I/O, worker and Go
control recovery, and two-fleet federation. It also runs the current Rust and Go
cutover verifiers against legacy data created in a pinned offline subprocess.
The report records the current source context and the legacy source revision.
The archived migration commands are [native_control_handoff.py](https://github.com/leizd/DeepSeek-Infra/blob/dcd5ebb832c292826de83fdc49228e1b3ee66085/scripts/native_control_handoff.py) and [native_mirror_handoff.py](https://github.com/leizd/DeepSeek-Infra/blob/dcd5ebb832c292826de83fdc49228e1b3ee66085/scripts/native_mirror_handoff.py).

The Go scheduler and policy tests consume the checked-in JSON golden cases.
The control shadow consumes eight cases from the frozen compatibility corpus.
The released proof validators remain available through the pinned offline
subprocess for historical typed evidence.

## Wave 3 reference snapshot

The removed FastAPI service, sidecar clients, compatibility tests, extended browser
smoke, and historical evaluation runners are available in the
[Wave 2 snapshot](https://github.com/leizd/DeepSeek-Infra/tree/dcd5ebb832c292826de83fdc49228e1b3ee66085). The maintained evaluation
runners exercise the RAG, tool policy, injection, security, and Agent corpora.
Media, skills, automation, and browser behavior are exercised by the current native
workload and platform jobs.

The cloud replay command stages the pinned verifier with an isolated profile and
uses the candidate's native binaries, frontend build, and contract fixtures.
Its log identifies the verifier and candidate revisions. The Agent process
checks materialize the candidate's tracked Go module under the replay directory
so the compiler and test overlays use the same package path. The native Docker
evidence manifest carries the real image, browser, package, full-stack workload,
and both cutover reports. The remaining historical hybrid jobs run on the
archive ref, with reports bound to that ref.

To inspect or rerun the historical Python checks, check out the pinned commit
into a separate directory.

```powershell
git worktree add --detach ../deepseek-wave2-archive dcd5ebb832c292826de83fdc49228e1b3ee66085
Set-Location ../deepseek-wave2-archive
python -m pip install -r requirements.txt -r requirements-dev.txt
```

The title, file route, and chat stream parity checks use the frozen JSON in
[compat/native-runtime/gateway-probes-v5.json](../../compat/native-runtime/gateway-probes-v5.json).
The probe checker reads the current Rust example output and reports mismatched
fields against the pinned Wave 2 expectations.
