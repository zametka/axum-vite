# Changelog

All notable changes to this crate are recorded here. Versions follow
[Semantic Versioning](https://semver.org/).

## 0.3.6 — unreleased

A production-only server can now build without an HTTP client or TLS stack.
Nothing changes for existing users: the new feature is on by default.

### Added

- The `dev-proxy` Cargo feature, on by default. It holds the dev mode: the
  proxy to the Vite dev server, HMR injection and auto-spawn in debug builds,
  and the `reqwest` dependency. With `default-features = false`, `reqwest`, its
  `hyper` client and every TLS crate leave the dependency tree. There is then no
  dev mode: every build, debug included, serves the embedded assets as a
  release build does, and `embedded_dir!` always embeds. The API is otherwise
  the same, with no `#[cfg]` needed at call sites; only the `ViteConfig::client`
  field is gone. See "Cargo features" in the README.
- Production serving (embedded files, `Cache-Control`, ETags, `304`, the 404
  page, `excluded_prefixes`, the SPA fallback) is now tested through
  `spa_router`. The tests run in release builds and, without `dev-proxy`, in
  debug builds too.

### Changed

- `reqwest` is built with `default-features = false` plus `system-proxy`. The
  dev proxy only ever sends plain `http://` to Vite, so the TLS backend
  (`native-tls`, and OpenSSL on Linux), HTTP/2 and charset decoding were never
  used. With default features, the Linux dependency tree loses `hyper-tls`,
  `native-tls`, `openssl`, `openssl-sys` and `h2`. Proxy behaviour is
  unchanged, including the system proxy lookup on macOS and Windows.
- `reqwest`'s minimum version is now 0.12.16, the first one with the
  `system-proxy` feature name (tested with 0.12.16 and 0.12.28).

### Fixed

- `embedded_dir!` compiles without a direct `include_dir` dependency in your
  crate. Before, the paths `include_dir!` expands to resolved against the
  calling crate, so a crate without its own `include_dir` failed to compile
  release builds. An existing `include_dir` dependency is harmless.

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
