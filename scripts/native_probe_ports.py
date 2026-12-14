"""Loopback port selection for offline probes of the native launcher."""

import socket

# The worker's TLS port is inside the ephemeral range on macOS and Windows.
LAUNCHER_PORTS = (8090, 8091, 8092, 50052)
MODEL_PORTS = (8081, 8082, 8083)


def native_http_port(*, desktop: bool = False) -> int:
    if desktop:
        for port in LAUNCHER_PORTS:
            with socket.socket() as probe:
                probe.bind(("127.0.0.1", port))
    for _ in range(8):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            selected = int(probe.getsockname()[1])
        if selected not in LAUNCHER_PORTS and selected not in MODEL_PORTS:
            return selected
    raise RuntimeError("no non-reserved native HTTP probe port available")
