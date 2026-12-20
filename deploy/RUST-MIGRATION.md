# Rust migration candidate

Use `compose.rust-migration.yml` on an isolated installation with synthetic data.
The overlay adds the Rust reader to the Bun backend's network namespace. Its
internal port stays on loopback. The Bun backend continues to serve public API
requests and handles read fallback. The overlay disables Rust writes.

## Build the candidate

From the Community source root, select a pinned Rust Alpine builder for the
target architecture and run:

```sh
docker buildx build --load --platform linux/amd64 \
  --build-arg RUST_BUILDER_IMAGE="$RUST_BUILDER_IMAGE" \
  -f backend-rust/Dockerfile -t veriqorn-local/rust-migration:test .
```

The Dockerfile checks the native musl toolchain, fetches the locked dependencies,
then compiles from that cache. Save the resulting image with the matching
Community backend, frontend, and database images for an offline test.

## Configure the isolated installation

1. Use backend and frontend images from the candidate source. For Enterprise,
   include the corresponding overlay and record its exact Community base digest.
2. Issue a PostgreSQL server certificate for `postgres` and provide the
   certificate, key and issuing CA through `RUST_POSTGRES_SERVER_CERT`,
   `RUST_POSTGRES_SERVER_KEY` and `RUST_POSTGRES_CA_FILE`. Set ownership and
   permissions for the private key as required by the PostgreSQL image. The
   reader requires a trusted certificate and a matching hostname.
3. Provision a separate read-only role on the disposable database. Set
   `RUST_READONLY_DATABASE_URL` to its PostgreSQL URL with host `postgres` and
   `sslmode=require`. Use independent credentials for the main backend.
4. Set `RUST_RUNS_TOKEN` to a private random value of at least 32 bytes and
   `VERIQORN_RUST_MIGRATION_IMAGE` to the locally built candidate.
5. Apply the overlay after `docker-compose.yml` and, if used,
   `compose.enterprise.yml`. Check Rust startup, confirm that its PostgreSQL
   session is using TLS, then compare the public responses and project isolation
   with and without the overlay on the same synthetic data.

To check the Bun path again, recreate the backend and database using the base
Compose configuration, plus the Enterprise overlay if applicable. Retain the
test data volumes. Record read parity and the database and object store
restoration results for the candidate's image digests.

Linux image build and startup require verification on a Linux builder before this
overlay can be used to evaluate a release.
