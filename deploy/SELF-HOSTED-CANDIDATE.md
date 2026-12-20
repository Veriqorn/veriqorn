# Self-hosted release candidate

Apply `compose.self-hosted.yml` after `docker-compose.yml` on an isolated test installation. Use the backend built with `veriqorn-enterprise/docker/self-hosted.Dockerfile` and the matching Enterprise extension frontend. The backend image supplies the AI entitlements locally. The installation uses the existing user accounts and project permissions.

## Local images and configuration

Set `SELF_HOSTED_BACKEND_IMAGE`, `SELF_HOSTED_FRONTEND_IMAGE`, `SELF_HOSTED_POSTGRES_IMAGE`, `SELF_HOSTED_MINIO_IMAGE`, and `SELF_HOSTED_MINIO_CLIENT_IMAGE` to the images loaded into the runner. Record the OCI index and platform digests before export. If the offline image store retains local tags, record their config IDs and compare with the exported image manifest. Verify the SBOM for each release image before treating the bundle as a release candidate.

Set the existing database, MinIO, and application secrets in a disposable test env file. A clean installation needs its own initial administrator credentials. An upgrade or restore with encrypted installation identity needs the original `VERIQORN_INSTALLATION_KEY_ENCRYPTION_KEY` and the same encryption setting. The base Compose file still requires `PLATFORM_UPDATE_AGENT_TOKEN` during interpolation. Use a separate test value for this candidate. The updater service has a profile and the backend's updater URL is empty.

For local AI, set `SELF_HOSTED_LOCAL_AI_ORIGIN` to the exact HTTP(S) origin of a model service reachable from the backend container. Select that endpoint and the model in AI settings. For the offline test, keep the model and its weights in the isolated network, and block external egress on the runner. The Compose overlay keeps the existing network topology. The candidate requires an independently confirmed offline test.

## Start and verify

```sh
docker compose --env-file ./candidate.env -f docker-compose.yml -f compose.self-hosted.yml config --quiet
docker compose --env-file ./candidate.env -f docker-compose.yml -f compose.self-hosted.yml up --pull never --no-build -d frontend backend postgres minio minio-init
```

Use a unique Compose project name, PostgreSQL and MinIO volume names, and available local ports in `candidate.env`. Record the git revisions, image index and platform digests, config IDs, SBOM verification output, Compose project name and sanitized configuration. Do not include secret values in evidence.

Run these scenarios with synthetic accounts and projects in disposable isolated environments.

1. **Clean install.** Start this overlay with no Enterprise overlay. Verify readiness, initial administrator login, project creation and access control, a public results import and attachment download. Configure the local AI endpoint and confirm one synthetic inference.
2. **Community update and rollback.** Restore a copy of a known Community backup into a separate project and start the candidate. Compare users, projects, membership roles, runs and attachment checksums against pre-upgrade manifests. Verify login and project isolation. Then restore the same backup into a fresh project using the previous image digests and repeat comparisons to exercise rollback.
3. **Enterprise update and rollback.** Repeat from an Enterprise backup in a separate project, preserving the original installation identity key and encryption setting. Verify extension entitlements, AI settings, permissions, runs and attachments, then repeat from the same backup with previous image digests.
4. **Storage recovery.** For both PostgreSQL and MinIO, make a backup using the product's documented procedures, restore into new isolated volumes, and compare row counts, selected data fingerprints and object checksums. Verify attachment downloads against the restored objects. Record backup commands and tool versions.
5. **Offline local AI.** Load the model and weights before isolating the runner. Block external egress, start the candidate from local images, and confirm UI/API access plus a synthetic local inference. Record observed outbound destinations and any failed requests.

Verify the SBOM subject and package inventory of each exact release image against its OCI index digest before calling the bundle a release candidate. Keep the raw outputs, commands and sanitized Compose config with the test record. Match all observations to loaded image IDs. No product backup, container startup, or migration has been exercised by this document alone.

## Credential constraints

`minio-init` validates the MinIO values before it configures anything. No MinIO credential may contain a double quote or a backslash, and `MINIO_SERVICE_ACCESS_KEY` and `MINIO_SERVICE_SECRET_KEY` must not begin with `-`, because the MinIO client reads such an argument as a flag. The service rejects these cases on startup with an explicit message.

Every step of `minio-init` is repeatable, so running `docker compose up -d` again on an existing installation finishes successfully; the self-hosted overlay makes the backend wait for that service, so a non-repeatable step would block upgrades.

## Verified on 2026-12-20

Against locally built linux/amd64 candidate images, in an isolated Compose network with `internal: true` and no product activation, these scenarios passed with synthetic data only: clean install with administrator login, two projects, a public Allure import, an owning-project read, a cross-project denial and an anonymous denial; in-place upgrade from published Community `v0.2.33` and Enterprise `v0.2.35` with preserved projects, keys, runs and results plus a working write on the migrated schema; PostgreSQL and MinIO backup restored into a separate installation with both attachment payloads returned byte-identical through the public API; and an offline local-AI analysis served by a model endpoint inside the installation with no outbound egress and a non-allowlisted host still refused.

Those runs used local image config IDs, not approved release OCI digests, and the backend was the Bun build with the Enterprise overlay rather than the target single Rust backend. Repeat the scenarios on the exact release images before treating them as release evidence.

The Rust migration overlay is separate and experimental. Its read-only configuration can be layered after this candidate when its PostgreSQL TLS prerequisites are met. Verify the delivered Linux stack and recovery before enabling any Rust write flag.
