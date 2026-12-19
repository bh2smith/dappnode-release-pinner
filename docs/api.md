# Pin API

The Action and the service talk over one authenticated HTTPS endpoint. The service defines the contract in `service/src/api.rs`, and `action/src/api.ts` mirrors it. Change both together.

Every request carries `Authorization: Bearer <GitHub OIDC token>`, requested for the service's configured audience. The repository always comes from the token, never from the request body.

## Request a pin

`POST /v1/pins`

```json
{ "release_id": 123456, "tag": "v0.6.1", "package": "example.public.dappnode.eth", "architecture": "linux/amd64" }
```

Unknown fields are rejected. On success the service answers `200` with:

```json
{
  "cid": "Qm…",
  "ipfs_path": "/ipfs/Qm…",
  "installer_link": "http://my.dappnode/installer/public/%2Fipfs%2FQm…"
}
```

An identical retry returns the same body. Requests for the same repository, package, tag and architecture run one at a time, so concurrent retries wait for the first and reuse its pin. A pin continues when its caller disconnects, so a retry after a lost response finds it.

## Read status

`GET /v1/pins?package=…&tag=…&architecture=…`

The service answers only for the caller's own repository. A found record returns `200` with the pin fields above, plus `release_id` and the verified `files` sorted by name, each with `name`, `size` and `sha256`.

## Errors

Every failure returns this body with a non-2xx status:

```json
{ "step": "verify", "message": "avatar.png: SHA-256 does not match GitHub", "operator_action": true }
```

| `step` | Status | Meaning | `operator_action` |
|---|---|---|---|
| `authenticate` | 401 | The token is missing, invalid, expired or replayed. | false |
| `authorize` | 403 | The token's identity may not pin this package, tag or architecture. | true |
| `fetch` | 502 | GitHub could not provide the release or an asset. | false |
| `verify` | 422 | The release does not match the request, or a file fails verification. This includes changed assets under an already pinned tag. A malformed request body or query also fails here, with status 400. | true |
| `capacity` | 503 | A configured storage limit, the free-space reserve or the concurrency cap was hit. | true |
| `pin` | 502 | Importing or pinning in IPFS failed. | false |
| `record` | 500 | Saving the pin record failed. | false |
| `not_found` | 404 | A status read found no record for the caller's release. | false |

When `operator_action` is true, retrying the same request fails again until someone changes the release, the configuration or the node. The service itself retries `fetch`, `pin` and `record` failures three times, after 1, 2 and 4 seconds, before it answers. After a failed import it first checks whether Kubo pinned the expected CID anyway.

## Configuration

The service reads one YAML file. [`service/config.example.yaml`](../service/config.example.yaml) documents every field. Run `release-pinner-service --check <path>` to check a file; the service refuses to start on any invalid rule, unknown field, pull request event or unsafe file name. Patterns must match the whole value.
