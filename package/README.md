# Dappnode package

This directory packages the [pinning service](../service/) as the Dappnode package `release-pinner.public.dappnode.eth`. The service runs in its own container on Dappnode's internal network and publishes no ports. The Tailscale package forwards HTTPS to it.

## What the package runs

- One container, `DAppNodePackage-release-pinner.public.dappnode.eth`. Other containers on `dncore_network` reach it as `release-pinner.public.dappnode`, on plain HTTP port 8080.
- It reaches Kubo at `http://ipfs.dappnode:5001` and GitHub over HTTPS. It has no Docker socket or host ports. Port 8080 serves only the pin API. Port 8081 serves the local operator page. Never forward 8081 or Kubo's RPC API to CI.
- It refuses to start on a Kubo older than 0.43, because older versions silently ignore import options they don't recognize. Dappnode's IPFS package ships 0.43.1.
- The service runs as an unprivileged user and keeps its files on two volumes:
  - `config`, at `/etc/release-pinner`, holds `config.yaml`. The service can read it but not change it.
  - `data`, at `/var/lib/release-pinner`, holds the pin records in `pins.sqlite` and the download staging in `staging/`.

## 1. Write the configuration

The service's defaults are the package's settings, so the file needs only your audience and one short rule per package:

```yaml
service:
  audience: https://pinner.example.invalid # yours, the same as the Action's audience input
packages:
  - name: example.public.dappnode.eth
    repository: owner/example
    workflow: .github/workflows/release.yml
    environment: ipfs-pin
```

Each rule pins a standard Dappnode release (`dappnode_package.json`, `docker-compose.yml`, `avatar.png` and the `linux/amd64` image) from a `v1.2.3` tag. [`service/config.example.yaml`](../service/config.example.yaml) lists every setting and its default, and [docs/api.md](../docs/api.md#configuration) says what each default allows. Leave out `listen`, `tls`, `kubo_api_url`, `staging_dir` and `database_path`, because their defaults match the package's network and volumes.

The free-space reserve applies to the disk that holds Docker's volumes.

## 2. Get the release onto the node's IPFS

Each [published release](https://github.com/bh2smith/dappnode-release-pinner/releases), from 0.1.1 on, attaches the five installer files with their SHA-256 digests and starts its notes with an installer link and CID. A pinning service the project runs has already pinned that CID. To keep the release available from your own node, add the attached files inside the IPFS container as in [Fallback: the CI release](#fallback-the-ci-release), using `gh release download v0.1.1 -R bh2smith/dappnode-release-pinner -D release-pinner` in place of `gh run download`. The CID it prints must match the one in the release notes. Then go to step 3.

### Build it yourself

To build from source instead, upload the release to your own node's IPFS with the Dappnode SDK. You need a machine with Docker and Node.js 22.13 or later that reaches the node's IPFS API at `ipfs.dappnode:5001`, such as over the Dappnode VPN.

First check that the node's IPFS imports the way the installer needs. The SDK sends no import options, so Kubo uses its own `Import` settings. The installer accepts only CIDv0 without raw leaves, which is what Kubo does when `Import.CidVersion` and `Import.UnixFSRawLeaves` are unset (`null`) or set to `0` and `false`:

```sh
docker exec DAppNodeCore-ipfs.dnp.dappnode.eth ipfs config Import
```

Then build and upload from this directory:

```sh
cd package
npx @dappnode/dappnodesdk@0.3.57 build --provider http://ipfs.dappnode:5001
```

The SDK builds the image, saves the release to `build_release-pinner.public.dappnode.eth_0.1.0/`, uploads that directory to the node, which pins it, and prints the release hash and installer link, such as `http://my.dappnode/installer/public/%2Fipfs%2FQm...`. The hash must start with `Qm`. One starting with `bafy` means the node imports CIDv1, and the installer will reject the release; fix the node's `Import` settings and upload again.

On a machine that isn't linux/amd64, such as an Apple Silicon Mac, the SDK builds with `docker buildx bake`. Newer buildx versions refuse to read the service source in `../service` without permission (`ERROR: additional privileges requested`), so turn that check off:

```sh
BUILDX_BAKE_ENTITLEMENTS_FS=0 npx @dappnode/dappnodesdk@0.3.57 build --provider http://ipfs.dappnode:5001
```

Docker then builds the linux/amd64 image under emulation, and the Rust build takes much longer than the 10 minutes it takes in CI.

### Fallback: the CI release

Every CI run also builds the release and keeps it for 14 days as the artifact `release-pinner-dappnode-package`. Download it on the Dappnode host and add it inside the IPFS container with the installer's settings:

```sh
gh run download <run-id> -R bh2smith/dappnode-release-pinner -n release-pinner-dappnode-package -D release-pinner
IPFS=DAppNodeCore-ipfs.dnp.dappnode.eth
docker cp release-pinner $IPFS:/tmp/release-pinner
docker exec $IPFS ipfs add -r -Q --cid-version=0 --raw-leaves=false /tmp/release-pinner
# prints the release CID, Qm...
docker exec -u 0 $IPFS rm -rf /tmp/release-pinner
```

## 3. Install it

Open the installer link the SDK printed, or `http://my.dappnode/installer/public/%2Fipfs%2F<CID>`. The installer shows `release-pinner` 0.1.0. Its setup step asks for the configuration file; upload `config.yaml` there, or skip the step and upload the file later. Accept the warning about an unverified package, then install.

Without a configuration, the service waits. It logs `waiting for /etc/release-pinner/config.yaml` once a minute until the file appears.

To add or change the configuration later:

1. On the package's page, open **File Manager**.
2. Under **Upload file**, choose your `config.yaml` and set the path to `/etc/release-pinner/config.yaml`.
3. A waiting service starts within a minute. A running one reads the file only at startup, so restart the package.

Before you restart, check the file:

```sh
docker exec DAppNodePackage-release-pinner.public.dappnode.eth release-pinner-service --check /etc/release-pinner/config.yaml
```

The package's **Logs** tab should show `using Kubo 0.43.1 at http://ipfs.dappnode:5001`, one `repository owner/name is ID …` line per rule that names its repository, and `serving the pin API on http://0.0.0.0:8080/v1/pins`. The `no tls is configured` line that follows is expected, because Tailscale adds HTTPS.

## 4. Forward HTTPS from the Tailscale package

The Tailscale package's container is the tailnet machine, and the access policy grants `tag:ci` only `tcp:8443` on it. Check that this container reaches the service, then forward HTTPS on port 8443 to the service:

```sh
TS=DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth
docker exec $TS wget -S -O- 'http://release-pinner.public.dappnode:8080/v1/pins?package=x&tag=v1&architecture=linux/amd64'
# expect 401 Unauthorized
docker exec $TS tailscale serve --bg --https=8443 http://release-pinner.public.dappnode:8080
docker exec $TS tailscale serve status
```

If port 8443 already forwards elsewhere, such as to a service on the host, run `docker exec $TS tailscale serve --https=8443 off` first. If `wget` cannot resolve the name, the Tailscale container is not using Docker's DNS. In that case, use the address that `docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' DAppNodePackage-release-pinner.public.dappnode.eth` prints instead. That address changes when the package is reinstalled.

The service URL is `https://<tailscale machine>.<tailnet>.ts.net:8443`. Tailscale stores the forwarding in its state, which survives restarts of the Tailscale package. Every other container on `dncore_network` can also reach port 8080, but every request still needs a valid GitHub token.

## 5. Check it from CI

Rerun a release workflow's pin job with `service-url` set to the service URL. A release that was already pinned gives the same CID again.

## Manage pins

Open the package's **UI** link or `http://release-pinner.public.dappnode:8081` on your trusted Dappnode network or VPN. Anyone on that network can browse the inventory. The page uses plain HTTP, so do not use it on an untrusted network.

Choose **Older** to see versions below the one Dappmanager reports at `/public-packages`. This compares package names and versions, not installed CIDs. If Dappmanager is unavailable or the versions cannot be ordered, check the package yourself. Expand a CID to see the full identifier and the service's verified file digests. **Other Kubo** includes direct and recursive pins outside the service. Their names and versions come from local `dappnode_package.json` files when available and are unverified. Kubo does not supply their pin dates. They do not count against package quotas.

The page starts read-only. To enable cleanup, generate a separate random token in a private terminal:

```sh
token=$(openssl rand -hex 32)
printf 'Save this operator token: %s\n' "$token"
printf %s "$token" | openssl dgst -sha256
unset token
```

Save the first value in a password manager. Put only the 64 hex digits from the second line in `service.operator_token_sha256` in `config.yaml`, in quotes. Upload the file and restart the package. Keep the token out of CI. Remove the setting and restart to disable cleanup.

1. Check the CID, choose **Unpin** and enter the token. This releases quota for all service records sharing the CID. It cannot recall copies on other nodes or uninstall an app. For pins already removed by hand, **Clear record** releases the quota without calling `pin rm`. The service keeps the original digests so an authorized retry can restore only the same release.
2. To reclaim disk space, choose **Run garbage collection** and confirm separately. This runs `ipfs repo gc` across the entire node, including unrelated cached content. Blocks still referenced by other pins stay on disk, so the space recovered can be smaller than the sizes shown.

## Moving from the host binary

Stop the binary on the host first. Kubo keeps its pins.

The package starts with an empty database. A retry of an already pinned release pins the same CID and records it again. To keep the old records instead, copy the database in before you upload the configuration, while the service is still waiting:

```sh
C=DAppNodePackage-release-pinner.public.dappnode.eth
docker cp /path/to/pins.sqlite $C:/var/lib/release-pinner/pins.sqlite
docker exec -u 0 $C chown pinner:pinner /var/lib/release-pinner/pins.sqlite
```

## Updating and removing

To update the package, open the installer link of a newer release, or build one yourself as in step 2. Dappnode keeps the volumes, so the configuration and records stay.

### Publishing a release

A maintainer bumps `version` in `dappnode_package.json` and the `image` tag in `docker-compose.yml`, merges, and pushes the tag `v<version>`, such as `v0.1.2`. Tags `v1` and `v1.x.y` belong to the Action, so package tags stay below 1.0. The [release workflow](../.github/workflows/release.yml) builds the package, publishes the files as a GitHub release, and asks the pinning service to pin it through the protected `ipfs-pin` environment. Once a maintainer approves that deployment, it adds the installer link and CID to the release notes.

The service's rule for this repository names that workflow, allows `push` and `workflow_dispatch` events, and lists `setup-wizard.json` alongside the four standard files:

```yaml
  - name: release-pinner.public.dappnode.eth
    repository: bh2smith/dappnode-release-pinner
    workflow: .github/workflows/release.yml
    environment: ipfs-pin
    events: [push, workflow_dispatch]
    files:
      - dappnode_package.json
      - docker-compose.yml
      - avatar.png
      - setup-wizard.json
      - '{name}_{version}_{architecture}.txz'
```

If the pin fails, the release stays published. To retry, run the release workflow by hand on the tag (**Use workflow from** › the tag). It skips the build and pins the existing release.

Removing the package together with its volumes deletes the configuration and records. Kubo keeps the pins.
