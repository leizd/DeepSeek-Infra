# Archived Python backup and federation reference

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
The working-tree migration commands are
[`native_control_handoff.py`](../native_control_handoff.py) and
[`native_mirror_handoff.py`](../native_mirror_handoff.py).

The Go scheduler and policy tests consume the checked-in JSON golden cases.
The control shadow consumes eight cases from the frozen compatibility corpus.
The released proof validators remain available through the pinned offline
subprocess for historical typed evidence.
