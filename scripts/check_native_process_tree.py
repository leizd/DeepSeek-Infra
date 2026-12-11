"""Source checks for native launcher and browser process ownership."""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any


@dataclass
class GateCheckResult:
    name: str
    passed: bool
    details: str
    data: dict[str, Any] | None = None


def _native_supervisor_contract(path: Path, root: Path, text: str) -> bool:
    """Allow the bounded native launcher, never arbitrary control-plane exec."""
    if path.relative_to(root).as_posix() != "go/internal/launch/plan.go":
        return False
    calls = re.findall(r"exec\.Command(?:Context)?\s*\(([^)]*)\)", text)
    if [re.sub(r"\s+", "", call) for call in calls] != ["ctx,process.Path"]:
        return False
    names = re.search(r"names\s*:=\s*\[\]string\s*\{([^}]+)\}", text)
    if names is None or re.findall(r'"([^"]+)"', names.group(1)) != ["deepseekd", "deepseek-worker", "deepseek-gateway"]:
        return False
    guard = text.find("if legacyCommand(process.Path)")
    spawn = text.find("exec.CommandContext")
    legacy = re.search(r"func legacyCommand\(path string\) bool\s*\{(.*?)\n\}", text, re.DOTALL)
    if not 0 <= guard < spawn or legacy is None:
        return False
    blocked = ["python", "python.exe", "python3", "python3.exe", "node", "node.exe", "py", "py.exe"]
    return (all(f'"{name}"' in legacy.group(1) for name in blocked)
            and "return true" in legacy.group(1) and 'runtimeMode = "python_disabled"' in text)


def _native_managed_initializer_contract(path: Path, root: Path, text: str) -> bool:
    """Permit only the Rust custody initializer under the native process fence.

    This is a source contract, not evidence that the built process tree is safe.
    The executable, deadline, inherited guardian lifetime and exit status remain
    mandatory; merely importing exec from the launch package is not sufficient.
    """
    if path.relative_to(root).as_posix() != "go/internal/launch/managed_profile.go":
        return False
    calls = re.findall(r"exec\.Command(?:Context)?\s*\(([^)]*)\)", text)
    if [re.sub(r"\s+", "", call) for call in calls] != ["ctx,prepared.path,prepared.args[1:]..."]:
        return False
    wrapper = re.search(r"func runManagedInitializer\([^\n]*\) error\s*\{(.*?)\n\}", text, re.DOTALL)
    initializer = re.search(r"func runManagedInitializerWithFence\([^\n]*\) error\s*\{(.*?)\n\}", text, re.DOTALL)
    plan = root / "go/internal/launch/plan.go"
    if wrapper is None or initializer is None or not plan.is_file():
        return False
    if ("return runManagedInitializerWithFence(ctx, process, environment, output," not in wrapper.group(1)
            or "return newProcessFence()" not in wrapper.group(1)
            or not _native_supervisor_contract(plan, root, plan.read_text(encoding="utf-8"))):
        return False
    body = initializer.group(1)
    ordered = [
        'if process.Name != "deepseek-worker" || !filepath.IsAbs(process.Path) || legacyCommand(process.Path)',
        "context.WithTimeout(ctx, 45*time.Second)", "fence, err := createFence()",
        "defer fence.close()", "prepared, err := fence.prepare(process, environment)",
        "exec.CommandContext(ctx, prepared.path, prepared.args[1:]...)",
        "cmd.SysProcAttr = fence.attributes()", "cmd.Env = prepared.env", "cmd.ExtraFiles = prepared.files",
        "if prepared.cancel != nil", "cmd.Cancel = prepared.cancel", "if err = cmd.Start(); err != nil",
        "if err = fence.admit(cmd.Process.Pid); err != nil", "cancel()", "_ = cmd.Wait()",
        "if err = cmd.Wait(); err != nil",
    ]
    position = 0
    for token in ordered:
        found = body.find(token, position)
        if found < 0:
            return False
        position = found + len(token)
    return not re.search(r"cmd\.(?:Args|Path)\s*=", body)


def _native_linux_guardian_contract(path: Path, root: Path, text: str) -> bool:
    """A same-binary guardian admits the same four native targets only."""
    if path.relative_to(root).as_posix() != "go/internal/launch/guardian_linux.go":
        return False
    calls = re.findall(r"exec\.Command(?:Context)?\s*\(([^)]*)\)", text)
    if [re.sub(r"\s+", "", call) for call in calls] != ["process.Path"]:
        return False
    guard = text.find("if !guardianProcessAllowed(process)")
    spawn = text.find("exec.Command(process.Path)")
    fence = root / "go/internal/launch/process_fence_linux.go"
    plan = root / "go/internal/launch/plan.go"
    if not 0 <= guard < spawn or not fence.is_file() or not plan.is_file():
        return False
    fence_text = fence.read_text(encoding="utf-8")
    cases = re.search(r"case ([^:]+):", fence_text)
    names = re.findall(r'"([^"]+)"', cases.group(1)) if cases else []
    if names != ["deepseekd", "deepseek-worker", "deepseek-gateway", "deepseek-desktop"]:
        return False
    plan_text = plan.read_text(encoding="utf-8")
    return (_native_supervisor_contract(plan, root, plan_text)
            and "fence.prepare(process, cmd.Env)" in plan_text
            and 'guardianArgument = "--deepseek-internal-guardian-v1"' in fence_text
            and "filepath.IsAbs(process.Path) && !legacyCommand(process.Path)" in fence_text
            and all(token in text for token in [
                'os.NewFile(3, "native-root-lifetime")', "unix.CloseOnExec(int(pipe.Fd()))",
                "unix.PR_SET_CHILD_SUBREAPER", "unix.PidfdOpen", "unix.PidfdSendSignal",
                "if guardianChild(pid)", "killOwnedChildren()", "Setsid: true",
            ]))


def _native_browser_hook_contract(path: Path, root: Path, text: str) -> bool:
    """Permit only the retained Android ACTION_VIEW helper, not business exec."""
    if path.relative_to(root).as_posix() != "go/internal/desktop/browser_termux.go":
        return False
    calls = re.findall(r"exec\.Command(?:Context)?\s*\(([^)]*)\)", text)
    if [re.sub(r"\s+", "", call) for call in calls] != ["ctx,path,raw"]:
        return False
    if re.findall(r'exec\.LookPath\("([^"]+)"\)', text) != ["termux-open-url"]:
        return False
    guard = text.find("if err := validateBrowserURL(raw); err != nil")
    spawn = text.find("exec.CommandContext(ctx, path, raw)")
    keys = re.search(r"for _, key := range \[\]string\{([^}]+)\}", text)
    allowed = ["PATH", "HOME", "PREFIX", "TMPDIR", "LANG", "LC_ALL", "TERMUX_VERSION", "TERMUX__USER_ID",
               "ANDROID_ROOT", "ANDROID_DATA", "ANDROID_ART_ROOT", "ANDROID_I18N_ROOT", "ANDROID_TZDATA_ROOT",
               "BOOTCLASSPATH", "DEX2OATBOOTCLASSPATH", "SYSTEMSERVERCLASSPATH"]
    validator = path.with_name("browser.go")
    if not validator.is_file():
        return False
    validation = validator.read_text(encoding="utf-8")
    return (0 <= guard < spawn
            and "context.WithTimeout(ctx, 5*time.Second)" in text
            and "cmd.Env = termuxBrowserEnvironment()" in text
            and keys is not None and re.findall(r'"([^"]+)"', keys.group(1)) == allowed
            and not re.search(r"cmd\.(?:Args|Path|ExtraFiles)\s*=", text)
            and all(token in validation for token in ['u.Scheme != "http"', 'u.Scheme != "https"', "u.User != nil",
                                                     "net.ParseIP(u.Hostname())", "url.ParseQuery(u.RawQuery)",
                                                     "number < 1 || number > 65535", "strings.ContainsAny(raw"]))


def _ordered_source_tokens(text: str, tokens: list[str]) -> bool:
    position = 0
    for token in tokens:
        found = text.find(token, position)
        if found < 0:
            return False
        position = found + len(token)
    return True


def _go_process_replacements(text: str) -> list[str]:
    """Recognize direct, aliased and dot-imported syscall/unix replacement APIs."""
    namespaces = {"syscall", "unix"}
    dot_import = False
    imports = re.findall(r'(?:^|[\s;(])(?:(\w+|\.)\s+)?"(syscall|golang\.org/x/sys/unix)"', text)
    for alias, module in imports:
        if alias == ".":
            dot_import = True
        elif alias and alias not in {"import", "_"}:
            namespaces.add(alias)
        else:
            namespaces.add("unix" if module.endswith("/unix") else "syscall")
    calls = re.findall(r"\b(?:" + "|".join(re.escape(name) for name in sorted(namespaces)) + r")\.Exec\s*\(", text)
    if dot_import:
        calls.extend(re.findall(r"(?<![.\w])Exec\s*\(", text))
    return calls


def _native_macos_browser_hook_contract(path: Path, root: Path, text: str) -> bool:
    """A bounded native UI helper may hand a validated URL to NSWorkspace only."""
    if path.relative_to(root).as_posix() != "go/internal/desktop/browser_darwin.go" or not text.startswith("//go:build darwin && !ios\n"):
        return False
    calls = re.findall(r"exec\.Command(?:Context)?\s*\(([^)]*)\)", text)
    if [re.sub(r"\s+", "", call) for call in calls] != ["ctx,helper"]:
        return False
    if "os.Environ()" in text or re.search(r"command\.(?:Args|Path|ExtraFiles|SysProcAttr|Dir|Cancel)\s*=", text):
        return False
    if not _ordered_source_tokens(text, [
        "if err := validateBrowserURL(raw); err != nil", "executable, err := os.Executable()",
        'helper := filepath.Join(filepath.Dir(executable), "deepseek-desktop")', "stat, err := os.Lstat(helper)",
        "if err != nil || !stat.Mode().IsRegular() || stat.Mode().Perm()&0o111 == 0",
        "context.WithTimeout(context.Background(), 8*time.Second)", "defer cancel()",
        "command := exec.CommandContext(ctx, helper)", "command.Env = macBrowserEnvironment(raw)",
        "command.WaitDelay = time.Second", "if err := command.Run(); err != nil",
    ]):
        return False
    keys = re.search(r"for _, key := range \[\]string\{([^}]+)\}", text)
    if keys is None or re.findall(r'"([^\"]+)"', keys.group(1)) != [
        "PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "__CF_USER_TEXT_ENCODING",
    ]:
        return False
    if 'return append(result, "DEEPSEEK_DESKTOP_KIND=browser", "DEEPSEEK_BROWSER_URL="+raw)' not in text:
        return False
    validator = path.with_name("browser.go")
    main = root / "go/cmd/deepseek-desktop/main_darwin.go"
    if not validator.is_file() or not main.is_file():
        return False
    validation = validator.read_text(encoding="utf-8")
    if not all(token in validation for token in [
        'u.Scheme != "http"', 'u.Scheme != "https"', "u.User != nil", "net.ParseIP(u.Hostname())",
        "url.ParseQuery(u.RawQuery)", "number < 1 || number > 65535", "strings.ContainsAny(raw",
    ]):
        return False
    entry = main.read_text(encoding="utf-8")
    body = re.search(r"func main\(\) \{(.*?)\n\}", entry, re.DOTALL)
    expected = ('var err error if os.Getenv("DEEPSEEK_DESKTOP_KIND") == "browser" {'
                'err = desktop.OpenMacBrowserOnInitialThread(os.Getenv("DEEPSEEK_BROWSER_URL"))'
                '} else { err = run() } if err != nil { fmt.Fprintln(os.Stderr, err) os.Exit(1) }')
    if (not entry.startswith("//go:build darwin && !ios\n") or "func init() { runtime.LockOSThread() }" not in entry
            or body is None or re.sub(r"\s+", "", body.group(1)) != re.sub(r"\s+", "", expected)):
        return False
    opener = re.search(r"func OpenMacBrowserOnInitialThread\([^\n]*\) error \{(.*?)\n\}", text, re.DOTALL)
    return opener is not None and _ordered_source_tokens(opener.group(1), [
        "if err := validateBrowserURL(raw); err != nil", "if err := loadMacRuntime(); err != nil",
        'macClass("NSURL").Send(macSEL("URLWithString:"), macString(raw))',
        'macClass("NSWorkspace").Send(macSEL("sharedWorkspace"))',
        'if url == 0 || !objc.Send[bool](workspace, macSEL("openURL:"), url)',
    ])


def _native_macos_bundle_exec_contract(path: Path, root: Path, text: str) -> bool:
    """Only the current native UI bytes may replace its same supervised PID."""
    if path.relative_to(root).as_posix() != "go/internal/desktop/profile_darwin.go" or not text.startswith("//go:build darwin && !ios\n"):
        return False
    if len(_go_process_replacements(text)) != 1 or '"os/exec"' in text:
        return False
    wrapper = re.search(r"func ensureMacAppBundle\([^\n]*\) \(macAppBundle, error\) \{(.*?)\n\}", text, re.DOTALL)
    if wrapper is None or not _ordered_source_tokens(wrapper.group(1), [
        "executable, err := os.Executable()", "result, err := prepareMacAppBundle(profile, executable)",
        "if filepath.Clean(executable) == result.executable", "return result, nil",
        "if err := syscall.Exec(result.executable, os.Args, os.Environ()); err != nil",
    ]):
        return False
    if len(re.findall(r"result\.executable\s*=", text)) != 1:
        return False
    return all(token in text for token in [
        "if !filepath.IsAbs(profile) || !filepath.IsAbs(executable)", "macPrivateDirectory(profile)",
        "filepath.EvalSymlinks(profile)", 'result.executable = filepath.Join(bin, "deepseek-desktop")',
        "!stat.Mode().IsRegular()", "source, err := os.Open(executable)", "stat, err := source.Stat()",
        "stat.Size() <= 0 || stat.Size() > 256*1024*1024",
        "macAtomicFile(result.executable, io.LimitReader(source, 256*1024*1024+1), 0o700)",
        "info.Mode()&os.ModeSymlink != 0", "stat.Uid != uint32(os.Geteuid())", "os.Chmod(path, 0o700)",
        "io.Copy(file, io.LimitReader(source, 256*1024*1024+1))", "copied > 256*1024*1024",
        "file.Chmod(mode)", "file.Sync()", "file.Close()", "os.Rename(name, destination)",
    ])


def _native_android_guardian_contract(path: Path, root: Path, text: str) -> bool:
    """The old-kernel guardian alone may start a bounded child without Cmd.Wait."""
    if path.relative_to(root).as_posix() != "go/internal/launch/guardian_android_compat.go":
        return False
    if (len(re.findall(r"\bos\.StartProcess\s*\(", text)) != 1
            or '"os/exec"' in text or re.search(r"\.\s*Wait\s*\(", text)):
        return False
    positions = [text.find(token) for token in [
        "if !guardianProcessAllowed(process)", "unix.Prctl(unix.PR_SET_CHILD_SUBREAPER",
        "signal.Notify(children, syscall.SIGCHLD)", "os.StartProcess(process.Path, []string{process.Path}",
    ]]
    if any(position < 0 for position in positions) or positions != sorted(positions):
        return False
    fence = root / "go/internal/launch/process_fence_linux.go"
    plan = root / "go/internal/launch/plan.go"
    if not fence.is_file() or not plan.is_file():
        return False
    fence_text = fence.read_text(encoding="utf-8")
    cases = re.search(r"case ([^:]+):", fence_text)
    names = re.findall(r'"([^\"]+)"', cases.group(1)) if cases else []
    return (names == ["deepseekd", "deepseek-worker", "deepseek-gateway", "deepseek-desktop"]
            and _native_supervisor_contract(plan, root, plan.read_text(encoding="utf-8"))
            and "filepath.IsAbs(process.Path) && !legacyCommand(process.Path)" in fence_text
            and text.count("unix.Wait4(") == 1
            and all(token in text for token in [
                'os.NewFile(3, "native-root-lifetime")', "unix.CloseOnExec(int(pipe.Fd()))",
                "if err != nil || !guardianChild(pid)", "unix.Kill(pid, unix.SIGKILL)",
                "defer child.Release()", "errors.Is(err, unix.ECHILD)", "Setsid: true",
            ]))


def check_process_tree_isolation(root: Path) -> GateCheckResult:
    # 1. Audit Rust crates for forbidden process invocations
    rust_root = root / "rust" / "crates"
    forbidden_tokens = ["python", "python3", "pyo3", "cpython"]
    rust_violations: list[str] = []
    for rs_file in rust_root.rglob("*.rs"):
        if "tests" in rs_file.parts:
            continue
        text = rs_file.read_text(encoding="utf-8").lower()
        if "command::new" in text:
            for token in forbidden_tokens:
                if f'"{token}"' in text or f"'{token}'" in text:
                    rust_violations.append(f"{rs_file.relative_to(root)} spawns {token}")

    if rust_violations:
        return GateCheckResult(
            name="process_tree_isolation",
            passed=False,
            details=f"Rust production code spawns forbidden process: {'; '.join(rust_violations)}",
        )

    # The native supervisor legitimately starts Rust/Go children. Its bounded
    # binary set and interpreter guard are checked; other exec imports fail.
    go_root = root / "go"
    go_violations: list[str] = []
    native_supervisors = 0
    browser_handlers = 0
    platform_ui_reexecs = 0
    for go_file in go_root.rglob("*.go"):
        if "_test.go" in go_file.name:
            continue
        text = go_file.read_text(encoding="utf-8")
        replacements = _go_process_replacements(text)
        if '"os/exec"' in text or re.search(r"\bos\.StartProcess\s*\(", text) or replacements:
            if replacements:
                if _native_macos_bundle_exec_contract(go_file, root, text):
                    platform_ui_reexecs += 1
                else:
                    go_violations.append(f"{go_file.relative_to(root)} replaces a process outside the bounded native UI bundle")
            elif re.search(r"\bos\.StartProcess\s*\(", text):
                if _native_android_guardian_contract(go_file, root, text):
                    native_supervisors += 1
                else:
                    go_violations.append(f"{go_file.relative_to(root)} starts a process outside the bounded Android guardian")
            elif (_native_supervisor_contract(go_file, root, text)
                    or _native_managed_initializer_contract(go_file, root, text)
                    or _native_linux_guardian_contract(go_file, root, text)):
                native_supervisors += 1
            elif (_native_browser_hook_contract(go_file, root, text)
                    or _native_macos_browser_hook_contract(go_file, root, text)):
                browser_handlers += 1
            else:
                go_violations.append(f"{go_file.relative_to(root)} imports os/exec outside the bounded native supervisor")

    if go_violations:
        return GateCheckResult(
            name="process_tree_isolation",
            passed=False,
            details=f"Go production code imports os/exec or replaces a process: {'; '.join(go_violations)}",
        )

    return GateCheckResult(
        name="process_tree_isolation",
        passed=True,
        details="Source invocation checks pass, including the bounded native supervisor; deployment process observation remains required",
        data={
            "rust_production_crates_checked": True,
            "go_production_packages_checked": True,
            "external_executors_detected": 0,
            "native_supervisors_checked": native_supervisors,
            "platform_browser_handlers_checked": browser_handlers,
            "platform_ui_reexecs_checked": platform_ui_reexecs,
            "external_executor_scope": "forbidden business/interpreter executors; platform browser hooks counted separately",
            "scope": "source_contract",
        },
    )
