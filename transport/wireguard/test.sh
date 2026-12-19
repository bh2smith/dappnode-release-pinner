#!/usr/bin/env bash
# Tests the WireGuard gateway end to end on a Linux machine with Docker, sudo
# and the wireguard kernel module, such as a GitHub-hosted runner.
#
# It runs the real pin service, Kubo and the gateway on a private network that
# stands in for dncore_network. The CI side of the tunnel lives in its own
# network namespace, so its only route to that network is the tunnel. Tokens
# are signed with the service's test key, which the gateway trusts here.
#
# usage: test.sh PATH_TO_RELEASE_PINNER_SERVICE_BINARY
set -euo pipefail

binary=$(realpath "${1:?usage: test.sh SERVICE_BINARY}")
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/wireguard-test.XXXXXX")
image=release-pinner-wireguard:test
net=dncore_test
subnet=172.30.99.0/24
kubo=172.30.99.5
gateway=172.30.99.10
service=172.30.99.20
jwks=172.30.99.30
audience=https://pinner.example.invalid/wireguard

cleanup() {
  status=$?
  if [ "$status" != 0 ]; then
    for c in gateway pinner; do echo "--- $c logs"; docker logs "$c" 2>&1 | tail -50 || true; done
  fi
  docker rm -f gateway pinner kubo jwks oidc >/dev/null 2>&1 || true
  docker network rm "$net" >/dev/null 2>&1 || true
  sudo ip netns del ci 2>/dev/null || true
  sudo wg-quick down pinner 2>/dev/null || true
  sudo rm -f /etc/wireguard/pinner.conf /etc/wireguard/wgci-test.key
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT

pass() { echo "ok: $*"; }
fail() { echo "::error::$*"; exit 1; }

sudo modprobe wireguard
command -v wg >/dev/null || sudo apt-get install -y -qq wireguard-tools >/dev/null
docker build -q -t "$image" "$here" >/dev/null

# Forwarding must be off, or the gateway refuses to start.
if docker run --rm --cap-add NET_ADMIN --sysctl net.ipv4.ip_forward=1 \
  -e PUBLIC_HOST=x -e AUDIENCE=x -e ALLOWED_REPOSITORY_IDS=1 "$image" > "$work/fwd.log" 2>&1; then
  fail "the gateway started with IP forwarding on"
fi
grep -q 'IP forwarding is on' "$work/fwd.log" || fail "unexpected refusal: $(cat "$work/fwd.log")"
pass "the gateway refuses to start with IP forwarding on"

docker network create --subnet "$subnet" "$net" >/dev/null
docker run -d --name kubo --network "$net" --ip "$kubo" --network-alias ipfs.dappnode ipfs/kubo:v0.43.1 >/dev/null
docker run -d --name jwks --network "$net" --ip "$jwks" --network-alias jwks \
  -v "$repo/service/testdata:/t:ro" --entrypoint python3 "$image" -m http.server 8000 -d /t >/dev/null

# The real service, configured as the Dappnode package runs it.
sed -e 's/^  listen: .*/  listen: 0.0.0.0:8080/' -e '/^  tls:/,+2d' \
  "$repo/service/config.example.yaml" > "$work/config.yaml"
docker run -d --name pinner --network "$net" --ip "$service" --network-alias release-pinner.public.dappnode \
  -v "$binary:/usr/local/bin/release-pinner-service:ro" -v "$work/config.yaml:/etc/release-pinner/config.yaml:ro" \
  -v /etc/ssl/certs:/etc/ssl/certs:ro ubuntu:24.04 release-pinner-service >/dev/null
for _ in $(seq 60); do docker logs pinner 2>&1 | grep 'serving the pin API' >/dev/null && break; sleep 2; done
docker logs pinner 2>&1 | grep 'serving the pin API' >/dev/null || fail "the service did not start"

docker run -d --name gateway --network "$net" --ip "$gateway" \
  --cap-add NET_ADMIN --sysctl net.ipv4.ip_forward=0 \
  -e PUBLIC_HOST="$gateway" -e AUDIENCE="$audience" -e ALLOWED_REPOSITORY_IDS=123456789 \
  -e JWKS_URL=http://jwks:8000/oidc-test-jwks.json "$image" >/dev/null
for _ in $(seq 30); do docker logs gateway 2>&1 | grep 'enrolling peers' >/dev/null && break; sleep 1; done
docker logs gateway 2>&1 | grep 'enrolling peers' >/dev/null || fail "the gateway did not start"
docker exec gateway cat /data/ca.pem > "$work/ca.pem"
[ "$(docker exec gateway cat /proc/sys/net/ipv4/ip_forward)" = 0 ] || fail "forwarding is on in the gateway"

# A GitHub-like OIDC token signed with the test key. The argument overrides claims.
cat > "$work/make_token.py" <<'EOF'
import json, sys, time, uuid, jwt
now = int(time.time())
claims = {
    "iss": "https://token.actions.githubusercontent.com",
    "aud": "https://pinner.example.invalid/wireguard",
    "iat": now, "nbf": now, "exp": now + 300, "jti": str(uuid.uuid4()),
    "repository": "owner/example", "repository_id": "123456789",
    "ref": "refs/tags/v0.1.0",
    "workflow_ref": "owner/example/.github/workflows/release.yml@refs/tags/v0.1.0",
    "event_name": "release", "environment": "ipfs-pin", "run_id": "1",
}
claims.update(json.loads(sys.argv[1]))
print(jwt.encode(claims, open("/t/oidc-test-key.pem").read(), algorithm="RS256", headers={"kid": "test-key"}))
EOF
token() {
  docker run --rm -v "$repo/service/testdata:/t:ro" -v "$work/make_token.py:/scripts/make_token.py:ro" \
    --entrypoint python3 "$image" /scripts/make_token.py "${1:-"{}"}"
}
# enroll TOKEN BODY prints the status and leaves the answer in $work/out.
enroll() {
  curl -sS --cacert "$work/ca.pem" -o "$work/out" -w '%{http_code}' -H "Authorization: Bearer $1" \
    -H 'Content-Type: application/json' --data "$2" "https://$gateway:51821/v1/peers"
}
revoke() {
  curl -sS --cacert "$work/ca.pem" -o "$work/out" -w '%{http_code}' -X DELETE \
    -H "Authorization: Bearer $1" "https://$gateway:51821/v1/peers"
}
expect() {
  [ "$1" = "$2" ] || fail "$3: expected $2, got $1: $(cat "$work/out")"
  pass "$3"
}
peers() { docker exec gateway wg show wg0 peers; }

key=$(wg genkey)
pub=$(printf '%s' "$key" | wg pubkey)
body="{\"public_key\":\"$pub\"}"

# Who may open a tunnel.
expect "$(enroll '' "$body")" 401 "a request without a token is refused"
expect "$(enroll "$(token '{"aud":"https://pinner.example.invalid"}')" "$body")" 401 "the pin service's audience is refused"
expect "$(enroll "$(token '{"iat":1,"nbf":1,"exp":2}')" "$body")" 401 "an expired token is refused"
expect "$(enroll "$(token '{"repository_id":"987654321"}')" "$body")" 403 "another repository is refused"
expect "$(enroll "$(token '{"event_name":"pull_request","ref":"refs/pull/1/merge","workflow_ref":"owner/example/.github/workflows/release.yml@refs/pull/1/merge"}')" "$body")" 403 "a pull request job is refused"
expect "$(enroll "$(token '{"environment":"other"}')" "$body")" 403 "another environment is refused"
expect "$(enroll "$(token '{"workflow_ref":"owner/example/.github/workflows/other.yml@refs/tags/v0.1.0"}')" "$body")" 403 "another workflow is refused"
good=$(token)
expect "$(enroll "$good" '{"public_key":"not-a-key"}')" 400 "a malformed public key is refused"
expect "$(enroll "$good" "{\"public_key\":\"$pub\",\"ttl_seconds\":999999}")" 400 "a TTL above the limit is refused"
[ -z "$(peers)" ] || fail "a refused request added a peer"

# A bad body does not use up the token, so the same token now enrolls once.
expect "$(enroll "$good" "$body")" 201 "an allowed job is admitted"
cp "$work/out" "$work/peer.json"
other=$(wg genkey | wg pubkey)
expect "$(enroll "$good" "{\"public_key\":\"$other\"}")" 401 "a replayed token is refused"
[ "$(peers)" = "$pub" ] || fail "the gateway should have exactly the admitted peer"

field() { python3 -c "import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])" "$work/peer.json" "$1"; }
address=$(field address)
url=$(field service_url)
tunnel_ip=$(field allowed_ips)
tunnel_ip=${tunnel_ip%/32}
[ "$(field endpoint)" = "$gateway:51821" ] || fail "unexpected endpoint $(field endpoint)"

# The CI side: a WireGuard interface whose socket stays in this namespace, moved
# into namespace ci, where the tunnel is the only route.
sudo ip netns add ci
sudo ip -n ci link set lo up
sudo ip link add wgci type wireguard
# Ubuntu's AppArmor profile lets wg read keys only under /etc/wireguard.
sudo install -D -m 600 /dev/stdin /etc/wireguard/wgci-test.key <<< "$key"
sudo wg set wgci private-key /etc/wireguard/wgci-test.key peer "$(field server_public_key)" \
  endpoint "$(field endpoint)" allowed-ips "$tunnel_ip/32" persistent-keepalive 5
sudo ip link set wgci netns ci
sudo ip -n ci address add "$address" dev wgci
sudo ip -n ci link set wgci up
sudo ip -n ci route add "$tunnel_ip/32" dev wgci
in_ci() { sudo ip netns exec ci env CURL_CA_BUNDLE="$work/ca.pem" "$@"; }

# The single host route reaches the pin API and nothing else on the gateway.
in_ci "$repo/transport/check-endpoint.sh" "$url" "$tunnel_ip:51821" "$tunnel_ip:22" "$tunnel_ip:8080"

# A peer that routes the whole network into the tunnel still reaches only the
# pin API: the gateway forwards nothing.
sudo ip netns exec ci wg set wgci peer "$(field server_public_key)" allowed-ips "$tunnel_ip/32,$subnet"
sudo ip -n ci route add "$subnet" dev wgci
in_ci "$repo/transport/check-endpoint.sh" "$url" \
  "$service:8080" "$kubo:5001" "$jwks:8000" "$gateway:51821"

# Revoking removes the peer, and the tunnel stops working.
expect "$(revoke wrong-token)" 404 "a wrong revoke token is refused"
expect "$(revoke "$(field revoke_token)")" 204 "the job revokes its peer"
[ -z "$(peers)" ] || fail "the revoked peer is still on the gateway"
if in_ci curl -sS --max-time 5 -o /dev/null "$url/v1/pins" 2>/dev/null; then
  fail "the service is reachable after revocation"
fi
pass "the service is unreachable after revocation"
expect "$(revoke "$(field revoke_token)")" 404 "a second revoke finds nothing"

# A peer the job never revokes expires on its own.
expect "$(enroll "$(token)" "{\"public_key\":\"$other\",\"ttl_seconds\":3}")" 201 "a job is admitted for 3 seconds"
[ "$(peers)" = "$other" ] || fail "the short-lived peer was not added"
sleep 8
[ -z "$(peers)" ] || fail "the expired peer is still on the gateway"
pass "an unrevoked peer expires"

# The example workflow's own steps and the Action, run as a GitHub runner
# would, with a stand-in for GitHub's token endpoint.
steps="$repo/examples/example-package/.github/workflows/release.yml"
step() { yq ".jobs.pin.steps[] | select(.name == \"$1\") | .run" "$steps" > "$work/$2.sh"; }
step "Open a WireGuard tunnel" open
step "Close the WireGuard tunnel" close
mkdir -p "$work/oidc" "$work/runner"
printf '{"value":"%s"}' "$(token)" > "$work/oidc/token.json"
docker run -d --name oidc -p 127.0.0.1:8099:8000 -v "$work/oidc:/o:ro" \
  --entrypoint python3 "$image" -m http.server 8000 -d /o >/dev/null
for _ in $(seq 20); do curl -sf -o /dev/null http://127.0.0.1:8099/token.json && break; sleep 0.5; done
export RUNNER_TEMP="$work/runner" GITHUB_ENV="$work/runner/env" GITHUB_OUTPUT="$work/runner/output" \
  GITHUB_STEP_SUMMARY="$work/runner/summary" ACTIONS_ID_TOKEN_REQUEST_TOKEN=test \
  ACTIONS_ID_TOKEN_REQUEST_URL="http://127.0.0.1:8099/token.json?api-version=2.0"
touch "$GITHUB_ENV" "$GITHUB_OUTPUT" "$GITHUB_STEP_SUMMARY"
GATEWAY="$gateway:51821" AUDIENCE="$audience" CA="$(cat "$work/ca.pem")" bash -eo pipefail "$work/open.sh"
[ "$(peers | wc -l)" = 1 ] || fail "the example's step did not add one peer"
pass "the example workflow opens a tunnel"
CURL_CA_BUNDLE="$RUNNER_TEMP/pinner-wg/ca.pem" "$repo/transport/check-endpoint.sh" "$url" "$tunnel_ip:51821"

# The Action trusts the private CA through NODE_EXTRA_CA_CERTS from the step,
# reaches the real service and is refused there, because the service only
# trusts GitHub's keys.
ca_env=$(grep '^NODE_EXTRA_CA_CERTS=' "$GITHUB_ENV")
env "$ca_env" 'INPUT_RELEASE-ID=1' INPUT_TAG=v0.1.0 INPUT_PACKAGE=example.public.dappnode.eth \
  INPUT_ARCHITECTURE=linux/amd64 "INPUT_SERVICE-URL=$url" INPUT_AUDIENCE=https://pinner.example.invalid \
  node "$repo/action/dist/index.cjs" > "$work/action.log" 2>&1 || true
cat "$work/action.log"
grep -x authenticate "$GITHUB_OUTPUT" >/dev/null || fail "the Action did not reach the service's authenticate step"
pass "the Action reaches the service over the tunnel with the gateway's CA"

GATEWAY="$gateway:51821" bash -eo pipefail "$work/close.sh"
[ -z "$(peers)" ] || fail "the example's close step left its peer on the gateway"
[ ! -e "$RUNNER_TEMP/pinner-wg" ] && ! sudo test -e /etc/wireguard/pinner.conf || fail "the close step left its files"
ip link show pinner >/dev/null 2>&1 && fail "the close step left the interface up"
pass "the example workflow closes its tunnel and revokes its peer"

echo "All WireGuard transport checks passed."
