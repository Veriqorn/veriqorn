#!/bin/sh
# Reads the addresses that are chosen when the container starts, then runs the
# command.
set -eu

# The first value that is not blank, without surrounding white space.
first_value() {
  for value in "$@"; do
    value=$(printf '%s' "$value" | tr -d '\r\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
    if [ -n "$value" ]; then
      printf '%s' "$value"
      return
    fi
  done
}

VERIQORN_API_URL=$(first_value "${VITE_API_URL:-}" http://localhost:3001)
VERIQORN_PLATFORM_URL=$(first_value "${VITE_PLATFORM_URL:-}" http://localhost:3000)

# The origin of the API for the Content Security Policy. Anything but a plain
# HTTP(S) address adds nothing, so a value cannot add its own directives.
api_origin=$(printf '%s\n' "$VERIQORN_API_URL" |
  sed -nE 's,^([Hh][Tt][Tt][Pp][Ss]?://(\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9._-]+)(:[0-9]+)?)([/?#].*)?$,\1,p')
VERIQORN_CSP_API_ORIGIN=${api_origin:+ $api_origin}

export VERIQORN_API_URL VERIQORN_PLATFORM_URL VERIQORN_CSP_API_ORIGIN

exec "$@"
