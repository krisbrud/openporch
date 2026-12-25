"""A small web server that reports whether it can sign in to its database and
write to its bucket.

It uses the Python standard library alone, so it runs on the stock
`python:3.13-alpine` image with this file mounted from a ConfigMap; no image needs
building. It speaks just enough of the PostgreSQL protocol to sign in:
TLS when the server offers it, then SCRAM-SHA-256, MD5 or a plain password.
It writes and reads back an object, `openporch-check/<pod name>.txt`, in the
bucket with credentials from EKS Pod Identity, signing the S3 requests itself
(Signature Version 4), at most once a minute once it worked.

Settings come from the environment: PORT, GREETING, BUCKET, BUCKET_REGION, the
libpq variables PGHOST, PGPORT, PGDATABASE, PGUSER and PGPASSWORD, and the
AWS_CONTAINER_CREDENTIALS_FULL_URI and AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE
that EKS Pod Identity sets. AWS_ENDPOINT_URL_S3, as the AWS SDKs read it, points
the bucket requests at another endpoint, path-style.

  GET /        {"greeting", "bucket", "database", "storage": "ok" or why not}
  GET /health  200 when the database accepts the sign-in and the bucket the
               write, 503 otherwise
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
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHECK_EVERY = 5.0
# Each storage check writes an object, which S3 bills.
STORAGE_CHECK_EVERY = 60.0
TIMEOUT = 5.0
# Each pod writes its own object, so pods never read back another's.
CHECK_KEY = f"openporch-check/{socket.gethostname()}.txt"
# The Pod Identity endpoint is on the node's link-local address, never behind
# a proxy.
_direct = urllib.request.build_opener(urllib.request.ProxyHandler({}))

_lock = threading.Lock()
_last = (0.0, "not checked yet")
_storage_lock = threading.Lock()
_storage_last = (0.0, "not checked yet")
_credentials = None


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


class StorageError(Exception):
    pass


def credentials():
    """The pod's AWS credentials from EKS Pod Identity, fetched again five
    minutes before they expire."""
    global _credentials
    if _credentials and _credentials["expires"] - time.time() > 300:
        return _credentials
    uri = os.environ.get("AWS_CONTAINER_CREDENTIALS_FULL_URI", "")
    if not uri:
        raise StorageError(
            "no AWS credentials: AWS_CONTAINER_CREDENTIALS_FULL_URI is not set, "
            "so EKS Pod Identity gave this pod no role"
        )
    request = urllib.request.Request(uri)
    token_file = os.environ.get("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "")
    if token_file:
        with open(token_file, encoding="utf-8") as f:
            request.add_header("Authorization", f.read().strip())
    with _direct.open(request, timeout=TIMEOUT) as response:
        body = json.load(response)
    expires = datetime.fromisoformat(body["Expiration"].replace("Z", "+00:00"))
    _credentials = {
        "key": body["AccessKeyId"],
        "secret": body["SecretAccessKey"],
        "token": body.get("Token", ""),
        "expires": expires.timestamp(),
    }
    return _credentials


def _hmac(key, text):
    return hmac.digest(key, text.encode(), "sha256")


def s3_request(method, key, body=b""):
    """Sends one signed request for `key` in the bucket and returns the
    response body."""
    bucket = os.environ.get("BUCKET", "")
    region = os.environ.get("BUCKET_REGION", "")
    if not bucket or not region:
        raise StorageError("BUCKET or BUCKET_REGION is not set")
    creds = credentials()
    endpoint = os.environ.get("AWS_ENDPOINT_URL_S3", "")
    if endpoint:
        parts = urllib.parse.urlsplit(endpoint)
        scheme, host = parts.scheme, parts.netloc
        path = f"{parts.path.rstrip('/')}/{bucket}/{key}"
    else:
        scheme, host, path = "https", f"{bucket}.s3.{region}.amazonaws.com", f"/{key}"
    path = urllib.parse.quote(path, safe="/-_.~")
    now = datetime.now(timezone.utc)
    stamp, day = now.strftime("%Y%m%dT%H%M%SZ"), now.strftime("%Y%m%d")
    payload = hashlib.sha256(body).hexdigest()
    headers = {"host": host, "x-amz-content-sha256": payload, "x-amz-date": stamp}
    if creds["token"]:
        headers["x-amz-security-token"] = creds["token"]
    signed = ";".join(sorted(headers))
    canonical = "\n".join(
        [method, path, ""]
        + [f"{name}:{headers[name]}" for name in sorted(headers)]
        + ["", signed, payload]
    )
    scope = f"{day}/{region}/s3/aws4_request"
    to_sign = "\n".join(
        ["AWS4-HMAC-SHA256", stamp, scope, hashlib.sha256(canonical.encode()).hexdigest()]
    )
    key_bytes = ("AWS4" + creds["secret"]).encode()
    for part in (day, region, "s3", "aws4_request"):
        key_bytes = _hmac(key_bytes, part)
    signature = hmac.digest(key_bytes, to_sign.encode(), "sha256").hex()
    headers["Authorization"] = (
        f"AWS4-HMAC-SHA256 Credential={creds['key']}/{scope}, "
        f"SignedHeaders={signed}, Signature={signature}"
    )
    del headers["host"]
    request = urllib.request.Request(
        f"{scheme}://{host}{path}", data=body if method == "PUT" else None,
        method=method, headers=headers,
    )
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
            return response.read()
    except urllib.error.HTTPError as e:
        # S3 says why in an XML `Code`, which holds nothing secret.
        text = e.read().decode(errors="replace")
        code = text.split("<Code>", 1)[-1].split("</Code>", 1)[0] if "<Code>" in text else ""
        raise StorageError(f"S3 answered {e.code} {code}".strip()) from None


def storage_status():
    """`ok` once an object written to the bucket reads back the same, or why
    not; checked at most every few seconds."""
    global _storage_last
    with _storage_lock:
        checked, status = _storage_last
        if status == "ok" and time.monotonic() - checked < STORAGE_CHECK_EVERY:
            return status
        if status != "ok" and time.monotonic() - checked < CHECK_EVERY:
            return status
        try:
            written = f"checked at {time.time():.0f}".encode()
            s3_request("PUT", CHECK_KEY, written)
            if s3_request("GET", CHECK_KEY) != written:
                raise StorageError("the object read back differs")
            status = "ok"
        except Exception as e:  # noqa: BLE001 - any failure is reported, not raised
            status = f"cannot write to the bucket: {type(e).__name__}: {e}"
        _storage_last = (time.monotonic(), status)
        return status


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/health":
            status = {"database": database_status(), "storage": storage_status()}
            ok = all(v == "ok" for v in status.values())
            self._json(200 if ok else 503, status)
        elif self.path == "/":
            self._json(
                200,
                {
                    "greeting": os.environ.get("GREETING", "Hello"),
                    "bucket": os.environ.get("BUCKET", ""),
                    "database": database_status(),
                    "storage": storage_status(),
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
