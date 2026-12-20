# Dappnode Release Pinner

Pin a published GitHub release of a Dappnode package to IPFS and get back a content identifier (CID) and an installer link. Only a person installs the package.

> Status: early. It pins real releases on a real Dappnode. The pinning service's own package is published as [GitHub releases](https://github.com/bh2smith/dappnode-release-pinner/releases), each with an installer link.

## Set up

Setting up takes about an hour, in three parts. Do them in this order:

1. **Tailnet** ([`transport/`](transport/README.md#set-up-tailscale), steps 1 to 4). Install the Dappnode Tailscale package, let CI reach only port 8443 on it, turn on MagicDNS and HTTPS certificates, and create the OAuth client CI joins with. A second Dappnode follows [Add another Dappnode](transport/README.md#add-another-dappnode-to-the-same-tailnet) instead.
2. **Pinning service** ([`package/`](package/README.md)). Write the configuration, build the package and add it to the node's IPFS, install it, and forward HTTPS from the Tailscale package to it.
3. **Your package's repository** ([`action/`](action/README.md#set-up-a-package-repository), with [`examples/`](examples/README.md#set-up-a-test-repository) as a complete example). Run `action/setup-repository.sh OWNER/NAME`, which creates the protected `ipfs-pin` environment and asks for the service URL, audience and Tailscale secrets. Then add a `pin` job of about ten lines that calls the [pin workflow](.github/workflows/pin.yml) after each release is published, and ask the service operator for a package rule naming your workflow file.

Then publish a release, approve the `ipfs-pin` deployment, and open the installer link in the job summary on your Dappnode. To try everything on a throwaway package first, use [`examples/`](examples/).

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
