# Design

This is the design the implementation must follow. Package rules live in configuration, so consumers need no custom code in the pinner.

## Decisions

- The service is written in Rust and ships as its own Dappnode package. It talks to Dappnode's Kubo node through the RPC API on the internal Docker network.
- The Action is a TypeScript (JavaScript) Action in `action/`, referenced as `bh2smith/dappnode-release-pinner/action@vX`.
- Package rules live in one YAML file on the service.
- The installer link is a configured URL prefix followed by the encoded `%2Fipfs%2F<CID>`.
- A status read returns only the record for the caller's own repository and tag.
- The first version pins public releases only. Private releases, which need a GitHub App, come later.
- Pin records and used OIDC token IDs persist in SQLite next to the service.
- The project is MIT licensed.

## The Action requests one published release

- Runs after publication, or on an approved rerun for an exact tag. Inputs: release ID, tag, package and architecture.
- Never resolves "latest", rebuilds assets or runs release code.
- Returns the CID, IPFS path and installer link as outputs and in the job summary. The installer link encodes the path `/ipfs/<CID>` once (as `%2Fipfs%2F<CID>`) against the operator's configured installer base.
- Needs only `contents: read` and `id-token: write`. It requests a short-lived GitHub OIDC token for the service audience.

## The service authorizes the workflow, not the network

- Verifies the OIDC token's signature, issuer, audience and expiry, then the immutable repository ID, approved workflow and ref, protected environment and allowed event.
- Maps that identity to allowed packages and tag rules on the server. Rejects pull request jobs, replayed tokens and cross-package requests.
- Network access alone grants no authority.

## CI reaches only the pinning service

CI reaches the service over Tailscale, through an authenticated HTTPS endpoint. CI gets no general VPN access. See [`transport/README.md`](../transport/README.md).

- Tailscale: an ephemeral runner identity with a grant limited to the service port. No subnet routes or other peers.
- WireGuard is deferred. Dappnode's WireGuard package gives every peer the whole Dappnode network, so it can't carry CI. A dedicated gateway (a temporary peer per job with a single host route, the destination and port enforced at its firewall, forwarding disabled, and the peer revoked after the job) is kept on a branch until an operator needs it.

The CI listener exposes only pin requests and scoped status reads. The raw IPFS admin API, Docker socket, node administration and install controls stay out of reach. It accepts no arbitrary URLs, commands, unpin requests or file uploads.

The Dappnode package serves the [pin inventory](../package/README.md#manage-pins) on a separate internal listener. Only a dedicated operator token permits unpinning and repository garbage collection. Neither operation runs automatically. Removing a pin frees its quota but preserves its release identity and digests for retries.

## The service verifies before it pins

- Fetches the release directly from GitHub for the authorized repository. Private assets use a short-lived, read-only GitHub App token scoped to that repository.
- Matches release ID, tag, manifest package, version and architecture.
- Requires the configured file set and rejects missing, extra, duplicate or unsafe names.
- Streams to bounded staging and compares each size and SHA-256 with GitHub's asset metadata. Missing or mismatched digests fail closed.
- Enforces per-file, per-bundle and per-package storage limits, a free-space reserve and a concurrency cap, before and during transfer. Cleans staging on failure. At capacity it refuses new pins and leaves existing ones for operator review. Kubo's own `Datastore.StorageMax` only triggers garbage collection and is often exceeded on Dappnode nodes, so it produces a warning, not a refusal.
- Imports verified files at the directory root with stable names and fixed import settings, pins the directory recursively, checks contents and pin status, and persists the CID and digest list before returning success.

## A failed pin leaves the release published

- Requests are serialized by repository ID, package, tag and architecture.
- Each record holds the release ID and sorted filename/digest pairs. Identical retries reuse the pin. Changed assets or a replaced release under the same tag are rejected.
- After a timeout, the service reconciles the expected CID with local pin state before retrying. Transient errors retry with bounded backoff.
- The failed step is reported separately. Permission, integrity and quota errors need operator action.
- Nothing ever retags, republishes or overwrites release notes.

## First acceptance run

- [ ] Publish a disposable fixture. With the service offline, publication succeeds and the pin job reports failure. Rerun without publishing again.
- [ ] Run through Tailscale. Only the service port is reachable, and an unauthorized repository or package is rejected.
- [ ] A modified file, missing digest, wrong architecture and over-quota bundle are rejected without a new pin. A lost response and concurrent retries produce one pin and one record.
- [ ] The directory resolves on a separate node. The installer preview shows the right package and version, and a fresh installation succeeds by hand. Upgrade testing is recorded separately.
