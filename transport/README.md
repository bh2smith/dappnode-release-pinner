# Transports

CI reaches the pinning service through Tailscale or WireGuard. Either way the runner reaches one HTTPS port, 8443, which forwards to the service, and nothing else on the node. The service still authorizes every request with its GitHub OIDC token ([the design](../docs/design.md#either-transport-reaches-only-the-pinning-service)).

The example [`release.yml`](../examples/example-package/.github/workflows/release.yml) has the steps for both. The `ipfs-pin` environment's `PINNER_TRANSPORT` variable, `tailscale` or `wireguard`, picks one.

| | Tailscale | WireGuard |
|---|---|---|
| Runner identity | An ephemeral `tag:ci` node | A key pair made in the job and admitted for that job only |
| CI holds | An OAuth client that can only add `tag:ci` nodes | No secret; the job's OIDC token admits it |
| Port limit enforced by | The tailnet access policy | The gateway's firewall, with forwarding off |
| HTTPS certificate | `*.ts.net`, publicly trusted | The gateway's private CA, which the job trusts |
| Service URL | `https://<machine>.<tailnet>.ts.net:8443` | `https://10.29.0.1:8443` |
| Tested | On a real Dappnode (DEL-123) | In CI ([`wireguard/test.sh`](wireguard/test.sh)); not yet on a Dappnode |

Both forward to the Dappnode package's plain HTTP port, `release-pinner.public.dappnode:8080`, on `dncore_network`. [`check-endpoint.sh`](check-endpoint.sh) runs the same check through either one.

## Tailscale

Tailscale runs as the Dappnode Tailscale package. Its container, `DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth`, is the tailnet machine CI reaches.

1. In the tailnet's access policy, let `tag:ci` reach only port 8443 on that machine, keep everything else for people, and test it. The address and owners are placeholders:

   ```jsonc
   {
     "tagOwners": { "tag:ci": ["autogroup:admin"] },
     // The Tailscale package's container on the Dappnode.
     "hosts": { "pinner": "100.64.0.10" },
     "grants": [
       // The former allow-all rule, narrowed to people's own devices.
       { "src": ["autogroup:member"], "dst": ["*"], "ip": ["*"] },
       { "src": ["tag:ci"], "dst": ["pinner"], "ip": ["tcp:8443"] }
     ],
     "tests": [
       { "src": "tag:ci", "accept": ["pinner:8443"], "deny": ["pinner:22", "pinner:80", "pinner:443", "pinner:8080"] }
     ]
   }
   ```

   The policy has no subnet routes or exit nodes for `tag:ci`, so a runner reaches no other peer and nothing on `dncore_network`.

2. Create an OAuth client that may only create auth keys for `tag:ci`. Add its ID and secret to the `ipfs-pin` environment as the secrets `TS_OAUTH_CLIENT_ID` and `TS_OAUTH_SECRET`. `tailscale/github-action@v3` joins each job as an ephemeral node, which the tailnet removes after the job.

3. Forward HTTPS on 8443 to the service. See [`package/README.md`](../package/README.md) for the full steps:

   ```sh
   docker exec DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth \
     tailscale serve --bg --https=8443 http://release-pinner.public.dappnode:8080
   ```

4. In the `ipfs-pin` environment, set `PINNER_TRANSPORT` to `tailscale` and `PINNER_URL` to `https://<machine>.<tailnet>.ts.net:8443`.

## WireGuard

### Dappnode's WireGuard package is too broad

Dappnode's own WireGuard package (`wireguard.dnp.dappnode.eth`) is a remote-access VPN for the node's admin. It can't carry CI under this design:

- Its server accepts and masquerades everything from its peers (`iptables -A FORWARD -i %i -j ACCEPT` plus NAT out of `eth+`). There is no per-peer port or destination limit, and the package refuses custom firewall rules.
- It routes `172.33.0.0/16,10.20.0.0/24` to every peer, which covers all of `dncore_network`: the Dappmanager admin UI, Kubo's RPC API and every package.
- Peers are names in the `PEERS` setting. Adding or removing one recreates the VPN container and drops the admin's tunnels, and their keys persist until someone removes them.

### A gateway that admits one job at a time

[`wireguard/`](wireguard/) is a small container on `dncore_network` that terminates WireGuard and TLS and reaches only the pin service:

- **One peer per job, with no CI secret.** The job makes a key pair; the private key never leaves the runner. It sends the public key with a GitHub OIDC token for the gateway's own audience to `POST https://<public-host>:51821/v1/peers`. The gateway admits it only if the token is GitHub's, unused and unexpired, and its repository ID, workflow, environment and event are allowed; pull request jobs are refused. The peer gets one tunnel address, `10.29.0.x/32`.
- **One host route.** The job routes only `10.29.0.1/32`, the gateway's tunnel address, through the tunnel.
- **The firewall enforces destination and port.** From the tunnel, the gateway accepts only TCP to `10.29.0.1:8443`. Forwarding is off (the container refuses to start otherwise), and the firewall drops forwarded packets anyway, so a peer that routes more through the tunnel still reaches nothing else. WireGuard drops any packet whose source isn't the peer's own `/32`, which includes all IPv6.
- **Revoked after the job.** The workflow's last step sends `DELETE /v1/peers` with the revoke token from the admission, even when the pin failed. A peer that is never revoked, such as from a cancelled job, expires after `PEER_TTL`, 40 minutes by default, longer than the job's 30-minute timeout. Peers live only in memory, so a gateway restart removes them all.
- **The same HTTPS endpoint.** Port 8443 is TLS, forwarded by `socat` to `release-pinner.public.dappnode:8080`. The certificate comes from a CA the gateway creates on first start and keeps on its volume. The job trusts that CA only for itself, through `curl --cacert` and `NODE_EXTRA_CA_CERTS`.

### Set it up on the Dappnode

1. Load the host's WireGuard module, which Dappnode's WireGuard package also needs: `sudo modprobe wireguard`, and add `wireguard` to `/etc/modules-load.d/wireguard.conf` to keep it after a reboot.
2. On the router, forward port 51821, both UDP (WireGuard) and TCP (admission), to the Dappnode.
3. Copy [`wireguard/`](wireguard/) to the Dappnode. In `docker-compose.yml`, set `PUBLIC_HOST` to the name CI reaches the node at, such as its Dappnode dynamic DNS name. Set `AUDIENCE` to a value of your own, different from the service's audience, and set `ALLOWED_REPOSITORY_IDS` to the repositories that pin (`gh api repos/OWNER/NAME --jq .id`). Then start it:

   ```sh
   docker compose up -d --build
   docker logs release-pinner-wireguard          # prints the CA certificate
   docker exec release-pinner-wireguard wget -S -O- \
     'http://release-pinner.public.dappnode:8080/v1/pins?package=x&tag=v1&architecture=linux/amd64'
   # expect 401 Unauthorized
   ```

4. In the `ipfs-pin` environment, set these variables:

   | Variable | Value |
   |---|---|
   | `PINNER_TRANSPORT` | `wireguard` |
   | `PINNER_URL` | `https://10.29.0.1:8443` |
   | `PINNER_WG_GATEWAY` | `<public-host>:51821` |
   | `PINNER_WG_AUDIENCE` | the gateway's `AUDIENCE` |
   | `PINNER_WG_CA` | the CA certificate, from `docker exec release-pinner-wireguard cat /data/ca.pem` |

   `PINNER_AUDIENCE` stays the service's audience. Nothing here is secret.

5. From outside the network, `curl --cacert ca.pem -i -X POST https://<public-host>:51821/v1/peers` should answer 401. Then run the release workflow.

To rotate the CA, remove the `ca` volume, restart the gateway and update `PINNER_WG_CA`. A restart also makes a new WireGuard server key, which jobs receive when they are admitted.

### Trade-offs

- The admission port is a second service open to the internet, besides WireGuard's UDP port. It answers only `POST` and `DELETE /v1/peers`, and it changes nothing without a valid GitHub token for its audience, repository, workflow and environment. It allows 4 peers at once (`MAX_PEERS`).
- CI keeps no long-lived credential at all, unlike Tailscale's OAuth client.
- The gateway runs from a Compose file, not as a Dappnode package, so the Dappnode UI doesn't show it.
- A simpler option skips admission: one fixed peer whose private key is an environment secret, with the same firewall. It still reaches only port 8443, but the key lives indefinitely and isn't revoked after each job, which the design rules out.

## Check a transport

[`check-endpoint.sh`](check-endpoint.sh) runs on the CI side of a transport. It checks that the pin API answers 401 at step `authenticate` over verified HTTPS, and that every other `HOST:PORT` given is unreachable:

```sh
transport/check-endpoint.sh SERVICE_URL [HOST:PORT ...]
```

CI runs it through a real WireGuard gateway, together with the admission rules, revocation, expiry and the example workflow's own steps ([`wireguard/test.sh`](wireguard/test.sh)). Tailscale's access policy tests cover its port limit. To run the same check through Tailscale, copy the script into the test repository and run it from a manual job in the `ipfs-pin` environment, after the "Join the tailnet" step:

```sh
transport/check-endpoint.sh "$PINNER_URL" <machine>:22 <machine>:80 <machine>:8080 <other-tailnet-device>:22
```

For WireGuard, set `CURL_CA_BUNDLE` to the CA file first.
