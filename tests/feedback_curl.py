#!/usr/bin/env python3
"""End-to-end test using real curl TLS, two mock SOCKS exits, and no public DNS."""
import pathlib
import socket
import socketserver
import ssl
import subprocess
import sys
import tempfile
import threading

from check import OK, read, read_addr

HOST = "api.ipify.test"


class Exit(socketserver.BaseRequestHandler):
    def handle(self):
        sock = self.request
        assert read(sock, 3) == b"\x05\x01\x00"
        sock.sendall(b"\x05\x00")
        assert read(sock, 4) == b"\x05\x01\x00\x03"
        assert read_addr(sock, 3) == (HOST.encode(), b"\x01\xbb")
        self.server.log.append("connect")
        sock.sendall(OK)
        if self.server.tls is None:
            # Deliberately fail after receiving TLS data, not during SOCKS.
            first = read(sock, 5)
            assert first[0] == 22
            read(sock, int.from_bytes(first[3:5], "big"))
            self.server.log.append("client-hello")
            sock.shutdown(socket.SHUT_WR)
            return
        with self.server.tls.wrap_socket(sock, server_side=True) as secure:
            request = b""
            while b"\r\n\r\n" not in request:
                data = secure.recv(4096)
                assert data
                request += data
            assert request.startswith(b"GET / HTTP/")
            self.server.log.append("one-http-request")
            secure.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nv4-works")


def main(binary):
    with (
        tempfile.TemporaryDirectory() as tmp,
        socketserver.ThreadingTCPServer(("127.0.0.1", 0), Exit) as v6,
        socketserver.ThreadingTCPServer(("127.0.0.1", 0), Exit) as v4,
    ):
        root = pathlib.Path(tmp)
        cert, key, config = [root / n for n in ("cert.pem", "key.pem", "config.toml")]
        subprocess.run(
            ["openssl", "req", "-x509", "-nodes", "-newkey", "rsa:2048", "-days", "1",
             "-subj", f"/CN={HOST}", "-addext", f"subjectAltName=DNS:{HOST}",
             "-keyout", str(key), "-out", str(cert)],
            check=True, capture_output=True,
        )
        v6.tls = None
        v4.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        v4.tls.load_cert_chain(cert, key)
        for srv in (v6, v4):
            srv.log = []
            threading.Thread(target=srv.serve_forever, daemon=True).start()
        config.write_text(
            'listen = "127.0.0.1:0"\nfallback_delay_ms = 250\n'
            f'[v6]\naddress = "127.0.0.1:{v6.server_address[1]}"\n'
            f'[v4]\naddress = "127.0.0.1:{v4.server_address[1]}"\n'
        )
        try:
            with subprocess.Popen([binary, "--config", str(config)], stderr=subprocess.PIPE, text=True) as proc:
                try:
                    ready = proc.stderr.readline()
                    assert ready.startswith("socks-route listening on "), ready
                    proxy = ready.strip().split()[-1]
                    command = [
                        "curl", "-sS", "--max-time", "8", "--noproxy", "",
                        "--proxy", f"socks5h://{proxy}", "--cacert", str(cert), f"https://{HOST}/",
                    ]
                    first = subprocess.run(command, capture_output=True, text=True)
                    assert first.returncode == 35, (first.returncode, first.stderr)
                    assert v6.log == ["connect", "client-hello"] and not v4.log, (v6.log, v4.log)
                    second = subprocess.run(command, capture_output=True, text=True)
                    assert second.returncode == 0 and second.stdout == "v4-works", second.stderr
                    assert v6.log == ["connect", "client-hello"], v6.log
                    assert v4.log == ["connect", "one-http-request"], v4.log
                    print("PASS: first curl TLS attempt returns 35; second succeeds via v4, no replay")
                finally:
                    proc.terminate()
                    proc.wait(timeout=5)
        finally:
            for srv in (v6, v4):
                srv.shutdown()


if __name__ == "__main__":
    main(sys.argv[1])
