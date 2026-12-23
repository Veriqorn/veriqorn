# Veriqorn

Veriqorn is an open source, self-hosted quality intelligence platform: test runs,
reports, history, dashboards and APIs, AI analysis of failures, a knowledge base
and a coverage report written from the sources of your project.

It is published under [Apache-2.0](LICENSE).

## What is here

- [Server](backend-rust), written in Rust
- [Web interface](frontend)
- [Knowledge base site](kb-site)
- [API and domain contracts](packages/contracts)
- [Extension SDK](packages/extension-sdk)

## Install Veriqorn

You need Docker with Compose 2.24 or newer. The installation is built from this
repository:

```sh
git clone https://github.com/Veriqorn/veriqorn.git
cd veriqorn/deploy
cp rust-server.env.example .env.rust   # fill in the empty values
docker compose --env-file .env.rust -f compose.rust-server.yml up -d --build
```

The web interface is then at `http://localhost:8080` and the knowledge base site
at `http://localhost:5174`.

The [installation guide](deploy/RUST-SERVER.md) covers configuration, TLS,
published images (from v0.3.0), taking over an existing installation, and the
limits. See the [release notes](docs/releases/v0.3.0.md) for what changed.

The AI features need a language model that you choose: a local one or a provider
with your own key. The server sends nothing to a host that you have not allowed.

## Verify locally

Requires Rust 1.98.1, Bun 1.4.4 and Node.js 26 LTS (26.13.0 for development and
CI). Bun builds the two web sites; no running container has it.

```sh
# Server
cd backend-rust
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The tests that need PostgreSQL and object storage are skipped by default. Set
`VERIQORN_TEST_DATABASE_URL` to an account that may create temporary databases
and `VERIQORN_TEST_MINIO_URL` to a test storage, then add
`-- --include-ignored`.

```sh
# Web interface and shared packages, from the root of the repository
bun install --frozen-lockfile
bun run build:packages
bun run check:frontend
bun run check:packages

# Knowledge base site
cd kb-site
bun install --frozen-lockfile
bun run build
```

Read the [extension architecture](docs/architecture.md) for API contracts, frontend
modules, and contribution rules.
For the maintainer-only artifact process, see the
[release procedure](docs/releases.md).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Copyright 2026 Veriqorn contributors. Licensed under the
[Apache License 2.0](LICENSE).

## Security

Please do not report security vulnerabilities in public issues. See
[SECURITY.md](SECURITY.md).
