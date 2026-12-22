# Extension architecture

Veriqorn is open source under [Apache-2.0](../LICENSE). The
[contracts package](../packages/contracts) defines API and domain types. The
[extension SDK](../packages/extension-sdk) defines how extensions register
their routes, UI contributions, schema contributions, and services.

## Frontend extensions

The frontend discovers bundled modules through the same-origin
`/extensions/manifest.json` static file. The manifest has
`schemaVersion: 1` and an `extensions` array. Each entry includes `id`,
`version`, `module`, `sdkApiVersion`, and `requiresCore`. The
`module` URL must point to a JavaScript module under `/extensions/` on the
frontend origin. The module exports an extension as `extension` or as its
default export. The ID, version, and SDK API version must match the entry.

Each loaded module can contribute navigation, pages, settings, and result
detail tabs. Supply the manifest and module files with the frontend build.
The server implements the feature APIs called by the modules. User access to
project data continues to follow the application permission model.

## Contributions

Contributions to this repository are accepted under the
[Developer Certificate of Origin](../DCO.md). Sign each commit with
`git commit -s`; pull-request CI verifies the sign-off.

The Veriqorn name and logo are not granted for forks or derivative products.
See [TRADEMARKS.md](../TRADEMARKS.md).
