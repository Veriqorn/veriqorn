# Self-host Veriqorn

Installation guide for the open-source Veriqorn Docker stack.

This directory is the single source of installation assets and instructions:
- `docker-compose.yml` and `.env.example`
- overlays: `compose.s3.yml`, `compose.self-hosted.yml`, `compose.rust-migration.yml`
- installation and update notes for running Veriqorn from prebuilt Docker images in GHCR
- [self-hosted release candidate](SELF-HOSTED-CANDIDATE.md) and [Rust migration candidate](RUST-MIGRATION.md) procedures
- [installation on the Rust server, without the Bun backend](RUST-SERVER.md) (`compose.rust-server.yml`)

Application source code lives in the repository root, not in this directory.

## Quick Start

1. Clone this repository or download `docker-compose.yml` and `.env.example`.
2. Copy `.env.example` to `.env`.
3. Set distinct strong values for `JWT_SECRET`, `TRACE_TOKEN_SECRET`, `POSTGRES_PASSWORD`, `MINIO_ROOT_PASSWORD`,
   `MINIO_SERVICE_SECRET_KEY`, and the one-time
   `BACKEND_BOOTSTRAP_ADMIN_EMAIL` / `BACKEND_BOOTSTRAP_ADMIN_PASSWORD` pair.
4. Run the preflight check before the first start. It validates required secrets and Compose configuration without printing their values:

```bash
chmod +x ./preflight.sh
./preflight.sh
```

On Windows PowerShell, use:

```powershell
powershell -ExecutionPolicy Bypass -File .\preflight.ps1
```

For an Internet-facing production deployment, configure the TLS values in `.env` and run:

```powershell
powershell -ExecutionPolicy Bypass -File .\preflight.ps1 -Production
```

On Linux, use `./preflight.sh .env --production`.

5. Optionally verify image access:

```bash
docker pull ghcr.io/veriqorn/veriqorn-backend:latest
docker pull ghcr.io/veriqorn/veriqorn-frontend:latest
```

If either command returns `unauthorized`, make the GHCR package public or run
`docker login ghcr.io` with a token that can read the package before starting.

6. Start the platform:

```bash
docker compose -f docker-compose.yml up -d
```

For an Internet-facing deployment, use the TLS profile instead. It serves the
application through Caddy on ports 80/443; keep the app, database, and MinIO
ports bound to loopback as provided by the Compose file:

```bash
docker compose --profile tls -f docker-compose.yml up -d
```

After `.env` is prepared, the platform starts with that single command.

## Air-gapped bundle

On an Internet-connected staging machine, pull a pinned, signed Veriqorn
release, verify its Cosign signature, then create a transport bundle from the
local images:

```powershell
powershell -ExecutionPolicy Bypass -File .\bundle-airgap.ps1 `
  -BackendImage ghcr.io/veriqorn/veriqorn-backend@sha256:<digest> `
  -FrontendImage ghcr.io/veriqorn/veriqorn-frontend@sha256:<digest> `
  -Version v0.2.32 `
  -OutputDirectory .\veriqorn-v0.2.32-airgap
```

The script copies Compose/preflight assets, exports the two Docker images, and
writes `bundle-manifest.json` and `SHA256SUMS`. It refuses to overwrite a
bundle. On the
offline host, verify `SHA256SUMS`, load the image archives with `docker load`,
set the pinned image references in `.env`, and run the normal preflight and
Compose commands.

## Data Persistence

Application updates recreate containers, but they do not recreate your data volumes.

- PostgreSQL data lives in the Docker named volume `${VERIQORN_POSTGRES_VOLUME}`.
- MinIO object storage lives in the Docker named volume `${VERIQORN_MINIO_VOLUME}`.
- A normal upgrade with `docker compose pull` and `docker compose up -d` keeps both volumes intact.

This means updating to a new backend or frontend image does not wipe projects, runs, or uploaded artifacts.

Only `docker compose down -v` removes persisted application data.

## What Starts

| Service | Purpose | Lifecycle |
|---------|---------|-----------|
| `frontend` | Web UI on port `3000` | Long-running |
| `backend` | API, auth, uploads, and application logic on port `3001` | Long-running |
| `postgres` | PostgreSQL database stored in the `postgres_data` named volume | Long-running |
| `minio` | S3-compatible object storage ([Silo](https://github.com/pgsty/silo)) stored in the `minio_data` named volume | Long-running |
| `minio-init` | One-shot bucket bootstrap for `artifacts`, `traces`, and `screenshots` | Exits after successful initialization |

A fresh installation starts 5 containers total. In steady state, 4 stay running and `minio-init` remains completed.

## Passwords And Secrets

Infrastructure passwords are configured in `.env` before the first start:
- `JWT_SECRET` - application signing secret
- `TRACE_TOKEN_SECRET` - distinct application secret for trace access tokens
- `POSTGRES_PASSWORD` - PostgreSQL password
- `MINIO_ROOT_PASSWORD` - MinIO admin password
- `MINIO_SERVICE_ACCESS_KEY` and `MINIO_SERVICE_SECRET_KEY` - least-privilege
  credentials used by the backend for artifacts, traces, and screenshots

Optional defaults you can override in `.env`:
- `POSTGRES_USER` (default `postgres`)
- `POSTGRES_DB` (default `test_ops`)
- `MINIO_ROOT_USER` (default `minioadmin`)
- `PLATFORM_VERSION` (default `latest`)
- `POSTGRES_HOST_PORT` (default `5432`)
- `MINIO_API_PORT` (default `9000`)
- `MINIO_CONSOLE_PORT` (default `9001`)
- `FRONTEND_PORT` (default `3000`)
- `BACKEND_PORT` (default `3001`)
- `VERIQORN_POSTGRES_VOLUME` (default `veriqorn-postgres-data`)
- `VERIQORN_MINIO_VOLUME` (default `veriqorn-minio-data`)
- `NEXT_PUBLIC_KB_URL` (default `http://localhost:5174`, if the standalone KB site is deployed)

## First Administrator

On an empty database, the backend creates only the administrator specified by
`BACKEND_BOOTSTRAP_ADMIN_EMAIL` and `BACKEND_BOOTSTRAP_ADMIN_PASSWORD`. No
default application users or passwords exist. Remove the bootstrap password
from the environment after the first successful login.

## Open The Services

- Frontend: `http://localhost:3000`
- Backend: `http://localhost:3001`
- MinIO Console: `http://localhost:9001`

## Reset To A Clean Installation

```bash
docker compose -f docker-compose.yml down -v
```

This removes the PostgreSQL and MinIO named volumes created by Docker Compose.

## Upgrading

```bash
docker compose -f docker-compose.yml pull
docker compose -f docker-compose.yml up -d
```

To pin a specific release, set `PLATFORM_VERSION` in `.env`.

If you stay on the same PostgreSQL major version, the existing database volume continues to work across application updates. A PostgreSQL major upgrade is different: treat that as a database migration and take a backup first.

### Object storage: Silo in place of MinIO

MinIO no longer publishes `minio/minio` and `minio/mc` on Docker Hub. The
`minio` and `minio-init` services now use [Silo](https://github.com/pgsty/silo),
a maintained fork of MinIO under the same license (AGPL-3.0). The image is
pinned by digest. Service names, variables and the data volume stay the same,
and `docker compose up -d` is the whole upgrade. We checked with test data that
Silo reads the objects and the service account that the previous images wrote.
Back up the object storage volume before you upgrade an installation that
matters.

Going back to a Compose file with the MinIO images needs those images on the
machine already. The objects stay readable, but the application gets
"access denied" until `minio-init` has run again, so run
`docker compose up -d`. In our test that first run did not finish: if
`minio-init` runs longer than a minute, stop it, run `docker compose down`
(without `-v`) and `docker compose up -d` once more.

The bundled update agent pulls immutable image digests and verifies their
keyless Cosign signatures before switching versions. Keep
`UPDATE_COSIGN_IDENTITY` set to the official publish workflow unless your
organization deliberately publishes its own signed images.

## DevOps Handoff

For customer-facing install preflight, validation, and data-safety commands, see
`DEVOPS-HANDOFF.md`.

## Images

- `ghcr.io/veriqorn/veriqorn-backend`
- `ghcr.io/veriqorn/veriqorn-frontend`

Available package versions are listed at `https://github.com/orgs/veriqorn/packages`.

## Related Repositories

- Source code: `https://github.com/Veriqorn/veriqorn`
- Public docs and marketing site: `https://github.com/veriqorn/veriqorn-site`

## License

The files in this repository are licensed under Apache-2.0.
# Configurable object storage

Administrators can select MinIO or Amazon S3 in **Settings > Storage**.
See [object storage setup](../docs/object-storage.md) for encryption, credentials,
existing attachment behavior, and `compose.s3.yml` for deployments without MinIO.
