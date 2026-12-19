#!/bin/sh
# Brings up the gateway's WireGuard interface and its firewall, issues the TLS
# certificate, then runs the enrollment server. See ../README.md.
set -eu

: "${PUBLIC_HOST:?set PUBLIC_HOST to the name or address CI connects to}"
: "${AUDIENCE:?set AUDIENCE to the OIDC audience the workflow requests}"
: "${ALLOWED_REPOSITORY_IDS:?set ALLOWED_REPOSITORY_IDS to the repository IDs that may connect}"
TUNNEL_ADDRESS=${TUNNEL_ADDRESS:-10.29.0.1/24}
LISTEN_PORT=${LISTEN_PORT:-51821}
SERVICE_PORT=${SERVICE_PORT:-8443}
ADDRESS=${TUNNEL_ADDRESS%/*}

# A peer must never reach past the gateway.
if [ "$(cat /proc/sys/net/ipv4/ip_forward)" != 0 ]; then
  echo "IP forwarding is on. Start the container with the sysctl net.ipv4.ip_forward=0." >&2
  exit 1
fi

umask 077
mkdir -p /data /run/gateway

# TLS. The CA stays on the /data volume; CI trusts only it. The server
# certificate is issued again at every start, for the tunnel address and
# PUBLIC_HOST.
if [ ! -s /data/ca.key ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
    -subj "/CN=release-pinner WireGuard gateway CA" \
    -addext basicConstraints=critical,CA:TRUE,pathlen:0 \
    -addext keyUsage=critical,keyCertSign,cRLSign \
    -keyout /data/ca.key -out /data/ca.pem 2>/dev/null
fi
case $PUBLIC_HOST in
  *[!0-9.]*) host_name="DNS:$PUBLIC_HOST" ;;
  *) host_name="IP:$PUBLIC_HOST" ;;
esac
printf '%s\n' \
  "subjectAltName=IP:$ADDRESS,$host_name" \
  "basicConstraints=critical,CA:FALSE" \
  "keyUsage=critical,digitalSignature" \
  "extendedKeyUsage=serverAuth" > /run/gateway/leaf.ext
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$ADDRESS" \
  -keyout /run/gateway/key.pem -out /run/gateway/leaf.csr 2>/dev/null
openssl x509 -req -in /run/gateway/leaf.csr -CA /data/ca.pem -CAkey /data/ca.key \
  -set_serial "0x$(openssl rand -hex 16)" -days 825 -extfile /run/gateway/leaf.ext \
  -out /run/gateway/leaf.pem 2>/dev/null
echo "CI trusts this CA certificate (the PINNER_WG_CA variable):"
cat /data/ca.pem

# WireGuard, with a new server key at every start. Peers get the public key
# when they enroll, so nothing else needs it.
ip link del wg0 2>/dev/null || true
if ! ip link add wg0 type wireguard; then
  echo "Cannot create a WireGuard interface. Load the host's wireguard kernel module and give the container NET_ADMIN." >&2
  exit 1
fi
wg genkey > /run/gateway/wg.key
wg set wg0 listen-port "$LISTEN_PORT" private-key /run/gateway/wg.key
ip address add "$TUNNEL_ADDRESS" dev wg0
ip link set wg0 up

# The firewall: from the tunnel, only new and ongoing TCP connections to the
# service port on the gateway's tunnel address. Nothing is forwarded, and the
# gateway opens nothing into the tunnel. WireGuard itself drops any packet
# whose source is not the peer's own /32, including all IPv6.
iptables -P FORWARD DROP
iptables -A INPUT -i wg0 -d "$ADDRESS" -p tcp --dport "$SERVICE_PORT" -j ACCEPT
iptables -A INPUT -i wg0 -j DROP
iptables -A OUTPUT -o wg0 -p tcp -s "$ADDRESS" --sport "$SERVICE_PORT" -m conntrack --ctstate ESTABLISHED -j ACCEPT
iptables -A OUTPUT -o wg0 -j DROP

exec python3 /app/enroll.py
