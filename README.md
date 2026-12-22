# Veriqorn

Veriqorn is a self-hosted quality intelligence platform for test runs,
reports, history, APIs, dashboards, and extensibility.

Veriqorn is open source and published under [Apache-2.0](LICENSE).

- [Bun API and runtime](backend)
- [Rust backend](backend-rust)
- [Web UI](frontend)
- [API and domain contracts](packages/contracts)
- [Extension SDK](packages/extension-sdk)

## Install Veriqorn

The deployment files, Docker Compose configuration, and installation notes live
in the [self-hosted installation guide](deploy/README.md).

The guide covers configuration, preflight checks, first launch, production TLS,
and updates.

## Verify locally

Requires Bun 1.4.4 and Node.js 26 LTS (26.13.0 for development and CI).

```sh
bun install --frozen-lockfile
bun run check
```

Read the [extension architecture](docs/architecture.md) for API contracts, frontend
modules, and contribution rules.
For the maintainer-only artifact process, see the
[release procedure](docs/releases.md).

## License

Copyright 2026 Veriqorn contributors. Licensed under the
[Apache License 2.0](LICENSE).

## Security

Please do not report security vulnerabilities in public issues. See
[SECURITY.md](SECURITY.md).

Dependency verification includes MinIO API regressions and optional PostgreSQL
integration tests. Set VERIQORN_TEST_DATABASE_URL to a PostgreSQL account with
permission to create temporary databases to enable the latter; the suite drops
its own randomly named databases afterwards. CI supplies an isolated service.
See [the dependency audit](docs/dependency-audit-2026-11-08.md) for versions,
compatibility notes and the MinIO patch.
