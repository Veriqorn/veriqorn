# Veriqorn backend in Rust

One crate, two programs:

- `veriqorn-server` is the public API server. It is written to replace the Bun
  backend in `../backend`. It serves a part of the routes so far, so it cannot
  run an installation alone yet. `src/server/route_list.rs` shows what is done.
- `veriqorn-rust-runs-reader` is the internal sidecar that the Bun backend can
  call. See `../deploy/RUST-MIGRATION.md`. It goes away together with Bun.

## Run the server

```sh
DATABASE_URL=postgresql://postgres:…@127.0.0.1:5432/veriqorn \
NODE_ENV=development \
JWT_SECRET=… \
BACKEND_BOOTSTRAP_ADMIN_EMAIL=admin@example.com \
BACKEND_BOOTSTRAP_ADMIN_PASSWORD=… \
cargo run --bin veriqorn-server
```

The image is a target of the same Dockerfile. Build it from the repository root
with a Rust Alpine image:

```sh
docker build --target server --build-arg RUST_BUILDER_IMAGE=rust:1.98.1-alpine \
  -f backend-rust/Dockerfile -t veriqorn-server .
```

On SIGTERM the server finishes open requests for up to 8 seconds, so give the
container at least 10 seconds to stop.

The image has no shell. For a health check run `/veriqorn-server --healthcheck`:
it asks `/healthz` on `PORT` of the same host and exits with `0` on `200`.

The server holds at most 4096 connections; more of them wait. It closes one when

- the headers of a request are not complete after 75 seconds. An idle connection
  ends after this time too, so a proxy should close its own earlier;
- the client sends nothing of a body, or takes nothing of an answer, for 2
  minutes. Such a connection is reset, and what the client has not taken is
  dropped. On Linux this includes an answer that already waits in the buffers of
  the system.

The headers may have 64 KiB. The limits are in `http/serve.rs`.

Do not publish the port of the server itself: that is not supported. Put a
reverse proxy in front of it, as `deploy/compose.rust-server.yml` does. The 4096
places are shared by all clients, and there is no limit for one address, because
behind a proxy all connections have the same one. So a client that reaches the
port directly can take all places. A limit for one client belongs in the proxy.

### Configuration

Names and defaults are those of the Bun backend. The server does not read a
`.env` file by itself. An empty variable counts as unset.

| Variable | Meaning |
| --- | --- |
| `PORT` | Default `3001` |
| `DATABASE_URL` | Required. `sslmode=require` and stricter turn TLS on |
| `DATABASE_SSL`, `DATABASE_SSL_REJECT_UNAUTHORIZED` | TLS to PostgreSQL. The certificate is checked unless the second is `false` |
| `NODE_EXTRA_CA_CERTS` | PEM file with more trusted roots |
| `JWT_SECRET`, `JWT_ISSUER`, `JWT_AUDIENCE` | The secret is required |
| `NODE_ENV` | Anything but `development` and `test` is production, no value too. Production demands both secrets, random and with 32 characters or more, for example from `openssl rand -hex 32` |
| `TRACE_TOKEN_SECRET` | Signs the links to Playwright traces. Required in production and different from `JWT_SECRET`, which is the default elsewhere |
| `TRACE_TOKEN_TTL_SECONDS` | How long such a link works. Default 300 |
| `CORS_ORIGINS`, `FRONTEND_URL` | Allowed origins, separated by commas. Without a trusted proxy, links to traces start with the first of `CORS_ORIGINS` |
| `BACKEND_SECURE_COOKIES`, `COOKIE_DOMAIN` | Session cookie |
| `BACKEND_TRUST_PROXY` | How many proxies add to `X-Forwarded-For`; `true` means one. With too small a number, all users share one login limit |
| `BACKEND_BOOTSTRAP_ADMIN_EMAIL`, `BACKEND_BOOTSTRAP_ADMIN_PASSWORD` | First administrator of a database without users. Production requires them for such a database |
| `BACKEND_BOOTSTRAP_EMPTY_DATABASE` | `false` refuses an empty database |
| `BACKEND_RUN_MIGRATIONS` | `true` allows changes to the schema of an existing database |
| `BACKEND_BUN_TIME_ZONE` | Required once, to take over a database of the Bun backend. See [below](#take-over-a-database-of-the-bun-backend) |
| `PLATFORM_VERSION` | Installed version to report when the update agent has no version. Default `dev` |
| `PLATFORM_UPDATE_AGENT_URL`, `PLATFORM_UPDATE_AGENT_TOKEN` | Both are needed for in-app updates. The server sends requests directly to the configured agent and uses `NODE_EXTRA_CA_CERTS` for extra HTTPS roots |
| `TEST_RERUN_AGENT_ENDPOINT` | Where reruns of the execution mode `agent` are sent. The address must pass the `OUTBOUND_*` rules |
| `OUTBOUND_ALLOWED_HOSTS` | Hosts that notifications, reruns, the language model, the AI connectors and the source index may reach, separated by commas; `*.example.com` covers subdomains. Empty means none |
| `OUTBOUND_PRIVATE_ALLOWED_ORIGINS` | Exact origins such as `https://hooks.internal:8443` that may resolve to private addresses. Their hosts must also be allowed |
| `MINIO_ENDPOINT`, `MINIO_PORT`, `MINIO_USE_SSL`, `MINIO_ACCESS_KEY`, `MINIO_SECRET_KEY` | The MinIO of the installation. Without the two keys there is none, and attachments stay in PostgreSQL |
| `MINIO_ENABLED` | `false` turns that MinIO off, `true` demands the two keys |
| `VERIQORN_STORAGE_ENCRYPTION_KEY` | 32 bytes in base64. Encrypts the credentials of the storages that administrators add and those in the AI settings. Another value stops the start |
| `ALLURE_ATTACHMENT_INLINE_MAX_BYTES` | Text attachments up to this size stay in PostgreSQL. Default 262144 |
| `LOCAL_REPOSITORY_ROOTS` | Directories, separated by commas, whose files may be indexed as local repositories. Mount them read-only |
| `VERIQORN_AI_SEARCH_ENGINE` | `legacy` searches the source index by chunks only. By default the search finds lines and falls back to chunks |
| `BACKEND_TEMP_DIR` | Directory for uploads while they are imported. Default is the one of the system, `/tmp` in the image. Give it 1 GiB. A container with a read-only root needs a volume there; a `tmpfs` takes its space from the memory |
| `ALLURE_IMPORT_ROOT` | Absolute path of a directory whose reports can be imported by their path. Without it, imports from a path are off. Every maintainer of any project can import everything in it, so put nothing else there |

## Module layout

Everything of the server is in `src/server/`.

| Module | Purpose |
| --- | --- |
| `domains/` | One module per domain: its routes, handlers, rules and SQL |
| `ai/` | What the AI domains share: credentials, repositories, the source index and its jobs, search, connectors |
| `llm.rs` | The client of the language model |
| `routes.rs` | `Routes`, the builder that a domain returns |
| `route_list.rs` | Every public route, marked done or not |
| `http/` | Connections, envelope, `JsonBody`, cookies, CORS and security headers, rate limits |
| `error.rs` | `HttpError` with a status, a code and a message |
| `auth/` | Sessions, API keys, passwords, project roles and the extractors for them |
| `storage/` | Content of attachments in PostgreSQL, MinIO or S3 |
| `validation.rs` | Body and query checks that report problems like the Bun backend |
| `timestamps.rs` | Turns database timestamps into the API format |
| `events.rs` | Tells live clients what happens to runs |
| `state.rs`, `db.rs`, `config.rs` | `ServerState`, the connection pool, the configuration |
| `schema/` | SQL migrations |
| `testing.rs` | A real server and database for tests |

The flat modules in `src/` hold the logic of the sidecar. When a handler needs a
query or a calculation that is there, move it out of the sidecar handler into a
function and call it from both. Do not copy it.

## Add a route

1. Find the route in `route_list.rs`. The comment above it names its module.
2. Write the handler in `domains/<module>.rs` and register it in `routes()` with
   the full path, no trailing slash, and the parameter names from the list. Add
   a new module to `domains/mod.rs`. Register an old path with `legacy`, a
   WebSocket with `websocket`.
3. Take access from the handler arguments, before the body: `CurrentUser`,
   `AdminUser`, `ProjectViewer` or `ProjectMaintainer`. The last two need a
   `{projectId}` in the path. When the project comes from a query, a body or a
   row, call `auth::project::grant` before anything else. These accept an API
   key too. What goes on after the key is deleted, such as an account, a password,
   a role, a key, a setting or an address that gets data, also takes
   `SessionOnly`, and so does a route that shows a secret: a key that has leaked
   must leave nothing behind. A new changing route goes into one of the two lists
   in the tests of `route_list.rs`, `NEEDS_SESSION` or `TAKES_API_KEY`.
4. A role can be withdrawn while the handler reads the body or hashes a
   password. So a write checks it again in its transaction: call
   `auth::project::confirm` or `auth::confirm_admin` before the first change.
   They lock the rows with the role until the commit. Take the locks in the
   order that `confirm` describes.
5. Return `ok(data)`. Return `HttpError` with a stable code for expected
   failures and use `?` for the rest: the client then gets a general message
   and the log gets the reason.
6. Bodies are limited to 1 MiB. A route that takes more sets its own limit with
   `add` and `DefaultBodyLimit`.
7. Change `todo` to `done` in the list and add tests to the module.

Keep the behavior of the Bun backend, except for its defects. Clients rely on
paths, field names, status codes and error codes.

### Error codes that the Bun backend does not have

| Status and code | Routes | Meaning |
| --- | --- | --- |
| `414 URI_TOO_LONG` | All | The path with its query is longer than 8 KiB |
| `403 API_KEY_NEEDS_SESSION` | [Those with a lasting effect or a secret](#what-an-api-key-cannot-do) | The request came with an API key. Only a signed-in user may do this |
| `409 LAST_ADMIN` | `PUT` and `DELETE /api/v1/users/{id}` | The change would leave the installation without an administrator. Give the role to another account first |
| `409 USER_EMAIL_TAKEN` | `POST /api/v1/users`, `PUT /api/v1/users/{id}` | Another account has this email address |
| `403 ORIGIN_FORBIDDEN` | `/ws` | A page of another site tried to open a live connection |
| `429 LIVE_CONNECTION_LIMIT`, `503 LIVE_CONNECTION_LIMIT` | `/ws` | The account holds 32 live connections already, or the process 1000 |
| `409 CONVERSATION_FULL` | `POST …/messages` and `…/message-streams` of `/api/v1/chat/conversations/{id}` | The conversation has 1000 messages or 4 MiB of text |
| `403 IMPORT_PATH_DISABLED` | Imports from a path | `ALLURE_IMPORT_ROOT` is not set |
| `408 IMPORT_TIMEOUT` | Imports | The upload has stopped for a minute, or takes more than 30 |
| `409 IMPORT_INTERRUPTED` | Imports | The run was deleted while the import was writing to it, or the import could not reach the database for two minutes |
| `503 IMPORT_BUSY` | Imports | Eight other imports are running, or four of the same user, or the server has no space for the upload |
| `503 MCP_SESSION_LIMIT` | `GET /api/v1/mcp/sse` | The process holds 1000 open streams already. One account holds at most 8; a further one closes its oldest |
| `400 RERUN_PROFILE_NOT_FOUND` | `POST /api/v1/projects/{projectId}/runs/{runId}/rerun` | The requested execution profile does not exist |
| `400 RERUN_UNSAFE_COMMAND` | `POST /api/v1/projects/{projectId}/runs/{runId}/rerun` | A test name has spaces or special characters, and the command template of the profile is not one of [the known forms](#test-names-in-the-command) |
| `503 AI_ENCRYPTION_KEY_REQUIRED` | `/api/v1/settings/{key}` | The value has a credential, and `VERIQORN_STORAGE_ENCRYPTION_KEY` is not set |
| `503 AI_CREDENTIALS_UNAVAILABLE` | AI routes | A stored credential was encrypted with another key |
| `429 INDEX_QUEUE_FULL` | Index jobs, webhooks | 100 index jobs are waiting |
| `413 INDEX_CATALOG_TOO_LARGE` | AI routes that search | The stored index has more than 256 MiB |
| `413 COVERAGE_INVENTORY_TOO_LARGE` | `/test-coverage/…` | The stored inventory has more than 4 MiB |
| `400 WEBHOOK_VALIDATION` | `POST /api/v1/ai/auto-index/webhook-secrets/regenerations` | The provider is not known |

### What an API key cannot do

An API key has the rights of its user, with these exceptions. They answer with
`403 API_KEY_NEEDS_SESSION`, whatever the role is:

- create, change or delete an account: `POST /api/v1/users`, `PUT` and `DELETE
  /api/v1/users/{id}`, and the old paths;
- change the own profile or password, or create an API key;
- give a user a role in a project;
- add an object storage or make another one active;
- change or delete a setting of the installation or of a project, also the logo.
  A setting can name a command for the runner or a server that gets data;
- change the notification rules of a project;
- change the automatic indexing, or make a new webhook secret;
- start an update of the platform;
- read a setting that can hold a secret in plain text, such as `webhookSecrets` and
  `testRerunProfiles`. `WITHOUT_SECRETS` in `domains/settings.rs` has the others.

The notification rules and the settings with credentials, such as
`aiLlmConnection`, are shown to a key without their secrets. The work of CI needs
no session: imports, runs, results, reruns, index jobs and all other reading. A
key can also take a role away.

## Traces and the trace viewer

The viewer is built into the binary, from `domains/trace_viewer/`. A reverse
proxy must send `/trace-viewer` and `/playwright-trace-viewer` to this server, as
it does `/api`.

The second address is the one that Bun has. A browser that has opened a trace
there keeps the service worker of that viewer, without the changes below, and it
would show the first traces after the change to this server. So the viewer has a
new address. The old one leads to it, and gives the browser a worker that removes
itself.

The viewer rebuilds pages from a trace in the origin of the server, and anyone
who can upload results can write a trace. The service worker of the viewer keeps
most of a trace from running script, and the server changes it when it serves it
to close the rest; `trace_viewer.rs` lists what protects what. It also changes the
pages so that a browser with the worker of an earlier version takes the new one
before it shows a trace.

The viewer is that of `playwright-core` 1.66.1. To update it, copy
`lib/vite/traceViewer` of a newer `playwright-core` byte for byte, and then:

- read the new service worker and pages for new ways to run content of a trace.
  Tests that pass do not show that there are none;
- adapt the changes until the tests pass, and update
  `trace_viewer/LICENSES.txt`;
- in Chromium, Firefox and WebKit, open traces of the old and the new version,
  and traces made to run script.

A frame around the viewer needs `allow-same-origin` and `allow-scripts` in its
`sandbox`, or the viewer cannot start its service worker.

## Chat and MCP

Both use the connection in the `aiLlmConnection` setting. Its host must be in
`OUTBOUND_ALLOWED_HOSTS`; a model on a private address also needs its origin in
`OUTBOUND_PRIVATE_ALLOWED_ORIGINS`. The MCP tools use the
[source search](#source-search) of the project that the request names, two
searches at a time. `list_indexed_files` shows the files of its index.

An MCP client connects to `/api/v1/mcp/sse?projectId=<id>` with a session or an API
key as bearer token. The transport is HTTP with SSE. There is no Streamable HTTP,
as in Bun. The stream tells the client the address for its messages, which names
the project too. Without `projectId` it is the system project, and only for those
who may see that.

A conversation takes 1000 messages with 4 MiB of text, and one message 100 000
characters. After that a question is refused with `409 CONVERSATION_FULL` and the
user starts a new conversation. Of a longer one that Bun left, a client gets the
newest messages within these limits. The list shows the 1000 conversations that
changed last, the thread of a failed result its 500 newest messages.

An answer of the model may take 16 384 tokens, and a model that reasons spends
them on its reasoning too. A model that refuses this limit is asked again with half
of it, down to 512. An answer that still reaches the limit ends with `[The answer
was cut off: the model reached its output limit.]`, in a stream and as it is
saved. A failure analysis says it in its warnings, and takes nothing from a JSON
reply that ends early. Reasoning in `<think>` tags in front of an answer is removed.

A stream that has nothing to say sends a comment, `: keep-alive`, every 10
seconds. Streams and MCP sessions live in the memory of one process. Behind a load
balancer, send `/api/v1/mcp` of one client to one instance. A reverse proxy must
not buffer `text/event-stream` responses.

## Source search

`ai/search.rs` serves the MCP tools, the questions about a failure and the
retrieval routes. It takes over what the repository search of the Bun extension
(FFF) did, without an external program:

- it looks for lines with the identifiers or words of the question, and prefers
  definitions, hinted files and the frames of a stack trace. Without any such
  line it looks for a word with one or two typing mistakes, and then ranks the
  chunks of the index by their words;
- only files of the project's own index are searched. Those of a local
  repository are read as they are now, so a change counts before the next index
  job. A file is left out of this when it is gone, ignored, excluded by the
  settings, behind a link, outside of `LOCAL_REPOSITORY_ROOTS`, binary or of 1 MB
  and more. New files count after an index job. A remote repository is searched
  as it was indexed;
- the settings count at once. A repository that they do not name any more, or that
  has another address now, is not searched, and neither are the paths that they
  exclude;
- a search gives at most 50 places, reads local files for at most 2 seconds,
  and four searches run at a time. After the 2 seconds the indexed text counts,
  but a file that is found is always looked at again.

`VERIQORN_AI_SEARCH_ENGINE=legacy` only ranks the chunks of the index. It leaves
out the same files.

The setting of a project that was changed last names its repositories. Bun saved a
list of its own sources when it found nothing else, so an older list counts before
such a one. For the system project it counts only if all of its local directories
are still there, or none of those in the newer list is.

A relative path of a repository is resolved against the working directory, which
is `/app` in the image.

A local repository whose directory a server cannot read gives nothing there. Its
index stays. So mount the directories of `LOCAL_REPOSITORY_ROOTS` on every server
that shares the database.

### Files that are never indexed

`ai/ignored.rs` leaves out, whatever the settings say:

- what `.gitignore` names in a local repository. The files in its directories and
  in those above it up to the root of the Git repository count, and
  `.git/info/exclude`. Without a `.git` directory it is up to the directory in
  `LOCAL_REPOSITORY_ROOTS`. Unlike in Git the rules also count for a file that was
  committed all the same. The global rules of a user do not count. In a linked
  worktree and in a submodule, where `.git` is a file, `info/exclude` is read from
  the directory of Git that it names, when that is there. When such a file cannot
  be read or is larger than 1 MiB, the repository is not indexed. A directory that
  the server may not list or search, such as the data of a database, is left out
  with everything in it;
- files that hold secrets by their name, also in a remote repository: `.env` and
  `.env.*`, also `.env.example`; keys and stores such as `*.pem`, `*.key`, `*.p12`
  and `*.jks`; `*.tfvars` and `*.tfstate`; files with values such as JSON, YAML,
  `.properties` and `.txt` that have `secret` or `credentials` as a word in their
  name or are in a directory `secrets`; JSON keys of a service such as
  `gcp-key.json`; `auth.json`, but not in a directory of translations such as
  `locales`; and everything in `.ssh`, `.aws`, `.kube`, `.docker`, `.auth` and the
  like. Code such as `secrets.ts` is indexed;
- files that show a secret in their text, whatever their name is: a private key in
  PEM form, an access token of GitHub, GitLab, Slack, Anthropic or OpenAI
  (`sk-proj-`), the id of an AWS access key, and the stored state of a browser with
  cookies. Placeholders and the key of the AWS documentation do not count.

This finds only secrets of these forms. A password in `config/local.yml` is indexed
when `.gitignore` does not name the file: exclude it in the settings. An index from
before gives none of these files any more, and the next index job removes them.

## Index jobs

An index job is a row of `index_job`, so a restart does not lose it and several
servers may share a database. A server runs one job at a time, and a project has
one running job at a time. A worker renews its job every 10 seconds. A job that
nobody has renewed for a minute is taken again, at most three times, and only the
worker that holds it may replace the index. 100 jobs may wait, and the last 100
finished ones are kept. The jobs that Bun or its sidecar held are not taken over:
start them again.

Automatic indexing runs in every server. They look at the jobs in the database
first, so several servers start one job at each interval of the poller, and one
for a change of a local directory. A change during a job may be missing in its
index. So the server looks again when the job has ended, and starts another one if
the index does not have the change. A webhook and a request during a job always
add one that runs after it. A server that starts, or that gets a new
configuration, also compares the local directories with the index, so a change
that was made while no server was looking is not lost without polling.

The status of automatic indexing, such as the time of the next poll, is that of
the process that answers.

## Questions about a failure and test coverage

A failure is analyzed with the source index of its own project only.

The connectors (Sentry, Kibana, Grafana) are not separated by project. They serve
all projects with the credentials of the installation, and everyone who may open
a failed result gets up to 1000 characters of each answer. The server asks about
the stored result, and a maintainer of a project can import a result with any
text. So connect only sources that every maintainer may search, or give the
connectors credentials that see no more than that.

What a text can do is limited:

- the connectors get the first line of the message of the failure, or the name of
  the test when there is none, with at most 200 characters. `{query}` in the
  address or the query of a connector stands for it, `{testName}` for the name;
- a text goes out as one phrase in double quotes, with the characters escaped
  that mean something in the query language. So it holds no operators, fields or
  wildcards. Write the placeholder with or without the quotes:
  `message:{query}`, `{app="shop"} |= "{query}"`;
- a connector with a placeholder where a text would be more than a phrase is not
  asked, and the analysis has a warning. These places are
  - single quotes, backticks, comments and JSON, and `_a` and `_g` in an address of
    Kibana;
  - regular expressions: after `|~`, `!~`, `=~` and `~`, also behind another text as
    in `|~ "error" or "{query}"`, between slashes, and a parameter of an address
    with `regex` or `regexp` in its name;
  - other patterns: after `like`, `match`, `grok`, `pattern` and `regexp`, and in the
    stages `line_format`, `label_format`, `json` and `logfmt` of a pipeline;
  - the arguments of a function, because it may take a pattern.

For a platform administrator the texts come from the request, for everyone else
from the stored result. The texts of their requests count for the model and the
search in the sources only. Without
a result only administrators get answers of connectors. The thread
of a failed test result belongs to the members of its project. A message can be
deleted by the one who asked and by maintainers, and a trigger deletes the thread
with its run. The model gets the stored analysis and excerpts of the sources
indexed for this project.

The coverage inventory counts the results of the last ten runs and the test
files indexed for this project. The index of another project never counts.
`coverageEvidenceConfig` turns either kind off with `includeImportedRunResults`
or `includeIndexedTestSources` set to `false`.

## Knowledge base

A generation job is a row of `kb_generation_job`, one per project, so a restart
does not lose it and several servers may share a database. The worker renews its
job every 10 seconds. A job that nobody has renewed for a minute is taken again,
at most three times, and only the worker that holds it may replace the articles.

The articles come from the source index of the project. Without an index the
repositories of the project are read for this job only. Without a language model,
or when it fails, the articles have a fixed text and the job message says so.

## Reruns

The request answers after CI or the agent has answered. The job is committed
before that, so a server that stops in between does not lose it: the next one
sends it. A job whose sending was interrupted is not sent again, because CI may
have received it. After two minutes it becomes `failed` with a message that says
so. Run one kind of server at a time on a database: Bun does not know which jobs
are still to be sent.

### Test names in the command

A test name is untrusted text. A name of letters, digits and `_@%+=:,./-#` that
does not begin with `-` goes into any command template as it is. Any other name,
also one with a space, is quoted, and that is safe only when one shell reads the
command and gives the name to a test runner as one argument. So the server takes
such names only in templates of a known form and refuses the rerun with
`400 RERUN_UNSAFE_COMMAND` otherwise. The form is:

- commands one after another, separated by `&&`, `||`, `;` or a new line. No
  pipe, redirection, `$(…)`, backtick, backslash, parenthesis or comment, and
  `*` and `?` only in quotes;
- the command of the placeholder starts, after variables such as `CI=1`, with
  - `mvn` or `mvnw`, and the placeholder is in `-Dtest=` or `-Dit.test=`;
  - `gradle` or `gradlew`, after `--tests`;
  - `pytest`, also after `python -m`, `poetry run`, `pipenv run` or `uv run`,
    after `-k` or as a word of its own;
  - `playwright test`, also after `npx`, `bunx`, `bun x`, `npm exec --`, `pnpm` or
    `yarn`, after `--grep` or `-g` or as a word of its own;
  - a script: `npm run <script> --`, `npm test --`, the same with `pnpm` or
    `yarn`, or `yarn test:<name>`, after `--grep`, `-g`, `-t` or
    `--testNamePattern`. `bun test` too, which is no script;
- or the placeholder is `{{selectorArgs}}` anywhere behind one of these.

Examples: `cd e2e && npx playwright test --grep "{{selectorExpression}}"`,
`mvn test -Dtest="{{selectorExpression}}"`, `npm run e2e -- {{selectorArgs}}`.
For anything else, such as `bash -c`, `ssh` or `docker run`, let the runner start
the tests with `args` or `commandArgs`. They need no quoting.

`bun run <script>`, `bun <script>` and `bun playwright` are not among them. Bun up
to version 1.1.31 puts the arguments of a script into a new command line without
quotes, and a shell runs what is in the name. The server does not know which
version the runner has. Use `bunx playwright test` instead.

**The server cannot see what a script does.** It knows `npm run e2e --`, but not that
`e2e` is `bun run test:e2e` in `package.json`. With Bun up to version 1.1.31 the name
is then read by a shell without quotes. A name with a space becomes several words
there, so other tests may run or none, and a word such as `--headed` is an option.
Let the script start the test runner itself (`"e2e": "playwright test"`), or use a
newer Bun on the runner.

In a pattern for Playwright, quotes, backticks, `$`, `;`, `&`, `|`, `<`, `>` and
control characters are written as `\x22` and the like, a leading `-` as `[-]`, and
the leading `/` of a name such as `/login/`, which Playwright would read as a
regular expression of its own, as `[/]`.
Several tests are joined as `(?:a|b)`. npm 7 and 8 let a second shell read the
arguments of `npx` and of a script, and so does an old Bun behind a script. It would
run what is in backticks or after a `;`. The names of JUnit and TestNG have no such
codes. So one with a backtick, `$`, `;`, `&`, `|`, `<`, `>` or a new line goes only
to `mvn`, `gradle` and `pytest`.

The quoting is that of a POSIX shell (`sh`, `bash`). It does not protect a
runner that gives `command` to `cmd.exe` or PowerShell.

## Live updates

`domains/live.rs` serves the WebSocket `/ws`. A page signs in with its session
cookie, a script with a bearer token or an API key. The server sends what
happens to the runs of every project that the user may see, and expects no
messages.

- A handshake with an `Origin` must name one of `CORS_ORIGINS` or the host of
  the request. So a reverse proxy that changes `Host` needs `CORS_ORIGINS`.
- The server reads the session and the role again for every event, and the
  session every 30 seconds. A connection whose session or key ends is closed
  with the code 1008.
- Events live in the memory of one process. Behind a load balancer, a client
  gets only the events of the instance that it is connected to.
- Events that happen while a client is away, or that a slow client does not
  take, are not repeated.

## Store files

`storage/` is the only code that talks to MinIO and S3. Do not hold a database
connection during these calls, they take their own.

- `storage::writer(&state)` opens the active storage. Use one writer for all
  files of a request.
- `writer.batch()` collects the files of one transaction. `batch.save(…)` returns
  the values for the content columns of `test_attachment`: a location, or the
  bytes when they belong in PostgreSQL.
- `batch.commit(transaction)` commits the rows and leaves the files in the
  storage. A batch that is dropped before deletes its files, also when the client
  goes away. Without a transaction call `batch.keep()` after the rows are written.
- `ObjectLocation::from_row(&row)` needs the columns `storageType`,
  `storageConnectionId`, `storageBucket`, `objectKey` and `size`. Old rows keep
  their storage after another one becomes active.
- `storage::read(&state, &location)` returns an `Object`. Send a file to the
  client with `object.into_body()`, which does not hold it in memory. Use
  `object.bytes()` when the server needs the content.
- `storage::discard(&state, locations)` deletes objects that no row needs. It
  returns at once and works in the background. The log names what it could not
  delete.
- Before you delete runs, call `storage::objects_of_runs(&transaction, ids)`,
  and discard what it returns after the commit. It leaves out objects that
  another attachment names too. The deletion of a project does this.

A write of attachments checks the role with `project::confirm` in its
transaction. This also makes a deletion of the project wait for it, so no object
is left behind.

Outbound TLS has one set of roots, `config.trust`, and HTTP/1 starts in
`outbound::handshake`. Use both for a new client.

Each save writes a new object key and never overwrites. To replace a file: save,
update the row, commit the batch, then discard the old location.

After a lost connection to the storage an import puts its other files into
PostgreSQL. A lost answer has this effect only twice in a row.

The address of a storage may be in a private network or on `127.0.0.1`, because
MinIO usually runs next to the server. Only administrators can set it. Addresses
that give out the credentials of a cloud machine are refused.

The server does not start when `MINIO_ENDPOINT` is not a plain host name or when
`NODE_EXTRA_CA_CERTS` names a file without certificates.

## Build on the AI modules

- `llm::load_config(&state)` returns the connection in `aiLlmConnection`.
  `llm::ask` returns one answer with the name of the model, `llm::stream` returns
  it in pieces. A failure is an `LlmError` whose text every user may see. Do not
  write another client.
- `ai::search::search(&state, project, query)` returns the best places in the
  source index of a project. `ai::catalog::load` returns whole files, without those
  that the settings do not select any more. Show or count files only with
  `ai::catalog::present`, which also looks whether a local file is still there.
- An index and its repositories belong to one project by its id. What Bun stored
  without a project belongs to the system project, whose id is `default`. The
  mark `isDefault` of a project gives it none of that: it only tells which
  project the web interface opens first.
- Bun stored a list of the platform's own sources for a project without
  repositories and indexed them. Only the system project gets such a list or
  index from these functions; the rows stay in the database.
- `ai::jobs::enqueue` builds the index again, see [Index jobs](#index-jobs).
- `ai::connectors::evidence` asks Sentry, Kibana and Grafana. The question must
  come from an administrator or from stored data of a project of the user. Give
  it only a `Subject`, which `ai/phrase.rs` turns into escaped phrases.
- `ai::may_view` tells whether a user may see the sources of a project. The
  search does not check this. Neither do the connectors, which serve all projects.

The settings `aiLlmConnection`, `aiConnectors`, `aiAnalysisEvidenceConnectors` and
`aiAnalysisRepositories` hold credentials. `ai::secrets` lists their fields. The
settings API encrypts them and shows `<field>Configured` instead. A client that
sends no credential keeps the stored one, unless the address of the service has
changed. Bun cannot read an encrypted credential: enter it again after a return
to Bun. Credentials that Bun stored stay as they are until the setting is saved.

Remote repositories are read over HTTPS with the protocol of Git, without a `git`
program and without files on disk. The host must be in `OUTBOUND_ALLOWED_HOSTS`.
A project may index 64 MiB of source text. A repository with more than 500,000
files and directories, with a path over 4096 bytes, or with more than 64 MiB of
paths together is refused.

## Write test results

Everything that writes results uses these functions. They take a transaction or a
connection, and the caller checks the role in the transaction first.

| Function | Writes |
| --- | --- |
| `run_writes::insert_run` | A run with the status `running` |
| `result_writes::insert_result` | A result |
| `result_writes::insert_step` | A step. The parent must be there already, and steps of one result go in the order of the report |
| `result_writes::insert_attachment` | A file of a result, or of one of its steps |
| `test_case_ids::observe` | The number of a test case that a report names. Returns the test that owns it |
| `domains::runs::end` | The end of a run, completed or failed |

- The functions for results, steps and files return `None` when the project has
  no such run, result or step. Treat this as an error of the import.
- `AttachmentContent::from(&saved)` turns what `batch.save(…)` returned into the
  content columns. `AttachmentContent::default()` is a file that the report names
  but does not have.
- `end(&transaction, …)` returns an `Ended`. Call its `announce(&state)` after the
  commit: it tells the live clients, starts the notifications of a completed run
  and returns the run for the response.
- Times are ISO texts, and `time_zone` is always `UTC` in the server.

## Import reports

`domains/imports.rs` has the routes. The request ends when the import has ended,
and its answer is the result. There is no queue, as in Bun.

1. The upload goes to a file without a name in `BACKEND_TEMP_DIR`. It disappears
   with the import, also when the server is killed. Nothing is unpacked: `form.rs`
   and `zip.rs` find the files in it, and each one is read when it is needed.
2. `report.rs` refuses reports beyond its limits: 110 MiB for a request, 100 MiB
   for an upload or for one file, 500 MiB and 10 000 files for an archive or a
   directory, and a compression of more than 250 times. An archive with an
   absolute path or with `..` is refused. Links are left out.
3. `pipeline.rs` reads all results, and refuses a report without a usable one.
   Only then it starts a run and writes the results in parts, each in a short
   transaction that checks the role again.

What is not stored as the report has it is a warning in `job.warnings`, not an
error: a broken result file, an unknown status, a file that is missing or too
large, and files with the same name, of which only the last one is imported.

The server checks the role before an upload gets one of the eight places for
imports, and one user has at most four of them. All imports together hold at most
256 MiB of files in memory. A file that goes into PostgreSQL counts three times,
because the driver copies it, so large files wait for each other when there is no
object storage.

| The request names | Results | The run after that | After a failure |
| --- | --- | --- | --- |
| nothing | go to a new run | `completed` | `failed`, without notifications |
| `testRunId` | are added | `completed` | has none of them |
| `parentRunId` | replace those of the same tests | keeps its status | has the new results of some tests and the old ones of the others, and is `failed` |

After a failure the client gets an error. A run with only a part of the
replacements becomes `failed`; if nothing was replaced yet, it stays as it was.

Every import has a row in `running_import` while it works, and renews it.
`pipeline::watch` finds the rows that are older than two minutes: their server was
stopped in the middle. Then

- a new run becomes `failed`;
- an addition is undone, and its run becomes `failed`;
- a replacement stays as far as it went, and its run becomes `failed`.

A run that was there before stays `failed` until the same tests are imported into
it again in the same way, which gives it its status back. Other imports into it
work, and have a warning about this. `POST …/runs/{runId}/complete` says that the
run is good as it is. If the client repeats the import before the two minutes are
over, the run does not become `failed` at all.

`imports/identity.rs` tells whether an import repeats the interrupted one:

- the number of results of a test does not count, because a flaky test is tried
  again more or less often;
- a parameter does not count when it is new each time: the report marks it as
  `excluded`, its value looks like a time, a UUID, a long hexadecimal number or the
  port of a local server, or its name says so, such as `seed`, `port` or `runId`,
  and its value has a digit: `time` with `morning` and `evening` counts;
- all other parameters count. The tests of another browser are other tests;
- a replacement may have more tests than the interrupted one, but none may be
  missing. An addition must have exactly the same tests.

If a parameter with another kind of name changes each time, the run stays `failed`.
Mark it as `excluded` in the report, or call `…/complete` when the results are
there.

A test is the same when the name is the same and no label like `suite` or
`package` differs. When some of its old results have the same parameters as the
new one, only those are replaced.

## Tell clients about runs

`state.events.publish(kind, project, run)` goes to everyone who called
`state.events.subscribe()`. Publish after the commit. A subscriber gets the events
of all projects and must pass on only those that its user may see. `message()`
of an event is the JSON that the clients know. `/ws` sends it to
browsers, see [Live updates](#live-updates).

## Read a file of a run

`domains::runs::attachments::find` returns the file of a run of one project, and
`open` its content as a response body. `file_response` serves it so that a
browser cannot run it. A browser shows images, videos, plain text and JSON. Any
other type, and a type that is not well formed, is sent as a download of the type
`application/octet-stream`. A link to a trace holds a token that `trace::verify`
reads; its route, `runs::other_paths::trace_file`, also checks the session and
the project role of the user.

## Change the schema

Add `schema/migrations/NNNN_name.sql`, list it in `MIGRATIONS` in
`schema/mod.rs`, and add new columns, keys, checks, indexes, functions and
triggers to `schema/expected.rs`. The server compares the database with that
list at every start, before it commits the migrations. Migrations run in one
transaction. Never edit a released file: each database stores its checksum. SQL
must run on PostgreSQL 14.

A table with project data needs a cascading key to `project` or a line in
`DELETE_PROJECT_DATA` in `domains/projects.rs`. A row with two parents needs a
key that keeps both in one project, like `FK_test_attachment_step_same_result`.

The server creates the schema in an empty database. A database that is neither
empty, nor its own, nor one of the Bun backend is refused and stays unchanged.

## Take over a database of the Bun backend

It must come from version 0.2.10 or newer.

1. Stop Bun and back up the database.
2. Find the time zone that Bun ran in. Its timestamps carry no zone, so a wrong
   answer moves them, and API keys expire hours too late or too early. Ask Bun
   itself in its container:

   ```sh
   bun -e "console.log(Intl.DateTimeFormat().resolvedOptions().timeZone)"
   ```

   Do not use `date`: the published images have no time zone data, so it prints
   UTC even when `TZ` gives Bun another zone. Without `TZ` the zone is UTC, and
   `Etc/Unknown`, which an empty `TZ` can give, means UTC too.
3. Start the server with `BACKEND_RUN_MIGRATIONS=true` and
   `BACKEND_BUN_TIME_ZONE=UTC`, or another name like `Europe/Berlin`.

The server rewrites the timestamps to UTC, once and in the transaction of the
migrations. Later starts move nothing, also when the variable stays set or Bun
has used the database in between. Two clocks wrote the timestamps, and
`schema/clocks.rs` lists each column:

- the Bun process wrote its local time: `test_run`, `test_result` and `test_step`
  (`startTime`, `endTime`), `test_rerun_job` and `test_rerun_job_item` (all),
  `api_key` (`lastUsedAt`, `expiresAt`), `notification_delivery.deliveredAt`,
  `kb_article.generatedAt` and `test_artifact.uploadedAt`. These are moved from
  `BACKEND_BUN_TIME_ZONE`;
- the database filled the others with `now()`. They are in the time zone of the
  database, which the server reads from its settings. It is UTC as a rule, and
  then they stay as they are;
- both wrote `settings.updatedAt`, `chat_conversation.updatedAt` and
  `test_case_id_registry.lastSeenAt`. The server tells them apart by row. The
  first two have whole milliseconds when Bun wrote them. One in a thousand times
  of the database has them too and is moved by mistake; both columns only order
  lists. `lastSeenAt` equals `updatedAt` when the database wrote it.

A time in the hour that repeats when the clocks go back can be one hour off,
because the stored value does not tell which of the two it was. The server
changes no other data. It stops, and leaves the database as it was, when

- a table, column, key, check, index or function of Bun is missing;
- a link between runs, results, steps and attachments does not have exactly the
  one foreign key that Bun made. Other keys of the installation stay as they are;
- a step or an attachment belongs to one test result and to a step of another;
- several projects are marked as default.

The message names the object. Repair it and start again.

Bun still works with a database that was created or taken over. Run it with
`TZ=UTC` then. Use the sidecar of this version with it: an older one cannot
change the default project any more.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets
cargo test
```

Tests with a real PostgreSQL are ignored by default. Each makes its own database
and drops it:

```sh
VERIQORN_TEST_DATABASE_URL=postgresql://postgres:…@127.0.0.1:5432/postgres \
  cargo test --lib -- --ignored
```

The storage tests also need a MinIO that they may fill with test data. Add
`VERIQORN_TEST_MINIO_URL=http://<access key>:<secret key>@127.0.0.1:9000`.

After a change of the dependencies run `generate-third-party-notices.ps1`.
