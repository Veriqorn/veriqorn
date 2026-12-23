# Run Veriqorn

`compose.rust-server.yml` is a complete installation: the Rust server,
PostgreSQL 14, MinIO, the web interface, the knowledge base site and Caddy.
The earlier backend on Bun was removed after v0.3.0; see
[Take over an installation of the Bun backend](#take-over-an-installation-of-the-bun-backend).

## Limits

- The server is new. `../backend-rust/src/server/route_list.rs` lists its
  routes. Try it with your reporters and integrations before you replace a
  working installation.
- Compose builds the server and both sites from this repository unless you name [published images](#published-images). Keep the checkout either way:
  the Compose file and the proxy settings come from it. Bun is only the tool that
  builds the sites; no running container has it.
- There is no update agent, so no updates from the web interface. To update,
  back up the database, update the checkout and run `up -d --build` again.
  Without `--build` Compose keeps the old images. With published images, set
  the new tag, then `pull` and `up -d --no-build`.
- There is no script for an air-gapped bundle and no preflight check.
- The object storage is [Silo](https://github.com/pgsty/silo), a maintained fork
  of MinIO, because MinIO no longer publishes its images on Docker Hub. An
  existing MinIO volume is used as it is; see
  [Object storage](README.md#object-storage-silo-in-place-of-minio).
- The server image has no shell. The health check of Compose runs
  `veriqorn-server --healthcheck`, which asks `/healthz` in the container. It
  does not check the database or MinIO.

## Published images

A release tag `v*` publishes three images for `linux/amd64` and `linux/arm64`,
with SBOM, provenance and a cosign signature:

- `ghcr.io/veriqorn/veriqorn-server`
- `ghcr.io/veriqorn/veriqorn-frontend-static`
- `ghcr.io/veriqorn/veriqorn-kb-site`

Releases up to v0.2.40 have none. To run them, check out the tag of the release
and set in `.env.rust`, with the release in place of `vX.Y.Z`:

```sh
VERIQORN_SERVER_IMAGE=ghcr.io/veriqorn/veriqorn-server
VERIQORN_FRONTEND_IMAGE=ghcr.io/veriqorn/veriqorn-frontend-static
VERIQORN_KB_SITE_IMAGE=ghcr.io/veriqorn/veriqorn-kb-site
VERIQORN_IMAGE_TAG=vX.Y.Z
PLATFORM_VERSION=vX.Y.Z
```

Then, in this directory:

```sh
docker compose --env-file .env.rust -f compose.rust-server.yml pull
docker compose --env-file .env.rust -f compose.rust-server.yml up -d --no-build
```

Keep `--no-build`: a missing image is then an error and not a local build. Do not
use `--build` with these settings, which gives a local build the name of the
release.

To check the signature of an image:

```sh
cosign verify \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity https://github.com/Veriqorn/veriqorn/.github/workflows/rust-server.yml@refs/tags/vX.Y.Z \
  ghcr.io/veriqorn/veriqorn-server:vX.Y.Z
```

## Web interface

The `frontend` service is `../frontend/Dockerfile`: the built files and Caddy,
which serves them on port 3000. Its container is read-only and keeps nothing.
The settings are in `../frontend/static`:

- the security headers and the Content Security Policy, which allows the origin
  of `VERIQORN_PUBLIC_URL` in frames and connections;
- `/runtime-config.js`, written from the environment when the container starts,
  so another address needs a restart and no build;
- `index.html` for every path that is not a file, and for names that start with
  a dot.

Browsers keep the files under `/assets/`, whose names change with their content,
and check the other files again (`Cache-Control: no-cache`). Only `GET` and
`HEAD` are answered.

## Knowledge base site

The knowledge base is a site of its own, `../kb-site`, with its own sign-in: its
readers need no access to the runs. The "Knowledge Base" entry of the web
interface opens it. Its service is Caddy with the built files, on port 5174, and
Caddy sends `/api` of that origin to the server.

It is at `NEXT_PUBLIC_KB_URL`, `http://localhost:5174` by default. For a public
name, set that address and `VERIQORN_KB_SITE_ADDRESS`; see the example file.
Its chat answers from the articles of the project that is selected there. A
language model in the settings of the platform writes the answers.

## Processor architecture

The images of the server and of both sites build for `linux/amd64` and
`linux/arm64`. The server has no cross build: build it on the architecture that
runs it, or expect a long build under emulation. Published images exist for both. For MinIO see the limits above.

## Imports of reports

Uploads go through Caddy to the server, which takes up to 110 MiB in one
request. They stay in the `server_tmp` volume while they are imported, so keep
1 GiB of disk free for it. Imports from a directory of the server are off. To
turn them on, mount a directory that holds reports only, read-only, into
`server` with another Compose file and set `ALLURE_IMPORT_ROOT` to its path in
the container. Every maintainer of any project can import everything in it.

## Source repositories

The server works in `/app`, and a relative path of a repository, such as
`backend/src` in saved settings, is resolved against it. So mount the directories
under `/app`, read-only, into `server` with another Compose file. The server reads
only inside the directories of `LOCAL_REPOSITORY_ROOTS`. Without a value in
`.env.rust` these are `backend/src`, `frontend/src`, `packages/contracts/src`,
`kb-site/src` and `test` under `/app`. The image holds no sources.

## New installation

Run the commands in this directory. They need Docker Compose 2.24 or newer.

1. Copy `rust-server.env.example` to `.env.rust` and fill in the empty values.
   The file explains each one.
2. Start:

   ```sh
   docker compose --env-file .env.rust -f compose.rust-server.yml up -d --build
   ```

3. Check the server, then open `VERIQORN_PUBLIC_URL` and log in with the first
   administrator:

   ```sh
   curl http://localhost:8080/healthz
   docker compose --env-file .env.rust -f compose.rust-server.yml logs server
   ```

4. Remove `BACKEND_BOOTSTRAP_ADMIN_PASSWORD` and the email from `.env.rust` and
   run `up -d` again.

Reporters and CI use the same address as the browser, for example
`<VERIQORN_PUBLIC_URL>/api/v1/...`. Only Caddy publishes ports. Do not publish the
port of `server`: it has no limit for the connections of one client. If you use
another proxy, send it the paths of `Caddyfile.rust-server`, `/trace-viewer` and
the old `/playwright-trace-viewer` included.

`down` keeps the data. `down -v` deletes the database and the files.

## Take over an installation of the Bun backend

The server changes the database of Bun in place. It must come from version
0.2.10 or newer. The commands below assume the default `.env` and
`docker-compose.yml`; add your other overlays and profiles to each old command.

The files of the Bun installation are no longer in this repository; the last
ones are at the tag `v0.3.0`. Run steps 1 and 2 before you update your checkout,
which removes them.

1. Find the time zone that Bun ran in, while it still runs. Its timestamps carry
   no zone, so a wrong answer moves all of them, and API keys expire hours too
   late or too early.

   ```sh
   docker compose exec backend bun -e "console.log(Intl.DateTimeFormat().resolvedOptions().timeZone)"
   ```

   Do not use `date`: the published images have no time zone data, so it prints
   UTC even when `TZ` gives Bun another zone. Without `TZ` the zone is UTC, and
   `Etc/Unknown`, which an empty `TZ` can give, means UTC too.

2. Stop the old installation. Never run both on the same volumes: two database
   servers on one volume destroy it. Do not add `-v`.

   ```sh
   docker compose down
   ```

3. Back up the database while it is stopped. This copy of the volume is the way
   back to the exact state before. Use the volume name of your `.env` if it has
   another one.

   ```sh
   docker run --rm -v veriqorn-postgres-data:/from:ro -v veriqorn-postgres-before-rust:/to timescale/timescaledb:2.14.2-pg14 cp -a /from/. /to/
   ```

   The server leaves stored files as they are, but it deletes the files of runs
   that you delete later. To get those back, copy `veriqorn-minio-data` in the
   same way.

4. Create `.env.rust` from `rust-server.env.example`. Keep `.env` as it is.

   - Copy from `.env`: `JWT_SECRET`, `TRACE_TOKEN_SECRET`, `POSTGRES_USER`,
     `POSTGRES_PASSWORD`, `POSTGRES_DB`, `MINIO_ROOT_USER`,
     `MINIO_ROOT_PASSWORD`, `MINIO_SERVICE_ACCESS_KEY` and
     `MINIO_SERVICE_SECRET_KEY`. `JWT_SECRET` and `TRACE_TOKEN_SECRET` must
     have at least 32 characters and differ; replace a weaker one, which logs
     everyone out.
   - `VERIQORN_STORAGE_ENCRYPTION_KEY`: the same key, if `.env` has one.
     Another key cannot read the saved storage connections.
   - `VERIQORN_POSTGRES_VOLUME` and `VERIQORN_MINIO_VOLUME`: the values of
     `.env`, or `veriqorn-postgres-data` and `veriqorn-minio-data`.
   - `VERIQORN_POSTGRES_IMAGE=timescale/timescaledb:2.14.2-pg14`, the image of
     the old installation. A plain PostgreSQL image cannot open its volume.
   - `BACKEND_BUN_TIME_ZONE`: the zone of step 1, such as `UTC` or
     `Europe/Berlin`. The server does not start without it.
   - `OUTBOUND_ALLOWED_HOSTS`: the value of `.env`. The old Compose file allowed
     `api.openai.com` when the value was not set; this one allows nothing.
   - `VERIQORN_PUBLIC_URL` and, for TLS, `VERIQORN_SITE_ADDRESS`: see the
     example file. Caddy obtains a new certificate.

5. Start as for a new installation and read the log of `server`. When the
   server cannot take the database over, the message names the reason and the
   database stays unchanged.

Point reporters and CI that used port 3001 of the backend to
`VERIQORN_PUBLIC_URL`. Old paths such as `/upload/...` and `/webhooks/...` are
passed on. `GET /profile` without `/api/v1` is now the page of the web interface.

## Return to Bun

The Bun backend gets no more releases; v0.3.0 is its last one. To run it again,
check out that tag next to your checkout and use its Compose file with your old
`.env`:

```sh
docker compose --env-file .env.rust -f compose.rust-server.yml down
git worktree add ../../veriqorn-bun v0.3.0
cp .env ../../veriqorn-bun/deploy/.env
cd ../../veriqorn-bun/deploy
docker compose up -d
```

- Bun reads the database that the server took over. Run it in UTC: remove a
  `TZ` setting, because the timestamps are in UTC now.
- Bun cannot read a credential that the Rust server saved. Enter the keys of the
  AI settings (language model, connectors, repositories) again.
- To go back to the state before the takeover, set
  `VERIQORN_POSTGRES_VOLUME=veriqorn-postgres-before-rust` in the `.env` of that
  directory before you start Bun. Everything that was written since is lost.
