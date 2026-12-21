# Rust migration candidate

Use `compose.rust-migration.yml` on an isolated installation with synthetic data.
The overlay adds the Rust reader to the Bun backend's network namespace. Its
internal port stays on loopback. The Bun backend continues to serve public API
requests and handles read fallback. Every gate the overlay lists is off unless
the environment turns it on, writes included.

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
4. A write gate also needs `RUST_WRITER_DATABASE_URL`, pointing at a second role
   that may write only the tables under test. Grant that role `USAGE` on the
   sequences behind the serial columns as well, `test_run_id_seq` and
   `test_step_attachment_id_seq` among them: table privileges alone leave the
   insert failing with `permission denied for sequence`.
5. Set `RUST_RUNS_TOKEN` to a private random value of at least 32 bytes and
   `VERIQORN_RUST_MIGRATION_IMAGE` to the locally built candidate.
6. Apply the overlay after `docker-compose.yml` and, if used,
   `compose.enterprise.yml`. Check Rust startup and confirm that its PostgreSQL
   session is using TLS.
7. Turn on the gates under test in the environment file, then recreate the
   backend. Applying the overlay alone changes no gate: every gate it lists
   defaults to off, which is also what the backend does with no variable set.
   Two of them, `RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED` and
   `RUST_AI_INDEX_JOB_TERMINAL_ENABLED`, turn on only for the exact string
   `true`, while the rest also accept `1`, `yes` and `on`.

   Confirm the value reached the process rather than assuming it: a variable
   exported in the shell takes precedence over the environment file, so
   `docker inspect` the backend and read the gate back. Then compare the public
   responses and project isolation against the same synthetic data with the
   gates off.

To check the Bun path again, set the gates back to off and recreate the backend,
or recreate it from the base Compose configuration plus the Enterprise overlay
if applicable. Retain the test data volumes, so the comparison covers rows the
reader itself wrote. Record read parity and the database and object store
restoration results for the candidate's image digests.

Linux image build and startup require verification on a Linux builder before this
overlay can be used to evaluate a release.

## Restarts and the silent fallback

Compose restarts the reader together with the backend, because its `depends_on`
entry sets `restart: true` and it shares the backend network namespace. The
backend becoming healthy therefore does not mean the reader is reachable yet,
and Core answers from its own query whenever a read gate is on but the reader
does not return a validated snapshot. The call also has a 500 ms timeout and the
reader admits 8 concurrent reads, answering `503` beyond that; each of those
paths falls back the same silent way.

That fallback is the intended rollback behaviour, not a fault, but it means a
measurement or an acceptance check can credit the reader for requests Bun
actually served. Verify which path served a request rather than assuming: the
reader uses its own read-only role, so with `pg_stat_statements` enabled the
statement counts per role separate the two engines exactly. A measured window
should show the reader issuing two statements per request, the attachment-table
probe and the snapshot query, and none at all while the gate is off.

When measuring, wait for the reader itself after every restart, not only for the
backend.

Writes do not behave this way. A write gate that reaches a reader which cannot
perform the write fails the request: an import answers `500` with
`Rust run creation failed after dispatch` rather than quietly completing through
Bun. Turning a write gate on with an under-privileged writing role therefore
stops imports instead of degrading, which is the safer failure but is not a
rollback. Put the gate back to off to recover.
