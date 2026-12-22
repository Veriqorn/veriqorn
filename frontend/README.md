# Veriqorn frontend

React 19 frontend built with Vite and TypeScript 7.

## Quality checks

Run from this directory:

```sh
bun run lint       # Oxlint
bun run typecheck  # TypeScript 7
bun run test:run
bun run build
bun run check      # all of the above
```

Oxlint is configured in [`.oxlintrc.json`](./.oxlintrc.json). Its configuration enables correctness checks and React Hooks validation.

## Images

[`Dockerfile`](./Dockerfile) has two targets. The default one serves `dist` with
[`server.js`](./server.js) on Bun. `--target static` serves the same build with
Caddy, without Bun, for `deploy/compose.rust-server.yml`; its settings are in
[`static/`](./static). A change of the headers, the runtime settings or the
fallback belongs in both.
