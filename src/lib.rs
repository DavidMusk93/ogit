//! ogit — Git hosting over ostore.
//!
//! Bare repositories are stored as ostore objects (`<prefix>/<name>.git/**`)
//! with per-repo metadata in `<prefix>/<name>.meta.json`. ogit materializes
//! each repo into a local bare working copy (per-repo lock + checksum
//! manifest), serves Git Smart HTTP through the official `git http-backend`,
//! and syncs changes back to ostore — objects first, refs next, HEAD last,
//! and for pushes before the response is sent.

pub mod auth_otp;
pub mod config;
pub mod error;
pub mod gitx;
pub mod intel;
pub mod inverted_index;
pub mod lfs;
pub mod metrics;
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
use axum::routing::{any, delete, get, post, put};
use tokio::sync::{Mutex, RwLock};

use auth_otp::OtpAuth;
use config::Config;
use metrics::Metrics;
use store::Store;
use sync::Syncer;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub sync: Arc<Syncer>,
    pub locks: Arc<RwLock<HashMap<String, Arc<Mutex<()>>>>>,
    pub auth: Arc<OtpAuth>,
    pub metrics: Arc<Metrics>,
    pub started: Instant,
}

async fn security_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.entry(axum::http::header::HeaderName::from_static("x-content-type-options"))
        .or_insert_with(|| axum::http::HeaderValue::from_static("nosniff"));
    h.entry(axum::http::header::HeaderName::from_static("referrer-policy"))
        .or_insert_with(|| axum::http::HeaderValue::from_static("no-referrer"));
    h.entry(axum::http::header::HeaderName::from_static("x-frame-options"))
        .or_insert_with(|| axum::http::HeaderValue::from_static("DENY"));
    h.entry(axum::http::header::HeaderName::from_static("content-security-policy"))
        .or_insert_with(|| axum::http::HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'",
        ));
    resp
}

/// Count every HTTP request (and 5xx) for /metrics. Cheap on purpose: two
/// relaxed atomics per request, no per-route cardinality.
async fn count_requests(
    axum::extract::State(st): axum::extract::State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use std::sync::atomic::Ordering;
    st.metrics.http_requests.fetch_add(1, Ordering::Relaxed);
    let resp = next.run(req).await;
    if resp.status().is_server_error() {
        st.metrics.http_errors.fetch_add(1, Ordering::Relaxed);
    }
    resp
}

pub fn build_router(state: AppState) -> Router {
    let inner = Router::new()
        .route("/healthz", get(routes::healthz))
        .route("/metrics", get(routes::metrics_prometheus))
        .route("/api/metrics", get(routes::metrics_json))
        .route("/api/metrics/pushes", get(routes::metrics_pushes))
        .route("/api/auth/login", post(routes::auth_login))
        .route("/api/auth/logout", post(routes::auth_logout))
        .route("/api/auth/verify", get(routes::auth_verify))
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
        .route(
            "/api/repos/{name}/branches",
            get(routes::branches).post(routes::create_branch),
        )
        .route("/api/repos/{name}/branches/{*branch}", delete(routes::delete_branch))
        .route("/api/repos/{name}/tags", post(routes::create_tag))
        .route("/api/repos/{name}/tags/{*tag}", delete(routes::delete_tag))
        .route(
            "/api/repos/{name}/contents",
            put(routes::put_contents).delete(routes::delete_contents),
        )
        .route("/api/repos/{name}/merge", post(routes::merge_branch))
        .route("/api/repos/{name}/blame", get(routes::blame))
        .route("/api/repos/{name}/compare", get(routes::compare))
        .route("/api/repos/{name}/resolve", get(routes::resolve_rev))
        .route("/api/repos/{name}/files", get(routes::files_list))
        .route("/api/repos/{name}/archive", get(routes::archive))
        .route("/api/repos/{name}/search", get(routes::search_code))
        .route("/api/repos/{name}/stats", get(routes::stats))
        .route("/api/repos/{name}/symbols", get(routes::symbols))
        .route("/api/repos/{name}/outline", get(routes::outline))
        .route("/api/repos/{name}/definition", get(routes::definition))
        .route("/api/repos/{name}/references", get(routes::references))
        .route("/api/repos/{name}/deps", get(routes::deps))
        .route("/api/repos/{name}/graph", get(routes::graph))
        .route("/api/repos/{name}/related", get(routes::related))
        .route("/api/repos/{name}/health", get(routes::repo_health))
        .route("/api/repos/{name}/gc", post(routes::gc_repo))
        .route(
            "/api/repos/{name}/upload",
            post(routes::upload_commit).layer(DefaultBodyLimit::disable()),
        )
        .route("/", get(ui::handler))
        .route("/{*rest}", any(routes::fallback))
        .with_state(state.clone());

    let inner = inner.layer(axum::middleware::from_fn(security_headers));
    let inner = inner.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        count_requests,
    ));

    let base = state.cfg.base_path.clone();
    if base.is_empty() {
        inner
    } else {
        // Note: nest() registers inner "/" at the bare prefix (/git) but
        // not the bare prefix itself, so register the trailing-slash form.
        Router::new()
            .route(&format!("{base}/"), get(ui::handler))
            .nest(&base, inner)
    }
}

pub fn make_state(cfg: Config) -> Result<AppState, String> {
    let store = Store::new(cfg.ostore_url.clone(), cfg.ostore_token.clone());
    let cache_root: PathBuf = cfg.cache_root.clone();
    let sync = Arc::new(Syncer {
        store: store.clone(),
        prefix: cfg.ostore_prefix.clone(),
        cache_root,
    });
    let sessions_path = cfg
        .totp_secret_file
        .parent()
        .map(|d| d.join("sessions.json"))
        .unwrap_or_else(|| PathBuf::from("sessions.json"));
    let auth = Arc::new(OtpAuth::load(&cfg.totp_secret_file, &sessions_path)?);
    Ok(AppState {
        cfg: Arc::new(cfg),
        store,
        sync,
        locks: Arc::new(RwLock::new(HashMap::new())),
        auth,
        metrics: Arc::new(Metrics::new()),
        started: Instant::now(),
    })
}
