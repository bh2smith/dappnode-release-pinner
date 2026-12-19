"""Admits one temporary WireGuard peer per CI job.

POST /v1/peers takes a GitHub OIDC token and the job's own WireGuard public
key. If the token comes from an allowed repository, workflow and environment,
the key becomes a peer with one tunnel address for at most PEER_TTL seconds.
DELETE /v1/peers with the revoke token from that answer removes it sooner.

This server decides only who gets a tunnel. The firewall that gateway.sh sets
up decides what a tunnel reaches: the pin service's HTTPS port and nothing
else. The pin service still authorizes every request on its own.

Peers live only in memory and in the kernel. A restart removes all of them.
"""

import base64
import hmac
import ipaddress
import json
import os
import secrets
import signal
import ssl
import subprocess
import sys
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import jwt

GITHUB_ISSUER = "https://token.actions.githubusercontent.com"
LEEWAY = 60
INTERFACE = "wg0"
MAX_BODY = 4096
TLS_CERT = "/run/gateway/leaf.pem"
TLS_KEY = "/run/gateway/key.pem"


def setting(name, default=None):
    value = os.environ.get(name, default)
    if not value:
        sys.exit(f"{name} must be set")
    return value


AUDIENCE = setting("AUDIENCE")
REPOSITORY_IDS = {int(i) for i in setting("ALLOWED_REPOSITORY_IDS").split(",")}
ENVIRONMENT = setting("ENVIRONMENT", "ipfs-pin")
WORKFLOW = setting("WORKFLOW", ".github/workflows/release.yml")
JWKS_URL = setting("JWKS_URL", GITHUB_ISSUER + "/.well-known/jwks")
PUBLIC_HOST = setting("PUBLIC_HOST")
LISTEN_PORT = int(setting("LISTEN_PORT", "51821"))
TUNNEL = ipaddress.ip_interface(setting("TUNNEL_ADDRESS", "10.29.0.1/24"))
SERVICE_PORT = int(setting("SERVICE_PORT", "8443"))
SERVICE_UPSTREAM = setting("SERVICE_UPSTREAM", "release-pinner.public.dappnode:8080")
PEER_TTL = int(setting("PEER_TTL", "2400"))
MAX_PEERS = int(setting("MAX_PEERS", "4"))

POOL = [a for a in TUNNEL.network.hosts() if a != TUNNEL.ip]
if not 1 <= MAX_PEERS <= len(POOL):
    sys.exit(f"MAX_PEERS must be between 1 and {len(POOL)}")


def log(message):
    print(message, file=sys.stderr, flush=True)


class Refused(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status
        self.message = message


class SigningKeys:
    """GitHub's signing keys, reloaded on an unknown key ID at most once a
    minute, so made-up key IDs cannot make the gateway flood GitHub."""

    def __init__(self):
        self.lock = threading.Lock()
        self.keys = {}
        self.loaded = None

    def get(self, kid):
        with self.lock:
            stale = self.loaded is None or time.monotonic() - self.loaded >= 60
            if kid not in self.keys and stale:
                self.loaded = time.monotonic()
                try:
                    with urllib.request.urlopen(JWKS_URL, timeout=10) as response:
                        document = json.loads(response.read(1 << 20))
                    self.keys = {
                        k["kid"]: jwt.PyJWK(k, "RS256")
                        for k in document["keys"]
                        if k.get("kty") == "RSA" and "kid" in k
                    }
                except Exception as error:  # keep the keys we had
                    log(f"cannot load signing keys from {JWKS_URL}: {error}")
            return self.keys.get(kid)


KEYS = SigningKeys()
USED_TOKENS = {}  # jti -> expiry, so a token admits one peer
PEERS = {}  # public key -> peer
LOCK = threading.Lock()


def verify(token):
    """Returns the token's claims if it may open a tunnel."""
    try:
        kid = jwt.get_unverified_header(token).get("kid")
    except jwt.PyJWTError:
        raise Refused(401, "token is malformed")
    key = KEYS.get(kid)
    if key is None:
        raise Refused(401, "token is signed with an unknown key")
    try:
        claims = jwt.decode(
            token,
            key.key,
            algorithms=["RS256"],
            audience=AUDIENCE,
            issuer=GITHUB_ISSUER,
            leeway=LEEWAY,
            options={"require": ["exp", "iat", "iss", "aud", "jti"]},
        )
    except jwt.PyJWTError as error:
        raise Refused(401, f"token is invalid: {error}")

    now = time.time()
    with LOCK:
        for jti in [j for j, expiry in USED_TOKENS.items() if expiry < now]:
            del USED_TOKENS[jti]
        if claims["jti"] in USED_TOKENS:
            raise Refused(401, "token was already used")
        USED_TOKENS[claims["jti"]] = claims["exp"] + LEEWAY

    repository = str(claims.get("repository", ""))
    ref = str(claims.get("ref", ""))
    if (
        str(claims.get("event_name", "")).startswith("pull_request")
        or ref.startswith("refs/pull/")
        or claims.get("head_ref")
    ):
        raise Refused(403, f"{repository}: pull request jobs may not connect")
    try:
        repository_id = int(claims.get("repository_id"))
    except (TypeError, ValueError):
        repository_id = None
    if repository_id not in REPOSITORY_IDS:
        raise Refused(403, f"repository {repository} may not connect")
    if claims.get("workflow_ref") != f"{repository}/{WORKFLOW}@{ref}":
        raise Refused(403, f"workflow {claims.get('workflow_ref')} may not connect")
    if claims.get("environment") != ENVIRONMENT:
        raise Refused(403, f"the job must run in environment {ENVIRONMENT}")
    return claims


def wg(*args):
    subprocess.run(["wg", *args], check=True, capture_output=True, timeout=10)


def add_peer(public_key, ttl, claims):
    with LOCK:
        if public_key in PEERS:
            raise Refused(409, "this public key is already a peer")
        if len(PEERS) >= MAX_PEERS:
            raise Refused(503, "too many peers are connected; try again later")
        taken = {peer["address"] for peer in PEERS.values()}
        address = next(a for a in POOL if a not in taken)
        wg("set", INTERFACE, "peer", public_key, "allowed-ips", f"{address}/32")
        peer = {
            "address": address,
            "expires_at": int(time.time()) + ttl,
            "revoke_token": secrets.token_urlsafe(32),
            "who": f"{claims['repository']} run {claims.get('run_id')}",
        }
        PEERS[public_key] = peer
    log(f"admitted {peer['who']} as {address} for {ttl}s")
    return peer


def remove_peer(public_key, why):
    peer = PEERS.pop(public_key)
    wg("set", INTERFACE, "peer", public_key, "remove")
    log(f"removed {peer['who']} at {peer['address']}: {why}")


def revoke(token):
    with LOCK:
        for public_key, peer in list(PEERS.items()):
            if hmac.compare_digest(peer["revoke_token"].encode(), token.encode()):
                remove_peer(public_key, "revoked")
                return
    raise Refused(404, "no peer has this revoke token")


def remove_expired():
    now = time.time()
    with LOCK:
        for public_key, peer in list(PEERS.items()):
            if peer["expires_at"] <= now:
                remove_peer(public_key, "expired")


def valid_public_key(value):
    try:
        return isinstance(value, str) and len(base64.b64decode(value, validate=True)) == 32
    except ValueError:
        return False


class Handler(BaseHTTPRequestHandler):
    server_version = "release-pinner-wireguard"
    sys_version = ""
    timeout = 10

    def setup(self):
        super().setup()
        # TLS starts here, in this request's thread and under its timeout,
        # so a slow client cannot stall the accept loop.
        self.connection.do_handshake()

    def log_message(self, format, *args):
        pass

    def answer(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Cache-Control", "no-store")
        if body is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
        log(f"{self.client_address[0]} {self.command} {self.path} {status}")

    def bearer(self):
        scheme, _, token = self.headers.get("Authorization", "").partition(" ")
        if scheme.lower() != "bearer" or not token:
            raise Refused(401, "send Authorization: Bearer <token>")
        return token.strip()

    def do_POST(self):
        try:
            if self.path != "/v1/peers":
                raise Refused(404, "not found")
            token = self.bearer()
            length = int(self.headers.get("Content-Length") or 0)
            if not 0 < length <= MAX_BODY:
                raise Refused(400, f"send a JSON body of at most {MAX_BODY} bytes")
            try:
                body = json.loads(self.rfile.read(length))
            except ValueError:
                raise Refused(400, "the body is not JSON")
            if not isinstance(body, dict) or set(body) - {"public_key", "ttl_seconds"}:
                raise Refused(400, "send only public_key and ttl_seconds")
            public_key = body.get("public_key")
            if not valid_public_key(public_key):
                raise Refused(400, "public_key must be a base64 WireGuard public key")
            ttl = body.get("ttl_seconds", PEER_TTL)
            if type(ttl) is not int or not 1 <= ttl <= PEER_TTL:
                raise Refused(400, f"ttl_seconds must be between 1 and {PEER_TTL}")
            # Check the body before the token, so a bad body does not use it up.
            claims = verify(token)
            peer = add_peer(public_key, ttl, claims)
        except Refused as refused:
            return self.answer(refused.status, {"message": refused.message})
        self.answer(
            201,
            {
                "address": f"{peer['address']}/32",
                "server_public_key": SERVER_PUBLIC_KEY,
                "endpoint": f"{PUBLIC_HOST}:{LISTEN_PORT}",
                "allowed_ips": f"{TUNNEL.ip}/32",
                "service_url": f"https://{TUNNEL.ip}:{SERVICE_PORT}",
                "expires_at": peer["expires_at"],
                "revoke_token": peer["revoke_token"],
            },
        )

    def do_DELETE(self):
        try:
            if self.path != "/v1/peers":
                raise Refused(404, "not found")
            revoke(self.bearer())
        except Refused as refused:
            return self.answer(refused.status, {"message": refused.message})
        self.answer(204)

    def do_GET(self):
        self.answer(404, {"message": "not found"})


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        log(f"{client_address[0]}: {sys.exc_info()[1]!r}")


def stop(signum, frame):
    raise SystemExit(0)


SERVER_PUBLIC_KEY = subprocess.run(
    ["wg", "show", INTERFACE, "public-key"], check=True, capture_output=True, text=True
).stdout.strip()

if __name__ == "__main__":
    signal.signal(signal.SIGTERM, stop)
    # The pin service's HTTPS port, on the tunnel address only.
    proxy = subprocess.Popen(
        [
            "socat",
            f"OPENSSL-LISTEN:{SERVICE_PORT},bind={TUNNEL.ip},reuseaddr,fork,max-children=8,"
            f"cert={TLS_CERT},key={TLS_KEY},verify=0,openssl-min-proto-version=TLS1.2",
            f"TCP:{SERVICE_UPSTREAM}",
        ]
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(TLS_CERT, TLS_KEY)
    server = Server(("0.0.0.0", LISTEN_PORT), Handler)
    server.socket = context.wrap_socket(
        server.socket, server_side=True, do_handshake_on_connect=False
    )
    threading.Thread(target=server.serve_forever, daemon=True).start()
    log(
        f"enrolling peers on https://{PUBLIC_HOST}:{LISTEN_PORT}/v1/peers; "
        f"forwarding https://{TUNNEL.ip}:{SERVICE_PORT} to {SERVICE_UPSTREAM}"
    )
    try:
        while proxy.poll() is None:
            time.sleep(2)
            remove_expired()
        log(f"the TLS proxy exited with status {proxy.returncode}")
        sys.exit(1)
    finally:
        proxy.terminate()
