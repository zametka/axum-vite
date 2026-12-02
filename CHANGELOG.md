# Changelog

All notable changes to this crate are recorded here. Versions follow
[Semantic Versioning](https://semver.org/).

## 0.3.5 — 2026-12-02

Production asset resolution now follows Vite's
[backend integration guide](https://vite.dev/guide/backend-integration) for
chunks an entry imports.

### Changed

- The repository moved to [github.com/zametka/axum-vite](https://github.com/zametka/axum-vite); `Cargo.toml`'s `repository` and the README's badges point there.

### Added

- `PageAssets` and `ViteConfig::page_assets()` / `ViteConfig::page_assets_for(&[(manifest_key, dev_script), …])`:
  everything one page needs for one or more entries.
  - `stylesheets`: the CSS of every chunk an entry statically imports (walked
    recursively, each chunk once, cycle-safe), then the entry's own CSS;
  - `scripts`: each entry's file (a CSS-only entry goes to `stylesheets`);
  - `preloads`: the file of every imported JS chunk, for
    `<link rel="modulepreload">`.

  `dynamicImports` are never followed, since they load lazily. Several entries
  on one page share one walk, so a chunk they both import is listed once, and a
  file that is a script on the page is never also preloaded. `PageAssets::tags()`
  (and `Display`) render the tags in the guide's order with HTML-escaped
  attributes. In dev mode `scripts` holds the dev scripts and the other lists are
  empty, as before.
- `ViteConfig::manifest_hash()`: a stable 64-bit FNV-1a hash of the embedded
  `.vite/manifest.json` as 16 hex digits (`None` in dev or without a manifest),
  for an asset-version header or a cache key. It does not depend on the Rust
  version or the process.

### Fixed

- `EntryAssets::stylesheets` (from `entry_assets()` / `entry_assets_for()`) now
  includes the CSS of the chunks the entry imports. Before, only the entry's own
  `css` was linked, so styles that Vite split into a shared chunk were missing
  from server-rendered pages until the JS ran. The fields and signatures of
  `EntryAssets` are unchanged.

### Changed

- The manifest parsing behind `entry_assets_for()` is now compiled and unit
  tested in debug builds too (it was release-only and the tests ran a copy).
- The `template-askama` example uses `page_assets()` and `modulepreload` links;
  its `/dashboard` page now loads the main entry and the widget entry together.
