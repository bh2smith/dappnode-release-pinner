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

The service reads one YAML file. [`service/config.example.yaml`](../service/config.example.yaml) documents every field and its default. Run `release-pinner-service --check <path>` to check a file; the service refuses to start on any invalid rule, unknown field, pull request event or unsafe file name. Patterns must match the whole value.

Only the audience and, for each package, its name, repository, workflow and environment are required:

```yaml
service:
  audience: https://pinner.example.invalid
packages:
  - name: example.public.dappnode.eth
    repository: owner/example
    workflow: .github/workflows/release.yml
    environment: ipfs-pin
```

The `service` defaults are the Dappnode package's settings: plain HTTP on `0.0.0.0:8080`, Kubo at `http://ipfs.dappnode:5001`, staging and the database under `/var/lib/release-pinner`, the installer base `http://my.dappnode/installer/public/`, a 10 GiB free-space reserve and one pin at a time. A host binary usually sets `listen` and `tls`.

A package rule's defaults allow a standard Dappnode release and nothing more:

| Field | Default | What it allows |
| --- | --- | --- |
| `ref_pattern` | `refs/tags/v\d+\.\d+\.\d+` | Only jobs running on a `v1.2.3` tag ref. Such a job may pin only its own tag. No branch may pin. |
| `events` | `[push, release, workflow_dispatch]` | A tag push, a published release, or a manual run, each still limited to tag refs by `ref_pattern`. |
| `tag_pattern` | `v\d+\.\d+\.\d+` | `v1.2.3` tags; prerelease tags such as `v1.2.3-rc1` are refused. |
| `architectures` | `[linux/amd64]` | Only `linux/amd64` releases. |
| `files` | `dappnode_package.json`, `docker-compose.yml`, `avatar.png`, `{name}_{version}_{architecture}.txz` | Exactly these four files. In YAML, quote a name that starts with `{`. |
| `limits` | 1 GiB per file, 1 GiB per release, 10 GiB for all of the package's releases | Larger releases are refused before any download. |

To let manual reruns from a branch pin, set `ref_pattern` to include it, such as `'refs/tags/v\d+\.\d+\.\d+|refs/heads/main'`. A run from `main` may then pin any tag that matches `tag_pattern`. If you change `tag_pattern`, change `ref_pattern` to match.

`repository: owner/name` is looked up on GitHub when the service starts, and the log shows the ID it found. The service remembers the first ID each name resolved to in its database and authorizes requests against it, so a renamed repository keeps pinning and a repository that later takes over the name never does. When the name can't be resolved, or now belongs to another repository, the rule refuses every request until the service restarts with the problem fixed. Use `repository_id` instead to name the ID directly.
