# Transport

CI reaches the pinning service over Tailscale. The runner reaches one HTTPS port, 8443, which forwards to the service, and nothing else on the node. The service still authorizes every request with its GitHub OIDC token ([the design](../docs/design.md#ci-reaches-only-the-pinning-service)).

This setup ran on a real Dappnode: a real release went from GitHub through Tailscale to the [Dappnode package](../package/), and the installer installed the pinned CID.

WireGuard is deferred. Dappnode's own WireGuard package can't carry CI, because every peer reaches the whole Dappnode network, including the admin UI and Kubo's RPC API, and it accepts no per-peer firewall rules. A dedicated gateway that admits one job at a time is built and tested in CI on the branch `bh2smith/del-119-task-9-restrict-ci-access-over-tailscale` ([PR #11](https://github.com/bh2smith/dappnode-release-pinner/pull/11)), but it needs a port open to the internet and hasn't run on a real node.

## Set up Tailscale

Tailscale runs as the Dappnode Tailscale package. Its container, `DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth`, is the tailnet machine CI reaches.

1. In the tailnet's access policy, let `tag:ci` reach only port 8443 on that machine, keep everything else for people, and test it. The address is a placeholder; use the machine's `100.` address from the Machines page:

   ```jsonc
   {
     "tagOwners": { "tag:ci": ["autogroup:admin"] },
     // The Tailscale package's container on the Dappnode.
     "hosts": { "pinner": "100.64.0.10" },
     "grants": [
       // The default allow-all rule, narrowed to people's own devices.
       { "src": ["autogroup:member"], "dst": ["*"], "ip": ["*"] },
       { "src": ["tag:ci"], "dst": ["pinner"], "ip": ["tcp:8443"] }
     ],
     // Checked on every save.
     "tests": [
       { "src": "tag:ci", "accept": ["pinner:8443"], "deny": ["pinner:22", "pinner:80", "pinner:443", "pinner:8080"] }
     ]
   }
   ```

   Narrowing the allow-all rule matters: with `"src": ["*"]`, a runner reaches every device on the tailnet. The change affects only tagged devices and devices shared from other tailnets. The policy gives `tag:ci` no subnet routes or exit nodes, so a runner reaches no other peer and nothing on `dncore_network`.

2. On the DNS page, enable MagicDNS and HTTPS certificates.

3. Create an OAuth client (Settings, then OAuth clients or Trust credentials) with write access to Auth Keys, limited to `tag:ci`. Add its ID and secret to the `ipfs-pin` environment as the secrets `TS_OAUTH_CLIENT_ID` and `TS_OAUTH_SECRET`. `tailscale/github-action@v3` joins each job as an ephemeral node, which the tailnet removes after the job.

4. Forward HTTPS on 8443 to the service, as [`package/README.md`](../package/README.md) describes:

   ```sh
   docker exec DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth \
     tailscale serve --bg --https=8443 http://release-pinner.public.dappnode:8080
   ```

5. In the `ipfs-pin` environment, set `PINNER_URL` to `https://<machine>.<tailnet>.ts.net:8443`.

## Add another Dappnode to the same tailnet

Each Dappnode's Tailscale package is its own tailnet machine with its own `100.` address and `.ts.net` name. To add one:

1. Install the Tailscale package on it and log it in to the same tailnet: leave the auth key empty and sign in from VPN, then Tailscale, in its Dappmanager. On the Machines page, disable its key expiry, so pins don't stop when it signs out after about 180 days, and note its `100.` address and full name.

   Leave its subnet routes, such as `172.33.0.0/16`, unapproved, and exit node off. Every Dappnode uses the same internal addresses, so approving a second node's routes makes `my.dappnode` ambiguous for people on the tailnet. The pinner needs no routes, because `tailscale serve` forwards from inside the Dappnode. This also lets you keep administering that node over WireGuard.
2. Give it its own name in `hosts`, and add it to the existing grant and test, so CI reaches port 8443 on both and nothing else:

   ```jsonc
   "hosts": { "pinner": "100.64.0.10", "pinner-prod": "100.64.0.11" },
   "grants": [
     { "src": ["autogroup:member"], "dst": ["*"], "ip": ["*"] },
     { "src": ["tag:ci"], "dst": ["pinner", "pinner-prod"], "ip": ["tcp:8443"] }
   ],
   "tests": [
     { "src": "tag:ci", "accept": ["pinner:8443", "pinner-prod:8443"], "deny": ["pinner-prod:22", "pinner-prod:80", "pinner-prod:8080"] }
   ]
   ```

   Steps 2 and 3 above apply to the whole tailnet, so a second node needs no new DNS settings or OAuth client. Each consumer repository's `ipfs-pin` environment needs the OAuth client's two secrets.
3. Install the [pinner package](../package/) on that node with its own configuration. Use a new `audience`, so a token meant for one node can't be used at the other.
4. Run the `tailscale serve` command from step 4 on that node.
5. In each consumer repository that pins to that node, set `PINNER_URL` to that node's `https://<machine>.<tailnet>.ts.net:8443` and `PINNER_AUDIENCE` to its audience.

To see the machine's name and address from the node itself, run `docker exec DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth tailscale status --self`.

## Check it

[`check-endpoint.sh`](check-endpoint.sh) runs on the CI side. It checks that the pin API answers 401 at step `authenticate` over verified HTTPS, and that every other `HOST:PORT` given is unreachable:

```sh
transport/check-endpoint.sh SERVICE_URL [HOST:PORT ...]
```

To run it through Tailscale, copy it into the consumer repository and run it from a manual job in the `ipfs-pin` environment, after the "Join the tailnet" step:

```sh
transport/check-endpoint.sh "$PINNER_URL" <machine>:22 <machine>:80 <machine>:8080 <other-tailnet-device>:22
```
