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
  "cid": "bafy…",
  "ipfs_path": "/ipfs/bafy…",
  "installer_link": "http://my.dappnode/installer/public/%2Fipfs%2Fbafy…"
}
```

An identical retry returns the same body.

## Read status

`GET /v1/pins?package=…&tag=…&architecture=…`

The service answers only for the caller's own repository. A found record returns `200` with the pin fields above, plus `release_id` and the verified `files` sorted by name, each with `name`, `size` and `sha256`.

## Errors

Every failure returns this body with a non-2xx status:

```json
{ "step": "verify", "message": "avatar.png: SHA-256 does not match GitHub", "operator_action": true }
```

| `step` | Meaning | `operator_action` |
|---|---|---|
| `authenticate` | The token is missing, invalid, expired or replayed. | false |
| `authorize` | The token's identity may not pin this package, tag or architecture. | true |
| `fetch` | GitHub could not provide the release or an asset. | false |
| `verify` | The release does not match the request, or a file fails verification. This includes changed assets under an already pinned tag. | true |
| `capacity` | A storage limit, the free-space reserve or the concurrency cap was hit. | true |
| `pin` | Importing or pinning in IPFS failed. | false |
| `record` | Saving the pin record failed. | false |
| `not_found` | A status read found no record for the caller's release. | false |

When `operator_action` is true, retrying the same request fails again until someone changes the release, the configuration or the node.

## Configuration

The service reads one YAML file. [`service/config.example.yaml`](../service/config.example.yaml) documents every field. Run `release-pinner-service <path>` to check a file; the service refuses to start on any invalid rule, unknown field, pull request event or unsafe file name. Patterns must match the whole value.
