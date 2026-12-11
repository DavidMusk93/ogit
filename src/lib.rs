//! ogit — Git hosting over ostore.
//!
//! Bare repositories are stored as ostore objects (`<prefix>/<name>.git/**`)
//! with per-repo metadata in `<prefix>/<name>.meta.json`. ogit materializes
//! each repo into a local bare working copy (per-repo lock + checksum
//! manifest), serves Git Smart HTTP through the official `git http-backend`,
//! and syncs changes back to ostore — objects first, refs next, HEAD last,
//! and for pushes before the response is sent.

pub mod config;
pub mod error;
pub mod gitx;
pub mod routes;
pub mod store;
pub mod sync;
pub mod ui;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{any, get, post};
use tokio::sync::{Mutex, RwLock};

use config::Config;
use store::Store;
use sync::Syncer;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub sync: Arc<Syncer>,
    pub locks: Arc<RwLock<HashMap<String, Arc<Mutex<()>>>>>,
    pub started: Instant,
}

pub fn build_router(state: AppState) -> Router {
    let inner = Router::new()
        .route("/healthz", get(routes::healthz))
        .route("/api/whoami", get(routes::whoami))
        .route("/api/help", get(routes::help))
        .route(
            "/api/repos",
            get(routes::list_repos).post(routes::create_repo),
        )
        .route("/api/import", post(routes::import_repo))
        .route(
            "/api/repos/{name}",
            get(routes::get_repo)
                .patch(routes::patch_repo)
                .delete(routes::delete_repo),
        )
        .route("/api/repos/{name}/rename", post(routes::rename_repo))
        .route("/api/repos/{name}/tree", get(routes::tree))
        .route("/api/repos/{name}/blob", get(routes::blob))
        .route("/api/repos/{name}/raw", get(routes::raw))
        .route("/api/repos/{name}/commits", get(routes::commits))
        .route("/api/repos/{name}/commits/{sha}", get(routes::commit_detail))
        .route("/api/repos/{name}/branches", get(routes::branches))
        .route("/api/repos/{name}/gc", post(routes::gc_repo))
        .route(
            "/api/repos/{name}/upload",
            post(routes::upload_commit).layer(DefaultBodyLimit::disable()),
        )
        .route("/", get(ui::handler))
        .route("/{*rest}", any(routes::fallback))
        .with_state(state.clone());

    let base = state.cfg.base_path.clone();
    if base.is_empty() {
        inner
    } else {
        // Note: nest() registers inner "/" at the bare prefix (/git) but
        // not /git/ itself, so register the trailing-slash form explicitly.
        Router::new()
            .route(&format!("{base}/"), get(ui::handler))
            .nest(&base, inner)
    }
}

pub fn make_state(cfg: Config) -> AppState {
    let store = Store::new(cfg.ostore_url.clone(), cfg.ostore_token.clone());
    let cache_root: PathBuf = cfg.cache_root.clone();
    let sync = Arc::new(Syncer {
        store: store.clone(),
        prefix: cfg.ostore_prefix.clone(),
        cache_root,
    });
    AppState {
        cfg: Arc::new(cfg),
        store,
        sync,
        locks: Arc::new(RwLock::new(HashMap::new())),
        started: Instant::now(),
    }
}
