# Service

The restricted pinning service, written in Rust, that verifies a release and pins it to the local IPFS node. See [the design](../docs/design.md).

The CI listener serves only `/v1/pins` ([docs/api.md](../docs/api.md)). The Dappnode package also enables a separate [local operator page](../package/README.md#manage-pins) on port 8081. Leave `DAPPNODE_PIN_UI` unset on a host binary.

On Dappnode, install it as the Dappnode package in [`package/`](../package/), which runs it in its own container. The next section is for running it without the package.

## Run it as a plain binary

The service also runs as a single binary with one configuration file. It needs Rust to build and, at runtime, Kubo's RPC API and outbound HTTPS to GitHub.

1. Build it on the machine that will run it, or on another Linux machine with the same CPU architecture:

   ```sh
   cd service
   cargo build --release --locked
   # The binary is target/release/release-pinner-service.
   ```

2. Copy [`config.example.yaml`](config.example.yaml) and fill it in. It lists every field with its default; [docs/api.md](../docs/api.md#configuration) says what each package rule default allows. The defaults are the Dappnode package's settings, so a binary on the host sets more of them:

   - `audience`: the same value as the Action's `audience` input. It is the only required service setting.
   - `packages[].repository`: the repository as `owner/name`. The service logs the ID it resolves to at startup; set `repository_id` instead to give the ID directly, which `gh api repos/OWNER/NAME --jq .id` prints.
   - `kubo_api_url`: Kubo's RPC API. `ipfs.dappnode` resolves only inside Dappnode's Docker network, so a binary on the host needs the IPFS container's address, such as `http://172.33.1.5:5001`. Find it with `docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' DAppNodeCore-ipfs.dnp.dappnode.eth`.
   - `staging_dir` and `database_path`: absolute paths on a disk with room for the largest release. The service creates them. They default to `/var/lib/release-pinner/staging` and `/var/lib/release-pinner/pins.sqlite`.
   - `listen` and `tls`: see the next step. Without them the service listens on every interface over plain HTTP on port 8080.

3. Give it HTTPS. The Action sends its token only over HTTPS, so pick one:

   - Serve HTTPS directly. On Tailscale, `tailscale cert <machine>.<tailnet>.ts.net` writes a certificate and key; set `tls.certificate_path` and `tls.private_key_path` to them, and `listen` to the machine's Tailscale address with a port such as `100.x.y.z:8443`. The service URL is then `https://<machine>.<tailnet>.ts.net:8443`.
   - Put a TLS proxy in front. Leave out `tls`, set `listen: 127.0.0.1:8080`, and run `tailscale serve --bg --https=8443 http://127.0.0.1:8080` or another TLS proxy.
   - On Dappnode, Tailscale usually runs as the Tailscale package, in its own container on `dncore_network`, not on the host. Its container is then the tailnet machine, and the access policy must grant `tcp:8443` on that machine's address. Leave out `tls` and set `listen` to the host's address on that network, which `docker network inspect dncore_network -f '{{range .IPAM.Config}}{{.Gateway}}{{end}}'` prints, such as `172.33.0.1:8080`. Check that the Tailscale container reaches the service, then forward HTTPS to it:

     ```sh
     TS=DAppNodePackage-tailscale.tailscale.dnp.dappnode.eth
     docker exec $TS wget -S -O- 'http://172.33.0.1:8080/v1/pins?package=x&tag=v1&architecture=linux/amd64'
     # expect 401 Unauthorized
     docker exec $TS tailscale serve --bg --https=8443 http://172.33.0.1:8080
     ```

     The service URL is `https://<tailscale machine>.<tailnet>.ts.net:8443`. The service then also listens to the other containers on `dncore_network`; every request still needs a valid GitHub token. Turn the forwarding off with `docker exec $TS tailscale serve --https=8443 off`.

4. Check the file, then start the service:

   ```sh
   ./release-pinner-service --check /path/to/config.yaml
   ./release-pinner-service /path/to/config.yaml
   ```

   Without a path it reads `/etc/release-pinner/config.yaml`. It checks that Kubo is version 0.43 or later, loads GitHub's signing keys and resolves `owner/name` repositories before it listens, and exits on any configuration error. It logs one line per request to stderr and stops on Ctrl-C or SIGTERM.

5. Check that it answers. A request without a token is refused with the API's error body:

   ```sh
   curl -i 'https://<host>:8443/v1/pins?package=x&tag=v1&architecture=linux/amd64'
   # HTTP/2 401 ... {"step":"authenticate",...}
   ```

   Then rerun the release workflow's pin job with `service-url` set to the service URL.

Records, used token IDs and the first ID each repository name resolved to live in the SQLite file at `database_path`; keep it across restarts. Stopping the service never removes pins.

The service does not treat Kubo's `Datastore.StorageMax` as a limit, because Kubo itself only uses it to decide when to collect garbage, and Dappnode nodes often hold more than its 10 GB default. It logs a warning when a pin goes past it. The free-space reserve and the per-package limits are what bound the space pins use. To see what the node holds, run `docker exec DAppNodeCore-ipfs.dnp.dappnode.eth ipfs repo stat --human`; `ipfs repo gc` removes cached blocks that nothing pins.

## Layout

Each module has one owner task, so parallel work rarely touches the same file.

- `src/api.rs`: request, response and error types ([docs/api.md](../docs/api.md)).
- `src/config.rs`: loading and validating the YAML package rules ([config.example.yaml](config.example.yaml)).
- `src/auth.rs`: OIDC verification and authorization (Task 3).
- `src/fetch.rs`: fetching and verifying a release (Task 4).
- `src/pin.rs`: pinning to Kubo, records and retries (Tasks 5 and 6).
- `src/server.rs`: the HTTP(S) server that wires them together (Task 6).

Check a configuration file with `cargo run -- --check config.example.yaml`.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

The pinning tests start a real offline Kubo daemon. Put `ipfs` on `PATH` or set `KUBO_BIN`; CI installs the version in `.github/workflows/ci.yml`.
