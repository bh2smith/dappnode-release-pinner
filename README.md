# Dappnode Release Pinner

Pin a published GitHub release of a Dappnode package to IPFS and get back a content identifier (CID) and an installer link. Only a person installs the package.

> Status: early development. Nothing here is ready to use yet.

## How it fits together

A maintainer tags a release by hand, and the project's existing workflow publishes it with GitHub-generated release notes. A separate, protected job then runs this project's GitHub Action, which asks a restricted pinning service to pin that one release.

- [`action/`](action/) is the GitHub Action. It sends one pin request for an exact, already published release and returns the CID, IPFS path and installer link. It never resolves "latest", rebuilds assets or runs release code.
- [`service/`](service/) is the pinning service that runs next to the IPFS node. It authenticates the request with a GitHub OIDC token, fetches the release from GitHub itself, verifies every asset's size and SHA-256 digest, then pins the files as one directory.
- [`package/`](package/) packages the service for Dappnode, with operator instructions.
- [`examples/`](examples/) holds a disposable example package and workflow. It contains no real network addresses, credentials or release data.
- [`docs/design.md`](docs/design.md) describes the security model, the transport and failure handling.
- [`docs/api.md`](docs/api.md) describes the pin API and the service configuration.
- [`transport/`](transport/) sets up Tailscale so CI reaches only the service's HTTPS port, on one Dappnode or several.

A failed pin never affects the published release. Manual upload stays the fallback.

## Pinned files are public

Anything pinned to IPFS can be fetched by anyone who learns its CID, even when the GitHub repository is private. Unpinning cannot recall copies other nodes already hold. Pin only releases you are willing to publish.

## License

[MIT](LICENSE)
