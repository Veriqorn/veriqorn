# The build output is the same for every platform, so it is built on the
# platform of the builder also when the image is for another one.
FROM --platform=$BUILDPLATFORM oven/bun:1.4.4-alpine AS deps
WORKDIR /app

COPY package.json bun.lock ./
COPY frontend/package.json ./frontend/package.json
COPY packages/contracts/package.json ./packages/contracts/package.json
COPY packages/extension-sdk/package.json ./packages/extension-sdk/package.json

RUN bun install --frozen-lockfile

FROM deps AS builder
COPY frontend ./frontend
COPY packages/contracts ./packages/contracts
COPY packages/extension-sdk ./packages/extension-sdk

RUN bun run --cwd packages/contracts build && bun run --cwd packages/extension-sdk build

WORKDIR /app/frontend
RUN bun run build

# The build served by Caddy, without Bun, for deploy/compose.rust-server.yml.
FROM caddy:2.8-alpine AS static

RUN apk upgrade --no-cache

COPY frontend/static/Caddyfile /etc/caddy/Caddyfile
COPY frontend/static/entrypoint.sh /usr/local/bin/veriqorn-web
COPY frontend/static/runtime-config.js /srv/runtime/runtime-config.js
COPY --from=builder /app/frontend/dist /srv/dist

# Nothing is kept: no certificates and no saved configuration.
ENV XDG_CONFIG_HOME=/tmp XDG_DATA_HOME=/tmp
USER 65532:65532

EXPOSE 3000

ENTRYPOINT ["/bin/sh", "/usr/local/bin/veriqorn-web"]
CMD ["caddy", "run", "--config", "/etc/caddy/Caddyfile", "--adapter", "caddyfile"]
