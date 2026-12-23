# The knowledge base site, a separate site of its own next to the platform.
# Build it from the root of the repository:
#   docker build -f kb-site/Dockerfile .
# The build output is the same for every platform, so it is built on the
# platform of the builder also when the image is for another one.
FROM --platform=$BUILDPLATFORM oven/bun:1.4.4-alpine AS builder
WORKDIR /app

COPY kb-site/package.json kb-site/bun.lock ./
RUN bun install --frozen-lockfile

COPY kb-site ./
RUN bun run build

FROM caddy:2.8-alpine

RUN apk upgrade --no-cache

COPY kb-site/static/Caddyfile /etc/caddy/Caddyfile
COPY kb-site/static/entrypoint.sh /usr/local/bin/veriqorn-web
COPY kb-site/static/runtime-config.js /srv/runtime/runtime-config.js
COPY --from=builder /app/dist /srv/dist

# Nothing is kept: no certificates and no saved configuration.
ENV XDG_CONFIG_HOME=/tmp XDG_DATA_HOME=/tmp
USER 65532:65532

EXPOSE 5174

ENTRYPOINT ["/bin/sh", "/usr/local/bin/veriqorn-web"]
CMD ["caddy", "run", "--config", "/etc/caddy/Caddyfile", "--adapter", "caddyfile"]
