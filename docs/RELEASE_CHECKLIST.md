# Release Checklist

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

Use the root `VERSION` and the candidate Git revision for every build, report and manifest. The v5.0.0 release is qualified by the committed [GA assessment](../release/native_runtime_5_0_evidence_v1.json). Evaluate later candidates against their own evidence.

## Candidate checks

1. Run `python scripts/check_release_version.py --strict-branch --require-release-note` and `python scripts/production_runtime_inventory.py --check`.
2. Run the main [CI workflow](../.github/workflows/ci.yml) for the candidate. Confirm default and Android Go coverage at 95% with race, Rust line coverage at 80%, Python offline coverage at 95%, offline evaluations, generated protocol parity, and the zero-Python Docker workload.
3. Confirm `native-s3-transport` executed the real MinIO transport, Rust and Go recovery, and two-fleet federation tests. The current workflow publishes run-bound evidence. [Native S3 transport](NATIVE_S3_TRANSPORT.md)
4. Collect the required [Rust](../.github/workflows/rust-cloud.yml), [Windows](../.github/workflows/native-windows-cloud.yml) and [Android](../.github/workflows/native-android-cloud.yml) reports for the same source revision. Include the physical `arm64-v8a` report for GA qualification. [Cloud verification](NATIVE_CLOUD_VERIFICATION.md)
5. Verify the assembled evidence and package checksums, then run strict preflight from the candidate checkout.

```powershell
$releaseRevision = git rev-parse HEAD
python scripts/preflight_release.py --ga --provenance-strict --expected-revision $releaseRevision --json
```

The evidence index describes the proof inputs and the historical release reports. [Evidence index](EVIDENCE_INDEX.md) · [Native assessment assembler](../scripts/assemble_native_5_0_evidence.py)

## Historical checklist

The following addendum records the pre-5.0 qualification process. Replay retired Python commands in the [pinned archive](../scripts/archive/README.md).

<details>
<summary>4.8.0 federation qualification</summary>

## 4.8.0 Federation qualification addendum

1. Confirm the Gate A history precedes every Federation write path: immutable
   schedule digest, terminal/running rewrite rejection, renewable schedule/wave
   leases, lease-loss fencing, and real two-process takeover with higher
   schedule/wave/action epochs and one underlying provider effect.
2. Confirm Fleet A and B use independent ROOT directories, Authority stores,
   federation roots/signers, SQLite journals, HTTP processes, storage targets,
   and long-lived storage principals. Attempt cross-auth in both directions and
   require provider denial.
3. Verify operators pinned each exact federation root fingerprint and
   provider/region/jurisdiction/siteClass metadata before activation. TOFU,
   same-Fleet identity, root collision, stale signer sequence, expired signer,
   and revoked signer must fail closed.
4. Verify signed readiness binds the complete canonical snapshot rather than only
   `riskDigest`; verify challenge nonce replay, wrong Fleet IDs, future timestamp,
   expiry, and revoked identity rejection.
5. Verify Receiver-signed ingress grants bind source/destination, transfer,
   policy, backup, object-set digest, prefix, max bytes, nonce, and expiry. Sender
   process/config/Evidence must contain no Receiver long-lived storage credential.
6. Verify same transfer ID/same digest resumes, same ID/different digest fails,
   and every partition or unknown remote outcome performs GET/reconcile before
   write retry.
7. Verify the Federation scenario uses four logical real MinIO targets A1/A2/B1/B2
   across two independent Fleet processes. The shared producer may start a fifth
   legacy target, but it must not be counted as a federated replica.
8. SIGKILL Receiver during a real component upload, restart a new PID with the
   same durable state, resume the same transfer ID, and prove exactly one Receipt
   v4/Commit v4 effect. Replay the old grant, tamper the replica attestation, and
   revoke the peer; all must fail closed.
9. Verify local `minCommittedCopies` and `minFailureDomains` are unchanged before/
   after Federation. No remote copy may authorize promotion, policy mutation,
   local pruning, or delete.
10. Run the recovery-capable production restore into an isolated workspace using
    an Age identity provisioned outside Federation. Require exact transfer/backup/
    object-set/Receipt/Commit/workspace binding and successful cleanup; confirm no
    Age private identity crosses config, HTTP, journal, or proof boundaries.
11. Download and independently validate the exact CI artifacts with the archived
    `scripts/validate_evidence_proof.py` (replay from the
    [pinned archive](../scripts/archive/README.md)):
    `federation-trust-proof-v${RELEASE_VERSION}.json`,
    `federated-replica-proof-v${RELEASE_VERSION}.json`, and
    `federated-dr-proof-v${RELEASE_VERSION}.json`. Match each report path,
    scenario, SHA-256, and byte size before Evidence Assembly.
12. Re-run frozen compatibility checks for `object-set-v1`, Receipt v4, Commit v4,
    FastCDC v3, Projection semantics, randomized Age, `control-authority-v1`,
    AuthorityCheckpoint v1, `dr-readiness-proof-v1`, the `evidence-proof-v2`
    envelope, and `predictive-planning-proof-v1`. No new Federation document may
    be represented as a storage wire revision.
13. Do not tag or call 4.8.0 release-ready from local MinIO success. Require the
    final PR head/merge SHA's Python 3.10/3.11/3.12, frontend, eval, security,
    five-MinIO producer, exact Evidence Assembly, RC readiness, and package gates.

The stateless MCP Redis volume remains operational state and is never copied directly. Preserve it explicitly, or configure the external Contributor to include a portable logical snapshot in Workspace Backup.

</details>
