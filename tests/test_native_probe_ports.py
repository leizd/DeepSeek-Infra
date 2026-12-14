"""Exercise port selection without opening listeners or starting the native stack."""

from unittest.mock import MagicMock, call, patch

import pytest

from scripts import measure_native_zero_invariants as invariants
from scripts import native_probe_ports as ports


def test_desktop_gateway_skips_reserved_ports_after_preflight() -> None:
    with patch.object(ports.socket, "socket") as create:
        probe = create.return_value.__enter__.return_value
        probe.getsockname.side_effect = [("127.0.0.1", p) for p in (50052, 8090, 8091, 8092, 8081, 8082, 8083, 50100)]
        assert ports.native_http_port(desktop=True) == 50100
        assert probe.bind.call_args_list[:4] == [call(("127.0.0.1", p)) for p in (8090, 8091, 8092, 50052)]
        assert create.return_value.__exit__.call_count == create.call_count


def test_no_native_port_is_returned_if_all_candidates_are_reserved() -> None:
    with patch.object(ports.socket, "socket") as create:
        create.return_value.__enter__.return_value.getsockname.return_value = ("127.0.0.1", 50052)
        with pytest.raises(RuntimeError, match="no non-reserved"):
            ports.native_http_port()
        assert create.call_count == 8


def test_mock_upstream_releases_worker_port_before_serving() -> None:
    worker = MagicMock(server_port=50052)
    upstream = MagicMock(server_port=50105, server_address=("127.0.0.1", 50105))
    with patch.object(invariants.http.server, "ThreadingHTTPServer", side_effect=[worker, upstream]):
        with invariants._mock_upstream_llm_server() as (url, _):
            worker.server_close.assert_called_once()
            worker.serve_forever.assert_not_called()
            assert url == "http://127.0.0.1:50105/chat/completions"
    upstream.shutdown.assert_called_once()
    upstream.server_close.assert_called_once()
