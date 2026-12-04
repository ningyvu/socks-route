#!/usr/bin/env python3
"""Check the emitted timestamp and final landing, including a silent cutover."""
import datetime
import pathlib
import queue
import socket
import subprocess
import sys
import tempfile
import threading

from check import Upstream, probe


def lines(pipe, output):
    for line in pipe:
        output.put(line.rstrip("\n"))


def verify(line, v6, v4, message):
    when, _ = line.split(" ", 1)
    assert when.endswith("Z"), line
    assert datetime.datetime.fromisoformat(when).utcoffset() == datetime.timedelta(0), line
    assert message in line, line
    assert f'upstream=127.0.0.1:{(v6 if "route=v6" in message else v4).server_address[1]}' in line, line


def run(binary, root, v6, v4, enabled):
    path = root / "settings.toml"
    path.write_text(
        'listen = "127.0.0.1:0"\n'
        + ('access_log = true\n' if enabled else '')
        + f'[v6]\naddress = "127.0.0.1:{v6.server_address[1]}"\n'
        + f'[v4]\naddress = "127.0.0.1:{v4.server_address[1]}"\n',
        encoding="utf-8",
    )
    with subprocess.Popen([binary, "--config", str(path)], stderr=subprocess.PIPE, text=True) as proc:
        try:
            output = queue.Queue()
            threading.Thread(target=lines, args=(proc.stderr, output), daemon=True).start()
            ready = output.get(timeout=10)
            assert ready.startswith("socks-route listening on "), ready
            proxy = ("127.0.0.1", int(ready.rsplit(":", 1)[-1]))
            probe(proxy, b"v6", name=b"log.test")
            if not enabled:
                try:
                    line = output.get(timeout=0.2)
                except queue.Empty:
                    return
                raise AssertionError(f"default must not log connections: {line}")
            verify(output.get(timeout=3), v6, v4, 'target="log.test" port=443 route=v6')
            probe(proxy, b"v4", name=b"silent-cut.test")
            verify(output.get(timeout=3), v6, v4, 'target="silent-cut.test" port=443 route=v4')
            probe(proxy, b"v4", name=socket.inet_aton("192.0.2.1"), atyp=1, port=80)
            verify(output.get(timeout=3), v6, v4, 'target="192.0.2.1" port=80 route=v4')
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def main(binary):
    with tempfile.TemporaryDirectory() as tmp, Upstream(b"v6") as v6, Upstream(b"v4") as v4:
        try:
            run(binary, pathlib.Path(tmp), v6, v4, True)
            run(binary, pathlib.Path(tmp), v6, v4, False)
            print("PASS: UTC timestamp, domain/IP, destination port, winning upstream, silent fallback, default disabled")
        finally:
            v6.shutdown()
            v4.shutdown()


if __name__ == "__main__":
    main(sys.argv[1])
