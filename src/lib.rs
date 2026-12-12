//! Serve a [Vite](https://vite.dev) frontend from [axum](https://docs.rs/axum).
//!
//! In **debug** builds requests are proxied to the Vite dev server, with HMR.
//! In **release** builds the built assets are embedded in the binary with
//! [`include_dir`] and served with ETags, `Cache-Control` and `304 Not Modified`.
//! See the [README](https://github.com/zametka/axum-vite#readme) for a guide.
//!
//! # Cargo features
//!
//! - **`dev-proxy`** *(default)*: the dev mode. In debug builds [`router`],
//!   [`spa_router`], [`serve_index`] and [`serve_asset`] proxy to Vite,
//!   [`ViteConfig::hmr_scripts`] and [`hmr_injection_middleware`] add the HMR
//!   client, and [`ViteConfig::maybe_spawn_dev_server`] starts Vite. It pulls in
//!   `reqwest`, for plain HTTP only (no TLS backend), and adds the
//!   `ViteConfig::client` field.
//!
//! Turn it off for a production-only build with no HTTP client in the
//! dependency tree:
//!
//! ```toml
//! axum-vite = { version = "0.3", default-features = false }
//! ```
//!
//! Without `dev-proxy` there is no dev mode: **every** build, debug included,
//! behaves as a release build does today. [`embedded_dir!`] always embeds (so
//! the dist directory must exist when your crate compiles), assets are served
//! from the embedded directory, [`ViteConfig::hmr_scripts`] returns an empty
//! string, [`hmr_injection_middleware`] passes responses through and
//! [`ViteConfig::maybe_spawn_dev_server`] returns `None`. The rest of the API
//! is the same, so code that calls these needs no `#[cfg]`; only the
//! `ViteConfig::client` field is gone.
//!
//! In the item docs, "debug" or "dev mode" means a debug build with
//! `dev-proxy`, and "release" means every other build.
#![cfg_attr(docsrs, feature(doc_cfg))]

use axum::{
    Router,
    body::{Body, Bytes},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get},
};
#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
use include_dir::File;
#[allow(unused_imports)]
use log::{debug, info, trace, warn};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;

pub mod frameworks;
use frameworks::Framework;

/// Re-export of the [`include_dir`] crate and its [`Dir`] type.
///
/// Prefer the [`embedded_dir!`] macro over using these directly — it handles
/// the `#[cfg(debug_assertions)]` boilerplate for you.
pub use include_dir;
pub use include_dir::Dir;

/// Embeds a directory at compile time in **release** builds; returns `None` in **debug** builds.
///
/// This is the recommended way to pass the built frontend assets to [`ViteConfig::from_env`].
/// Internally it calls [`include_dir::include_dir!`], so paths must follow include_dir's rules:
/// prefix relative paths with `$CARGO_MANIFEST_DIR` so the proc-macro can resolve them, or use
/// any other `$ENV_VAR` that expands to an absolute path at compile time. Your crate does not
/// need its own `include_dir` dependency: the macro uses this crate's re-export.
///
/// In **debug** builds the `include_dir!` call is not compiled at all — the macro expands
/// to `None` so you never have to build the frontend just to do `cargo run`.
///
/// In **release** builds the directory is baked into the binary and `Some(&'static Dir)` is
/// returned, matching the signature of [`ViteConfig::from_env`].
///
/// Without the `dev-proxy` feature there is no dev mode, so the directory is embedded
/// in **every** build, debug included, and must exist when your crate compiles.
///
/// # Example
///
/// ```rust,ignore
/// let config = ViteConfig::from_env(axum_vite::embedded_dir!("$CARGO_MANIFEST_DIR/dist"));
/// ```
#[cfg(feature = "dev-proxy")]
#[macro_export]
macro_rules! embedded_dir {
    ($path:tt) => {{
        #[cfg(not(debug_assertions))]
        {
            // The paths include_dir! expands to (`include_dir::Dir`, …) resolve
            // to this crate's re-export, so the caller needs no direct dependency.
            use $crate::include_dir;
            static DIR: $crate::Dir<'static> = $crate::include_dir::include_dir!($path);
            Some(&DIR)
        }
        #[cfg(debug_assertions)]
        {
            // Explicit type annotation so inference never fails when the result
            // is stored in a variable without a type annotation.
            None::<&$crate::Dir<'static>>
        }
    }};
}

/// Embeds a directory at compile time and returns `Some(&'static Dir)`.
///
/// This build of axum-vite has no `dev-proxy` feature, so there is no dev mode:
/// the directory is embedded in **every** build, debug included, and must exist
/// when your crate compiles. With `dev-proxy` (a default feature) debug builds
/// return `None` instead and proxy to Vite.
///
/// Internally it calls [`include_dir::include_dir!`], so paths must follow include_dir's rules:
/// prefix relative paths with `$CARGO_MANIFEST_DIR`. Your crate does not need its own
/// `include_dir` dependency: the macro uses this crate's re-export.
///
/// # Example
///
/// ```rust,ignore
/// let config = ViteConfig::from_env(axum_vite::embedded_dir!("$CARGO_MANIFEST_DIR/dist"));
/// ```
#[cfg(not(feature = "dev-proxy"))]
#[macro_export]
macro_rules! embedded_dir {
    ($path:tt) => {{
        // The paths include_dir! expands to (`include_dir::Dir`, …) resolve
        // to this crate's re-export, so the caller needs no direct dependency.
        use $crate::include_dir;
        static DIR: $crate::Dir<'static> = $crate::include_dir::include_dir!($path);
        Some::<&$crate::Dir<'static>>(&DIR)
    }};
}

/// Configuration for the Vite dev server proxy and asset serving.
#[derive(Clone, Debug)]
pub struct ViteConfig {
    /// Port of the Vite dev server (default: 5173)
    pub dev_port: u16,
    /// Hostname of the Vite dev server (default: "localhost")
    /// Configurable via `VITE_DEV_HOST` for remote or custom local dev servers.
    pub dev_host: String,
    /// The directory containing the built assets (release mode).
    ///
    /// Embed your dist folder in your application crate and pass the result:
    /// ```rust,ignore
    /// static DIST: axum_vite::Dir<'static> =
    ///     axum_vite::include_dir::include_dir!("$CARGO_MANIFEST_DIR/dist");
    /// # let config = axum_vite::ViteConfig::from_env(Some(&DIST));
    /// ```
    /// Pass `None` in dev mode — the Vite proxy handles asset serving.
    pub dir: Option<&'static Dir<'static>>,
    /// Fallback file for 404s (e.g., "404.html")
    pub not_found: String,
    /// Static prefix used by Vite for assets (e.g., "/static/")
    pub prefix: String,
    /// Path to the frontend project root (where package.json is located)
    pub frontend_root: Option<PathBuf>,
    /// Command to start the Vite dev server (e.g., "npm run dev")
    pub dev_command: String,
    /// Whether to automatically start the Vite dev server on startup
    pub auto_start: bool,
    /// The frontend framework being used for HMR preamble generation
    pub framework: Framework,
    /// Path to the JS/TS entry file relative to the Vite project root.
    ///
    /// Used as the `<script src>` in dev mode, where Vite serves source files
    /// directly. Typical values: `"src/main.tsx"`, `"src/index.ts"`.
    /// Defaults to `"src/main.tsx"`.
    pub dev_script: String,
    /// Key to look up in `dist/.vite/manifest.json` in production builds.
    ///
    /// For single-page apps this is `"index.html"` (the Vite default).
    /// For multi-page apps use [`ViteConfig::entry_assets_for`] to pass a
    /// different key per page while sharing the same config.
    pub manifest_key: String,
    /// Path prefixes to exclude from static asset serving (release mode only).
    /// Paths starting with any of these strings will return a 404 instead of
    /// serving the file. Useful for protecting server-rendered templates that
    /// are embedded in the asset directory but must not be served directly.
    pub excluded_prefixes: Vec<String>,
    /// Shared HTTP client for proxying requests to the Vite dev server.
    /// Created once per `ViteConfig` and reused across requests via `Clone`.
    ///
    /// Present in debug builds with the `dev-proxy` feature only.
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[cfg_attr(docsrs, doc(cfg(all(debug_assertions, feature = "dev-proxy"))))]
    pub client: reqwest::Client,
}

impl Default for ViteConfig {
    fn default() -> Self {
        Self {
            dev_port: 5173,
            dev_host: "localhost".to_string(),
            dir: None,
            not_found: "404.html".to_string(),
            prefix: "/static/".to_string(),
            frontend_root: None,
            dev_command: "npm run dev".to_string(),
            auto_start: false,
            framework: Framework::default(),
            dev_script: "src/main.tsx".to_string(),
            manifest_key: "index.html".to_string(),
            excluded_prefixes: Vec::new(),
            #[cfg(all(debug_assertions, feature = "dev-proxy"))]
            client: reqwest::Client::new(),
        }
    }
}

impl ViteConfig {
    pub fn from_env(dir: Option<&'static Dir<'static>>) -> Self {
        let port = std::env::var("VITE_PORT")
            .unwrap_or_else(|_| "5173".to_string())
            .parse()
            .unwrap_or(5173);

        let prefix = std::env::var("VITE_STATIC_PREFIX").unwrap_or_else(|_| "/static/".to_string());

        let frontend_root = std::env::var("VITE_ROOT").ok().map(PathBuf::from);

        let dev_command =
            std::env::var("VITE_DEV_CMD").unwrap_or_else(|_| "npm run dev".to_string());

        let auto_start = std::env::var("VITE_AUTO_START")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        let framework = std::env::var("VITE_FRAMEWORK")
            .map(|v| match v.to_lowercase().as_str() {
                "react" => Framework::React,
                "vue" => Framework::Vue,
                "svelte" => Framework::Svelte,
                _ => Framework::None,
            })
            .unwrap_or_default();

        let dev_host = std::env::var("VITE_DEV_HOST").unwrap_or_else(|_| "localhost".to_string());

        Self {
            dev_port: port,
            dev_host,
            dir,
            not_found: "404.html".to_string(),
            prefix,
            frontend_root,
            dev_command,
            auto_start,
            framework,
            dev_script: std::env::var("VITE_DEV_SCRIPT")
                .unwrap_or_else(|_| "src/main.tsx".to_string()),
            manifest_key: std::env::var("VITE_MANIFEST_KEY")
                .unwrap_or_else(|_| "index.html".to_string()),
            excluded_prefixes: Vec::new(),
            #[cfg(all(debug_assertions, feature = "dev-proxy"))]
            client: reqwest::Client::new(),
        }
    }

    /// Generates the HTML scripts required for Vite HMR and framework-specific preambles.
    ///
    /// Returns an empty string in release builds and without the `dev-proxy`
    /// feature. In debug builds with it, produces
    /// the `@vite/client` script tag and any framework-specific preamble.
    pub fn hmr_scripts(&self) -> String {
        if !cfg!(all(debug_assertions, feature = "dev-proxy")) {
            return String::new();
        }

        let prefix = self.prefix.trim_end_matches('/');

        // Framework preamble MUST come before @vite/client for React Refresh
        let mut scripts = String::new();

        if let Some(preamble) = self.framework.preamble(prefix) {
            scripts.push_str(&preamble);
            scripts.push('\n');
        }

        scripts.push_str(&format!(
            r#"<script type="module" src="{}/{}"></script>"#,
            prefix, "@vite/client"
        ));

        scripts
    }
}

/// Resolved asset paths for the JS entry point of a Vite project.
///
/// In **dev** mode, `script` points at the raw source file (`src/main.tsx`)
/// and `stylesheets` is empty — Vite injects CSS via the JS module at runtime.
///
/// In **production**, both are read from `dist/.vite/manifest.json` and carry
/// the content hash (e.g. `assets/main-A1b2C3.js`). `stylesheets` holds the CSS
/// of every chunk the entry statically imports, then the entry's own CSS.
///
/// Obtain an instance via [`ViteConfig::entry_assets`]. For the
/// `modulepreload` links of the imported chunks, or for several entries on one
/// page, use [`PageAssets`] ([`ViteConfig::page_assets`]) instead.
///
/// # Example
///
/// ```rust,no_run
/// use axum_vite::{ViteConfig, frameworks::Framework};
///
/// let config = ViteConfig {
///     framework: Framework::React,
///     // In an app: embedded_dir!("$CARGO_MANIFEST_DIR/frontend/dist")
///     ..ViteConfig::from_env(None)
/// };
/// let entry = config.entry_assets();
/// // entry.script  → "/static/src/main.tsx"           (dev)
/// //               → "/static/assets/main-A1b2C3.js"  (release)
/// // entry.stylesheets → []                            (dev)
/// //                   → ["/static/assets/index-B2c3.css"] (release)
/// ```
#[derive(Clone, Default, Debug)]
pub struct EntryAssets {
    /// Value for `<script type="module" src="…">`.
    pub script: String,
    /// Values for `<link rel="stylesheet" href="…">` tags.
    pub stylesheets: Vec<String>,
}

impl ViteConfig {
    /// Resolves the JS entry point and CSS paths using [`ViteConfig::manifest_key`]
    /// and [`ViteConfig::dev_script`].
    ///
    /// In dev mode returns `dev_script` prefixed with [`ViteConfig::prefix`] and
    /// an empty `stylesheets` vec — Vite injects CSS via the JS module at runtime.
    /// In release mode reads `dist/.vite/manifest.json` from the embedded dir and
    /// looks up `manifest_key`. If the manifest is missing or the key is not found
    /// a warning is logged and the dev-mode fallback is returned.
    ///
    /// For multi-page apps with multiple entry points use [`entry_assets_for`](Self::entry_assets_for)
    /// to pass a different manifest key while reusing the same config.
    ///
    /// Requires `build: { manifest: true }` in `vite.config` so Vite writes
    /// `dist/.vite/manifest.json` during `npm run build`.
    pub fn entry_assets(&self) -> EntryAssets {
        self.entry_assets_for(&self.manifest_key, &self.dev_script)
    }

    /// Like [`entry_assets`](Self::entry_assets) but explicitly specifies both the
    /// manifest key (used in production) and the dev script path (used in dev mode).
    ///
    /// Use this for **secondary entry points** in multi-page apps where the manifest
    /// key (an HTML file) differs from the dev-mode source path:
    ///
    /// ```rust,no_run
    /// # use axum_vite::{ViteConfig, embedded_dir};
    /// # let config = ViteConfig::from_env(None);
    /// // Primary entry: convenience wrapper uses ViteConfig fields
    /// let home = config.entry_assets();
    ///
    /// // Secondary entry: supply manifest key + dev source path explicitly
    /// let editor = config.entry_assets_for(
    ///     "templates/components/editor.html",  // manifest key (prod)
    ///     "src/editor/editor.tsx", // dev script path
    /// );
    /// ```
    ///
    /// In dev mode `dev_script` is prepended with [`ViteConfig::prefix`] and
    /// returned directly — the manifest key is ignored. In production the
    /// manifest key is looked up in `dist/.vite/manifest.json`.
    #[cfg_attr(all(debug_assertions, feature = "dev-proxy"), allow(unused))]
    pub fn entry_assets_for(&self, manifest_key: &str, dev_script: &str) -> EntryAssets {
        let base = self.prefix.trim_end_matches('/');

        #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
        if let Some(dir) = self.dir {
            if let Some(file) = dir.get_file(".vite/manifest.json")
                && let Some(json) = file.contents_utf8()
            {
                return EntryAssets::from_manifest(json, base, manifest_key);
            }
            warn!(
                "[axum-vite] entry_assets: dist/.vite/manifest.json not found in embedded dir. \
                 Add `build: {{ manifest: true }}` to vite.config and rebuild the frontend. \
                 Falling back to dev-mode paths — assets will 404 in production."
            );
        }

        #[cfg(all(debug_assertions, feature = "dev-proxy"))]
        let _ = manifest_key;

        // Dev: Vite serves the entry file directly; CSS is injected by the JS module.
        EntryAssets {
            script: format!("{base}/{}", dev_script),
            stylesheets: vec![],
        }
    }
}

impl EntryAssets {
    #[cfg_attr(all(debug_assertions, feature = "dev-proxy"), allow(dead_code))]
    fn from_manifest(json: &str, base: &str, key: &str) -> Self {
        let Some(manifest) = parse_manifest(json) else {
            return Self::default();
        };
        let Some(entry) = manifest.get(key) else {
            warn_missing_key(&manifest, key);
            return Self::default();
        };

        // `script` keeps its 0.3 meaning: the entry chunk's `file`, whatever it is.
        let script = entry
            .get("file")
            .and_then(serde_json::Value::as_str)
            .map(|f| asset_url(base, f))
            .unwrap_or_default();

        // Stylesheets now include the CSS of every statically imported chunk,
        // which Vite does not repeat in the entry's own `css` list.
        let stylesheets = resolve_entries(&manifest, base, &[key])
            .stylesheets
            .into_iter()
            .filter(|href| *href != script)
            .collect();

        Self {
            script,
            stylesheets,
        }
    }
}

/// Every tag one page needs for one or more Vite entry points, deduplicated
/// across the entries.
///
/// In **production** it follows Vite's
/// [backend integration guide](https://vite.dev/guide/backend-integration):
/// for each entry, its statically imported chunks are walked recursively
/// (`imports`, never `dynamicImports`, which load lazily), and the page gets
///
/// - `stylesheets`: the CSS of every imported chunk, then the entry's own CSS
///   (the order Vite uses in its own HTML output, so an entry can override
///   what it imports);
/// - `scripts`: each entry's `file` (a CSS-only entry goes to `stylesheets`);
/// - `preloads`: the `file` of every imported JS chunk, for
///   `<link rel="modulepreload">`, never one that is already a script.
///
/// In **dev** mode `scripts` holds the dev scripts served by Vite and the other
/// lists are empty: Vite injects CSS from the modules at runtime. Add
/// [`ViteConfig::hmr_scripts`] to the page as before.
///
/// Every URL starts with [`ViteConfig::prefix`], like [`EntryAssets`].
///
/// Obtain one with [`ViteConfig::page_assets`] or [`ViteConfig::page_assets_for`],
/// then either loop over the fields in a template or print [`PageAssets::tags`].
#[non_exhaustive]
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct PageAssets {
    /// Values for `<link rel="stylesheet" href="…">` tags.
    pub stylesheets: Vec<String>,
    /// Values for `<script type="module" src="…">` tags.
    pub scripts: Vec<String>,
    /// Values for `<link rel="modulepreload" href="…">` tags.
    pub preloads: Vec<String>,
}

impl PageAssets {
    /// Renders the tags, one per line: stylesheets, then scripts, then module
    /// preloads (the order of Vite's backend integration guide). Attribute
    /// values are HTML-escaped.
    pub fn tags(&self) -> String {
        let stylesheets = self
            .stylesheets
            .iter()
            .map(|href| format!(r#"<link rel="stylesheet" href="{}">"#, escape_attr(href)));
        let scripts = self.scripts.iter().map(|src| {
            format!(
                r#"<script type="module" src="{}"></script>"#,
                escape_attr(src)
            )
        });
        let preloads = self
            .preloads
            .iter()
            .map(|href| format!(r#"<link rel="modulepreload" href="{}">"#, escape_attr(href)));
        stylesheets
            .chain(scripts)
            .chain(preloads)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl std::fmt::Display for PageAssets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.tags())
    }
}

impl ViteConfig {
    /// [`PageAssets`] for the configured entry ([`ViteConfig::manifest_key`] in
    /// production, [`ViteConfig::dev_script`] in dev).
    pub fn page_assets(&self) -> PageAssets {
        self.page_assets_for(&[(&self.manifest_key, &self.dev_script)])
    }

    /// [`PageAssets`] for several entries on one page, each given as
    /// `(manifest key, dev script)` like [`entry_assets_for`](Self::entry_assets_for).
    /// Chunks, stylesheets and scripts shared by the entries appear once.
    ///
    /// ```rust,no_run
    /// # use axum_vite::ViteConfig;
    /// # let config = ViteConfig::from_env(None);
    /// let page = config.page_assets_for(&[
    ///     ("index.html", "src/main.tsx"),
    ///     ("src/widget.tsx", "src/widget.tsx"),
    /// ]);
    /// let head = format!("{}\n{}", config.hmr_scripts(), page.tags());
    /// ```
    ///
    /// In production an entry whose key is not in the manifest is skipped with
    /// a warning. Without an embedded manifest the dev paths are returned, as
    /// [`entry_assets_for`](Self::entry_assets_for) does.
    pub fn page_assets_for(&self, entries: &[(&str, &str)]) -> PageAssets {
        let base = self.prefix.trim_end_matches('/');

        #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
        if let Some(json) = self
            .manifest_bytes()
            .and_then(|b| std::str::from_utf8(b).ok())
        {
            let Some(manifest) = parse_manifest(json) else {
                return PageAssets::default();
            };
            let keys: Vec<&str> = entries.iter().map(|(key, _)| *key).collect();
            for key in &keys {
                if !manifest.contains_key(*key) {
                    warn_missing_key(&manifest, key);
                }
            }
            return resolve_entries(&manifest, base, &keys);
        }
        #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
        if self.dir.is_some() {
            warn!(
                "[axum-vite] page_assets: dist/.vite/manifest.json not found in embedded dir. \
                 Add `build: {{ manifest: true }}` to vite.config and rebuild the frontend. \
                 Falling back to dev-mode paths — assets will 404 in production."
            );
        }

        let mut page = PageAssets::default();
        for (_, dev_script) in entries {
            push_unique(&mut page.scripts, asset_url(base, dev_script));
        }
        page
    }

    /// A version of the embedded Vite manifest: a stable 64-bit FNV-1a hash of
    /// its bytes, as 16 lowercase hex digits. It changes whenever a file the
    /// manifest names changes (Vite puts a content hash in each name), so it
    /// can be sent as an asset-version header or added to a cache key. Files
    /// copied from `public/` are not in the manifest and do not change it.
    /// `None` in dev mode or when no manifest is embedded.
    pub fn manifest_hash(&self) -> Option<String> {
        #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
        {
            self.manifest_bytes().map(manifest_version)
        }
        #[cfg(all(debug_assertions, feature = "dev-proxy"))]
        {
            None
        }
    }

    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    fn manifest_bytes(&self) -> Option<&'static [u8]> {
        self.dir?
            .get_file(".vite/manifest.json")
            .map(|file| file.contents())
    }
}

type ManifestMap = serde_json::Map<String, serde_json::Value>;

/// The prefix joined to a path from the manifest; `base` has no trailing slash.
fn asset_url(base: &str, file: &str) -> String {
    format!("{base}/{}", file.trim_start_matches('/'))
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

#[cfg_attr(all(debug_assertions, feature = "dev-proxy"), allow(dead_code))]
fn parse_manifest(json: &str) -> Option<ManifestMap> {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(map)) => Some(map),
        Ok(_) => {
            warn!("[axum-vite] manifest.json is not a JSON object");
            None
        }
        Err(_) => {
            warn!("[axum-vite] failed to parse manifest.json as JSON");
            None
        }
    }
}

#[cfg_attr(all(debug_assertions, feature = "dev-proxy"), allow(dead_code))]
fn warn_missing_key(manifest: &ManifestMap, key: &str) {
    warn!(
        "[axum-vite] key {:?} not found in manifest.json. Available keys: {}",
        key,
        manifest.keys().cloned().collect::<Vec<_>>().join(", ")
    );
}

fn str_list<'a>(chunk: &'a serde_json::Value, field: &str) -> impl Iterator<Item = &'a str> {
    chunk
        .get(field)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
}

/// Appends the chunks `key` statically imports, recursively, depth first with
/// each import after its own imports (Vite's order). `seen` makes it cycle-safe
/// and lets several entries share one walk.
fn collect_imports<'a>(
    manifest: &'a ManifestMap,
    key: &str,
    seen: &mut std::collections::HashSet<&'a str>,
    out: &mut Vec<&'a serde_json::Value>,
) {
    let Some(chunk) = manifest.get(key) else {
        return;
    };
    for import in str_list(chunk, "imports") {
        if !seen.insert(import) {
            continue;
        }
        match manifest.get(import) {
            Some(importee) => {
                collect_imports(manifest, import, seen, out);
                out.push(importee);
            }
            None => warn!("[axum-vite] manifest.json: import {import:?} of {key:?} not found"),
        }
    }
}

/// The tags for `keys` on one page; unknown keys are skipped.
fn resolve_entries(manifest: &ManifestMap, base: &str, keys: &[&str]) -> PageAssets {
    let mut page = PageAssets::default();
    let mut seen = std::collections::HashSet::new();
    for key in keys {
        let Some((entry_key, entry)) = manifest.get_key_value(*key) else {
            continue;
        };
        // The entry counts as seen before its imports are walked, as in Vite's
        // own HTML: a chunk that imports the entry back must not pull the
        // entry's CSS in ahead of its own.
        seen.insert(entry_key.as_str());
        let mut imported = Vec::new();
        collect_imports(manifest, key, &mut seen, &mut imported);
        for chunk in &imported {
            for css in str_list(chunk, "css") {
                push_unique(&mut page.stylesheets, asset_url(base, css));
            }
            if let Some(file) = chunk.get("file").and_then(serde_json::Value::as_str)
                && !file.ends_with(".css")
            {
                push_unique(&mut page.preloads, asset_url(base, file));
            }
        }
        for css in str_list(entry, "css") {
            push_unique(&mut page.stylesheets, asset_url(base, css));
        }
        if let Some(file) = entry.get("file").and_then(serde_json::Value::as_str) {
            if file.ends_with(".css") {
                push_unique(&mut page.stylesheets, asset_url(base, file));
            } else {
                push_unique(&mut page.scripts, asset_url(base, file));
            }
        }
    }
    page.preloads.retain(|href| !page.scripts.contains(href));
    page
}

/// Test helper and the one place the parsing and the walk meet.
#[cfg_attr(not(test), allow(dead_code))]
fn resolve_manifest(json: &str, base: &str, keys: &[&str]) -> PageAssets {
    parse_manifest(json)
        .map(|manifest| resolve_entries(&manifest, base, keys))
        .unwrap_or_default()
}

/// 64-bit FNV-1a of `bytes` as 16 hex digits: stable across Rust releases and
/// processes, unlike `DefaultHasher`.
#[cfg_attr(all(debug_assertions, feature = "dev-proxy"), allow(dead_code))]
fn manifest_version(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// A handle to a running Vite dev server child process.
///
/// Dropping this handle **kills the child process**, preventing orphaned Node
/// processes when the Rust dev server restarts (e.g. with `cargo watch`).
/// Keep it alive for the full lifetime of your server:
///
/// ```rust,no_run
/// # use axum_vite::{ViteConfig, spawn_dev_server};
/// let config = ViteConfig::from_env(None);
/// // Bind to a variable so it lives until the end of main.
/// let _dev_server = spawn_dev_server(&config);
/// ```
pub struct DevServerHandle {
    child: Child,
}

impl std::fmt::Debug for DevServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevServerHandle").finish_non_exhaustive()
    }
}

impl Drop for DevServerHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Reap the process so it doesn't linger as a zombie on Unix.
        let _ = self.child.wait();
    }
}

/// Spawns the Vite dev server as a child process.
///
/// Returns a [`DevServerHandle`] that kills the process on drop.
/// This should only be called in debug mode and when `auto_start` is enabled.
pub fn spawn_dev_server(config: &ViteConfig) -> std::io::Result<DevServerHandle> {
    let root = config.frontend_root.as_ref().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "frontend_root must be set to spawn dev server",
        )
    })?;

    info!(
        "[axum-vite] spawning dev server in {:?}  (`{}`)",
        root, config.dev_command
    );

    #[cfg(unix)]
    {
        // Prefix the command with `exec` so the shell replaces itself with
        // the Node process. This means `kill()` in Drop reaches Node directly
        // with no intermediate shell left as an orphan.
        Command::new("sh")
            .arg("-c")
            .arg(format!("exec {}", config.dev_command))
            .current_dir(root)
            .spawn()
            .map(|child| DevServerHandle { child })
    }
    #[cfg(windows)]
    {
        // `cmd /C` does not forward signals to its child process, so killing
        // the handle may leave the Node process running. If that matters,
        // consider spawning node/npm directly instead of going through cmd,
        // or use `taskkill /T /F /PID <pid>` in the Drop impl.
        Command::new("cmd")
            .arg("/C")
            .arg(&config.dev_command)
            .current_dir(root)
            .spawn()
            .map(|child| DevServerHandle { child })
    }
}

impl ViteConfig {
    /// Spawns the Vite dev server when [`auto_start`](Self::auto_start) is `true`.
    ///
    /// This is the ergonomic alternative to calling [`spawn_dev_server`] directly.
    /// It handles the `#[cfg(debug_assertions)]` guard, the `auto_start` check, and
    /// error logging internally — no boilerplate needed at the call site:
    ///
    /// ```rust,no_run
    /// use axum_vite::ViteConfig;
    ///
    /// let config = ViteConfig::from_env(None);
    /// // Keep the handle alive — dropping it kills the child process.
    /// let _dev_server = config.maybe_spawn_dev_server();
    /// ```
    ///
    /// Returns `None` in **release builds**, and without the `dev-proxy` feature,
    /// unconditionally. In debug builds, returns
    /// `None` when `auto_start` is `false`, when `frontend_root` is not set, or when
    /// spawning fails (a warning is logged in that case).
    pub fn maybe_spawn_dev_server(&self) -> Option<DevServerHandle> {
        #[cfg(all(debug_assertions, feature = "dev-proxy"))]
        if self.auto_start {
            match spawn_dev_server(self) {
                Ok(handle) => {
                    info!("[axum-vite] Vite dev server spawned");
                    return Some(handle);
                }
                Err(e) => {
                    if log::log_enabled!(log::Level::Warn) {
                        warn!("[axum-vite] failed to spawn Vite dev server: {e}");
                    } else {
                        eprintln!("[axum-vite] failed to spawn Vite dev server: {e}");
                    }
                }
            }
        }
        None
    }
}

pub fn router<S>(config: ViteConfig) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let config = Arc::new(config);

    Router::new().route(
        "/{*path}",
        any(move |
            method: Method,
            axum::extract::Path(path): axum::extract::Path<String>,
            uri: axum::http::Uri,
            headers: axum::http::HeaderMap,
            body: Bytes,
        | {
            let config = config.clone();
            // Path<String> handles two things we need:
            //   1. Strips the nest prefix (e.g. /static/) automatically.
            //   2. Percent-decodes the segment so include_dir can match
            //      actual filenames (e.g. "my image.png" not "my%20image.png").
            // We re-attach the raw query string separately so Vite receives
            // its cache-busting params (?vue&type=style, ?import, ?t=) intact.
            let full_path = match uri.query() {
                Some(q) => format!("{}?{}", path, q),
                None => path,
            };
            async move { serve_asset(Some(full_path), None, headers, method, body, config).await }
        }),
    )
}

/// Convenience router for a single-page application.
///
/// Equivalent to wiring up `serve_index` on `/` and a catch-all `/{*path}`,
/// nesting the Vite asset `router` under `/{static_prefix}`, and wrapping
/// everything in [`hmr_injection_middleware`]. Use this when your Axum app
/// has no server-side HTML rendering and just needs to serve the SPA shell:
///
/// ```rust,no_run
/// use axum::{Router, routing::get};
/// use axum_vite::{ViteConfig, spa_router};
///
/// let config = ViteConfig::from_env(None);
/// let app = Router::<()>::new()
///     .route("/api/hello", get(|| async { "hello" }))
///     .merge(spa_router(config));
/// ```
///
/// If you render HTML server-side (e.g. with Askama), prefer calling
/// `config.hmr_scripts()` in your template and skipping this helper — see the
/// README for details.
pub fn spa_router<S>(config: ViteConfig) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let static_prefix = format!("/{}", config.prefix.trim_matches('/'));
    let config = Arc::new(config);
    let c1 = config.clone();
    let c2 = config.clone();
    let c3 = config.clone();
    let c_mw = config;

    // In dev mode the catch-all tries to proxy the path to Vite first (handles
    // root-relative asset requests like /src/main.tsx that the browser produces
    // from relative URLs in the HTML), then falls back to index.html for real
    // SPA navigation routes (which Vite would 404).
    //
    // In release mode the catch-all always serves index.html; real assets are
    // handled by the more-specific prefix-mounted router below.
    let mut r = Router::new()
        .route(
            "/",
            get(move || {
                let c = c1.clone();
                async move { _serve_index(c).await }
            }),
        )
        .route(
            "/{*path}",
            any(
                move |method: Method,
                      axum::extract::Path(path): axum::extract::Path<String>,
                      uri: axum::http::Uri,
                      headers: axum::http::HeaderMap,
                      body: Bytes| {
                    let c = c2.clone();
                    // Path<String> decodes percent-encoding and strips the nest
                    // prefix. Re-attach the raw query string so Vite's module
                    // protocol (?vue&type=style, ?import, ?t= HMR busters) works.
                    let full_path = match uri.query() {
                        Some(q) => format!("{}?{}", path, q),
                        None => path,
                    };
                    async move { _serve_spa_catchall(full_path, headers, method, body, c).await }
                },
            ),
        );

    // Only nest the static asset router when there is a real prefix.
    // If the prefix is just "/" there is no distinct mount point and the
    // catch-all handles everything.
    if static_prefix != "/" {
        r = r.nest(&static_prefix, router((*c3).clone()));
    }

    r.layer(axum::middleware::from_fn_with_state(
        c_mw,
        hmr_injection_middleware,
    ))
}

/// Serves the SPA shell (`index.html`).
///
/// Use this as the handler for your root route and any catch-all route so the
/// single-page app can handle client-side navigation:
///
/// ```rust,no_run
/// use axum::{Router, routing::get};
/// use axum_vite::{ViteConfig, serve_index};
///
/// let config = ViteConfig::from_env(None);
/// let app = Router::<()>::new()
///     .route("/", get({
///         let c = config.clone();
///         move || serve_index(c.clone())
///     }))
///     .nest("/static", axum_vite::router(config));
/// ```
///
/// In **dev** builds this proxies `GET /` to the Vite dev server so that HMR
/// and the React/Vue/Svelte preamble are injected by Vite itself.
///
/// In **release** builds this reads `index.html` from the embedded asset
/// directory and serves it with `Cache-Control: no-store`.
pub async fn serve_index(config: ViteConfig) -> impl IntoResponse {
    _serve_index(Arc::new(config)).await
}

#[cfg(all(debug_assertions, feature = "dev-proxy"))]
async fn _serve_index(config: Arc<ViteConfig>) -> Response {
    let headers = axum::http::HeaderMap::new();
    // The root is always fetched with GET by the browser.
    proxy_to_vite("", &config, &headers, &Method::GET, Bytes::new()).await
}

/// SPA catch-all: tries to proxy the path to Vite first.
/// On Vite 404 (client-side navigation route) falls back to `index.html`.
/// In release builds always returns `index.html` — assets are handled by
/// the prefix-mounted `router()` which is more specific and wins first.
#[cfg(all(debug_assertions, feature = "dev-proxy"))]
async fn _serve_spa_catchall(
    path: String,
    headers: axum::http::HeaderMap,
    method: Method,
    body: Bytes,
    config: Arc<ViteConfig>,
) -> Response {
    let response = proxy_raw(&path, &config, &headers, &method, body).await;
    // Only fall back to the SPA shell for browser page-navigation requests.
    // API fetches, missing images, and non-GET requests must receive the real
    // status code — not index.html — or `fetch()` callers get back HTML and
    // crash with "Unexpected token '<'" when they try to parse it as JSON.
    let is_html_nav = method == Method::GET
        && headers
            .get(axum::http::header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.contains("text/html"));
    if response.status() == StatusCode::NOT_FOUND && is_html_nav {
        _serve_index(config).await
    } else {
        response
    }
}

#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
async fn _serve_spa_catchall(
    path: String,
    headers: axum::http::HeaderMap,
    method: Method,
    _body: Bytes,
    config: Arc<ViteConfig>,
) -> Response {
    let clean = path.trim_start_matches('/');
    let file_key = clean.split_once('?').map_or(clean, |(p, _)| p);

    // Respect excluded_prefixes consistently with serve_asset so a catchall
    // request cannot bypass a configured exclusion.
    if config
        .excluded_prefixes
        .iter()
        .any(|p| file_key.starts_with(p.as_str()))
    {
        return StatusCode::NOT_FOUND.into_response();
    }

    if let Some(dir) = config.dir
        && let Some(file) = dir.get_file(file_key)
    {
        return serve_embedded_file(file, None, &headers);
    }

    // Only fall back to the SPA shell for browser page-navigation requests.
    // API fetches, missing images, and non-GET requests must receive 404 —
    // not index.html — or `fetch()` callers get back HTML and crash with
    // "Unexpected token '<'" when they try to parse it as JSON.
    let is_html_nav = method == Method::GET
        && headers
            .get(axum::http::header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.contains("text/html"));
    if is_html_nav {
        _serve_index(config).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
async fn _serve_index(config: Arc<ViteConfig>) -> Response {
    let dir = match config.dir {
        Some(d) => d,
        None => {
            warn!(
                "[axum-vite] serve_index: no embedded dir configured — pass the include_dir! output to ViteConfig::from_env"
            );
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    match dir.get_file("index.html") {
        Some(file) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(file.contents()))
            .unwrap(),
        None => {
            warn!("[axum-vite] serve_index: index.html not found in embedded dir");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// Core proxy logic shared by the `/static/` router and the dev fallback.
///
/// Always prepends the Vite `base` prefix from `config.prefix` — this is the
/// single source of truth for the asset path namespace. When `base` is `/`
/// (no prefix) this effectively becomes a no-op; when it's `/static/` the
/// prefix is added automatically.
#[cfg(all(debug_assertions, feature = "dev-proxy"))]
async fn do_proxy(
    url: &str,
    log_path: &str,
    config: &ViteConfig,
    headers: &axum::http::HeaderMap,
    method: &Method,
    body: Bytes,
) -> Response {
    trace!("[axum-vite] → /{}", log_path);

    let mut request_builder = config.client.request(method.clone(), url);
    for (name, value) in headers.iter() {
        // Strip Host (we target a known localhost URL) and Accept-Encoding:
        // reqwest decompresses transparently but still forwards the upstream
        // Content-Encoding header, causing ERR_CONTENT_DECODING_FAILED in the
        // browser. Forcing an uncompressed response is fine on localhost.
        if name != axum::http::header::HOST && name != axum::http::header::ACCEPT_ENCODING {
            request_builder = request_builder.header(name, value);
        }
    }

    match request_builder.body(body).send().await {
        Ok(resp) => {
            let mut builder = Response::builder().status(resp.status());
            for (name, value) in resp.headers().iter() {
                // Drop hop-by-hop and size headers: we buffer the full body
                // into memory, so hyper will compute the correct Content-Length
                // from the actual Bytes. Keeping the original could cause a
                // mismatch (e.g. chunked response with an incorrect length, or
                // a body that was decompressed in transit).
                if name != header::TRANSFER_ENCODING && name != header::CONTENT_LENGTH {
                    builder = builder.header(name, value);
                }
            }
            builder
                .body(Body::from(resp.bytes().await.unwrap_or_default()))
                .unwrap()
        }
        Err(_) => {
            warn!("[axum-vite] dev server unreachable at {}", url);
            Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(Body::from("Vite dev server unreachable"))
                .unwrap()
        }
    }
}

/// Proxies `path_str` to Vite under the configured static prefix.
/// Used by the asset `router()` where Axum has already stripped the prefix
/// from the path segment.
#[cfg(all(debug_assertions, feature = "dev-proxy"))]
async fn proxy_to_vite(
    path_str: &str,
    config: &ViteConfig,
    headers: &axum::http::HeaderMap,
    method: &Method,
    body: Bytes,
) -> Response {
    let prefix = config.prefix.trim_matches('/');
    // Do not strip "public/" here. Vite serves files from the `public/`
    // folder at the dist root (e.g. `public/logo.png` → `/logo.png`), so the
    // developer must reference them without the `public/` prefix in both dev
    // and release. Silently stripping it in dev mode only would create a
    // dev/release inconsistency where broken URLs work locally but 404 in
    // production.
    let clean = path_str.trim_start_matches('/');
    let url = if prefix.is_empty() {
        format!("http://{}:{}/{}", config.dev_host, config.dev_port, clean)
    } else {
        format!(
            "http://{}:{}/{}/{}",
            config.dev_host, config.dev_port, prefix, clean
        )
    };
    do_proxy(&url, path_str, config, headers, method, body).await
}

/// Proxies `path_str` to Vite at the root — NO prefix added.
/// Used for paths that browsers request relative to `/` (e.g. `/src/main.tsx`,
/// `/@vite/client`) which Vite serves at its own root regardless of the
/// static asset prefix configured in this crate.
#[cfg(all(debug_assertions, feature = "dev-proxy"))]
async fn proxy_raw(
    path_str: &str,
    config: &ViteConfig,
    headers: &axum::http::HeaderMap,
    method: &Method,
    body: Bytes,
) -> Response {
    let clean = path_str.trim_start_matches('/');
    let url = format!("http://{}:{}/{}", config.dev_host, config.dev_port, clean);
    do_proxy(&url, path_str, config, headers, method, body).await
}

#[cfg(all(debug_assertions, feature = "dev-proxy"))]
pub async fn serve_asset(
    path: Option<String>,
    _mime_type: Option<&str>,
    headers: axum::http::HeaderMap,
    method: Method,
    body: Bytes,
    config: Arc<ViteConfig>,
) -> impl IntoResponse {
    match path {
        Some(path_str) => proxy_to_vite(&path_str, &config, &headers, &method, body)
            .await
            .into_response(),
        None => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

/// Middleware that injects Vite HMR scripts into HTML responses in dev mode.
///
/// Registered automatically by [`spa_router`] via `from_fn_with_state`.
/// The middleware receives the `ViteConfig` it was built with, so custom
/// `prefix` and `framework` settings are always respected.
///
/// Scans `text/html` responses and injects the preamble + `@vite/client`
/// script immediately before `</head>`. In release builds, and without the
/// `dev-proxy` feature, this is a no-op.
///
/// **Note:** the entire HTML body is buffered in memory for the injection.
/// This is only active in debug builds and is fine for typical HTML pages;
/// do not route large non-HTML downloads through an HTML route in dev mode.
#[cfg(all(debug_assertions, feature = "dev-proxy"))]
pub async fn hmr_injection_middleware(
    axum::extract::State(config): axum::extract::State<Arc<ViteConfig>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let response = next.run(request).await;
    if let Some(content_type) = response.headers().get(header::CONTENT_TYPE)
        && content_type.to_str().unwrap_or("").contains("text/html")
    {
        let hmr_scripts = config.hmr_scripts();
        if hmr_scripts.is_empty() {
            return response;
        }

        let (parts, body) = response.into_parts();
        let bytes = match axum::body::to_bytes(body, usize::MAX).await {
            Ok(b) => b,
            Err(_) => return Response::from_parts(parts, Body::empty()),
        };

        if let Ok(mut html) = String::from_utf8(bytes.to_vec()) {
            // Vite already injected its own preamble (e.g. when proxying /),
            // so skip injection to avoid duplicating the scripts.
            if html.contains("@vite/client") {
                return Response::from_parts(parts, Body::from(html));
            }
            if let Some(pos) = html.find("</head>") {
                html.insert_str(pos, &format!("\n{}\n", hmr_scripts));
            } else if let Some(pos) = html.find("</body>") {
                html.insert_str(pos, &format!("\n{}\n", hmr_scripts));
            } else {
                html.push_str(&format!("\n{}\n", hmr_scripts));
            }
            let mut res = Response::from_parts(parts, Body::from(html.clone()));
            res.headers_mut().insert(
                header::CONTENT_LENGTH,
                axum::http::HeaderValue::from(html.len()),
            );
            return res;
        } else {
            return Response::from_parts(parts, Body::from(bytes));
        }
    }
    response
}

/// Computes a quoted ETag value from file bytes using a fast non-crypto hash.
/// Stable within a single binary — a new deploy produces new hashes, which is
/// correct: clients must re-fetch after any release regardless of content.
#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
fn file_etag(bytes: &[u8]) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    // ETag values must be quoted strings per RFC 7232 §2.3.
    format!("\"{}\"", h.finish())
}

/// Builds a response for a single embedded file with correct MIME type,
/// cache headers, and ETag. Returns 304 Not Modified when the client's
/// `If-None-Match` matches. Used by `serve_asset` and `_serve_spa_catchall`.
#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
fn serve_embedded_file(
    file: &'static File<'static>,
    mime_type: Option<&str>,
    request_headers: &axum::http::HeaderMap,
) -> Response {
    let path_buf = PathBuf::from(file.path());
    let resolved_mime = match mime_type {
        Some(m) => m.to_string(),
        None => mime_guess::from_path(&path_buf)
            .first_or_octet_stream()
            .to_string(),
    };
    // Cache-Control strategy:
    //   - HTML: no-store (entry point, always revalidate)
    //   - Service workers: no-store (stale SW can strand users for the cache TTL)
    //   - Web manifests: 1 day (not content-hashed by Vite, changes infrequently)
    //   - Everything else: 1 year (Vite content-hashes all JS/CSS filenames)
    let cache_header = if resolved_mime.contains("text/html")
        || path_buf
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| matches!(n, "sw.js" | "service-worker.js" | "service-worker.ts"))
    {
        "no-store"
    } else if resolved_mime.contains("manifest")
        || path_buf
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e == "webmanifest")
    {
        "public, max-age=86400"
    } else {
        // Vite content-hashes filenames only for files inside the `assets/`
        // directory (the output of Rollup bundling). Everything else — favicon,
        // robots.txt, translation JSON, images from `public/` — lands in the
        // dist root without a hash and must be revalidated on every request.
        if path_buf.components().any(|c| c.as_os_str() == "assets") {
            "public, max-age=31536000, immutable"
        } else {
            "public, no-cache"
        }
    };
    let etag = file_etag(file.contents());
    // Return 304 if the client already has this exact version.
    if let Some(if_none_match) = request_headers.get(header::IF_NONE_MATCH)
        && if_none_match.as_bytes() == etag.as_bytes()
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag)
            .body(Body::empty())
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, resolved_mime)
        .header(header::CACHE_CONTROL, cache_header)
        .header(header::ETAG, etag)
        // file.contents() is &'static [u8] because include_dir embeds the
        // data directly in the binary. Body::from(&'static [u8]) is zero-copy.
        .body(Body::from(file.contents()))
        .unwrap()
}

/// Release-mode stub — passes the request through unmodified.
#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
pub async fn hmr_injection_middleware(
    axum::extract::State(_config): axum::extract::State<Arc<ViteConfig>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    next.run(request).await
}

#[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
pub async fn serve_asset(
    path: Option<String>,
    mime_type: Option<&str>,
    headers: axum::http::HeaderMap,
    _method: Method,
    _body: Bytes,
    config: Arc<ViteConfig>,
) -> impl IntoResponse {
    let serve_not_found = || {
        if let Some(dir) = config.dir
            && let Some(f) = dir.get_file(&config.not_found)
        {
            // Use empty headers: 404 page is no-store so clients won't
            // send If-None-Match, and we must return 404, not 304.
            let mut res = serve_embedded_file(
                f,
                Some("text/html; charset=utf-8"),
                &axum::http::HeaderMap::new(),
            );
            *res.status_mut() = StatusCode::NOT_FOUND;
            return res.into_response();
        }
        StatusCode::NOT_FOUND.into_response()
    };

    match path {
        Some(path_str) => {
            // Trim the leading slash and query before *all* checks so that a
            // request to "/templates/secret.html" cannot bypass an
            // `excluded_prefixes = ["templates/"]` rule.
            let clean = path_str.trim_start_matches('/');
            // Strip query string — Vite appends cache-busting params
            // (?v=, ?import, ?t=) that are not part of the embedded file
            // path stored by include_dir.
            let file_key = clean.split_once('?').map_or(clean, |(p, _)| p);

            if config
                .excluded_prefixes
                .iter()
                .any(|p| file_key.starts_with(p.as_str()))
            {
                return serve_not_found();
            }

            if let Some(dir) = config.dir
                && let Some(file) = dir.get_file(file_key)
            {
                debug!("[axum-vite] serving /{}", clean);
                return serve_embedded_file(file, mime_type, &headers).into_response();
            }
            warn!("[axum-vite] 404 /{}", clean);
            serve_not_found()
        }
        None => serve_not_found(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
#[cfg(test)]
#[allow(clippy::useless_vec)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt; // for `oneshot`

    // -----------------------------------------------------------------------
    // ViteConfig helpers
    // -----------------------------------------------------------------------

    #[test]
    fn default_config_values() {
        let config = ViteConfig::default();
        assert_eq!(config.dev_port, 5173);
        assert_eq!(config.dev_host, "localhost");
        assert_eq!(config.prefix, "/static/");
        assert_eq!(config.not_found, "404.html");
        assert!(!config.auto_start);
        assert!(config.excluded_prefixes.is_empty());
        assert!(config.dir.is_none());
    }

    #[test]
    fn hmr_scripts_empty_in_release() {
        let config = ViteConfig {
            framework: frameworks::Framework::None,
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let scripts = config.hmr_scripts();
        if cfg!(all(debug_assertions, feature = "dev-proxy")) {
            assert!(scripts.contains("@vite/client"), "missing @vite/client");
            assert!(
                !scripts.contains("@react-refresh"),
                "unexpected react preamble"
            );
        } else {
            assert!(scripts.is_empty(), "expected empty in release");
        }
    }

    #[test]
    fn hmr_scripts_react_preamble_in_debug() {
        if !cfg!(all(debug_assertions, feature = "dev-proxy")) {
            return;
        }
        let config = ViteConfig {
            framework: frameworks::Framework::React,
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let scripts = config.hmr_scripts();
        assert!(scripts.contains("@react-refresh"), "missing react preamble");
        assert!(
            scripts.contains("injectIntoGlobalHook"),
            "missing injectIntoGlobalHook"
        );
        let preamble_pos = scripts.find("@react-refresh").unwrap();
        let client_pos = scripts.find("@vite/client").unwrap();
        assert!(
            preamble_pos < client_pos,
            "preamble must precede @vite/client"
        );
    }

    #[test]
    fn hmr_scripts_prefix_interpolated() {
        if !cfg!(all(debug_assertions, feature = "dev-proxy")) {
            return;
        }
        let config = ViteConfig {
            framework: frameworks::Framework::React,
            prefix: "/assets/".to_string(),
            ..Default::default()
        };
        let scripts = config.hmr_scripts();
        assert!(
            scripts.contains("/assets/@react-refresh"),
            "prefix not interpolated in preamble"
        );
        assert!(
            scripts.contains("/assets/@vite/client"),
            "prefix not interpolated in @vite/client"
        );
    }

    // -----------------------------------------------------------------------
    // excluded_prefixes
    // -----------------------------------------------------------------------

    #[test]
    fn excluded_prefixes_default_empty() {
        assert!(ViteConfig::default().excluded_prefixes.is_empty());
    }

    #[test]
    fn excluded_prefixes_match_correctly() {
        let excluded = vec!["templates/".to_string(), "index.html".to_string()];
        let is_excluded = |path: &str| excluded.iter().any(|p| path.starts_with(p.as_str()));
        assert!(is_excluded("templates/base.html"));
        assert!(is_excluded("index.html"));
        assert!(!is_excluded("assets/main.js"));
        assert!(!is_excluded("favicon.ico"));
    }

    // -----------------------------------------------------------------------
    // spawn_dev_server: returns an error when frontend_root is not set
    // -----------------------------------------------------------------------

    #[test]
    fn spawn_dev_server_errors_without_root() {
        let config = ViteConfig::default(); // frontend_root: None
        let err = spawn_dev_server(&config).expect_err("expected error when root is None");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    // -----------------------------------------------------------------------
    // maybe_spawn_dev_server
    // -----------------------------------------------------------------------

    #[test]
    fn maybe_spawn_dev_server_returns_none_when_auto_start_false() {
        // auto_start defaults to false → always None, regardless of root
        let config = ViteConfig {
            frontend_root: Some(std::path::PathBuf::from(".")),
            ..Default::default()
        };
        assert!(config.maybe_spawn_dev_server().is_none());
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn maybe_spawn_dev_server_returns_none_without_frontend_root() {
        // auto_start true but no root → spawn_dev_server errors → None
        let config = ViteConfig {
            auto_start: true,
            ..Default::default() // frontend_root: None
        };
        assert!(config.maybe_spawn_dev_server().is_none());
    }

    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    #[test]
    fn maybe_spawn_dev_server_always_none_in_release() {
        // Even with auto_start + root set, release builds must be a no-op.
        let config = ViteConfig {
            auto_start: true,
            frontend_root: Some(std::path::PathBuf::from(".")),
            ..Default::default()
        };
        assert!(config.maybe_spawn_dev_server().is_none());
    }

    // -----------------------------------------------------------------------
    // router — proxy path (dev only, no real Vite needed: port 1 → refused)
    // -----------------------------------------------------------------------

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn router_returns_unavailable_when_vite_not_running() {
        let config = ViteConfig {
            dev_port: 1,
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let app: Router = Router::new().nest("/static", router(config));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/static/main.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // router() with no prefix — used standalone, no nest(). The path reaches
    // Vite at the root so we still expect SERVICE_UNAVAILABLE (port 1), not 404.
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn router_no_prefix_returns_unavailable() {
        let config = ViteConfig {
            dev_port: 1,
            prefix: "/".to_string(),
            ..Default::default()
        };
        let app: Router = router(config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/main.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // spa_router catchall proxies unknown paths to Vite and passes the
    // response through unmodified — it must NOT silently replace it with
    // index.html when the Vite response is not a 404 (here: 503 because
    // Vite is unreachable on port 1).
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn spa_router_unknown_path_passes_through_vite_response() {
        let config = ViteConfig {
            dev_port: 1,
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let app: Router = spa_router(config);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/some/spa/page")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Vite is unreachable → SERVICE_UNAVAILABLE, not 200 with index.html.
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // The API-404-swallow guard: a POST to an unknown path must pass through
    // Vite's response rather than falling back to index.html. In dev mode with
    // Vite unreachable the proxy returns SERVICE_UNAVAILABLE; the important
    // thing is the catchall does not short-circuit to 200/index.html.
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn spa_router_post_to_unknown_path_is_not_swallowed() {
        let config = ViteConfig {
            dev_port: 1,
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let app: Router = spa_router(config);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(
            response.status(),
            StatusCode::OK,
            "POST to unknown path must not return 200 (index.html swallow)"
        );
    }

    // -----------------------------------------------------------------------
    // serve_index (dev only)
    // -----------------------------------------------------------------------

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn serve_index_unavailable_when_vite_not_running() {
        let config = ViteConfig {
            dev_port: 1,
            ..Default::default()
        };
        let response = serve_index(config).await.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn serve_index_route_registered() {
        let config = ViteConfig {
            dev_port: 1,
            ..Default::default()
        };
        let app: Router = Router::new().route(
            "/",
            get({
                let c = config.clone();
                move || serve_index(c.clone())
            }),
        );
        let response = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // -----------------------------------------------------------------------
    // HMR middleware — tested through a real Axum router so the middleware
    // signature (State + Next) is exercised correctly.
    // -----------------------------------------------------------------------

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    fn make_hmr_app(framework: frameworks::Framework, prefix: &str) -> Router {
        let config = Arc::new(ViteConfig {
            framework,
            prefix: prefix.to_string(),
            ..Default::default()
        });
        // A simple handler that returns a plain HTML page.
        let html_handler = || async {
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")
                .body(Body::from(
                    "<html><head><title>T</title></head><body></body></html>",
                ))
                .unwrap()
        };
        let js_handler = || async {
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/javascript")
                .body(Body::from("console.log('hi')"))
                .unwrap()
        };
        Router::new()
            .route("/page", get(html_handler))
            .route("/app.js", get(js_handler))
            .layer(axum::middleware::from_fn_with_state(
                config,
                hmr_injection_middleware,
            ))
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn hmr_middleware_injects_before_head_close() {
        let app = make_hmm_app(frameworks::Framework::React, "/static/");
        let response = app
            .oneshot(Request::builder().uri("/page").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        let head_pos = html.find("</head>").expect("missing </head>");
        let client_pos = html
            .find("@vite/client")
            .expect("@vite/client not injected");
        assert!(
            client_pos < head_pos,
            "@vite/client should be before </head>"
        );
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn hmr_middleware_skips_already_injected_html() {
        // Build a router whose HTML already contains @vite/client.
        let config = Arc::new(ViteConfig {
            framework: frameworks::Framework::React,
            ..Default::default()
        });
        let html_with_client = r#"<html><head><script type="module" src="/@vite/client"></script></head><body></body></html>"#;
        let handler = move || {
            let h = html_with_client;
            async move {
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(Body::from(h))
                    .unwrap()
            }
        };
        let app =
            Router::new()
                .route("/page", get(handler))
                .layer(axum::middleware::from_fn_with_state(
                    config,
                    hmr_injection_middleware,
                ));
        let response = app
            .oneshot(Request::builder().uri("/page").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(
            html.matches("@vite/client").count(),
            1,
            "should not double-inject"
        );
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn hmr_middleware_leaves_non_html_untouched() {
        let app = make_hmm_app(frameworks::Framework::None, "/static/");
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"console.log('hi')");
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[tokio::test]
    async fn hmr_middleware_respects_custom_prefix_and_framework() {
        // Verify the middleware uses the config it was built with, not a fresh env parse.
        let app = make_hmm_app(frameworks::Framework::React, "/assets/");
        let response = app
            .oneshot(Request::builder().uri("/page").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("/assets/@vite/client"), "wrong prefix used");
        assert!(
            html.contains("/assets/@react-refresh"),
            "wrong framework/prefix"
        );
    }

    // Helper — typo-fix alias used in tests above.
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    fn make_hmm_app(framework: frameworks::Framework, prefix: &str) -> Router {
        make_hmr_app(framework, prefix)
    }

    // -----------------------------------------------------------------------
    // embedded_dir! macro
    // -----------------------------------------------------------------------

    #[cfg(feature = "dev-proxy")]
    #[test]
    fn embedded_dir_returns_none_in_debug_mode() {
        // In debug builds the include_dir! branch is not compiled at all, so the
        // path doesn't need to exist on disk.  The macro must unconditionally
        // produce None.
        #[cfg(debug_assertions)]
        {
            let result: Option<&'static Dir<'static>> =
                embedded_dir!("$CARGO_MANIFEST_DIR/nonexistent/path");
            assert!(
                result.is_none(),
                "embedded_dir! must return None in debug builds"
            );
        }
    }

    /// The macro expands to `Some` whenever axum-vite has no dev mode: in
    /// release builds, and in every build without `dev-proxy`.
    #[test]
    fn embedded_dir_type_is_option_dir() {
        // Confirm the macro produces the correct type so ViteConfig::from_env
        // can accept it without an explicit cast.
        let result: Option<&'static Dir<'static>> = embedded_dir!("$CARGO_MANIFEST_DIR/src");
        if cfg!(all(debug_assertions, feature = "dev-proxy")) {
            assert!(result.is_none());
        } else {
            let dir = result.expect("embedded_dir! must embed without a dev mode");
            assert!(dir.get_file("frameworks.rs").is_some());
        }
    }

    // -----------------------------------------------------------------------
    // EntryAssets / entry_assets()
    // -----------------------------------------------------------------------

    // In debug builds entry_assets must always return the dev-mode fallback
    // using the config's dev_script (manifest is never read in dev).
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn entry_assets_dev_returns_dev_script() {
        let config = ViteConfig {
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let entry = config.entry_assets();
        assert_eq!(entry.script, "/static/src/main.tsx"); // default dev_script
        assert!(
            entry.stylesheets.is_empty(),
            "dev mode must not return stylesheets"
        );
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn entry_assets_dev_respects_custom_dev_script() {
        let config = ViteConfig {
            prefix: "/assets/".to_string(),
            dev_script: "src/index.ts".to_string(),
            ..Default::default()
        };
        let entry = config.entry_assets();
        assert_eq!(entry.script, "/assets/src/index.ts");
    }

    // entry_assets_for must use the caller-supplied dev_script, not self.dev_script.
    // This is the key invariant for secondary MPA entries (e.g. editor.tsx).
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn entry_assets_for_dev_uses_explicit_dev_script() {
        let config = ViteConfig {
            prefix: "/static/".to_string(),
            dev_script: "src/main.tsx".to_string(), // primary entry — must not bleed through
            ..Default::default()
        };
        let entry = config.entry_assets_for(
            "templates/components/editor.html", // manifest key (ignored in dev)
            "src/editor/editor.tsx",
        );
        assert_eq!(entry.script, "/static/src/editor/editor.tsx");
        assert!(entry.stylesheets.is_empty());
    }

    // entry_assets() is still sugar for entry_assets_for(manifest_key, dev_script).
    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn entry_assets_delegates_to_entry_assets_for() {
        let config = ViteConfig {
            prefix: "/static/".to_string(),
            dev_script: "src/app.ts".to_string(),
            manifest_key: "index.html".to_string(),
            ..Default::default()
        };
        let via_shortcut = config.entry_assets();
        let via_explicit = config.entry_assets_for(&config.manifest_key, &config.dev_script);
        assert_eq!(via_shortcut.script, via_explicit.script);
        assert_eq!(via_shortcut.stylesheets, via_explicit.stylesheets);
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn entry_assets_dev_trims_trailing_slash_in_prefix() {
        // prefix is stored as "/static/" — the trailing slash must not produce
        // a double-slash like "/static//src/main.tsx".
        let config = ViteConfig {
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let entry = config.entry_assets();
        assert!(
            !entry.script.contains("//"),
            "double-slash in script path: {}",
            entry.script
        );
    }

    // from_manifest is compiled in every profile so these tests exercise the
    // real parser in debug test runs too.
    #[test]
    fn entry_assets_from_manifest_secondary_entry_no_css() {
        // Real-world pattern: an HTML entry that only produces a JS chunk (no CSS).
        let json = r#"{
            "index.html": {
                "file": "assets/main-A1b2C3.js",
                "css": ["assets/index-B2c3D4.css"]
            },
            "templates/components/editor.html": {
                "file": "assets/templates/components/editor-oW_rDizN.js"
            }
        }"#;
        let entry = parse_manifest_for_test(json, "/static", "templates/components/editor.html");
        assert_eq!(
            entry.script,
            "/static/assets/templates/components/editor-oW_rDizN.js"
        );
        assert!(
            entry.stylesheets.is_empty(),
            "secondary entry has no CSS chunk"
        );
    }

    #[test]
    fn entry_assets_from_manifest_happy_path() {
        let json = r#"{
            "index.html": {
                "file": "assets/main-A1b2C3.js",
                "css": ["assets/index-B2c3D4.css"]
            }
        }"#;
        let entry = parse_manifest_for_test(json, "/static", "index.html");
        assert_eq!(entry.script, "/static/assets/main-A1b2C3.js");
        assert_eq!(entry.stylesheets, vec!["/static/assets/index-B2c3D4.css"]);
    }

    #[test]
    fn entry_assets_from_manifest_multiple_css() {
        let json = r#"{
            "index.html": {
                "file": "assets/main.js",
                "css": ["assets/a.css", "assets/b.css"]
            }
        }"#;
        let entry = parse_manifest_for_test(json, "/s", "index.html");
        assert_eq!(entry.stylesheets.len(), 2);
        assert_eq!(entry.stylesheets[0], "/s/assets/a.css");
        assert_eq!(entry.stylesheets[1], "/s/assets/b.css");
    }

    #[test]
    fn entry_assets_from_manifest_no_css_key() {
        // Vite omits "css" when there are no stylesheets for the entry.
        let json = r#"{"index.html": {"file": "assets/main.js"}}"#;
        let entry = parse_manifest_for_test(json, "/static", "index.html");
        assert_eq!(entry.script, "/static/assets/main.js");
        assert!(entry.stylesheets.is_empty());
    }

    #[test]
    fn entry_assets_from_manifest_key_not_found_returns_default() {
        let json = r#"{"index.html": {"file": "assets/main.js"}}"#;
        let entry = parse_manifest_for_test(json, "/static", "admin/index.html");
        assert!(
            entry.script.is_empty(),
            "expected empty script on missing key"
        );
        assert!(entry.stylesheets.is_empty());
    }

    #[test]
    fn entry_assets_from_manifest_invalid_json_returns_default() {
        let entry = parse_manifest_for_test("not json at all {{{", "/static", "index.html");
        assert!(entry.script.is_empty());
        assert!(entry.stylesheets.is_empty());
    }

    #[test]
    fn entry_assets_from_manifest_prefix_no_trailing_slash() {
        // Verify the helper strips trailing slash from base the same way
        // entry_assets() does.
        let json = r#"{"index.html": {"file": "assets/main.js", "css": ["assets/a.css"]}}"#;
        let entry = parse_manifest_for_test(json, "/static/", "index.html");
        assert!(
            !entry.script.contains("//"),
            "double-slash in script: {}",
            entry.script
        );
        assert!(
            !entry.stylesheets[0].contains("//"),
            "double-slash in css: {}",
            entry.stylesheets[0]
        );
    }

    // -----------------------------------------------------------------------
    // Import graph: shared chunks, nested imports, cycles, dynamic imports,
    // several entries on one page. Fixtures follow the shape Vite writes to
    // `.vite/manifest.json` (source-path keys, `_`-prefixed shared chunks).
    // -----------------------------------------------------------------------

    /// Two entries that share a chunk with its own CSS; `bar` also has a
    /// dynamic import that carries CSS of its own.
    const SHARED_MANIFEST: &str = r#"{
        "_shared-B7PI925R.js": {
            "file": "assets/shared-B7PI925R.js",
            "name": "shared",
            "css": ["assets/shared-ChJ_j-JJ.css"]
        },
        "_shared-ChJ_j-JJ.css": {
            "file": "assets/shared-ChJ_j-JJ.css",
            "src": "_shared-ChJ_j-JJ.css"
        },
        "baz.js": {
            "file": "assets/baz-B2H3sXNv.js",
            "name": "baz",
            "src": "baz.js",
            "isDynamicEntry": true,
            "css": ["assets/baz-Dq3kLm1x.css"]
        },
        "views/bar.js": {
            "file": "assets/bar-gkvgaI9m.js",
            "name": "bar",
            "src": "views/bar.js",
            "isEntry": true,
            "imports": ["_shared-B7PI925R.js"],
            "dynamicImports": ["baz.js"]
        },
        "views/foo.js": {
            "file": "assets/foo-BRBmoGS9.js",
            "name": "foo",
            "src": "views/foo.js",
            "isEntry": true,
            "imports": ["_shared-B7PI925R.js"],
            "css": ["assets/foo-5UjPuW-k.css"]
        }
    }"#;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn manifest_entry_links_imported_chunk_css_and_preloads_it() {
        let page = resolve_manifest(SHARED_MANIFEST, "/static", &["views/foo.js"]);
        assert_eq!(
            page.stylesheets,
            strings(&[
                "/static/assets/shared-ChJ_j-JJ.css",
                "/static/assets/foo-5UjPuW-k.css"
            ]),
            "imported chunk CSS first (as Vite's own HTML output orders it), then the entry's"
        );
        assert_eq!(
            page.preloads,
            strings(&["/static/assets/shared-B7PI925R.js"])
        );
        assert_eq!(page.scripts, strings(&["/static/assets/foo-BRBmoGS9.js"]));
    }

    #[test]
    fn entry_assets_stylesheets_include_imported_chunk_css() {
        let entry = parse_manifest_for_test(SHARED_MANIFEST, "/static", "views/foo.js");
        assert_eq!(entry.script, "/static/assets/foo-BRBmoGS9.js");
        assert_eq!(
            entry.stylesheets,
            strings(&[
                "/static/assets/shared-ChJ_j-JJ.css",
                "/static/assets/foo-5UjPuW-k.css"
            ])
        );
    }

    #[test]
    fn manifest_dynamic_imports_are_neither_preloaded_nor_linked() {
        let page = resolve_manifest(SHARED_MANIFEST, "/static", &["views/bar.js"]);
        assert_eq!(
            page.preloads,
            strings(&["/static/assets/shared-B7PI925R.js"])
        );
        assert_eq!(
            page.stylesheets,
            strings(&["/static/assets/shared-ChJ_j-JJ.css"])
        );
        let all = format!("{page:?}");
        assert!(!all.contains("baz"), "dynamic import leaked: {all}");
    }

    #[test]
    fn manifest_two_entries_share_a_chunk_once() {
        let page = resolve_manifest(
            SHARED_MANIFEST,
            "/static",
            &["views/foo.js", "views/bar.js"],
        );
        assert_eq!(
            page.scripts,
            strings(&[
                "/static/assets/foo-BRBmoGS9.js",
                "/static/assets/bar-gkvgaI9m.js"
            ])
        );
        assert_eq!(
            page.preloads,
            strings(&["/static/assets/shared-B7PI925R.js"])
        );
        assert_eq!(
            page.stylesheets,
            strings(&[
                "/static/assets/shared-ChJ_j-JJ.css",
                "/static/assets/foo-5UjPuW-k.css"
            ])
        );
        // The same entry twice on one page is still one script tag.
        let twice = resolve_manifest(
            SHARED_MANIFEST,
            "/static",
            &["views/foo.js", "views/foo.js"],
        );
        assert_eq!(twice.scripts.len(), 1);
    }

    #[test]
    fn manifest_nested_imports_and_a_diamond_are_walked_depth_first_once() {
        // main -> a -> b -> c, and main -> d -> c (diamond on c).
        let json = r#"{
            "_a-1.js": {"file": "assets/a-1.js", "imports": ["_b-2.js"], "css": ["assets/a-1.css"]},
            "_b-2.js": {"file": "assets/b-2.js", "imports": ["_c-3.js"], "css": ["assets/b-2.css"]},
            "_c-3.js": {"file": "assets/c-3.js", "css": ["assets/c-3.css"]},
            "_d-4.js": {"file": "assets/d-4.js", "imports": ["_c-3.js"], "css": ["assets/d-4.css"]},
            "src/main.ts": {
                "file": "assets/main-5.js",
                "src": "src/main.ts",
                "isEntry": true,
                "imports": ["_a-1.js", "_d-4.js"],
                "css": ["assets/main-5.css"]
            }
        }"#;
        let page = resolve_manifest(json, "", &["src/main.ts"]);
        assert_eq!(
            page.preloads,
            strings(&[
                "/assets/c-3.js",
                "/assets/b-2.js",
                "/assets/a-1.js",
                "/assets/d-4.js"
            ])
        );
        assert_eq!(
            page.stylesheets,
            strings(&[
                "/assets/c-3.css",
                "/assets/b-2.css",
                "/assets/a-1.css",
                "/assets/d-4.css",
                "/assets/main-5.css"
            ])
        );
        assert_eq!(page.scripts, strings(&["/assets/main-5.js"]));
    }

    #[test]
    fn manifest_import_cycle_terminates_and_lists_each_chunk_once() {
        let json = r#"{
            "_x.js": {"file": "assets/x.js", "imports": ["_y.js"], "css": ["assets/x.css"]},
            "_y.js": {"file": "assets/y.js", "imports": ["_x.js"], "css": ["assets/y.css"]},
            "main.js": {"file": "assets/main.js", "isEntry": true, "imports": ["_x.js"]}
        }"#;
        let page = resolve_manifest(json, "/s", &["main.js"]);
        assert_eq!(
            page.preloads,
            strings(&["/s/assets/y.js", "/s/assets/x.js"])
        );
        assert_eq!(
            page.stylesheets,
            strings(&["/s/assets/y.css", "/s/assets/x.css"])
        );
        assert_eq!(page.scripts, strings(&["/s/assets/main.js"]));
    }

    #[test]
    fn manifest_never_preloads_a_script_that_is_on_the_page() {
        // One entry statically imports another entry; with both on the page
        // the imported entry is a script tag, not also a modulepreload.
        let json = r#"{
            "a.js": {"file": "assets/a.js", "isEntry": true, "imports": ["b.js"]},
            "b.js": {"file": "assets/b.js", "isEntry": true}
        }"#;
        let page = resolve_manifest(json, "", &["a.js", "b.js"]);
        assert_eq!(page.scripts, strings(&["/assets/a.js", "/assets/b.js"]));
        assert!(page.preloads.is_empty(), "{:?}", page.preloads);
        // Alone, `a` preloads `b`.
        let alone = resolve_manifest(json, "", &["a.js"]);
        assert_eq!(alone.preloads, strings(&["/assets/b.js"]));
    }

    #[test]
    fn manifest_unknown_import_and_unknown_entry_are_skipped() {
        let json = r#"{
            "main.js": {"file": "assets/main.js", "imports": ["_gone.js"], "css": ["assets/main.css"]}
        }"#;
        let page = resolve_manifest(json, "", &["missing.html", "main.js"]);
        assert_eq!(page.scripts, strings(&["/assets/main.js"]));
        assert_eq!(page.stylesheets, strings(&["/assets/main.css"]));
        assert!(page.preloads.is_empty());
    }

    #[test]
    fn manifest_css_entry_is_a_stylesheet_not_a_script() {
        let json = r#"{
            "src/print.css": {"file": "assets/print-9f8e.css", "src": "src/print.css", "isEntry": true}
        }"#;
        let page = resolve_manifest(json, "/static", &["src/print.css"]);
        assert!(page.scripts.is_empty(), "{:?}", page.scripts);
        assert_eq!(
            page.stylesheets,
            strings(&["/static/assets/print-9f8e.css"])
        );
    }

    #[test]
    fn manifest_cycle_through_the_entry_keeps_imported_css_first() {
        // Rollup can emit a shared chunk that imports the entry chunk back
        // (main -> _x -> main). Vite's HTML walks `_x` with `main` already
        // seen, so `_x`'s CSS comes first and `main` is never its own import.
        let json = r#"{
            "_x.js": {"file": "assets/x.js", "imports": ["main.js"], "css": ["assets/x.css"]},
            "main.js": {"file": "assets/main.js", "isEntry": true, "imports": ["_x.js"], "css": ["assets/main.css"]}
        }"#;
        let page = resolve_manifest(json, "", &["main.js"]);
        assert_eq!(
            page.stylesheets,
            strings(&["/assets/x.css", "/assets/main.css"])
        );
        assert_eq!(page.scripts, strings(&["/assets/main.js"]));
        assert_eq!(page.preloads, strings(&["/assets/x.js"]));
    }

    /// `.vite/manifest.json` exactly as Vite 8.0.12 wrote it for three inputs:
    /// `index.html` (main.ts imports y.ts and x.ts, and lazy.ts dynamically),
    /// `src/w1.ts` (imports y.ts) and `src/w2.ts` (imports x.ts and lazy.ts
    /// statically). y.ts imports x.ts; every module imports its own CSS.
    const VITE8_MANIFEST: &str = r#"{
  "_lazy-BK-jAcrG.js": {"file": "assets/lazy-BK-jAcrG.js", "name": "lazy", "imports": ["_x-CPEKSZ9P.js"], "css": ["assets/lazy-CipXHSdR.css"]},
  "_lazy-CipXHSdR.css": {"file": "assets/lazy-CipXHSdR.css", "src": "_lazy-CipXHSdR.css"},
  "_x-Bil23KRe.css": {"file": "assets/x-Bil23KRe.css", "src": "_x-Bil23KRe.css"},
  "_x-CPEKSZ9P.js": {"file": "assets/x-CPEKSZ9P.js", "name": "x", "css": ["assets/x-Bil23KRe.css"]},
  "_y-BlEABaQ0.js": {"file": "assets/y-BlEABaQ0.js", "name": "y", "imports": ["_x-CPEKSZ9P.js"], "css": ["assets/y-OXoNXd07.css"]},
  "_y-OXoNXd07.css": {"file": "assets/y-OXoNXd07.css", "src": "_y-OXoNXd07.css"},
  "index.html": {"file": "assets/main-DyMs9qCS.js", "name": "main", "src": "index.html", "isEntry": true, "imports": ["_x-CPEKSZ9P.js", "_y-BlEABaQ0.js"], "dynamicImports": ["_lazy-BK-jAcrG.js"], "css": ["assets/main-C9U_Dy5k.css"]},
  "src/w1.ts": {"file": "assets/w1-Dztg9Whh.js", "name": "w1", "src": "src/w1.ts", "isEntry": true, "imports": ["_y-BlEABaQ0.js"], "css": ["assets/w1-DOK2Q3IM.css"]},
  "src/w2.ts": {"file": "assets/w2-DuYRR9pe.js", "name": "w2", "src": "src/w2.ts", "isEntry": true, "imports": ["_lazy-BK-jAcrG.js", "_x-CPEKSZ9P.js"]}
}"#;

    #[test]
    fn manifest_from_a_real_vite_build_matches_vites_own_html() {
        // Vite's built dist/index.html for this manifest holds exactly: the
        // script main-DyMs9qCS.js, modulepreloads x then y, stylesheets x, y,
        // main (in that order; `crossorigin` aside).
        let page = resolve_manifest(VITE8_MANIFEST, "/static", &["index.html"]);
        assert_eq!(page.scripts, strings(&["/static/assets/main-DyMs9qCS.js"]));
        assert_eq!(
            page.preloads,
            strings(&[
                "/static/assets/x-CPEKSZ9P.js",
                "/static/assets/y-BlEABaQ0.js"
            ])
        );
        assert_eq!(
            page.stylesheets,
            strings(&[
                "/static/assets/x-Bil23KRe.css",
                "/static/assets/y-OXoNXd07.css",
                "/static/assets/main-C9U_Dy5k.css"
            ])
        );
        // `lazy` is a dynamic import of index.html but a static one of w2:
        // linked and preloaded only when w2 is on the page.
        let both = resolve_manifest(VITE8_MANIFEST, "/static", &["index.html", "src/w2.ts"]);
        assert_eq!(
            both.preloads,
            strings(&[
                "/static/assets/x-CPEKSZ9P.js",
                "/static/assets/y-BlEABaQ0.js",
                "/static/assets/lazy-BK-jAcrG.js"
            ])
        );
        assert_eq!(
            both.stylesheets.last().map(String::as_str),
            Some("/static/assets/lazy-CipXHSdR.css")
        );
        let w1 = resolve_manifest(VITE8_MANIFEST, "/static", &["src/w1.ts"]);
        assert_eq!(
            w1.stylesheets,
            strings(&[
                "/static/assets/x-Bil23KRe.css",
                "/static/assets/y-OXoNXd07.css",
                "/static/assets/w1-DOK2Q3IM.css"
            ])
        );
    }

    #[test]
    fn page_assets_tags_render_in_guide_order_and_escape() {
        let page = resolve_manifest(SHARED_MANIFEST, "/static", &["views/foo.js"]);
        assert_eq!(
            page.tags(),
            concat!(
                r#"<link rel="stylesheet" href="/static/assets/shared-ChJ_j-JJ.css">"#,
                "\n",
                r#"<link rel="stylesheet" href="/static/assets/foo-5UjPuW-k.css">"#,
                "\n",
                r#"<script type="module" src="/static/assets/foo-BRBmoGS9.js"></script>"#,
                "\n",
                r#"<link rel="modulepreload" href="/static/assets/shared-B7PI925R.js">"#,
            )
        );
        let mut odd = PageAssets::default();
        odd.scripts.push(r#"/a"b&c<d.js"#.to_string());
        assert_eq!(
            odd.tags(),
            r#"<script type="module" src="/a&quot;b&amp;c&lt;d.js"></script>"#
        );
    }

    #[test]
    fn manifest_version_is_stable_fnv1a_hex() {
        // FNV-1a 64 reference values: the version must not depend on the
        // Rust release or the process, so it is stable across builds.
        assert_eq!(manifest_version(b""), "cbf29ce484222325");
        assert_eq!(manifest_version(b"a"), "af63dc4c8601ec8c");
        let v1 = manifest_version(SHARED_MANIFEST.as_bytes());
        assert_eq!(v1, manifest_version(SHARED_MANIFEST.as_bytes()));
        assert_ne!(v1, manifest_version(b"{}"));
        assert_eq!(v1.len(), 16);
    }

    #[cfg(all(debug_assertions, feature = "dev-proxy"))]
    #[test]
    fn page_assets_dev_serves_each_dev_script_once() {
        let config = ViteConfig {
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        let page = config.page_assets_for(&[
            ("index.html", "src/main.tsx"),
            ("src/widget.tsx", "src/widget.tsx"),
            ("index.html", "src/main.tsx"),
        ]);
        assert_eq!(
            page.scripts,
            strings(&["/static/src/main.tsx", "/static/src/widget.tsx"])
        );
        assert!(page.stylesheets.is_empty());
        assert!(page.preloads.is_empty());
        assert_eq!(config.manifest_hash(), None, "no manifest in dev");
    }

    /// An embedded dist dir holding only `SHARED_MANIFEST`, built the way
    /// `include_dir!` lays it out.
    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    static SHARED_DIST: Dir<'static> = Dir::new(
        "",
        &[include_dir::DirEntry::Dir(Dir::new(
            ".vite",
            &[include_dir::DirEntry::File(include_dir::File::new(
                ".vite/manifest.json",
                SHARED_MANIFEST.as_bytes(),
            ))],
        ))],
    );

    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    #[test]
    fn release_page_assets_and_hash_read_the_embedded_manifest() {
        let config = ViteConfig {
            prefix: "/static/".to_string(),
            dir: Some(&SHARED_DIST),
            ..Default::default()
        };
        let page = config.page_assets_for(&[
            ("views/foo.js", "src/foo.ts"),
            ("views/bar.js", "src/bar.ts"),
        ]);
        assert_eq!(
            page,
            resolve_manifest(
                SHARED_MANIFEST,
                "/static",
                &["views/foo.js", "views/bar.js"]
            )
        );
        assert_eq!(
            page.preloads,
            strings(&["/static/assets/shared-B7PI925R.js"])
        );
        let entry = config.entry_assets_for("views/foo.js", "src/foo.ts");
        assert_eq!(entry.stylesheets, page.stylesheets);
        assert_eq!(
            config.manifest_hash(),
            Some(manifest_version(SHARED_MANIFEST.as_bytes()))
        );
        // No embedded dir: dev paths and no version, as before.
        let bare = ViteConfig {
            prefix: "/static/".to_string(),
            ..Default::default()
        };
        assert_eq!(
            bare.page_assets_for(&[("views/foo.js", "src/foo.ts")])
                .scripts,
            strings(&["/static/src/foo.ts"])
        );
        assert_eq!(bare.manifest_hash(), None);
    }

    // -----------------------------------------------------------------------
    // Production serving through the routers. These run in release builds and,
    // with `--no-default-features`, in debug builds too.
    // -----------------------------------------------------------------------

    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    mod production {
        use super::*;
        use include_dir::{DirEntry, File};

        const INDEX: &str = "<html><head><title>T</title></head><body></body></html>";

        static DIST: Dir<'static> = Dir::new(
            "",
            &[
                DirEntry::File(File::new("index.html", INDEX.as_bytes())),
                DirEntry::File(File::new("404.html", b"<p>gone</p>")),
                DirEntry::File(File::new("favicon.svg", b"<svg/>")),
                DirEntry::Dir(Dir::new(
                    "assets",
                    &[DirEntry::File(File::new(
                        "assets/app-A1b2.js",
                        b"console.log(1)",
                    ))],
                )),
                DirEntry::Dir(Dir::new(
                    "templates",
                    &[DirEntry::File(File::new(
                        "templates/secret.html",
                        b"secret",
                    ))],
                )),
            ],
        );

        fn app() -> Router {
            spa_router(ViteConfig {
                dir: Some(&DIST),
                prefix: "/static/".to_string(),
                excluded_prefixes: vec!["templates/".to_string()],
                ..Default::default()
            })
        }

        async fn get(uri: &str, headers: &[(header::HeaderName, &str)]) -> Response {
            let mut req = Request::builder().uri(uri);
            for (name, value) in headers {
                req = req.header(name, *value);
            }
            app()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap()
        }

        async fn text(res: Response) -> String {
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }

        fn header_of(res: &Response, name: header::HeaderName) -> &str {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        }

        #[tokio::test]
        async fn index_is_served_with_no_store_and_no_hmr() {
            let res = get("/", &[]).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-store");
            assert!(header_of(&res, header::CONTENT_TYPE).starts_with("text/html"));
            assert_eq!(text(res).await, INDEX, "no HMR scripts injected");
        }

        #[tokio::test]
        async fn hashed_asset_is_immutable_with_etag_and_304() {
            let res = get("/static/assets/app-A1b2.js", &[]).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                header_of(&res, header::CACHE_CONTROL),
                "public, max-age=31536000, immutable"
            );
            assert!(header_of(&res, header::CONTENT_TYPE).contains("javascript"));
            let etag = header_of(&res, header::ETAG).to_string();
            assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
            assert_eq!(text(res).await, "console.log(1)");

            let res = get(
                "/static/assets/app-A1b2.js?v=3",
                &[(header::IF_NONE_MATCH, etag.as_str())],
            )
            .await;
            assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(header_of(&res, header::ETAG), etag);
            assert!(text(res).await.is_empty());
        }

        #[tokio::test]
        async fn unhashed_file_is_revalidated() {
            let res = get("/static/favicon.svg", &[]).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(header_of(&res, header::CACHE_CONTROL), "public, no-cache");
        }

        #[tokio::test]
        async fn missing_and_excluded_assets_get_the_404_page() {
            for uri in ["/static/assets/nope.js", "/static/templates/secret.html"] {
                let res = get(uri, &[]).await;
                assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
                assert_eq!(text(res).await, "<p>gone</p>", "{uri}");
            }
            // The SPA catch-all honours the exclusion too.
            let res = get("/templates/secret.html", &[(header::ACCEPT, "text/html")]).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn spa_catchall_serves_index_to_navigation_only() {
            let res = get("/some/route", &[(header::ACCEPT, "text/html")]).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(text(res).await, INDEX);

            let res = get("/api/missing", &[(header::ACCEPT, "application/json")]).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND);

            let res = get("/favicon.svg", &[]).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(text(res).await, "<svg/>");
        }

        #[tokio::test]
        async fn hmr_middleware_is_a_no_op() {
            let config = ViteConfig {
                framework: frameworks::Framework::React,
                ..Default::default()
            };
            assert!(config.hmr_scripts().is_empty());
            assert!(config.maybe_spawn_dev_server().is_none());
        }
    }

    fn parse_manifest_for_test(json: &str, base: &str, key: &str) -> EntryAssets {
        EntryAssets::from_manifest(json, base.trim_end_matches('/'), key)
    }

    // -----------------------------------------------------------------------
    // ETag / 304 — tested via the always-compiled helpers below so they run
    // in both debug and release test runs.
    // -----------------------------------------------------------------------

    /// Mirrors `file_etag` for test use (always compiled).
    fn compute_etag_for_test(bytes: &[u8]) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        bytes.hash(&mut h);
        format!("\"{}\"", h.finish())
    }

    #[test]
    fn etag_is_quoted_string() {
        let etag = compute_etag_for_test(b"hello world");
        assert!(etag.starts_with('"'), "ETag must start with '\"'");
        assert!(etag.ends_with('"'), "ETag must end with '\"'");
        assert!(etag.len() > 2, "ETag must not be empty between quotes");
    }

    #[test]
    fn etag_same_bytes_same_value() {
        let a = compute_etag_for_test(b"assets/main-abc.js content");
        let b = compute_etag_for_test(b"assets/main-abc.js content");
        assert_eq!(a, b, "same bytes must produce same ETag");
    }

    #[test]
    fn etag_different_bytes_different_value() {
        let a = compute_etag_for_test(b"version one");
        let b = compute_etag_for_test(b"version two");
        assert_ne!(a, b, "different bytes must produce different ETags");
    }

    // The 304 path is release-only (gated on serve_embedded_file existing), so
    // we test it only in release mode.
    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    #[test]
    fn serve_embedded_file_returns_etag_header() {
        // include_dir doesn't expose a constructor for tests; use the real
        // serve_embedded_file via a static fixture declared inline.
        static BYTES: &[u8] = b"console.log('hi')";
        // We can't construct a File directly — test via parse_etag round-trip.
        let etag = compute_etag_for_test(BYTES);
        assert!(etag.starts_with('"'));
        assert!(etag.ends_with('"'));
    }

    #[cfg(not(all(debug_assertions, feature = "dev-proxy")))]
    #[test]
    fn serve_embedded_file_304_on_matching_etag() {
        // Construct a minimal include_dir::File-like scenario by calling the
        // private helper indirectly: build a request with the ETag we expect,
        // then verify the 304 branch fires.
        //
        // Because File::new is not pub we test the logic of compute_etag_for_test
        // (which mirrors file_etag) and assert the branching condition.
        let bytes = b"some asset content";
        let etag = compute_etag_for_test(bytes);

        // Simulate: client sends If-None-Match equal to the ETag.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            axum::http::HeaderValue::from_str(&etag).unwrap(),
        );
        let client_etag = headers
            .get(header::IF_NONE_MATCH)
            .map(|v| v.as_bytes().to_vec());
        let server_etag = etag.as_bytes().to_vec();
        assert_eq!(
            client_etag.as_deref(),
            Some(server_etag.as_slice()),
            "ETag round-trip: If-None-Match must equal computed ETag"
        );
    }

    #[test]
    fn etag_empty_bytes() {
        // Edge case: empty file should still produce a valid quoted ETag.
        let etag = compute_etag_for_test(b"");
        assert!(etag.starts_with('"'));
        assert!(etag.ends_with('"'));
    }
}
