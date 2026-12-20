# Transport

CI reaches the pinning service over Tailscale. The runner reaches one HTTPS port, 8443, which forwards to the service, and nothing else on the node. The service still authorizes every request with its GitHub OIDC token ([the design](../docs/design.md#ci-reaches-only-the-pinning-service)).

This setup ran on a real Dappnode: a real release went from GitHub through Tailscale to the [Dappnode package](../package/), and the installer installed the pinned CID.

WireGuard is deferred. Dappnode's own WireGuard package can't carry CI, because every peer reaches the whole Dappnode network, including the admin UI and Kubo's RPC API, and it accepts no per-peer firewall rules. A dedicated gateway that admits one job at a time is built and tested in CI on the branch `bh2smith/del-119-task-9-restrict-ci-access-over-tailscale` ([PR #11](https://github.com/bh2smith/dappnode-release-pinner/pull/11)), but it needs a port open to the internet and hasn't run on a real node.

## Set up Tailscale

Tailscale runs as the Dappnode Tailscale package. Its container, `DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth`, is the tailnet machine CI reaches. You need a Tailscale account; the steps below happen in your Dappnode's admin UI, the [Tailscale admin console](https://login.tailscale.com/admin) and the consumer repository's settings on GitHub.

1. **Put the Dappnode on the tailnet (Dappnode admin UI).** Install the Tailscale package from the DAppStore. Leave its auth key empty and submit. Then open **VPN**, then the **Tailscale** tab, click sign in, and approve the device with your Tailscale account. If your Dappmanager has no Tailscale tab, run `docker exec DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth tailscale status` on the node and open the `login.tailscale.com` link it prints.

   The node then appears on the [Machines page](https://login.tailscale.com/admin/machines). In its "…" menu, choose **Disable key expiry**, so pins don't stop when it signs out after about 180 days, and note its `100.` address and its full name, such as `mynode.tail1234.ts.net`.

2. **Restrict CI to port 8443 ([access policy](https://login.tailscale.com/admin/acls/file)).** Let `tag:ci` reach only port 8443 on that machine, keep everything else for people, and test it. Merge these entries into the policy that is there; the address is a placeholder for the machine's `100.` address:

   ```jsonc
   {
     "tagOwners": { "tag:ci": ["autogroup:admin"] },
     // Example address: replace it with your machine's 100. address.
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

   Click **Save**. The policy saves only if the tests pass.

3. **Turn on HTTPS names ([DNS page](https://login.tailscale.com/admin/dns)).** Enable MagicDNS, and under HTTPS Certificates, click **Enable HTTPS**.

4. **Create the credential CI joins with ([OAuth clients](https://login.tailscale.com/admin/settings/oauth)).** Generate an OAuth client with write access to Auth Keys, limited to `tag:ci`. Tailscale shows the secret only once. Enter its ID and secret as `TS_OAUTH_CLIENT_ID` and `TS_OAUTH_SECRET` when [`action/setup-repository.sh`](../action/setup-repository.sh) asks for them; it stores them in the consumer repository's `ipfs-pin` environment. The [pin workflow](../.github/workflows/pin.yml) joins each job with `tailscale/github-action@v3` as an ephemeral `tag:ci` node, which the tailnet removes after the job.

5. **Forward HTTPS on 8443 to the service (on the Dappnode, after [installing the pinner package](../package/README.md)):**

   ```sh
   docker exec DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth \
     tailscale serve --bg --https=8443 http://release-pinner.public.dappnode:8080
   ```

6. **Point CI at it (GitHub).** Give `PINNER_URL` as `https://<machine>.<tailnet>.ts.net:8443` when `action/setup-repository.sh` asks for it, or rerun the script to change it.

## Add another Dappnode to the same tailnet

Each Dappnode's Tailscale package is its own tailnet machine with its own `100.` address and `.ts.net` name. To add one:

1. Put it on the same tailnet as in step 1 above: install the Tailscale package, sign in with the same Tailscale account, disable key expiry, and note its `100.` address and full name.

   On the [Machines page](https://login.tailscale.com/admin/machines), open its "…" menu, choose **Edit route settings…**, and leave its subnet routes, such as `172.33.0.0/16`, unapproved, and exit node off. Every Dappnode uses the same internal addresses, so approving a second node's routes makes `my.dappnode` ambiguous for people on the tailnet. The pinner needs no routes, because `tailscale serve` forwards from inside the Dappnode. This also lets you keep administering that node over WireGuard.
2. In the [access policy](https://login.tailscale.com/admin/acls/file), give it its own name in `hosts`, and add it to the existing grant and test, so CI reaches port 8443 on both and nothing else:

   ```jsonc
   // Example addresses: keep your first node's, and use the new node's 100. address.
   "hosts": { "pinner": "100.64.0.10", "pinner-prod": "100.64.0.11" },
   "grants": [
     { "src": ["autogroup:member"], "dst": ["*"], "ip": ["*"] },
     { "src": ["tag:ci"], "dst": ["pinner", "pinner-prod"], "ip": ["tcp:8443"] }
   ],
   "tests": [
     { "src": "tag:ci", "accept": ["pinner:8443", "pinner-prod:8443"], "deny": ["pinner-prod:22", "pinner-prod:80", "pinner-prod:8080"] }
   ]
   ```

   Steps 3 and 4 above apply to the whole tailnet, so a second node needs no new DNS settings or OAuth client. Each consumer repository's `ipfs-pin` environment needs the OAuth client's two secrets.
3. Install the [pinner package](../package/) on that node with its own configuration. Use a new `audience`, so a token meant for one node can't be used at the other.
4. Run the `tailscale serve` command from step 5 on that node.
5. In each consumer repository that pins to that node, rerun `action/setup-repository.sh` and give `PINNER_URL` as that node's `https://<machine>.<tailnet>.ts.net:8443` and `PINNER_AUDIENCE` as its audience.

To see the machine's name and address from the node itself, run `docker exec DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth tailscale status --self`.

## Check it

[`check-endpoint.sh`](check-endpoint.sh) runs on the CI side. It checks that the pin API answers 401 at step `authenticate` over verified HTTPS, and that every other `HOST:PORT` given is unreachable:

```sh
transport/check-endpoint.sh SERVICE_URL [HOST:PORT ...]
```

To run it through Tailscale, copy it into the consumer repository and run it from a manual job in the `ipfs-pin` environment, after a step that joins the tailnet the way the [pin workflow](../.github/workflows/pin.yml) does:

```sh
transport/check-endpoint.sh "$PINNER_URL" <machine>:22 <machine>:80 <machine>:8080 <other-tailnet-device>:22
```
