# Self-host Veriqorn

Installation of the open-source Veriqorn Docker stack:

- [installation guide](RUST-SERVER.md): new installation, published images,
  updates, and taking over an installation of the Bun backend;
- `compose.rust-server.yml` with `Caddyfile.rust-server`;
- `rust-server.env.example`, the settings to copy to `.env.rust`.

Application source code lives in the repository root, not in this directory.

### Object storage: Silo in place of MinIO

MinIO no longer publishes `minio/minio` and `minio/mc` on Docker Hub. The
`minio` and `minio-init` services use [Silo](https://github.com/pgsty/silo), a
maintained fork of MinIO under the same license (AGPL-3.0). The image is pinned
by digest. Service names, variables and the data volume stay the same. We
checked with test data that Silo reads the objects and the service account that
the previous images wrote. Back up the object storage volume before you upgrade
an installation that matters.

Administrators can also select another MinIO or Amazon S3 in **Settings >
Storage**; see [object storage setup](../docs/object-storage.md).

## Images

- `ghcr.io/veriqorn/veriqorn-server`
- `ghcr.io/veriqorn/veriqorn-frontend-static`
- `ghcr.io/veriqorn/veriqorn-kb-site`

## Related Repositories

- Source code: `https://github.com/Veriqorn/veriqorn`
- Public docs and marketing site: `https://github.com/veriqorn/veriqorn-site`

## License

The files in this directory are licensed under Apache-2.0.
