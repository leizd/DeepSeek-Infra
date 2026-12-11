"""Native runtime ownership and mechanical writer denial gates."""

from __future__ import annotations

import os
from enum import Enum


class RuntimeMode(str, Enum):
    PYTHON_AUTHORITATIVE = "python_authoritative"
    SHADOW = "shadow"
    GO_AUTHORITATIVE = "go_authoritative"
    PYTHON_DISABLED = "python_disabled"


class PythonWriterMechanicallyDeniedError(RuntimeError):
    """Raised when an unauthorized Python writer attempts to mutate a native-owned domain."""

    pass


class PythonRuntimeDisabledError(RuntimeError):
    """Raised when Python is invoked in a production topology where Python is de-authoritized."""

    pass


GO_CONTROL_DOMAINS = frozenset(
    {
        "policy",
        "policy_crud",
        "target",
        "target_registry",
        "scheduler",
        "backup_scheduler",
        "action",
        "action_journal",
        "risk",
        "risk_manager",
        "wave",
        "wave_scheduler",
        "capacity",
        "capacity_controller",
        "forecast",
        "forecast_service",
        "maintenance",
        "maintenance_window",
        "federation_peer",
        "federation_topology",
        "federation_session",
        "federation_session_handshake",
        "federation_transfer",
        "federation_transfer_broker",
        "agent_run",
        "a2a_task_lifecycle",
        "agent_dag_scheduler",
        "dr_orchestration",
        "dr_orchestrator",
    }
)


RUST_DATA_DOMAINS = frozenset(
    {
        # Both are declared in `release/native_runtime_ownership_v1.json` as python -> rust at 4.9.4,
        # and each has one write choke point in Python — `memory._save_memories_unlocked` and
        # `reminders._write_reminders` — so this set is what makes the handover mechanical rather than
        # a convention each caller has to remember. Both stores also have a *second* Python writer
        # path that runs outside any conversation (the memory tools and routes; `due_reminders`'s
        # delivery marking), which is the reason the gate is per store and not per call site.
        "memory_store",
        "reminders_store",
        # Project metadata is the project.json record, including conversation
        # snapshots and legacy bindings. Child stores retain separate ownership.
        "project_metadata_store",
        # The capability registry under `.skills/`: the custom Skill records, the custom
        # Packs, `disabled.json`, the version history and the security review/trust
        # records. Python reaches all of it through one scope per module —
        # `skills.registry.skill_store_scope()` — which is what makes this gate per store
        # rather than per call site. The run log, the catalog and the eval-case file sit
        # in the same directory as child stores and keep their own ownership.
        "skills_store",
        # The sealed frontend replica mirror under `.backup-mirror/`: immutable generation
        # directories plus the `HEAD.json` pointer. `backup_mirror.put_frontend_mirror` is the
        # only Python path that creates a generation, moves HEAD, drops the legacy 4.4.4
        # files or prunes an old generation, so gating the store there covers every writer.
        # The scheduler only *reads* it (`backup_scheduled` → `mirror_files`), which stays
        # allowed: this gate denies mutations, not reads.
        "frontend_mirror_store",
        "observability_trace_store",
        "generated_files_store",
        "media_library_store",
        # The S0 prerequisite declarations: the workspace backup, restore, DR and
        # resilience stores. Each is declared in
        # `release/native_runtime_ownership_v1.json` as python -> rust at 4.9.4 with
        # its `storePath` and `writerEntryPoints`, so the S0 cutover tooling and the
        # ported Rust store readers share one machine-readable description.
        #
        # These are declared now and gated now, before any of them is ported. That
        # order is deliberate: the declarations are what make the later ports
        # mechanical, and a store that is already gated cannot be lost to a stray
        # Python writer during the transition. Today they are inert in production
        # because the gate only fires under `PYTHON_DISABLED`; the reason for
        # declaring them early is to start from the ownership contract rather than
        # from the port.
        "backup_catalog_store",
        "backup_index_store",
        "backup_spool_store",
        "backup_dr_ledger_store",
        "restore_staging_store",
        "backup_replication_store",
        "backup_retirement_store",
        "backup_drain_store",
        "backup_run_plan_store",
        "backup_component_cache_store",
        "backup_write_continuity_store",
        "backup_retention_store",
        "authority_retention_store",
        "resilience_scheduler_store",
        "resilience_capacity_store",
        # Auxiliary runtime stores written by deepseek-gateway under python_disabled and
        # mechanically fenced in Python: automation definitions/runs/state (.automation/),
        # semantic cache SQLite (.semantic-cache/), request queue SQLite (.request-queue/),
        # scheduler dead-letter queue (.scheduler/), daily spend ledger (.budget/), and
        # append-only tool/external-MCP audit log (.tool-audit/).
        "automation_store",
        "semantic_cache_store",
        "request_queue_store",
        "scheduler_dlq_store",
        "budget_ledger_store",
        "tool_audit_store",
        # Extracted upload cache (.file-cache/), web search & URL-fetch cache (.search-cache/),
        # local vector/BM25 SQLite index (.local-rag/), and isolated browser audit/downloads/
        # profile state (.browser-audit/, .browser-downloads/, .browser-profiles/).
        "file_cache_store",
        "search_cache_store",
        "local_rag_store",
        "browser_state_store",
        # Resilience runtime durable stores: SLO ledger (.resilience-slo/), risk observation
        # ledger (.resilience-risk/), action journal (.resilience-journal/), wave orchestration
        # (.resilience-waves/), autonomous action policy (.resilience-policy/), price catalog
        # (.resilience-cost/), and placement optimizer outcomes (.resilience-optimizer/).
        "resilience_slo_store",
        "resilience_risk_store",
        "resilience_journal_store",
        "resilience_wave_store",
        "resilience_policy_store",
        "resilience_cost_store",
        "resilience_optimizer_store",
    }
)


def get_runtime_mode() -> RuntimeMode:
    mode_str = os.environ.get("DEEPSEEK_RUNTIME_MODE", "").strip().lower()
    if mode_str == "python_disabled":
        return RuntimeMode.PYTHON_DISABLED
    if mode_str == "go_authoritative" or os.environ.get("DEEPSEEK_GO_CONTROL", "").strip() == "1":
        return RuntimeMode.GO_AUTHORITATIVE
    if mode_str == "shadow":
        return RuntimeMode.SHADOW
    return RuntimeMode.PYTHON_AUTHORITATIVE


def assert_python_writer_allowed(domain: str) -> None:
    """Mechanically deny Python writers for native-owned domains.

    Two planes, and deliberately **different** mode conditions:

    - **Go control domains** are denied once Go is authoritative (`GO_AUTHORITATIVE`) or Python is
      disabled, matching ADR-0049's staging, which hands over the control plane first ("4.9.3 makes
      Go control domains authoritative one at a time").
    - **Rust data domains** are denied only once Python is disabled
      (`PYTHON_DISABLED`, "4.9.4 disables Python production authority"). Denying them under
      `GO_AUTHORITATIVE` would be wrong in the other direction: that mode says nothing about the
      *data* plane, and during 4.9.3 the data plane can still be Python's.

    That asymmetry is the point. ADR-0049's rule is "a cutover gate that has not passed leaves the
    prior owner authoritative; it does not permit dual writers" — so a domain is denied in exactly
    the mode that means its owner has changed, and not before.
    """
    mode = get_runtime_mode()
    lowered = domain.lower()
    if mode == RuntimeMode.GO_AUTHORITATIVE and lowered in GO_CONTROL_DOMAINS:
        raise PythonWriterMechanicallyDeniedError(
            f"Domain {domain!r} write mutation is mechanically denied in Python: "
            f"Go control plane is authoritative (mode={mode.value})"
        )
    if mode == RuntimeMode.PYTHON_DISABLED and lowered in GO_CONTROL_DOMAINS | RUST_DATA_DOMAINS:
        plane = "Rust data plane" if lowered in RUST_DATA_DOMAINS else "Go control plane"
        raise PythonWriterMechanicallyDeniedError(
            f"Domain {domain!r} write mutation is mechanically denied in Python: "
            f"{plane} is authoritative (mode={mode.value})"
        )


def assert_production_python_allowed() -> None:
    """Verify that Python production execution is allowed or explicitly opted into legacy rollback."""
    mode = get_runtime_mode()
    if mode == RuntimeMode.PYTHON_DISABLED:
        if os.environ.get("DEEPSEEK_LEGACY_PYTHON", "").strip() != "1":
            raise PythonRuntimeDisabledError(
                "Python production server is de-authoritized in Native Rust+Go topology. "
                "Set DEEPSEEK_LEGACY_PYTHON=1 to enable explicit emergency rollback."
            )
