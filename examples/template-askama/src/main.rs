//! template-askama example: Axum + Askama templates + axum-vite.
//!
//! Demonstrates **Option B**: your template engine owns `index.html`.
//! axum-vite handles:
//!   - **Dev**: proxying `/static/…` to the Vite dev server + HMR preamble via `hmr_scripts()`.
//!   - **Prod**: serving embedded, content-hashed assets directly from the binary.
//!
//! **Production JS/CSS paths** come from `dist/.vite/manifest.json`, read via
//! `config.page_assets()` — no runtime file I/O, the JSON is embedded in the binary.
//! The result lists every stylesheet (the entry's and those of the chunks it
//! imports), the entry script, and a `modulepreload` for each imported chunk.
//!
//! This example also shows the **multi-entry (MPA) pattern**: the `/dashboard` page
//! also loads a separate `src/widget.tsx` entry that is never downloaded by visitors
//! to other pages. Both entries are resolved together, so the chunk they share
//! (React) is preloaded once:
//! ```
//! config.page_assets_for(&[("index.html", "src/main.tsx"), ("src/widget.tsx", "src/widget.tsx")])
//! ```
//! Each pair is `(manifest key, dev script)`. In dev the manifest key is ignored
//! and the dev script is served directly by Vite.
//!
//! ```sh
//! # Terminal 1 — Vite dev server
//! cd examples/template-askama/frontend && npm install && npm run dev
//!
//! # Terminal 2 — Axum server (proxies /static/… to Vite)
//! cargo run -p template-askama
//! ```
//!
//! Release build:
//! ```sh
//! cd examples/template-askama/frontend && npm run build && cd ../../..
//! cargo build --release -p template-askama
//! ./target/release/template-askama
//! ```

use std::sync::Arc;

use askama::Template;
use axum::{Router, extract::State, response::Html, routing::get};
use axum_vite::{PageAssets, ViteConfig, frameworks::Framework, router as asset_router};
use tokio::net::TcpListener;

// ── App state ────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct AppState {
    vite: Arc<ViteConfig>,
    /// Resolved once at startup: hashed paths in prod, source paths in dev.
    page: PageAssets,
    /// The main entry plus the `src/widget.tsx` entry, for /dashboard only.
    /// Dev:  `/static/src/main.tsx`, `/static/src/widget.tsx`
    /// Prod: content-hashed paths from the manifest, shared chunks once.
    dashboard: PageAssets,
}

// ── Templates ────────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "home.html")]
struct IndexPage {
    hmr_scripts: String,
    page: PageAssets,
}

#[derive(Template)]
#[template(path = "about.html")]
struct AboutPage {
    hmr_scripts: String,
    page: PageAssets,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardPage {
    hmr_scripts: String,
    page: PageAssets,
}

// ── Handlers ─────────────────────────────────────────────────────────────────

async fn index(State(state): State<AppState>) -> Html<String> {
    Html(
        IndexPage {
            hmr_scripts: state.vite.hmr_scripts(),
            page: state.page.clone(),
        }
        .render()
        .unwrap(),
    )
}

async fn about(State(state): State<AppState>) -> Html<String> {
    Html(
        AboutPage {
            hmr_scripts: state.vite.hmr_scripts(),
            page: state.page.clone(),
        }
        .render()
        .unwrap(),
    )
}

async fn dashboard(State(state): State<AppState>) -> Html<String> {
    Html(
        DashboardPage {
            hmr_scripts: state.vite.hmr_scripts(),
            page: state.dashboard.clone(),
        }
        .render()
        .unwrap(),
    )
}

// ── Main ─────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    env_logger::init();

    let config = ViteConfig {
        framework: Framework::React,
        ..ViteConfig::from_env(axum_vite::embedded_dir!(
            "$CARGO_MANIFEST_DIR/frontend/dist"
        ))
    };

    // Optional: automatically start the Vite dev server (dev mode only).
    // The handle must be kept alive — dropping it kills the child process.
    let _dev_server = config.maybe_spawn_dev_server();

    let page = config.page_assets();
    // Secondary entry: loaded only on /dashboard, next to the main one. In dev,
    // Vite serves src/widget.tsx directly. In production, the manifest key
    // "src/widget.tsx" resolves to the content-hashed chunk produced by the
    // separate Rollup input; the chunk both entries import is listed once.
    let dashboard_page = config.page_assets_for(&[
        (config.manifest_key.as_str(), config.dev_script.as_str()),
        ("src/widget.tsx", "src/widget.tsx"),
    ]);
    let config = Arc::new(config);

    let static_prefix = format!("/{}", config.prefix.trim_matches('/'));

    let app = Router::new()
        .route("/", get(index))
        .route("/about", get(about))
        .route("/dashboard", get(dashboard))
        // Serve static assets: proxied to Vite in dev, embedded in production.
        .nest(&static_prefix, asset_router((*config).clone()))
        .with_state(AppState {
            vite: config,
            page,
            dashboard: dashboard_page,
        });

    let addr = "127.0.0.1:3000";
    let listener = TcpListener::bind(addr).await.unwrap();
    log::info!("listening on http://{addr}");
    axum::serve(listener, app).await.unwrap();
}
