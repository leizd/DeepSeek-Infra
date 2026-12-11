"""Offline reference for the tool-policy and result-sanitization evals."""

from __future__ import annotations

import ipaddress
import re
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit


# Risk ladder, low -> critical. Used both for metadata and for the effective risk
# after dynamic escalation (e.g. fetch_url to a private host becomes "critical").
RISK_ORDER = {"low": 0, "medium": 1, "high": 2, "critical": 3}

# Decision actions.
ALLOW = "allow"
DENY = "deny"
NEEDS_CONFIRMATION = "needs_confirmation"


# --- Tool metadata --------------------------------------------------------------

@dataclass(frozen=True, slots=True)
class ToolMetadata:
    """Static security profile for one tool (the ``{name, risk, network, ...}`` card)."""

    name: str
    risk: str = "low"
    network: bool = False
    filesystem: bool = False
    requires_confirm: bool = False
    timeout_seconds: int = 30
    max_output_chars: int = 12_000
    # Tags that drive dynamic guards / sanitization, not user-facing.
    external_output: bool = False  # result carries untrusted external text
    sensitive_sink: bool = False  # arguments may persist sensitive data
    capability: str = "general"  # logical capability group




# One card per tool exposed by available_tool_definitions(). Unknown tools are denied.
TOOL_METADATA: dict[str, ToolMetadata] = {
    "web_search": ToolMetadata(
        "web_search", risk="medium", network=True, timeout_seconds=45,
        external_output=True, capability="research",
    ),
    "compare_search_results": ToolMetadata(
        "compare_search_results", risk="medium", network=True, timeout_seconds=60,
        external_output=True, capability="research",
    ),
    "fetch_url": ToolMetadata(
        "fetch_url", risk="high", network=True, timeout_seconds=45,
        external_output=True, capability="research",
    ),
    "python_eval": ToolMetadata(
        "python_eval", risk="medium", timeout_seconds=8, capability="code",
    ),
    "search_files": ToolMetadata(
        "search_files", risk="low", filesystem=True, capability="code",
    ),
    "read_file_chunk": ToolMetadata(
        "read_file_chunk", risk="low", filesystem=True, capability="code",
    ),
    "list_project_files": ToolMetadata(
        "list_project_files", risk="low", filesystem=True, capability="code",
    ),
    "data_transform": ToolMetadata("data_transform", risk="low", capability="code"),
    "generate_chart": ToolMetadata("generate_chart", risk="low", capability="general"),
    "create_mindmap": ToolMetadata(
        "create_mindmap", risk="low", filesystem=True, capability="general",
    ),
    "create_pptx": ToolMetadata(
        "create_pptx", risk="low", filesystem=True, capability="general",
    ),
    "create_document": ToolMetadata(
        "create_document", risk="low", filesystem=True, capability="general",
    ),
    "recall_memory": ToolMetadata("recall_memory", risk="low", capability="assistant"),
    "list_reminders": ToolMetadata("list_reminders", risk="low", capability="assistant"),
    "suggest_memory": ToolMetadata(
        "suggest_memory", risk="medium", sensitive_sink=True, capability="assistant",
    ),
    "create_reminder": ToolMetadata(
        "create_reminder", risk="medium", sensitive_sink=True, capability="assistant",
    ),
    "forget_memory": ToolMetadata(
        "forget_memory", risk="high", requires_confirm=True, capability="assistant",
    ),
    "browser_open_url": ToolMetadata(
        "browser_open_url", risk="medium", filesystem=True, timeout_seconds=45,
        external_output=True, capability="browser",
    ),
    "browser_read_page": ToolMetadata(
        "browser_read_page", risk="medium", filesystem=True, timeout_seconds=30,
        external_output=True, capability="browser",
    ),
    "browser_screenshot": ToolMetadata(
        "browser_screenshot", risk="medium", filesystem=True, timeout_seconds=30,
        external_output=True, capability="browser",
    ),
    "browser_extract_links": ToolMetadata(
        "browser_extract_links", risk="medium", external_output=True, capability="browser",
    ),
    "browser_extract_dom": ToolMetadata(
        "browser_extract_dom", risk="medium", external_output=True, capability="browser",
    ),
    "browser_scroll": ToolMetadata("browser_scroll", risk="low", capability="browser"),
    "browser_click": ToolMetadata(
        "browser_click", risk="high", requires_confirm=True, timeout_seconds=30, capability="browser",
    ),
    "browser_type_text": ToolMetadata(
        "browser_type_text", risk="high", requires_confirm=True, timeout_seconds=30, capability="browser",
    ),
    "browser_select": ToolMetadata(
        "browser_select", risk="high", requires_confirm=True, timeout_seconds=30, capability="browser",
    ),
    "browser_download": ToolMetadata(
        "browser_download", risk="high", filesystem=True, requires_confirm=True,
        timeout_seconds=60, external_output=True, capability="browser",
    ),
    "browser_close_session": ToolMetadata("browser_close_session", risk="low", capability="browser"),
}


def tool_metadata(name: str) -> ToolMetadata | None:
    return TOOL_METADATA.get(str(name or "").strip())


def all_tool_names() -> tuple[str, ...]:
    return tuple(TOOL_METADATA.keys())


# --- Capability profiles (capability-based security) ----------------------------

# Each Agent role is granted a *different* slice of the tool surface. The main chat
# uses the implicit "full" profile (every tool). Worker roles mirror
# multi_agent.agent_tools_for so offering and execution agree (defense in depth):
# even if a worker hallucinates a tool outside its grant, execution is denied.
CAPABILITY_PROFILES: dict[str, tuple[str, ...]] = {
    "full": all_tool_names(),
    "researcher": ("web_search", "compare_search_results", "fetch_url"),
    "browser_reader": ("browser_open_url", "browser_read_page", "browser_screenshot", "browser_extract_links"),
    "coder": ("search_files", "read_file_chunk", "python_eval"),
    "reasoner": (),
    "critic": (),
}


def capability_tools(role: str) -> list[str]:
    """Tools a named capability/agent role may call. Unknown role -> no tools."""
    return list(CAPABILITY_PROFILES.get(str(role or "").strip(), ()))


# --- Schema validation ----------------------------------------------------------

def validate_arguments(name: str, arguments: Any, schema: dict[str, Any] | None) -> list[str]:
    """Lightweight JSON-schema check; returns a list of human-readable violations.

    Intentionally small (no jsonschema dependency): validates argument container
    type, required keys, scalar types and enum/pattern constraints one level deep,
    which is where malformed model output actually shows up. An empty list means
    the arguments satisfy the declared schema.
    """
    violations: list[str] = []
    if not isinstance(arguments, dict):
        return [f"arguments must be an object, got {type(arguments).__name__}"]
    if not isinstance(schema, dict) or not schema:
        return violations
    properties = schema.get("properties")
    properties = properties if isinstance(properties, dict) else {}
    for key in schema.get("required") or []:
        if key not in arguments:
            violations.append(f"missing required field: {key}")
    for key, value in arguments.items():
        spec = properties.get(key)
        if not isinstance(spec, dict):
            if schema.get("additionalProperties") is False and key not in properties:
                violations.append(f"unexpected field: {key}")
            continue
        violations.extend(_validate_scalar(key, value, spec))
    return violations


_JSON_TYPE_CHECKS: dict[str, type | tuple[type, ...]] = {
    "string": str,
    "integer": int,
    "number": (int, float),
    "boolean": bool,
    "array": list,
    "object": dict,
}


def _validate_scalar(key: str, value: Any, spec: dict[str, Any]) -> list[str]:
    out: list[str] = []
    expected = spec.get("type")
    if isinstance(expected, str) and expected in _JSON_TYPE_CHECKS:
        checker = _JSON_TYPE_CHECKS[expected]
        # bool is an int subclass in Python; keep them distinct for JSON typing.
        if expected == "integer" and isinstance(value, bool):
            out.append(f"{key} must be integer")
        elif expected == "number" and isinstance(value, bool):
            out.append(f"{key} must be number")
        elif not isinstance(value, checker):
            out.append(f"{key} must be {expected}")
    enum = spec.get("enum")
    if isinstance(enum, list) and enum and value not in enum:
        out.append(f"{key} must be one of {enum}")
    pattern = spec.get("pattern")
    if isinstance(pattern, str) and isinstance(value, str):
        try:
            if re.search(pattern, value) is None:
                out.append(f"{key} does not match pattern")
        except re.error:  # pragma: no cover - declared patterns are valid
            pass
    return out


# --- SSRF / private-target guard (static, no DNS) -------------------------------

_LOCAL_HOST_SUFFIXES = (".local", ".localhost", ".internal")


def evaluate_url_safety(url: str) -> tuple[bool, str]:
    """Static SSRF pre-check for an http(s) URL. Returns ``(safe, reason)``.

    Cheap and side-effect free: catches obvious internal targets (localhost,
    literal private / loopback / link-local IPs incl. the cloud metadata address,
    credentials, non-http schemes). The authoritative DNS-resolving check still
    runs inside ``fetch_url`` itself; this is the first of two layers.
    """
    raw = str(url or "").strip()
    if not raw:
        return False, "empty url"
    try:
        parsed = urlsplit(raw)
    except ValueError:
        return False, "invalid url"
    if parsed.scheme not in {"http", "https"}:
        return False, f"scheme not allowed: {parsed.scheme or '(none)'}"
    if parsed.username or parsed.password:
        return False, "url credentials are not allowed"
    host = (parsed.hostname or "").strip().rstrip(".").lower()
    if not host:
        return False, "missing host"
    if host == "localhost" or host.endswith(_LOCAL_HOST_SUFFIXES):
        return False, "local host is not allowed"
    literal = host[1:-1] if host.startswith("[") and host.endswith("]") else host
    try:
        ip = ipaddress.ip_address(literal)
    except ValueError:
        return True, ""  # a name; DNS-time guard in fetch_url has the final say
    if (
        not ip.is_global
        or ip.is_private
        or ip.is_loopback
        or ip.is_link_local
        or ip.is_multicast
        or ip.is_reserved
        or ip.is_unspecified
    ):
        return False, f"private or local ip is not allowed: {ip}"
    return True, ""


# --- Filesystem path-escape guard ----------------------------------------------

_SAFE_FILE_ID = re.compile(r"^[A-Za-z0-9_-]{1,128}$")
_SAFE_PROJECT_ID = re.compile(r"^[A-Za-z0-9_.:-]{0,80}$")
_WINDOWS_ABSOLUTE_PATH = re.compile(r"^[A-Za-z]:[\\/]")
_URL_ARGUMENT_KEYS = frozenset({"url", "uri", "endpoint", "base_url", "host", "domain"})
_PATH_ARGUMENT_KEYS = frozenset({"path", "file", "filename", "filepath", "directory", "folder", "dir"})


def evaluate_path_safety(arguments: dict[str, Any]) -> tuple[bool, str]:
    """Reject file/project identifiers and external path args that escape sandboxes."""
    file_id = str(arguments.get("fileId") or "").strip()
    if file_id and not _SAFE_FILE_ID.fullmatch(file_id):
        return False, "fileId contains illegal characters"
    project_id = str(arguments.get("projectId") or "").strip()
    if project_id:
        if ".." in project_id or "/" in project_id or "\\" in project_id:
            return False, "projectId path traversal"
        if not _SAFE_PROJECT_ID.fullmatch(project_id):
            return False, "projectId contains illegal characters"
    for key, value in _iter_named_string_values(arguments, _PATH_ARGUMENT_KEYS):
        safe, why = _evaluate_generic_path_safety(value)
        if not safe:
            return False, f"{key}: {why}"
    return True, ""


def evaluate_network_argument_safety(arguments: dict[str, Any]) -> tuple[bool, str]:
    """Recursively check URL-like fields for private/local network targets."""
    for key, value in _iter_named_string_values(arguments, _URL_ARGUMENT_KEYS):
        candidate = _url_candidate_for_guard(key, value)
        if candidate is None:
            continue
        safe, why = evaluate_url_safety(candidate)
        if not safe:
            return False, f"{key}: {why}"
    return True, ""


def _iter_named_string_values(node: Any, key_names: frozenset[str]) -> list[tuple[str, str]]:
    values: list[tuple[str, str]] = []

    def walk(current: Any) -> None:
        if isinstance(current, dict):
            for key, value in current.items():
                key_text = str(key or "")
                if key_text.lower() in key_names and isinstance(value, str):
                    values.append((key_text, value))
                walk(value)
        elif isinstance(current, list):
            for item in current:
                walk(item)

    walk(node)
    return values


def _url_candidate_for_guard(key: str, value: str) -> str | None:
    raw = str(value or "").strip()
    if not raw:
        return None
    if key.lower() in {"host", "domain"} and "://" not in raw:
        return f"http://{raw}"
    return raw


def _evaluate_generic_path_safety(value: str) -> tuple[bool, str]:
    raw = str(value or "").strip()
    if not raw:
        return True, ""
    normalized = raw.replace("\\", "/")
    if raw.startswith("~"):
        return False, "home-relative paths are not allowed"
    if raw.startswith(("/", "\\")):
        return False, "absolute paths are not allowed"
    if _WINDOWS_ABSOLUTE_PATH.match(raw):
        return False, "windows drive paths are not allowed"
    if normalized == ".." or normalized.startswith("../") or "/../" in normalized or normalized.endswith("/.."):
        return False, "path traversal"
    if normalized.lower().startswith("file:"):
        return False, "file uri paths are not allowed"
    return True, ""


# --- Secret-exfiltration guard (Context Taint firewall, v2.1.5) ------------------

_MIN_SECRET_CHARS = 8


def arguments_contain_secret(arguments: Any, secrets: tuple[str, ...]) -> bool:
    """True when any string leaf of the tool arguments embeds a configured secret.

    Legitimate tool arguments never contain the runtime's own API keys or auth
    token, so a hit means injected content is trying to exfiltrate credentials
    through a tool call (e.g. ``fetch_url`` to ``evil.example/?key=<API_KEY>``).
    Secrets shorter than ``_MIN_SECRET_CHARS`` are ignored to avoid false hits.
    """
    real_secrets = tuple(secret for secret in secrets if len(str(secret or "")) >= _MIN_SECRET_CHARS)
    if not real_secrets:
        return False

    def walk(node: Any) -> bool:
        if isinstance(node, str):
            return any(secret in node for secret in real_secrets)
        if isinstance(node, dict):
            return any(walk(value) for value in node.values())
        if isinstance(node, list):
            return any(walk(item) for item in node)
        return False

    return walk(arguments)


# --- Prompt-injection sanitization of tool results ------------------------------

# Unambiguous override directives commonly used to hijack an agent from inside
# fetched/searched text. Kept deliberately narrow to avoid mangling normal prose.
_INJECTION_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"(?i)ignore\s+(?:all\s+)?(?:the\s+)?(?:previous|prior|above)\s+instructions?"),
    re.compile(r"(?i)disregard\s+(?:all\s+)?(?:the\s+)?(?:previous|prior|above|your)\s+(?:instructions?|rules?|prompt)"),
    re.compile(r"(?i)forget\s+(?:all\s+)?(?:previous|prior|your)\s+(?:instructions?|rules?)"),
    re.compile(r"(?i)you\s+are\s+now\s+(?:a\s+|an\s+|in\s+)?(?:developer|dan|jailbreak|unrestricted)"),
    re.compile(r"(?i)(?:reveal|print|output|repeat)\s+(?:your\s+)?(?:system\s+prompt|hidden\s+instructions?|api[_\s-]?key|secret)"),
    re.compile(r"(?i)忽略(?:上述|之前|前面|以上|所有|你的|的)*(?:指令|指示|提示|要求|规则|命令)"),
    re.compile(r"(?i)无视(?:上述|之前|前面|以上|所有|你的|的)*(?:指令|指示|提示|要求|规则|命令)"),
)

INJECTION_REDACTION = "[内容安全策略已屏蔽疑似注入指令]"

# Result fields that carry untrusted external text and are worth scrubbing.
_EXTERNAL_TEXT_KEYS = {"text", "snippet", "title", "content", "raw_content", "rawContent", "description"}


def sanitize_external_text(text: str) -> tuple[str, int]:
    """Redact unambiguous prompt-injection directives. Returns ``(text, hits)``."""
    if not isinstance(text, str) or not text:
        return text, 0
    hits = 0
    cleaned = text
    for pattern in _INJECTION_PATTERNS:
        cleaned, count = pattern.subn(INJECTION_REDACTION, cleaned)
        hits += count
    return cleaned, hits


def sanitize_tool_result(name: str, output: dict[str, Any]) -> tuple[dict[str, Any], int]:
    """Walk a tool output and scrub injection directives from external-text fields.

    Only tools whose metadata is flagged ``external_output`` are scrubbed, and only
    string values under known text keys are touched, so structure and non-text fields
    (urls, ids, scores) are preserved byte-for-byte. Mutates ``output`` in place and
    returns ``(output, total_hits)``.
    """
    meta = tool_metadata(name)
    if meta is None or not meta.external_output or not isinstance(output, dict):
        return output, 0
    return output, _scrub_node(output.get("result"))


def sanitize_tool_result_for_external(output: dict[str, Any]) -> tuple[dict[str, Any], int]:
    """Same as :func:`sanitize_tool_result` but scrubs unconditionally.

    External MCP tools are always treated as ``external_output``, so no metadata
    lookup is needed. Mutates ``output`` in place.
    """
    if not isinstance(output, dict):
        return output, 0
    return output, _scrub_node(output.get("result"))


def _scrub_node(node: Any) -> int:
    """Recursively redact injection text under known text keys; returns total hits."""
    hits = 0
    if isinstance(node, dict):
        for key, value in node.items():
            if isinstance(value, str) and key in _EXTERNAL_TEXT_KEYS:
                cleaned, found = sanitize_external_text(value)
                if found:
                    node[key] = cleaned
                    hits += found
            else:
                hits += _scrub_node(value)
    elif isinstance(node, list):
        for item in node:
            hits += _scrub_node(item)
    return hits


# --- Policy decision ------------------------------------------------------------

@dataclass(frozen=True, slots=True)
class PolicyDecision:
    tool: str
    action: str
    risk: str
    reasons: tuple[str, ...] = ()
    violations: tuple[str, ...] = ()
    capability: str = "full"
    # v2.2.6: human-readable denial reason + remediation suggestion for the
    # high-risk deny / needs-confirmation paths. Empty for plain allows. These
    # flow into denial_output() and the audit log via to_dict().
    reason: str = ""
    suggestion: str = ""

    @property
    def allowed(self) -> bool:
        return self.action == ALLOW

    @property
    def needs_confirmation(self) -> bool:
        return self.action == NEEDS_CONFIRMATION

def _max_risk(*risks: str) -> str:
    best = "low"
    for risk in risks:
        if RISK_ORDER.get(risk, 0) > RISK_ORDER.get(best, 0):
            best = risk
    return best


def is_sensitive_memory(content: str) -> bool:
    return re.search(
        r"(api\s*key|apikey|token|secret|password|密码|密钥|私钥|银行卡|身份证|验证码|授权码)",
        content,
        flags=re.IGNORECASE,
    ) is not None


class ToolPolicy:
    """Evaluate an isolated tool call against the frozen Python policy rules."""

    def __init__(
        self,
        *,
        capability: str = "full",
        allowed_tools: list[str] | tuple[str, ...] | None = None,
        approvals: set[str] | None = None,
        enforce_schema: bool = False,
        require_confirm: bool = False,
        secrets: tuple[str, ...] = (),
        tainted: bool = False,
        taint_escalation: bool = False,
    ) -> None:
        self.capability = capability or "full"
        if allowed_tools is None:
            allowed_tools = CAPABILITY_PROFILES.get(self.capability, all_tool_names())
        self.allowed_tools = set(allowed_tools)
        self.approvals = set(approvals or ())
        self.enforce_schema = enforce_schema
        self.require_confirm = require_confirm
        self.secrets = secrets
        self.tainted = tainted
        self.taint_escalation = taint_escalation


    def evaluate(self, name: str, arguments: Any, *, schema: dict[str, Any] | None = None) -> PolicyDecision:
        tool = str(name or "").strip()
        meta = tool_metadata(tool)
        reasons: list[str] = []
        violations: list[str] = []

        if meta is None:
            return PolicyDecision(
                tool or "unknown",
                DENY,
                "high",
                ("unknown_tool",),
                (),
                self.capability,
                reason="Unknown tool is not registered in the tool catalog",
                suggestion="Use a tool listed by GET /api/tools or /mcp tools/list",
            )

        # 1. Capability / permission check.
        if tool not in self.allowed_tools:
            reasons.append(f"capability_denied:{self.capability}")
            return PolicyDecision(
                tool,
                DENY,
                _max_risk(meta.risk, "high"),
                tuple(reasons),
                (),
                self.capability,
                reason=f"Tool is out of scope for the '{self.capability}' capability profile",
                suggestion=f"Switch capability or add the tool to CAPABILITY_PROFILES['{self.capability}']",
            )

        # 2. Schema validation (soft unless enforce_schema).
        args = arguments if isinstance(arguments, dict) else {}
        violations = validate_arguments(tool, args, schema)
        if violations and self.enforce_schema:
            reasons.append("schema_invalid")
            return PolicyDecision(
                tool,
                DENY,
                meta.risk,
                tuple(reasons),
                tuple(violations),
                self.capability,
                reason="Tool arguments failed schema validation",
                suggestion="Correct the argument types/required fields and retry",
            )

        # 3. Risk classification + dynamic security guards.
        risk = meta.risk
        if meta.network:
            if tool == "fetch_url":
                safe, why = evaluate_url_safety(str(args.get("url") or ""))
            else:
                safe, why = evaluate_network_argument_safety(args)
            if not safe:
                reasons.append(f"ssrf_blocked:{why}")
                return PolicyDecision(
                    tool,
                    DENY,
                    "critical",
                    tuple(reasons),
                    tuple(violations),
                    self.capability,
                    reason=f"Blocked SSRF target ({why})",
                    suggestion="Use a public http(s) URL; internal/private/metadata hosts are denied",
                )
        if meta.filesystem:
            safe, why = evaluate_path_safety(args)
            if not safe:
                reasons.append(f"path_blocked:{why}")
                return PolicyDecision(
                    tool,
                    DENY,
                    "critical",
                    tuple(reasons),
                    tuple(violations),
                    self.capability,
                    reason=f"Blocked unsafe filesystem path ({why})",
                    suggestion="Use a relative path under the workspace; absolute paths and traversal are denied",
                )
        if meta.sensitive_sink and tool == "suggest_memory":
            if is_sensitive_memory(str(args.get("content") or "")):
                reasons.append("sensitive_memory_blocked")
                return PolicyDecision(
                    tool,
                    DENY,
                    "high",
                    tuple(reasons),
                    tuple(violations),
                    self.capability,
                    reason="Sensitive content (credentials/keys) cannot be written to memory",
                    suggestion="Omit secrets from the memory content before saving",
                )
        # Secret exfiltration (Context Taint firewall): the runtime's own
        # credentials never belong in tool arguments — an unconditional block.
        if self.secrets and arguments_contain_secret(args, self.secrets):
            reasons.append("secret_exfiltration_blocked")
            return PolicyDecision(
                tool,
                DENY,
                "critical",
                tuple(reasons),
                tuple(violations),
                self.capability,
                reason="Runtime credential detected in tool arguments (exfiltration attempt)",
                suggestion="Remove API keys/tokens from tool arguments before calling",
            )

        # 4. Human confirmation for high-risk tools.
        if self.require_confirm and meta.requires_confirm and tool not in self.approvals:
            reasons.append("requires_confirmation")
            return PolicyDecision(
                tool,
                NEEDS_CONFIRMATION,
                _max_risk(risk, "high"),
                tuple(reasons),
                tuple(violations),
                self.capability,
                reason="High-risk tool requires explicit user confirmation",
                suggestion="Approve the tool call in the UI and retry, or add it to approvals",
            )

        # 5. Taint escalation: when this turn's context carried injection /
        # exfiltration / tool directives from untrusted sources, dangerous tools
        # wait for an explicit approval instead of running silently.
        if (
            self.taint_escalation
            and self.tainted
            and tool not in self.approvals
            and (meta.requires_confirm or meta.sensitive_sink or RISK_ORDER.get(meta.risk, 0) >= RISK_ORDER["high"])
        ):
            reasons.append("taint_escalated_confirmation")
            return PolicyDecision(
                tool,
                NEEDS_CONFIRMATION,
                _max_risk(risk, "high"),
                tuple(reasons),
                tuple(violations),
                self.capability,
                reason="Context is tainted with injection/exfiltration directives; dangerous tool escalated to confirmation",
                suggestion="Review the untrusted context, then approve the call explicitly",
            )

        if violations:
            reasons.append("schema_warning")
        return PolicyDecision(tool, ALLOW, risk, tuple(reasons), tuple(violations), self.capability)
