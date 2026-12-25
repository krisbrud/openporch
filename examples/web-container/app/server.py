"""A small web server that reports whether it can sign in to its database.

It uses the Python standard library alone, so it runs on the stock
`python:3.13-alpine` image with this file mounted from a ConfigMap; no image needs
building. It speaks just enough of the PostgreSQL protocol to sign in:
TLS when the server offers it, then SCRAM-SHA-256, MD5 or a plain password.

Settings come from the environment: PORT, GREETING, BUCKET, and the libpq
variables PGHOST, PGPORT, PGDATABASE, PGUSER and PGPASSWORD.

  GET /        {"greeting", "bucket", "database": "ok" or why not}
  GET /health  200 when the database accepts the sign-in, 503 otherwise
"""

import base64
import hashlib
import hmac
import json
import os
import secrets
import socket
import ssl
import struct
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHECK_EVERY = 5.0
TIMEOUT = 5.0

_lock = threading.Lock()
_last = (0.0, "not checked yet")


class DatabaseError(Exception):
    pass


def _message(sock):
    """Reads one backend message: its type and body."""
    head = _exactly(sock, 5)
    kind, length = head[:1], struct.unpack("!I", head[1:])[0]
    return kind, _exactly(sock, length - 4)


def _exactly(sock, n):
    data = b""
    while len(data) < n:
        chunk = sock.recv(n - len(data))
        if not chunk:
            raise DatabaseError("the server closed the connection")
        data += chunk
    return data


def _send(sock, kind, body):
    sock.sendall(kind + struct.pack("!I", len(body) + 4) + body)


def _error(body):
    """The message of an ErrorResponse, without anything but its text."""
    fields = {}
    for part in body.split(b"\0"):
        if part:
            fields[part[:1]] = part[1:].decode(errors="replace")
    return fields.get(b"M", "unknown error")


def _scram(sock, user, password, mechanisms):
    if "SCRAM-SHA-256" not in mechanisms:
        raise DatabaseError("the server offers no SCRAM-SHA-256")
    nonce = base64.b64encode(secrets.token_bytes(18)).decode()
    first_bare = "n=,r=" + nonce
    first = ("n,," + first_bare).encode()
    _send(sock, b"p", b"SCRAM-SHA-256\0" + struct.pack("!I", len(first)) + first)
    kind, body = _message(sock)
    if kind == b"E":
        raise DatabaseError(_error(body))
    if kind != b"R" or struct.unpack("!I", body[:4])[0] != 11:
        raise DatabaseError("unexpected SCRAM exchange")
    server_first = body[4:].decode()
    attrs = dict(item.split("=", 1) for item in server_first.split(","))
    if not attrs["r"].startswith(nonce):
        raise DatabaseError("the server's SCRAM nonce does not extend ours")
    salted = hashlib.pbkdf2_hmac(
        "sha256", password.encode(), base64.b64decode(attrs["s"]), int(attrs["i"])
    )
    client_key = hmac.digest(salted, b"Client Key", "sha256")
    stored_key = hashlib.sha256(client_key).digest()
    final_bare = "c=biws,r=" + attrs["r"]
    auth = ",".join([first_bare, server_first, final_bare]).encode()
    signature = hmac.digest(stored_key, auth, "sha256")
    proof = bytes(a ^ b for a, b in zip(client_key, signature))
    final = final_bare + ",p=" + base64.b64encode(proof).decode()
    _send(sock, b"p", final.encode())
    kind, body = _message(sock)
    if kind == b"E":
        raise DatabaseError(_error(body))
    server_key = hmac.digest(salted, b"Server Key", "sha256")
    expected = "v=" + base64.b64encode(hmac.digest(server_key, auth, "sha256")).decode()
    if kind != b"R" or struct.unpack("!I", body[:4])[0] != 12 or body[4:].decode() != expected:
        raise DatabaseError("the server did not prove it knows the password")


def sign_in():
    """Signs in to the database and returns, or raises why it could not."""
    host = os.environ.get("PGHOST", "")
    if not host:
        raise DatabaseError("PGHOST is not set")
    port = int(os.environ.get("PGPORT") or 5432)
    user = os.environ.get("PGUSER", "")
    password = os.environ.get("PGPASSWORD", "")
    database = os.environ.get("PGDATABASE") or user
    sock = socket.create_connection((host, port), timeout=TIMEOUT)
    try:
        # SSLRequest: RDS requires TLS by default. Its certificate authority
        # is not in the image, so the connection is encrypted but the server
        # is not verified: good enough to check a sign-in, not to trust data.
        sock.sendall(struct.pack("!II", 8, 80877103))
        if _exactly(sock, 1) == b"S":
            context = ssl.create_default_context()
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE
            sock = context.wrap_socket(sock)
        params = b"user\0" + user.encode() + b"\0database\0" + database.encode() + b"\0\0"
        sock.sendall(struct.pack("!II", len(params) + 8, 196608) + params)
        while True:
            kind, body = _message(sock)
            if kind == b"E":
                raise DatabaseError(_error(body))
            if kind == b"Z":
                _send(sock, b"X", b"")
                return
            if kind != b"R":
                continue
            code = struct.unpack("!I", body[:4])[0]
            if code == 0:
                continue
            if code == 3:
                _send(sock, b"p", password.encode() + b"\0")
            elif code == 5:
                inner = hashlib.md5((password + user).encode()).hexdigest()
                outer = hashlib.md5(inner.encode() + body[4:8]).hexdigest()
                _send(sock, b"p", b"md5" + outer.encode() + b"\0")
            elif code == 10:
                mechanisms = body[4:].decode().split("\0")
                _scram(sock, user, password, mechanisms)
            else:
                raise DatabaseError(f"unsupported authentication method {code}")
    finally:
        sock.close()


def database_status():
    """`ok`, or why the database cannot be signed in to; checked at most
    every few seconds."""
    global _last
    with _lock:
        checked, status = _last
        if time.monotonic() - checked < CHECK_EVERY:
            return status
        try:
            sign_in()
            status = "ok"
        except Exception as e:  # noqa: BLE001 - any failure is reported, not raised
            status = f"cannot sign in: {type(e).__name__}: {e}"
        _last = (time.monotonic(), status)
        return status


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/health":
            status = database_status()
            self._json(200 if status == "ok" else 503, {"database": status})
        elif self.path == "/":
            self._json(
                200,
                {
                    "greeting": os.environ.get("GREETING", "Hello"),
                    "bucket": os.environ.get("BUCKET", ""),
                    "database": database_status(),
                },
            )
        else:
            self._json(404, {"error": "not found"})

    def _json(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    port = int(os.environ.get("PORT") or 8080)
    print(f"listening on port {port}", flush=True)
    ThreadingHTTPServer(("", port), Handler).serve_forever()
