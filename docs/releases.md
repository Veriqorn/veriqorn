# Release procedure

The **Rust server** workflow publishes the images. It accepts a `v*` Git tag or
an explicit manual dispatch with the same version value.

## Release prerequisites

1. The commit is on `main` and the **Public boundary check** and **Rust server**
   workflows are successful.
2. The version follows the project release convention, for example `v0.1.0`.
3. `docs/releases/release-train.json` on `main` names this version.
4. The GitHub Actions `GITHUB_TOKEN` has package-write permission and the
   resulting GHCR packages are public before publishing installation instructions.
5. The release owner has reviewed the generated SBOM and provenance attached
   to each image in GHCR.

## Publish

Create and push an annotated version tag from the reviewed commit. The workflow
first runs the release, test and image checks. Only after those checks pass does
it publish, for `linux/amd64` and `linux/arm64`:

- `ghcr.io/veriqorn/veriqorn-server:<version>`
- `ghcr.io/veriqorn/veriqorn-frontend-static:<version>`
- `ghcr.io/veriqorn/veriqorn-kb-site:<version>`

Stable tags also receive `:latest`. Each image gets BuildKit provenance, an
SBOM, and a keyless Cosign signature.

## The update channel of Bun installations

`docs/releases/latest.json` is read by the update agent of installations of the
Bun backend. Keep it at `v0.3.0`: there are no newer Bun images, so a newer
value would offer them an update that cannot be applied.

## Verify a published digest

Always verify the immutable image digest rather than a mutable tag. The
workflow identity is pinned to the tagged public release workflow:

```sh
cosign verify \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity-regexp '^https://github\.com/Veriqorn/veriqorn/\.github/workflows/rust-server\.yml@refs/tags/v.*$' \
  ghcr.io/veriqorn/veriqorn-server@sha256:<digest>
```
