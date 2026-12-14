"""Blazar AMA agent: confined credential egress on an account's bound AMA.

The Hub opens this script over SSH (or sshd runs it as a forced command). It
reads exactly one JSON operation line on stdin, performs that operation, and
answers with one framed response on stdout.

Isolation rules:
- No credential ever arrives over the wire. Tokens are read only from this
  machine's private per-account directory, and are only ever written into the
  outbound TLS stream to api.anthropic.com.
- The egress upstream is pinned to api.anthropic.com. Request method, path,
  headers, and body size are validated before any network activity.
"""

import fcntl
import http.client
import json
import os
import re
import ssl
import sys
import time

MAX_LINE = 256 * 1024
MAX_BODY = 64 * 1024 * 1024
MAX_STORED = 256 * 1024
MAX_HEADER_VALUE = 16 * 1024

ACCOUNT = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}\Z")
TARGET = re.compile(r"/[!-~]{0,8191}\Z")
HEADER_NAME = re.compile(r"[!#$%&'*+.^_`|~A-Za-z0-9-]{1,256}\Z")
METHODS = {"GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"}
TOKEN_CHARS = re.compile(r"[!-~]{8,8192}\Z")

UPSTREAM_HOST = "api.anthropic.com"
UPSTREAM_PORT = 443
REFRESH_URL = "https://console.anthropic.com/v1/oauth/token"
OAUTH_CLIENT_ID = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
REFRESH_SLACK_MS = 120_000
CONNECT_TIMEOUT = 30

# Headers never forwarded in either direction, and the credential slots the
# agent owns. Everything else passes through so the CLI behaves natively.
DROP_REQUEST = {
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
    "authorization",
    "x-api-key",
}
DROP_RESPONSE = {
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
}


def die(message, status=502):
    emit(status, [], {"error": message})
    sys.exit(0)


def emit(status, headers, body=b""):
    out = sys.stdout.buffer
    out.write(json.dumps({"status": status, "headers": headers}).encode() + b"\n")
    out.write(body if isinstance(body, bytes) else json.dumps(body).encode())
    out.flush()


def read_frame():
    line = sys.stdin.buffer.readline(MAX_LINE + 1)
    if not line or len(line) > MAX_LINE or not line.endswith(b"\n"):
        die("missing or oversized frame", 400)
    try:
        frame = json.loads(line)
    except ValueError:
        die("frame is not JSON", 400)
    if not isinstance(frame, dict):
        die("frame is not an object", 400)
    return frame


def read_body(length):
    if not isinstance(length, int) or length < 0 or length > MAX_BODY:
        die("body length missing or out of range", 400)
    view = memoryview(bytearray(length))
    read = 0
    while read < length:
        chunk = sys.stdin.buffer.read(min(65536, length - read))
        if not chunk:
            die("body shorter than declared", 400)
        view[read : read + len(chunk)] = chunk
        read += len(chunk)
    return bytes(view)


def egress_root():
    home = os.environ.get("HOME") or ""
    if not os.path.isabs(home):
        die("no home directory")
    return os.path.join(home, ".blazar", "egress")


def account_dir(account):
    if not isinstance(account, str) or not ACCOUNT.fullmatch(account):
        die("invalid account name", 400)
    root = os.path.realpath(egress_root())
    d = os.path.realpath(os.path.join(root, account))
    if d != os.path.join(root, account):
        die("account directory escapes the egress root", 400)
    try:
        st = os.lstat(d)
    except FileNotFoundError:
        die("no credential is stored for this account", 401)
    if not os.path.isdir(d) or st.st_uid != os.geteuid() or st.st_mode & 0o077:
        die("account credential directory is not private", 401)
    return d


def read_secret(path, limit=MAX_STORED):
    st = os.lstat(path)
    if st.st_uid != os.geteuid() or st.st_mode & 0o077 or st.st_size > limit:
        die("stored credential is not private", 401)
    with open(path, "rb") as f:
        return f.read(limit + 1)


def refresh_oauth(path, data):
    oauth = data.get("claudeAiOauth") or {}
    rt = oauth.get("refreshToken")
    if not isinstance(rt, str) or not rt:
        die("stored login is expired and has no refresh token", 401)
    payload = json.dumps(
        {
            "grant_type": "refresh_token",
            "refresh_token": rt,
            "client_id": OAUTH_CLIENT_ID,
        }
    ).encode()
    conn = http.client.HTTPSConnection(
        "console.anthropic.com", 443, timeout=30, context=ssl.create_default_context()
    )
    try:
        conn.request(
            "POST",
            "/v1/oauth/token",
            body=payload,
            headers={"content-type": "application/json"},
        )
        resp = conn.getresponse()
        raw = resp.read(MAX_STORED)
    except (OSError, http.client.HTTPException) as e:
        die("login refresh is unreachable: %s" % type(e).__name__)
    finally:
        conn.close()
    # Only a refusal means the login is gone. A rate limit or a server error
    # says nothing about the credential and must not read as signed out.
    if resp.status == 429:
        die("login refresh is rate limited (429); try again later", 429)
    if resp.status >= 500:
        die("login refresh failed upstream (%d); try again later" % resp.status)
    if resp.status != 200:
        die("stored login refresh was refused; sign in again on this AMA", 401)
    try:
        fresh = json.loads(raw)
        access = fresh["access_token"]
    except (ValueError, KeyError):
        die("stored login refresh returned an unexpected format", 502)
    oauth["accessToken"] = access
    if isinstance(fresh.get("refresh_token"), str) and fresh["refresh_token"]:
        oauth["refreshToken"] = fresh["refresh_token"]
    if isinstance(fresh.get("expires_in"), (int, float)):
        oauth["expiresAt"] = int(time.time() * 1000 + fresh["expires_in"] * 1000)
    data["claudeAiOauth"] = oauth
    tmp = path + ".blazar-tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(json.dumps(data).encode())
    os.replace(tmp, path)
    return access


def credential(account):
    """Resolve the bearer for this account purely from local storage."""
    d = account_dir(account)
    token_path = os.path.join(d, "token")
    if os.path.isfile(token_path):
        try:
            token = read_secret(token_path, 8192).strip().decode("ascii", "strict")
        except (UnicodeDecodeError, ValueError):
            die("stored token is malformed", 401)
        if not TOKEN_CHARS.fullmatch(token):
            die("stored token is malformed", 401)
        return token
    cred_path = os.path.join(d, "credentials.json")
    if os.path.isfile(cred_path):
        try:
            data = json.loads(read_secret(cred_path))
        except ValueError:
            die("stored credentials are malformed", 401)
        oauth = data.get("claudeAiOauth") or {}
        access = oauth.get("accessToken")
        if not isinstance(access, str) or not access:
            die("stored credentials have no access token", 401)
        expires = oauth.get("expiresAt") or 0
        if not isinstance(expires, (int, float)):
            expires = 0
        if expires - time.time() * 1000 > REFRESH_SLACK_MS:
            return access
        # Refresh under a lock so concurrent requests do not race the file.
        with open(cred_path, "r+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            lock.seek(0)
            latest = json.loads(lock.read(MAX_STORED) or b"{}")
            latest_oauth = latest.get("claudeAiOauth") or {}
            latest_exp = latest_oauth.get("expiresAt") or 0
            if (
                isinstance(latest_oauth.get("accessToken"), str)
                and isinstance(latest_exp, (int, float))
                and latest_exp - time.time() * 1000 > REFRESH_SLACK_MS
            ):
                return latest_oauth["accessToken"]
            return refresh_oauth(cred_path, latest)
    die("no credential is stored for this account", 401)


def do_egress(account):
    request = read_frame()
    method = request.get("method")
    target = request.get("path")
    headers = request.get("headers")
    if method not in METHODS:
        die("unsupported method", 400)
    if (
        not isinstance(target, str)
        or not TARGET.fullmatch(target)
        or target.startswith("//")
        or ".." in target
    ):
        die("unsupported request path", 400)
    if not isinstance(headers, list) or len(headers) > 128:
        die("unsupported header list", 400)
    kept = []
    for pair in headers:
        if not (isinstance(pair, list) and len(pair) == 2):
            die("malformed header", 400)
        name, value = pair
        if (
            not isinstance(name, str)
            or not HEADER_NAME.fullmatch(name)
            or not isinstance(value, str)
            or len(value) > MAX_HEADER_VALUE
            or re.search(r"[\x00-\x08\x0a-\x1f\x7f]", value)
        ):
            die("malformed header", 400)
        if name.lower() not in DROP_REQUEST:
            kept.append((name, value))
    body = read_body(request.get("body"))
    token = credential(account)

    # Test hook: a plain-HTTP upstream for fixture servers. Never set on the AMA.
    override = os.environ.get("BLAZAR_AMA_UPSTREAM", "")
    plain = os.environ.get("BLAZAR_AMA_PLAIN") == "1"
    if override and re.fullmatch(r"[A-Za-z0-9.-]+:\d{1,5}", override):
        host, port = override.rsplit(":", 1)
        port = int(port)
    else:
        host, port = UPSTREAM_HOST, UPSTREAM_PORT
        plain = False
    cls = http.client.HTTPConnection if plain else http.client.HTTPSConnection
    kwargs = {"timeout": CONNECT_TIMEOUT}
    if not plain:
        kwargs["context"] = ssl.create_default_context()
    conn = cls(host, port, **kwargs)
    try:
        conn.putrequest(method, target)
        for name, value in kept:
            conn.putheader(name, value)
        conn.putheader("Authorization", "Bearer " + token)
        conn.putheader("Content-Length", str(len(body)))
        conn.endheaders(body if body else None)
        resp = conn.getresponse()
    except (OSError, http.client.HTTPException) as e:
        die("upstream is unreachable: %s" % type(e).__name__)
    out_headers = [
        [k, v] for k, v in resp.getheaders() if k.lower() not in DROP_RESPONSE
    ]
    out = sys.stdout.buffer
    out.write(
        json.dumps({"status": resp.status, "headers": out_headers}).encode() + b"\n"
    )
    try:
        while True:
            chunk = resp.read(65536)
            if not chunk:
                break
            out.write(chunk)
            out.flush()
    except BrokenPipeError:
        pass
    finally:
        conn.close()


def do_store(account):
    request = read_frame()
    kind = request.get("kind")
    if kind not in ("token", "credentials"):
        die("unsupported credential kind", 400)
    blob = read_body(request.get("body"))
    if not blob or len(blob) > MAX_STORED:
        die("credential is empty or too large", 400)
    d = account_dir(account)
    if kind == "token":
        try:
            token = blob.strip().decode("ascii", "strict")
        except UnicodeDecodeError:
            die("credential is malformed", 400)
        if not TOKEN_CHARS.fullmatch(token):
            die("credential is malformed", 400)
        path, payload = os.path.join(d, "token"), token.encode() + b"\n"
    else:
        try:
            data = json.loads(blob)
            access = data["claudeAiOauth"]["accessToken"]
        except (ValueError, KeyError, TypeError):
            die("credential is not a Claude credentials object", 400)
        if not isinstance(access, str) or not access:
            die("credential has no access token", 400)
        path, payload = os.path.join(d, "credentials.json"), blob
    tmp = path + ".blazar-tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(payload)
    os.replace(tmp, path)
    emit(200, [], {"ok": True})


def do_hold():
    while sys.stdin.buffer.read(65536):
        pass


def main():
    os.umask(0o077)
    op = read_frame()
    account = op.get("account")
    action = op.get("op")
    if action == "hold":
        do_hold()
    elif action == "egress":
        do_egress(account)
    elif action == "store":
        # Create the account directory here, before validation reads it.
        account_dir_for_store(account)
        do_store(account)
    else:
        die("unsupported operation", 400)


def account_dir_for_store(account):
    if not isinstance(account, str) or not ACCOUNT.fullmatch(account):
        die("invalid account name", 400)
    root = os.path.realpath(egress_root())
    os.makedirs(root, mode=0o700, exist_ok=True)
    d = os.path.realpath(os.path.join(root, account))
    if d != os.path.join(root, account):
        die("account directory escapes the egress root", 400)
    os.makedirs(d, mode=0o700, exist_ok=True)
    st = os.lstat(d)
    if not os.path.isdir(d) or st.st_uid != os.geteuid() or st.st_mode & 0o077:
        die("account credential directory is not private", 400)


if __name__ == "__main__":
    main()
