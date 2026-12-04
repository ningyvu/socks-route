#!/usr/bin/env python3
"""Local SOCKS5 integration test and optional TCP loopback comparison."""
import argparse
import concurrent.futures
import os
import socket
import socketserver
import statistics
import subprocess
import tempfile
from pathlib import Path
import threading
import time

OK = b"\x05\x00\x00\x01\x00\x00\x00\x00\x00\x00"
AUTH = (b"tester", b"secret")
CHUNK = b"x" * (256 << 10)
BULK_BYTES = 128 << 20


def read(sock, n):
    parts = bytearray()
    while len(parts) < n:
        chunk = sock.recv(n - len(parts))
        if not chunk:
            raise EOFError(f"expected {n}, got {len(parts)}")
        parts += chunk
    return bytes(parts)


def read_addr(sock, atyp):
    if atyp == 3:
        return read(sock, read(sock, 1)[0]), read(sock, 2)
    return read(sock, {1: 4, 4: 16}[atyp]), read(sock, 2)


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        s, server = self.request, self.server
        s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        try:
            version, count = read(s, 2)
            methods = read(s, count)
            method = 2 if server.auth else 0
            assert version == 5 and method in methods
            s.sendall(bytes([5, method]))
            if server.auth:
                version, length = read(s, 2)
                usr = read(s, length)
                pwd = read(s, read(s, 1)[0])
                assert version == 1 and (usr, pwd) == server.auth
                s.sendall(b"\x01\x00")
            version, cmd, rsv, atyp = read(s, 4)
            assert (version, cmd, rsv) == (5, 1, 0)
            addr, port = read_addr(s, atyp)
            server.calls.append((atyp, addr, int.from_bytes(port, "big")))
            if server.name == b"v6" and (
                addr.lower() == b"timeout.test" or
                (addr.lower() == b"port.test" and port == b"\x00\x50")
            ):
                time.sleep(0.8)
                return
            if addr == b"silent-cut.test" and server.name == b"v6":
                s.sendall(OK)
                s.shutdown(socket.SHUT_WR)
                server.sent_silent_close.set()
                return
            if addr == b"learn.test" and port == b"\x01\xbb":
                if server.name == b"v6":
                    s.sendall(OK)
                    server.learned_payloads.append(read(s, len(b"first-attempt")))
                    s.shutdown(socket.SHUT_WR)
                    return
                # v4 is slow enough that an optimistic v6 reply would win a
                # normal 250 ms race. A learned fallback must give v4 its try.
                time.sleep(0.4)
            if addr == b"race-v4.test" and server.name == b"v6":
                time.sleep(0.4)
            if addr == b"race-v6.test":
                time.sleep(0.4 if server.name == b"v6" else 0.55)
            if (addr == b"race-v4.test" and server.name == b"v6") or (
                addr == b"race-v6.test" and server.name == b"v4"
            ):
                # The losing socket must close without client payload.
                try:
                    s.sendall(OK)
                    s.sendall(server.name)
                    s.settimeout(1)
                    server.loser_data[addr] = s.recv(65536)
                except ConnectionError:
                    # Winsock may report ConnectionAbortedError instead of
                    # EOF/reset when the proxy has cancelled this TCP dial.
                    server.loser_data[addr] = b""
                return
            if addr == b"alternate-reject.test":
                if server.name == b"v4":
                    s.sendall(b"\x05\x04" + OK[2:])
                    return
                time.sleep(0.4)
            if addr.lower() == b"reject.test" or (
                server.name == b"v4" and addr.lower() == b"timeout.test" and server.reject_v4
            ):
                s.sendall(b"\x05\x04" + OK[2:])
                return
            s.sendall(OK)
            if server.name == b"v6" and (
                addr == b"optimistic-close.test" or (addr == b"flip.test" and server.close_flip)
            ):
                # Xray can return SOCKS success, spend time retrying a failed dial,
                # then close without ever forwarding payload.
                time.sleep(1.0 if addr == b"optimistic-close.test" else 0.025)
                s.shutdown(socket.SHUT_WR)
                s.settimeout(0.5)
                try:
                    if data := s.recv(65536):
                        server.early_payload.append(data)
                except (TimeoutError, ConnectionResetError):
                    pass
                return
            if addr == b"client-first.test":
                data = read(s, 5)
                s.sendall(data.upper())
                return
            if addr == b"bulk.test":
                for _ in range(BULK_BYTES // len(CHUNK)):
                    s.sendall(CHUNK)
                return
            s.sendall(server.name)
            while (data := s.recv(65536)):
                s.sendall(data)
            s.sendall(b"EOF")
        except (EOFError, BrokenPipeError, ConnectionResetError):
            pass


class Upstream(socketserver.ThreadingTCPServer):
    request_queue_size = 256
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, name, auth=None, bind="127.0.0.1"):
        self.address_family = socket.AF_INET6 if ":" in bind else socket.AF_INET
        super().__init__((bind, 0), Handler)
        self.name, self.auth = name, auth
        self.calls, self.reject_v4 = [], False
        self.close_flip, self.early_payload = False, []
        self.loser_data = {}
        self.learned_payloads = []
        self.sent_silent_close = threading.Event()
        threading.Thread(target=self.serve_forever, daemon=True).start()


def request(addr, name=b"timeout.test", port=443, atyp=3, auth=None, cmd=1):
    s = socket.create_connection(addr, timeout=5)
    try:
        s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        method = 2 if auth else 0
        s.sendall(bytes([5, 1, method]))
        assert read(s, 2) == bytes([5, method])
        if auth:
            user, pwd = auth
            s.sendall(bytes([1, len(user)]) + user + bytes([len(pwd)]) + pwd)
            assert read(s, 2) == b"\x01\x00"
        addr_field = bytes([len(name)]) + name if atyp == 3 else name
        s.sendall(bytes([5, cmd, 0, atyp]) + addr_field + port.to_bytes(2, "big"))
        version, rep, rsv, reply_type = read(s, 4)
        assert (version, rsv) == (5, 0)
        read_addr(s, reply_type)
        return s, rep
    except BaseException:
        s.close()
        raise


def probe(addr, expected, **kw):
    s, rep = request(addr, **kw)
    with s:
        assert rep == 0, f"SOCKS reply {rep}, expected route {expected!r} for {kw}"
        actual = read(s, 2)
        assert actual == expected, f"route {actual!r}, expected {expected!r} for {kw}"


def checks(proxy, v6, v4, ttl):
    probe(proxy, b"v6", name=b"healthy.test")
    assert v6.calls[-1] == (3, b"healthy.test", 443)
    assert not v4.calls
    probe(proxy, b"v4", name=b"Timeout.TEST")
    assert v4.calls[-1] == (3, b"Timeout.TEST", 443)
    start = len(v6.calls)
    probe(proxy, b"v4")
    assert len(v6.calls) == start, "cache hit tried v6"
    probe(proxy, b"v4", name=b"port.test", port=80)
    probe(proxy, b"v6", name=b"port.test", port=443)
    probe(proxy, b"v6", name=socket.inet_pton(socket.AF_INET6, "2001:db8::1"), atyp=4)
    probe(proxy, b"v4", name=socket.inet_aton("192.0.2.1"), atyp=1)
    time.sleep(ttl + 0.1)
    start = len(v6.calls)
    probe(proxy, b"v4")
    assert len(v6.calls) == start + 1, "expired entry did not retry v6"
    v4.reject_v4 = True
    for name, cmd, code in [(b"timeout.test", 1, 4), (b"reject.test", 1, 4), (b"x", 3, 7)]:
        s, rep = request(proxy, name=name, cmd=cmd)
        with s:
            assert rep == code
    since = (len(v6.calls), len(v4.calls))
    for cmd in (2, 3):
        s, rep = request(proxy, name=b"not-supported.test", cmd=cmd)
        with s:
            assert rep == 7 and s.recv(1) == b""
    assert since == (len(v6.calls), len(v4.calls))
    v4.reject_v4 = False
    probe(proxy, b"v6", name=b"a" * 255)
    data = bytes(range(256)) * 4096
    s, rep = request(proxy, name=b"echo.test")
    with s:
        assert rep == 0 and read(s, 2) == b"v6"
        s.sendall(data)
        s.shutdown(socket.SHUT_WR)
        assert read(s, len(data) + 3) == data + b"EOF"
        assert s.recv(1) == b""
    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        list(pool.map(lambda _: probe(proxy, b"v6", name=b"echo.test"), range(128)))
    print("PASS: routing, timeout fallback, cache hit/expiry, raw domain, port keys, "
          "IP literals, auth, errors, half-close and concurrent TCP", flush=True)


def check_early_close(proxy, v6, v4, racing):
    s, rep = request(proxy, name=b"optimistic-close.test")
    with s:
        assert rep == 0 and read(s, 2) == b"v4"
        s.sendall(b"client-data")
        assert read(s, 11) == b"client-data"
    before = len(v6.calls)
    probe(proxy, b"v4", name=b"OPTIMISTIC-CLOSE.TEST")
    assert len(v6.calls) == before, "early failure was not cached as v4"
    assert not v6.early_payload, "client payload reached a rejected upstream"
    assert sum(name == b"optimistic-close.test" for _, name, _ in v4.calls) == 1

    # A previously cached v6 route must still be checked on new TCP sessions.
    probe(proxy, b"v6", name=b"flip.test")
    v6.close_flip = True
    probe(proxy, b"v4", name=b"flip.test")
    before = len(v6.calls)
    probe(proxy, b"v4", name=b"flip.test")
    assert len(v6.calls) == before

    # A quiet TCP connection is not failure, and data is not consumed by peek.
    s, rep = request(proxy, name=b"client-first.test")
    with s:
        assert rep == 0
        s.sendall(b"hello")
        assert read(s, 5) == b"HELLO"
    assert any(name == b"client-first.test" for _, name, _ in v4.calls) == racing
    before = len(v6.calls)
    probe(proxy, b"v4", name=b"API4.IPIFY.ORG.")
    assert len(v6.calls) == before, "forced-v4 domain tried v6"
    probe(proxy, b"v6", name=b"other.api4.ipify.org")
    print("PASS: staged SOCKS success then EOF, cached failover, no payload replay, "
          "silent client-first protocol and exact v4 override", flush=True)


def check_race(proxy, v6, v4):
    for name, winner, loser in [(b"race-v4.test", v4, v6), (b"race-v6.test", v6, v4)]:
        s, rep = request(proxy, name=name)
        with s:
            assert rep == 0
            assert read(s, 2) == winner.name
            s.sendall(b"winner-data")
            assert read(s, 11) == b"winner-data"
        assert any(target == name for _, target, _ in winner.calls)
        assert any(target == name for _, target, _ in loser.calls)
        until = time.monotonic() + 1.5
        while name not in loser.loser_data and time.monotonic() < until:
            time.sleep(0.01)
        assert loser.loser_data.get(name) == b"", f"loser still open or received data: {name!r}"

    before = len(v6.calls)
    probe(proxy, b"v4", name=b"race-v4.test")
    assert len(v6.calls) == before, "v4 race winner was not reused"
    probe(proxy, b"v6", name=b"alternate-reject.test")
    assert any(target == b"alternate-reject.test" for _, target, _ in v4.calls)
    print("PASS: delayed backup wins when faster, v6 can still win after backup starts, "
          "losing sockets close before client data, cached winner stays first", flush=True)


def check_feedback(proxy, v6, v4):
    name = b"learn.test"
    s, rep = request(proxy, name=name)
    with s:
        assert rep == 0  # The v6 mock gives optimistic SOCKS success.
        s.sendall(b"first-attempt")
        assert s.recv(1) == b""
    assert v6.learned_payloads == [b"first-attempt"]
    assert not any(target == name for _, target, _ in v4.calls), "the original request was retried"

    s, rep = request(proxy, name=name)
    with s:
        assert rep == 0 and read(s, 2) == b"v4"
        s.sendall(b"second-attempt")
        assert read(s, 14) == b"second-attempt"
    assert sum(target == name for _, target, _ in v6.calls) == 1, "v6 was retried on the next connection"
    probe(proxy, b"v4", name=name)
    probe(proxy, b"v6", name=name, port=8443)

    # When the v6 leg closes before any payload is written, the original
    # SOCKS client socket survives and the same client sends the payload once.
    s, rep = request(proxy, name=b"silent-cut.test")
    with s:
        assert rep == 0
        assert v6.sent_silent_close.wait(1)
        assert read(s, 2) == b"v4"
        s.sendall(b"same-client")
        assert read(s, 11) == b"same-client"
    assert sum(target == b"silent-cut.test" for _, target, _ in v4.calls) == 1

    # EOF after a response is normal and must not penalize v6.
    s, rep = request(proxy, name=b"normal-close.test")
    with s:
        assert rep == 0 and read(s, 2) == b"v6"
        s.shutdown(socket.SHUT_WR)
        assert read(s, 3) == b"EOF" and s.recv(1) == b""
    probe(proxy, b"v6", name=b"normal-close.test")
    print("PASS: post-ACK early failure without replay, next connection goes v4, "
          "safe same-connection fallback, port isolation, no penalty after a real response", flush=True)


def bench(proxy, direct):
    times = [[], []]
    pairs = [(direct, b"v6"), (proxy, b"v6")]
    for _ in range(200):
        for i, (addr, tag) in enumerate(pairs):
            t = time.perf_counter_ns()
            probe(addr, tag, name=b"perf.test")
            times[i].append((time.perf_counter_ns() - t) / 1e6)
    rates = [[], []]
    buf = bytearray(256 << 10)
    for r in range(7):
        for i in (range(2) if r % 2 == 0 else reversed(range(2))):
            s, rep = request(pairs[i][0], name=b"bulk.test")
            with s:
                assert rep == 0
                total = 0
                t = time.perf_counter()
                while (n := s.recv_into(buf)):
                    total += n
                duration = time.perf_counter() - t
                assert total == BULK_BYTES
                rates[i].append(total * 8 / duration / 1e9)
    for i, label in enumerate(["direct mock SOCKS", "via Rust router"]):
        p95 = sorted(times[i])[int(len(times[i]) * .95) - 1]
        print(f"{label}: connect + first bytes p50 {statistics.median(times[i]):.3f} ms, "
              f"p95 {p95:.3f} ms; 128 MiB throughput median {statistics.median(rates[i]):.2f} Gbit/s")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("--bench", action="store_true")
    parser.add_argument("--learn", action="store_true", help="exercise late failure and next-connection fallback")
    parser.add_argument("--race", action="store_true", help="exercise staggered route racing")
    parser.add_argument("--early-close", action="store_true", help="exercise optional Xray early-close handling")
    parser.add_argument("--dns", action="store_true", help="use localhost as an upstream hostname")
    parser.add_argument("--config", action="store_true", help="start using a generated TOML file")
    args = parser.parse_args()
    if args.learn and args.early_close:
        parser.error("--learn tests post-ACK failure with the grace window disabled")
    bind = "127.0.0.1"
    if args.dns:
        local_ips = [result[4][0] for result in socket.getaddrinfo("localhost", 0, type=socket.SOCK_STREAM)]
        assert "127.0.0.1" in local_ips or "::1" in local_ips, f"unexpected localhost: {local_ips}"
        if "127.0.0.1" not in local_ips:
            bind = "::1"
    with tempfile.TemporaryDirectory() as tmp, Upstream(b"v6", bind=bind) as v6, Upstream(b"v4", AUTH, bind=bind) as v4:
        first_ms = 700 if args.race else 300
        fallback_ms = 250 if args.race else 0
        ttl = 3 if args.race else 1
        route_env = {**os.environ, "V4_USER": "tester", "V4_PASS": "secret",
                     "FIRST_TIMEOUT_MS": str(first_ms), "FALLBACK_DELAY_MS": str(fallback_ms),
                     "ROUTE_TTL_SECS": str(ttl)}
        for name in ("V6_USER", "V6_PASS", "V6_CONNECT_GRACE_MS", "V4_CONNECT_GRACE_MS", "FORCE_V4_DOMAINS"):
            route_env.pop(name, None)
        if args.early_close:
            route_env["V6_CONNECT_GRACE_MS"] = "1450"
            route_env["FORCE_V4_DOMAINS"] = "api4.ipify.org"
        v6_endpoint = f"127.0.0.1:{v6.server_address[1]}"
        v4_endpoint = f"127.0.0.1:{v4.server_address[1]}"
        if args.dns:
            v6_endpoint = f"localhost:{v6.server_address[1]}"
            v4_endpoint = f"localhost:{v4.server_address[1]}"
        command = [args.binary, v6_endpoint, v4_endpoint, "127.0.0.1:0"]
        if args.config:
            file = Path(tmp) / "settings.toml"
            file.write_text(
                ('listen = "127.0.0.1:0"\n'
                 f'first_timeout_ms = {first_ms}\nfallback_delay_ms = {fallback_ms}\nroute_ttl_secs = {ttl}\n')
                + ('force_v4_domains = ["api4.ipify.org"]\n' if args.early_close else '')
                + f'[v6]\naddress = "{v6_endpoint}"\n'
                + ('connect_grace_ms = 1450\n' if args.early_close else '')
                + f'[v4]\naddress = "{v4_endpoint}"\nusername = "tester"\npassword = "secret"\n',
                encoding="utf-8",
            )
            route_env["V4_USER"] = "ignored-in-file-mode"
            command = [args.binary, "--config", str(file)]
        try:
            with subprocess.Popen(
                command,
                env=route_env,
                stderr=subprocess.PIPE, text=True,
            ) as proc:
                try:
                    while (line := proc.stderr.readline()):
                        if line.startswith("socks-route listening on "):
                            break
                        print(f"router startup: {line.strip()}", flush=True)
                    assert line, "socks-route exited before opening a listener"
                    proxy = ("127.0.0.1", int(line.strip().rsplit(":", 1)[1]))
                    checks(proxy, v6, v4, ttl)
                    if args.early_close:
                        check_early_close(proxy, v6, v4, args.race)
                    if args.race:
                        check_race(proxy, v6, v4)
                    if args.learn:
                        check_feedback(proxy, v6, v4)
                    if args.bench:
                        bench(proxy, v6.server_address[:2])
                finally:
                    proc.terminate()
                    proc.wait(timeout=5)
        finally:
            v6.shutdown()
            v4.shutdown()


if __name__ == "__main__":
    main()
