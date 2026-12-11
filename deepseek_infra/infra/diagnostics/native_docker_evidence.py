"""Validate evidence from the current native image and its isolated profiles."""

from __future__ import annotations

from typing import Any

from .authority import RUST_DATA_DOMAINS


REPORTS = {
    "image": "result.json",
    "package": "native-package-bundle.json",
    "zeroInvariants": "full-stack-zero-invariants.json",
    "goCutover": "control-domain-cutover.json",
    "rustCutover": "rust-store-cutover.json",
}
ZERO_METRICS = frozenset({
    "pythonProductionHttpRequests", "pythonProductionMutations", "pythonProductionSchedulerRuns",
    "pythonProductionStorageWrites", "pythonProductionFederationSigns", "sharedDatabaseWrites", "crossLanguageCgoAllocations",
})

REQUIRED_GO_CONTROL_DOMAINS: tuple[str, ...] = (
    "action",
    "agent_run",
    "forecast",
    "grant",
    "peer",
    "policy",
    "risk",
    "scheduler_run",
    "session",
    "target",
    "transfer",
    "wave",
)
REQUIRED_PARITY_COUNTERS: tuple[str, ...] = (
    "streaming_chat_tool_loop",
    "agent_run_lifecycle",
    "mcp_jsonrpc",
    "a2a_protocol",
    "rag_reindex_and_citation",
    "gateway_skills",
    "automation_lifecycle",
    "backup_dr_drill",
    "media_lifecycle",
    "file_upload_and_reader",
    "browser_safety_refusal",
    "ssrf_policy_refusal",
)

def mapping(value: Any) -> dict[str, Any]:
    return value if isinstance(value, dict) else {}


def validate_native_docker(report: dict[str, Any], revision: str) -> list[str]:
    if report.get("schema") != "native-docker-release-evidence-v1":
        return ["invalid native Docker evidence schema"]
    reports = mapping(report.get("reports"))
    if reports.keys() != REPORTS.keys():
        return ["native Docker evidence reports missing or unexpected"]
    context = mapping(report.get("sourceContext"))
    errors: list[str] = []
    image = mapping(reports["image"])
    cases = mapping(image.get("cases"))
    if (
        image.get("sourceCommit") != revision or image.get("sourceTreeDirty") is not False or image.get("status") != "PASS"
        or image.get("runId") != context.get("workflowRunId")
        or cases.keys() != {"positive", "legacy-seed", "missing-bundle"}
        or any(mapping(case).get("status") != "PASS" for case in cases.values())
    ):
        errors.append("native image boot and refusal cases did not pass on this revision and run")
    positive = mapping(cases.get("positive"))
    browser = mapping(positive.get("browser"))
    if (
        positive.get("PythonAndNodeRuntimeExecutablesAbsent") is not True or positive.get("reactEntryAndScriptsServed") is not True
        or browser.get("rendered") is not True or browser.get("settingsInteraction") is not True or browser.get("pageErrors") != []
    ):
        errors.append("native image did not prove zero Python and a working React browser")
    package = mapping(reports["package"])
    if (
        package.get("testedRevision") != revision or package.get("sourceTreeDirty") is not False or package.get("status") != "PASS"
        or package.get("zeroPythonBundleVerified") is not True or package.get("zeroPythonArchiveVerified") is not True
        or mapping(package.get("boot")).get("booted") is not True
    ):
        errors.append("native package did not pass zero-Python bundle, archive, and boot checks")
    full_stack = mapping(reports["zeroInvariants"])
    measurements = mapping(full_stack.get("measurements"))
    if (
        full_stack.get("testedRevision") != revision or full_stack.get("sourceTreeDirty") is not False
        or full_stack.get("topologyMode") != "full_stack" or full_stack.get("authorityMode") != "python_disabled"
        or measurements.keys() != ZERO_METRICS
    ):
        errors.append("missing exact-revision full-stack zero-invariant measurements")
    for name, value in measurements.items():
        metric = mapping(value)
        operations = metric.get("workload_operations")
        samples = metric.get("samples")
        if (
            type(metric.get("value")) is not int or metric["value"] != 0
            or type(operations) is not int or operations <= 0 or type(samples) is not int or samples <= 0
            or mapping(metric.get("evidence")).get("pythonProcessesObserved") != []
        ):
            errors.append(f"native Docker invariant was not observed at zero under load: {name}")
    http_evidence = mapping(mapping(measurements.get("pythonProductionHttpRequests")).get("evidence"))
    succeeded = mapping(http_evidence.get("succeeded"))
    for counter in REQUIRED_PARITY_COUNTERS:
        count = succeeded.get(counter)
        if type(count) is not int or count <= 0:
            errors.append(f"native Docker public workload did not exercise {counter}")
    control = mapping(reports["goCutover"])
    additional = mapping(control.get("additionalControlDomains"))
    go_domains = mapping(control.get("domains")).keys() | mapping(additional.get("domains")).keys()
    if additional.get("status") != "PASS" or not set(REQUIRED_GO_CONTROL_DOMAINS) <= go_domains:
        errors.append("Go cutover domain inventory incomplete")
    rust = mapping(reports["rustCutover"])
    denials = rust.get("mechanicalDenialsVerified")
    if type(denials) is not int or denials < len(RUST_DATA_DOMAINS) or not RUST_DATA_DOMAINS <= mapping(rust.get("domains")).keys():
        errors.append("Rust cutover domain inventory or mechanical denials incomplete")
    for name, schema in (("goCutover", "native-control-domain-cutover-v1"), ("rustCutover", "native-rust-store-cutover-v1")):
        cutover = mapping(reports[name])
        witness = mapping(cutover.get("sourceContext"))
        if (
            cutover.get("schema") != schema or cutover.get("status") != "PASS"
            or witness.get("testedRevision") != revision or witness.get("sourceTreeDirty") is not False
            or str(witness.get("workflowRunId")) != str(context.get("workflowRunId"))
            or not mapping(cutover.get("domains"))
        ):
            errors.append(f"cutover verifier failed or ran on a different revision or run: {name}")
    return errors
