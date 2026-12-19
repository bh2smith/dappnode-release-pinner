# Examples

A disposable example package and release workflow for testing. Keep real network addresses, credentials and private release data out of this directory.

## `example-package/`

A throwaway Dappnode package, `example.public.dappnode.eth`, that serves one static page. Copy the directory to the root of a new public repository to use it. Its release has the four-file set from [`service/config.example.yaml`](../service/config.example.yaml):

- `dappnode_package.json`
- `docker-compose.yml`
- `avatar.png`
- `example.public.dappnode.eth_<version>_linux-amd64.txz`, the saved Docker image

The two workflows keep publishing and pinning apart:

- [`publish.yml`](example-package/.github/workflows/publish.yml) runs when a maintainer pushes a tag such as `v0.1.0` that matches the manifest version. It builds the four files and publishes them with GitHub-generated release notes. It publishes with a GitHub App token, because a release published with `GITHUB_TOKEN` starts no other workflow.
- [`release.yml`](example-package/.github/workflows/release.yml) runs on the `release` event once the release is published. Its `pin` job runs in the protected `ipfs-pin` environment with only `contents: read` and `id-token: write`, takes the release ID and tag from the event without checking out code, reaches the service over Tailscale or WireGuard, and runs the [Action](../action/). A failed pin leaves the release published.

To retry a failed pin, rerun the failed job, or run `release.yml` by hand from `main` with the exact tag. Neither publishes again.

## Set up a test repository

1. Create a public repository from `example-package/` and push it.
2. Create a GitHub App with only the Contents: write permission and install it on that repository alone. Add its ID as the variable `RELEASE_APP_ID` and its private key as the secret `RELEASE_APP_PRIVATE_KEY`.
3. Create the `ipfs-pin` environment with required reviewers. Add the variables `PINNER_URL` (the service's HTTPS URL) and `PINNER_AUDIENCE` (its configured audience).
4. Set up a transport as [`transport/README.md`](../transport/README.md) describes, and set the environment variable `PINNER_TRANSPORT` to `tailscale` or `wireguard`. The `pin` job already has the steps for both.
5. On the service, add a package rule like the one in [`config.example.yaml`](../service/config.example.yaml), with the repository's ID (`gh api repos/OWNER/NAME --jq .id`). Its `workflow`, `environment`, `events` and `ref_pattern` already match this example.
6. Tag the manifest version and push the tag, such as `git tag v0.1.0 && git push origin v0.1.0`. For a later release, change the version in both `dappnode_package.json` and the `image:` line of `docker-compose.yml` first.
