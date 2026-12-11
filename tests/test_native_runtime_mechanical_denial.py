from __future__ import annotations


import pytest

from deepseek_infra.infra.native_runtime.authority import (
    PythonRuntimeDisabledError,
    PythonWriterMechanicallyDeniedError,
    RuntimeMode,
    assert_production_python_allowed,
    assert_python_writer_allowed,
    get_runtime_mode,
)


def test_python_writer_allowed_in_legacy_mode(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("DEEPSEEK_GO_CONTROL", raising=False)
    monkeypatch.delenv("DEEPSEEK_RUNTIME_MODE", raising=False)
    assert get_runtime_mode() == RuntimeMode.PYTHON_AUTHORITATIVE
    assert_python_writer_allowed("scheduler")
    assert_python_writer_allowed("policy")


def test_python_writer_mechanically_denied_when_go_authoritative(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DEEPSEEK_GO_CONTROL", "1")
    assert get_runtime_mode() == RuntimeMode.GO_AUTHORITATIVE

    with pytest.raises(PythonWriterMechanicallyDeniedError, match="Domain 'scheduler' write mutation is mechanically denied"):
        assert_python_writer_allowed("scheduler")

    with pytest.raises(PythonWriterMechanicallyDeniedError, match="Domain 'policy' write mutation is mechanically denied"):
        assert_python_writer_allowed("policy")


def test_python_production_disabled_without_legacy_flag(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    monkeypatch.delenv("DEEPSEEK_LEGACY_PYTHON", raising=False)
    assert get_runtime_mode() == RuntimeMode.PYTHON_DISABLED

    with pytest.raises(PythonRuntimeDisabledError, match="Python production server is de-authoritized"):
        assert_production_python_allowed()


def test_python_production_rollback_allowed_with_legacy_flag(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    monkeypatch.setenv("DEEPSEEK_LEGACY_PYTHON", "1")
    assert_production_python_allowed()


def test_real_server_startup_denied_when_python_disabled(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from deepseek_infra.web.server import create_app

    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    monkeypatch.delenv("DEEPSEEK_LEGACY_PYTHON", raising=False)

    with pytest.raises(PythonRuntimeDisabledError, match="Python production server is de-authoritized"):
        create_app()


#: A syntactically valid age recipient; the mirror's gate fires before any crypto runs,
#: so nothing here is ever sealed.
_TEST_RECIPIENT = "age1fu59d59ghmr8x2t5dyzjs9xdcjgnakujp7mjy7cz2v7fq6vjqypskh4e62"


def test_the_mirror_store_is_a_declared_rust_data_domain() -> None:
    from deepseek_infra.infra.native_runtime.authority import RUST_DATA_DOMAINS

    assert "frontend_mirror_store" in RUST_DATA_DOMAINS


def test_legacy_python_entrypoints_retired_and_shims_refuse_startup_when_python_disabled(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import importlib.util

    from deepseek_infra import app as app_mod

    retired_modules = (
        "app",
        "launch",
        "deepseek_infra.android_entry",
        "deepseek_infra.backup_worker",
        "deepseek_infra.desktop_app",
        "deepseek_infra.federation_app",
        "deepseek_infra.web.federation_app",
        "deepseek_infra.launcher",
    )
    for module_name in retired_modules:
        assert importlib.util.find_spec(module_name) is None, f"retired module reintroduced: {module_name}"

    monkeypatch.setenv("DEEPSEEK_RUNTIME_MODE", "python_disabled")
    monkeypatch.delenv("DEEPSEEK_LEGACY_PYTHON", raising=False)

    with pytest.raises(PythonRuntimeDisabledError, match="Python production server is de-authoritized"):
        app_mod.main()

