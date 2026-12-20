# backend

`backend` is the Bun-first API shell for EPIC-1505.

Current direction:
- Bun runtime + Elysia transport;
- normalized `/api/v1` routing;
- TypeORM + PostgreSQL persistence on the current product schema;
- project-scoped resources moved to path-first routing;
- imports consolidated under `projects/:projectId/imports/allure/*` instead of legacy `upload/*` and `allure-import/*` duplication.

This package is self-contained for the target stack runtime. Transport, auth, domain services, static assets, and migrations live under `backend`.

## Scripts

- `bun run dev`
- `bun run start`
- `bun run build`
- `bun run typecheck`
- `bun run test:run`

## Environment

Set `VERIQORN_IMPORT_DEBUG=true` to log Allure file and step processing during import. Import start and completion, warnings, and errors are logged at the default setting.

`backend` loads environment variables from `backend/.env`.

Required values for a functional API runtime include at least:

- `DATABASE_URL`
- `JWT_SECRET`
- `TRACE_TOKEN_SECRET` (a distinct secret in production)
- `BACKEND_BOOTSTRAP_ADMIN_EMAIL` and `BACKEND_BOOTSTRAP_ADMIN_PASSWORD` for a new production database

Useful optional values:

- `PORT`
- `CORS_ORIGINS`
- `COOKIE_DOMAIN`
- `BACKEND_RUN_MIGRATIONS`
- `BACKEND_BOOTSTRAP_EMPTY_DATABASE`
- `BACKEND_SECURE_COOKIES`
- `BACKEND_MIGRATIONS_DIR`
- `MINIO_ENABLED`
- `MINIO_ENDPOINT`
- `MINIO_PORT`
- `MINIO_USE_SSL`
- `MINIO_ACCESS_KEY`
- `MINIO_SECRET_KEY`
- `TRACE_TOKEN_SECRET`
- `TRACE_TOKEN_TTL_SECONDS`

## Verifying the Rust migration

The Rust reader starts its internal HTTP server on `127.0.0.1:7801`. To
exercise the migration from Bun, configure `RUST_RUNS_URL` with that
loopback origin and set the same `RUST_RUNS_TOKEN` in both processes.
Use a separate read-only PostgreSQL role for `RUST_READONLY_DATABASE_URL`.
Write experiments use a separate role in `RUST_WRITER_DATABASE_URL`.

`RUST_RUN_RESULTS_ENABLED` opts the public run-results route into Rust's
snapshot reader. It defaults to `false`. If disabled, the route uses the Bun
query. If the Rust client is unavailable or rejects a snapshot, it also falls
back to Bun. Set it to `false` and restart the backend to roll this slice back.
This switch is independent of `RUST_RUN_ATTACHMENT_READS_ENABLED`.

For TCP PostgreSQL outside loopback, set `RUST_POSTGRES_CA_FILE` to the PEM
trust bundle. Use explicit hosts and `sslmode=require` in both Rust database
URLs. The certificate must match the database hostname or address. The
connector verifies the certificate and host using rustls. A server policy
requiring SCRAM channel binding is currently unsupported.

Write experiments default to disabled. `RUST_WRITES_ENABLED` selects Rust
before an eligible write. The Allure result and step inserts also require
`RUST_ALLURE_RESULTS_ENABLED` and `RUST_ALLURE_STEPS_ENABLED`, respectively.
`RUST_ALLURE_ATTACHMENT_REFERENCES_ENABLED` selects step attachment reference
inserts, and `RUST_ALLURE_OBJECT_METADATA_ENABLED` selects updates to existing
MinIO/S3 pointers after upload. `RUST_ALLURE_INLINE_CONTENT_ENABLED` selects
updates to existing inline attachments up to 2 MiB. The
`RUST_ALLURE_RESULT_ATTACHMENTS_ENABLED` option selects inserts for direct
result attachments on the current table. Inline files over 2 MiB and insert
requests over 3 MiB use Bun from the start. These options all require
`RUST_WRITES_ENABLED`.
`RUST_ALLURE_MERGE_DELETE_ENABLED` uses the writer for the delete phase of
rerun merging. `RUST_RUN_ATTACHMENT_READS_ENABLED` independently selects
Rust lookups for downloads and trace files, with Bun fallback for large files.
`RUST_RERUN_DISPATCH_WRITES_ENABLED` selects the Rust write for the CI or agent
dispatch result and requires `RUST_WRITES_ENABLED`. The gateway sends the CI or
agent request once. Rust records the outcome while the job is still queued.
`RUST_PROJECT_LIST_ENABLED` selects project catalog reads for authenticated
users. `RUST_PROJECT_ACCESS_READS_ENABLED` also enables the administrator access
report with a current-role check in PostgreSQL. `RUST_PROJECT_DETAILS_WRITE_ENABLED`
selects active non-default project name, description, and key updates. Rust
normalizes keys and allocates the same numeric suffixes as Bun. The gate
defaults to `false` and requires `RUST_WRITES_ENABLED`.
`RUST_PROJECT_DEFAULT_WRITE_ENABLED` selects serialized active-project default
changes and clears the previous default in the same PostgreSQL operation. It
also defaults to `false` and requires `RUST_WRITES_ENABLED`.
`RUST_PROJECT_ARCHIVE_WRITES_ENABLED`
selects reversible soft archive for non-default projects. It requires
`RUST_WRITES_ENABLED`. `RUST_PROJECT_PERMANENT_DELETE_ENABLED` selects the
existing hard-delete transaction in Rust, including notification deliveries,
runs, project settings, and project removal. Database foreign-key failures roll
back the transaction. It also defaults to `false` and requires
`RUST_WRITES_ENABLED`. `RUST_AI_INDEX_TOKENS_ENABLED`
enables local Rust tokenization for Enterprise index jobs up to 160 chunks and
256 KiB per file request. Unavailable or oversized batches use Bun.
`RUST_AI_INDEX_CHUNKS_ENABLED` enables local Rust chunk splitting for Enterprise
index jobs (1600 UTF-16 code units per chunk, 160-unit overlap). Requests above
256 KiB, unavailable responses, or boundaries that split a surrogate pair use
the existing Bun splitter. It defaults to `false`.
`RUST_AI_INDEX_CATALOG_WRITES_ENABLED` selects the Rust writer for the two exact
project-scoped Enterprise AI catalog settings when combined with
`RUST_WRITES_ENABLED`. Catalog values are written as JSON without transformation;
each setting remains a separate operation, and a dispatched failure is not
retried through Bun. Oversized values and invalid JSON stay on the existing Bun
path. The flag defaults to `false`.
`AI_INDEX_CATALOG_ATOMIC_PUBLISH_ENABLED` enables the first-party Enterprise
atomic Core/PostgreSQL publisher for a summary/full pair. It defaults to
`false`. If both `RUST_WRITES_ENABLED` and
`RUST_AI_INDEX_CATALOG_WRITES_ENABLED` are enabled, Core withholds this port so
the existing Rust writer remains selected. The atomic publisher preserves raw
values and adds no catalog size limit.
`AI_INDEX_CATALOG_SETTINGS_LOCK_ENABLED` enables transaction-scoped per-project
locking for the two exact catalog keys in Core's compatibility settings
`set`, `setIfAbsent` and `delete`; it defaults to `false`, preserving the old
settings transaction path when disabled. When enabling the atomic pair publisher,
also enable this lock to serialize Core compatibility writes with pair commits.
It does not make two separate legacy SDK calls an atomic pair or serialize Rust
catalog PUT/terminal writes; those remain migration work.
`RUST_AI_INDEX_CATALOG_READS_ENABLED` selects Rust reads for the same two exact
project-scoped catalog settings. A missing setting returns `null`, preserving
Enterprise's legacy default-alias lookup; unavailable or oversized responses
fall back to Bun. It defaults to `false`.
`RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED` enables an internal, authenticated
single-query snapshot of both scoped catalog strings and the nullable terminal
catalog watermark. It validates the pair and preserves the stored strings, but
the watermark does not establish ordering against legacy writers. Core exposes
the optional read-only SDK port only when this strict `true` flag is set; no
Enterprise catalog consumer is enabled. This flag defaults to `false`.
When enabled, the Rust read-only database role also needs `SELECT` on
`enterprise_ai_index_job_catalog_watermark` for the optional marker join.
`RUST_AI_INDEX_DOC_FREQUENCY_ENABLED` selects bounded Rust counting of distinct
tokens per indexed chunk for Enterprise AI. Only token arrays and project ID are
sent; Enterprise verifies first-seen order and exact counts against Bun before
using the result. Invalid, oversized, or unavailable responses use Bun. It
defaults to `false`.
`RUST_AI_INDEX_PATH_HINT_SCORE_ENABLED` selects a bounded project-scoped Rust
batch for FFF file path hints. Only paths from the current indexed catalog and
path hints are sent; Enterprise checks every score against Bun before use. Finder,
filesystem access, snippets, and candidate ordering remain in FFF/Enterprise.
`RUST_AI_RETRIEVAL_PATH_HINT_BOOST_ENABLED` selects a separate bounded batch for
legacy evidence retrieval. Rust receives candidate file paths and path hints,
not chunk contents; Enterprise validates every boost against Bun before use.
It defaults to `false`.
`RUST_AI_RETRIEVAL_SYMBOL_HINT_BOOST_ENABLED` opts in to the corresponding
legacy retrieval symbol boost. It sends bounded indexed chunk content and symbol
hints only to the local Rust process; Enterprise validates each result against
Bun. Each path/content/hint is capped at 16 KiB, with an 8 MiB request cap. It
defaults to `false`.
Invalid, oversized, or unavailable batches use Bun. It defaults to `false`.
`RUST_AI_INDEX_JOB_STORE_ENABLED` optionally writes the latest validated AI
IndexJob snapshot to `enterprise_ai_index_job_shadow_state`. It defaults to
`false`, uses the Rust writer connection, and does not change the Enterprise
worker or make Rust authoritative. The row is a latest-state snapshot, not a
replayable event log; it does not resume jobs after restart and has no TTL.
The initial queued snapshot is stored separately; it can be filled in after a
newer coalesced transition arrives, while the latest snapshot remains unchanged.
Keep it disabled until retention, restart recovery, and the Linux package are
reviewed.
`RUST_AI_INDEX_JOB_ENQUEUE_ENABLED` separately opts into a durable queued
record before the Enterprise worker starts. It defaults to `false`, requires
the paired local Rust URL/token, and does not resume queued work after a
restart. A failed or ambiguous receipt prevents local dispatch until Core
reconciles the same job ID. The Rust writer role needs only `SELECT, INSERT`
on `enterprise_ai_index_job_queue` and `USAGE` on its `created_order` sequence;
the optional lease primitives additionally require column-level `UPDATE` on
`status`, `lease_owner`, `lease_claim_id`, `lease_expires_at`, `fencing_token`, and
`attempt_count`. They do not start a worker or authorize catalog publication.
`RUST_AI_INDEX_JOB_LEASES_ENABLED=true` enables these internal endpoints in the
Rust process; the default is disabled. A claim retry with the same worker and
claim ID returns its active generation. A release retry returns 409. After
expiry or release the same claim ID can create a new fencing generation.
Before connecting any worker, callers must generate a fresh unique claim ID
per attempt and reconcile an ambiguous release. Shipping writer DSN and column
privileges have not been provisioned or verified; they remain a release blocker.
Queue entries default to immutable `receipt_only` execution mode. Claim and
reclaim require `managed`; the existing enqueue path never creates managed
entries. Changing that boundary requires a separate worker ownership design.
it does not need `UPDATE` or `DELETE` for this enqueue slice.

`RUST_AI_INDEX_JOB_TERMINAL_ENABLED=true` enables the internal GET and POST at
`/internal/v1/projects/{projectId}/ai/index-jobs/{jobId}/terminal`. It defaults to
disabled. Finalization requires a managed job and its active worker, claim ID,
and fence. POST accepts `workerId`, `claimId`, `fence`, `status` (`completed`
or `failed`), and a validated terminal `state` (64 KiB serialized), which GET
returns as part of the durable receipt. Its IDs, status, phase and original
start time must match the job, and it includes the terminal time and progress.
Completion requires `catalog` with raw `summary` and `full` JSON strings.
Each raw string is capped at 8 MiB. The 32 MiB plus 128 KiB body cap allows
both settings to reach that size with escaping from `JSON.stringify`. Their
generation time, ordered repository IDs and chunk count must agree. Nonempty
queued repository selections bound the catalog. A failed job sends no catalog.
One PostgreSQL statement releases the lease, records the status and retains a
bounded receipt and SHA-256 request digest that includes the terminal state and
the exact catalog bytes. It also saves both settings strings
for an accepted successful publication. The original enqueue snapshot stays
intact. Repeating a committed request returns its original receipt, including
the `published` flag. GET retrieves that receipt after an ambiguous response.
A changed terminal request conflicts. Among terminal publications in a
project, `created_order` prevents an older job from overwriting a later one.
Legacy catalog writes still bypass that check. This slice supplies no managed
worker or installer wiring. The test writer gets `EXECUTE` on the terminal
function, `SELECT, INSERT` on receipts, and `SELECT, INSERT, UPDATE` limited to
the watermark's `created_order` column for updates, in addition to the queue
lease and catalog settings permissions.

`RUST_CHAT_NATIVE_ENABLED` selects the native chat conversation and message
CRUD routes in Rust. It defaults to `false` and also requires
`RUST_WRITES_ENABLED`. The existing streaming route continues to use the
configured LLM adapter. The Rust reader needs `SELECT` on `chat_conversation`
and `chat_message`; the writer needs `SELECT, INSERT, UPDATE, DELETE` on both
tables and `USAGE, SELECT` on their id sequences.
`RUST_KB_ARTICLE_READS_ENABLED` selects project-scoped Enterprise KB article
reads by canonical project id and slug. It defaults to `false`; the Rust reader
needs only `SELECT` on `kb_article`. Core project authorization remains before
the lookup, and an unavailable Rust reader falls back to the existing provider.
`RUST_KB_CATEGORY_READS_ENABLED` separately selects project-scoped category
counts; it also defaults to `false` and uses the same reader-only table grant.
`RUST_KB_ARTICLE_LIST_READS_ENABLED` separately selects full Enterprise KB
article lists, with the existing optional category filter and ordering. It also
defaults to `false`; project authorization remains in the Enterprise route and
unavailable Rust reads fall back to the Bun provider.
`RUST_KB_STATUS_READS_ENABLED` separately selects the project-scoped KB status
snapshot (article count, latest generated date, and index version). It defaults
to `false`; Core project authorization runs first, and an unavailable or invalid
Rust snapshot falls back to both existing Bun article queries together. Job state,
repair, and persistence remain in the Enterprise service.
`RUST_COVERAGE_INVENTORY_READS_ENABLED` separately selects the raw Enterprise
coverage inventory setting for the canonical authorized project. It defaults
to `false`; only the exact `testCoverageInventory:<projectId>` key is read by
Rust. If the sidecar is unavailable or rejects the response, Core reads the
same setting through Bun. The public route checks project authorization and the
`ai.analysis` entitlement before either read.
Experimental session issuance requires `RUST_AUTH_JWT_ISSUE_ENABLED` in Bun
and `RUST_SESSION_JWT_ISSUE_ENABLED=true` in the companion, with matching JWT
issuer, audience, and signing secret. The gateway still checks the password
and verifies the signed receipt. An unavailable companion uses the normal
signer. A reported session change rejects the login.
Leave the switches disabled on deployed instances while the Linux package
and upgrades are being verified.

On Windows with PostgreSQL tools and OpenSSL available, run the synthetic
suite from this directory:

```powershell
powershell -NoProfile -File .\bench\run-rust-results-postgres-parity.ps1 -VerifyDatabaseTls -VerifyCleanSchema -VerifyDatabaseRestore
```

The suite uses disposable loopback databases and certificate files. The
regular backend container still runs Bun.

## Migrations

`backend` uses packaged migrations from `backend/migrations`. Set
`BACKEND_MIGRATIONS_DIR` to override that lookup explicitly.

On an empty PostgreSQL database, `backend` can bootstrap the current schema
with TypeORM `synchronize` and baseline the existing migration history. In
production, it will refuse an empty database unless the initial administrator
email and password are supplied through the bootstrap environment variables;
there are no built-in credentials.
