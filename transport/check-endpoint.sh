#!/usr/bin/env bash
# Checks a transport from the CI side: the pin API answers 401 over verified
# HTTPS at SERVICE_URL, and every HOST:PORT after it is unreachable.
# Set CURL_CA_BUNDLE to trust a private CA, such as the WireGuard gateway's.
#
# usage: check-endpoint.sh SERVICE_URL [HOST:PORT ...]
set -euo pipefail

url=${1:?usage: check-endpoint.sh SERVICE_URL [HOST:PORT ...]}
shift
body=$(mktemp)
trap 'rm -f "$body"' EXIT

code=$(curl -sS --max-time 20 -o "$body" -w '%{http_code}' \
  "${url%/}/v1/pins?package=x&tag=v1&architecture=linux/amd64") || code=000
if [ "$code" != 401 ] || ! grep -q '"step":"authenticate"' "$body"; then
  echo "FAIL: $url answered $code: $(cat "$body")"
  exit 1
fi
echo "ok: $url answers 401 at step authenticate over verified HTTPS"

failed=0
for target in "$@"; do
  if timeout 5 bash -c 'exec 3<>"/dev/tcp/$0/$1"' "${target%:*}" "${target##*:}" 2>/dev/null; then
    echo "FAIL: $target is reachable"
    failed=1
  else
    echo "ok: $target is unreachable"
  fi
done
exit "$failed"
