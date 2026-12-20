# Action

The GitHub Action that requests a pin for one published release. See [the design](../docs/design.md#the-action-requests-one-published-release) and [the pin API](../docs/api.md).

It sends exactly one pin request for the release it is given. It never resolves "latest", never rebuilds assets or runs release code, and never reads or changes the GitHub release. A failed pin fails this job only; the published release stays as it is.

## Set up a package repository

1. Run [`setup-repository.sh`](setup-repository.sh) with the [GitHub CLI](https://cli.github.com/) signed in as a repository admin, from a checkout of this repository:

   ```sh
   action/setup-repository.sh OWNER/NAME
   ```

   It creates the protected `ipfs-pin` environment with you as a required reviewer, and asks for the variables `PINNER_URL` and `PINNER_AUDIENCE` and the secrets `TS_OAUTH_CLIENT_ID` and `TS_OAUTH_SECRET` from [the transport setup](../transport/README.md#set-up-tailscale). Rerun it to change a value. It prints the repository ID for the service's package rule.

2. Add a `pin` job that calls the [pin workflow](../.github/workflows/pin.yml). It joins the tailnet and runs this Action in the `ipfs-pin` environment:

   ```yaml
   pin:
     needs: release # the job that publishes the release, if it is in this workflow
     uses: bh2smith/dappnode-release-pinner/.github/workflows/pin.yml@v1
     permissions:
       contents: read
       id-token: write
     with:
       package: example.public.dappnode.eth
       tag: ${{ inputs.tag }} # for manual reruns; empty on tag and release runs
     secrets:
       TS_OAUTH_CLIENT_ID: ${{ secrets.TS_OAUTH_CLIENT_ID }}
       TS_OAUTH_SECRET: ${{ secrets.TS_OAUTH_SECRET }}
   ```

   The job must grant `id-token: write`, and must pass both secrets by name even though they live in the environment; GitHub gives a called workflow only the secrets its caller passes. `tag` defaults to the tag the run is for, on a `release` event or a tag push. On a manual run, pass the exact tag. Other inputs are `architecture` (default `linux/amd64`) and `environment` (default `ipfs-pin`). The workflow's outputs are `cid`, `ipfs-path` and `installer-link`.

3. Ask the service operator for a package rule. Its `workflow` is the file with your `pin` job, such as `.github/workflows/release.yml`, not `pin.yml`: the service checks the OIDC token's `workflow_ref`, which names the calling workflow, along with its ref, event and the `ipfs-pin` environment.

[`examples/`](../examples/) has a complete release workflow.

## Usage

To write the job yourself, run the Action in a separate, protected job after the release is published. The job must reach the service, such as by [joining the tailnet](../transport/README.md) first:

```yaml
pin:
  needs: release
  runs-on: ubuntu-latest
  environment: ipfs-pin # the protected environment the service requires
  timeout-minutes: 30
  permissions:
    contents: read
    id-token: write
  steps:
    - id: pin
      uses: bh2smith/dappnode-release-pinner/action@v1
      with:
        release-id: ${{ github.event.release.id }}
        tag: ${{ github.event.release.tag_name }}
        package: example.public.dappnode.eth
        architecture: linux/amd64
        service-url: ${{ vars.PINNER_URL }}
        audience: ${{ vars.PINNER_AUDIENCE }}
```

The job needs only `contents: read` and `id-token: write`. The Action requests a short-lived GitHub OIDC token for `audience` and sends it as the bearer token; the service takes the repository from that token. [`examples/`](../examples/) has a complete release workflow.

`service-url` must use HTTPS. Plain HTTP is accepted only for `localhost`, `127.0.0.1` and `[::1]`, such as a local transport endpoint. Pinning a large bundle can take a while, so bound the wait with the job's `timeout-minutes`.

## Inputs

| Input          | Description                                                                 |
| -------------- | --------------------------------------------------------------------------- |
| `release-id`   | The numeric ID of the published release, such as `github.event.release.id`. |
| `tag`          | The exact tag of that release.                                              |
| `package`      | The Dappnode package name.                                                  |
| `architecture` | The architecture to pin, such as `linux/amd64`.                             |
| `service-url`  | The base URL of the pinning service. `/v1/pins` is appended.                |
| `audience`     | The OIDC audience the service requires.                                     |

All inputs are required.

## Outputs

| Output           | Description                                                                |
| ---------------- | -------------------------------------------------------------------------- |
| `cid`            | The CID of the pinned release directory.                                   |
| `ipfs-path`      | `/ipfs/<CID>`.                                                             |
| `installer-link` | The operator's installer base followed by `%2Fipfs%2F<CID>`, encoded once. |
| `failed-step`    | Where a failed pin stopped. Empty on success.                              |

The same values go to the job summary. The Action rejects a success response whose path or link does not name the returned CID, or whose link encodes the path twice or not at all.

## Failures

On failure the job fails with the step, the message and whether an operator must act. `failed-step` is one of the service's steps from [the API](../docs/api.md#errors), or one of the Action's own:

| Step      | Meaning                                                                                     |
| --------- | ------------------------------------------------------------------------------------------- |
| `input`   | An input is missing or invalid, such as a non-numeric `release-id`. Nothing was sent.       |
| `token`   | The OIDC token could not be requested, usually because the job lacks `id-token: write`.     |
| `request` | The service could not be reached, or answered with something other than the API's response. |

When the service reports `operator_action: true` (`authorize`, `verify` or `capacity`), rerunning fails again until someone changes the release, the configuration or the node. Other failures may succeed on a rerun.

## Development

```sh
npm ci
npm run format:check && npm run lint && npm run typecheck && npm test
npm run build   # commit the updated dist/ with every source change
```

The tests run the Action against a fake pinning service and OIDC endpoint. CI fails when `dist/` does not match the source.
