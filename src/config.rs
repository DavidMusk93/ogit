//! Daemon configuration, entirely from environment variables.

use std::env;
use std::path::PathBuf;

pub struct Config {
    /// OGIT_HOST (default 127.0.0.1).
    pub host: String,
    /// OGIT_PORT (default 8783).
    pub port: u16,
    /// OGIT_BASE_PATH (default "/ogit"; "" mounts at root). Normalized:
    /// leading '/', no trailing '/'.
    pub base_path: String,
    /// Ogits own user-facing token: required for all writes and private reads.
    /// OGIT_TOKEN, falling back to OSTORE_TOKEN.
    pub token: String,
    /// OSTORE_URL (default http://127.0.0.1:8781).
    pub ostore_url: String,
    /// OSTORE_TOKEN (required): token ogit uses server-side against ostore.
    /// A scoped rw token limited to the git prefix is strongly recommended.
    pub ostore_token: String,
    /// OSTORE_PREFIX (default "git"): prefix inside the ostore root under
    /// which `<name>.git/` bare repos and `<name>.meta.json` files live.
    pub ostore_prefix: String,
    /// OGIT_CACHE (default `<cwd>/cache` in dev, set explicitly in prod):
    /// local materialized bare repos + manifests + temp CGI/work dirs.
    pub cache_root: PathBuf,
    /// GIT_BIN (default "git").
    pub git_bin: String,
    /// OGIT_IMPORT_ALLOW_PRIVATE=1 permits importing from private/loopback
    /// hosts (tests, LAN mirrors). Default: block private-range hosts.
    pub import_allow_private: bool,
    /// Default author identity for web-upload commits when the form omits it.
    pub upload_author_name: String,
    pub upload_author_email: String,
    /// Server-side TOTP secret file (0600). Never served over HTTP;
    /// enroll/rotate with `ogit otp init|show` on the server.
    pub totp_secret_file: PathBuf,
    /// Post-push auto-gc runs only when the local bare repo is at most this
    /// many bytes (OGIT_AUTO_GC_MAX_BYTES, default 512 MiB). Above it, ogit
    /// runs the cheap `git prune-packed` instead: the pack pushed by
    /// receive-pack syncs incrementally instead of being re-packed and
    /// re-uploaded whole on every push. Manual gc stays in the UI/API.
    pub auto_gc_max_bytes: u64,
    /// OGIT_DISABLE_STATIC_TOKEN=1 rejects the static OGIT_TOKEN entirely;
    /// OTP-issued sessions are then the only client credential.
    pub disable_static_token: bool,
    /// OGIT_ACCEPT_SHALLOW_PUSH (default 1): allow `git receive-pack` to
    /// accept a push from a shallow client. Rejecting it does not protect the
    /// data (the client has no more history to send) — it only throws away the
    /// uploaded pack and fails every affected ref. With this on, the mirror
    /// records the cut points in its own `shallow` file and reports
    /// `shallow: true` in /api/repos/{name}/health plus push metrics.
    pub accept_shallow_push: bool,
    /// OGIT_DENY_NON_FAST_FORWARD (default 0): set
    /// `receive.denyNonFastForwards` so a force push is refused server-side.
    pub deny_non_fast_forward: bool,
}

/// Default TOTP secret location: $OGIT_TOTP_SECRET_FILE, else
/// `<cache_root>/../totp.secret` (falling back to cache_root itself).
pub fn default_totp_path(cache_root: &std::path::Path) -> PathBuf {
    if let Ok(v) = env::var("OGIT_TOTP_SECRET_FILE") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    match cache_root.parent() {
        Some(parent) if !parent.as_os_str().is_empty() && parent != std::path::Path::new("/") => {
            parent.join("totp.secret")
        }
        _ => cache_root.join("totp.secret"),
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let ostore_token = env_nonempty("OSTORE_TOKEN")
            .ok_or_else(|| "OSTORE_TOKEN is required (ogit's server-side credential for ostore; a scoped rw token for the git prefix is recommended)".to_string())?;
        let token = env_nonempty("OGIT_TOKEN").unwrap_or_else(|| ostore_token.clone());
        let host = env::var("OGIT_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        let port = match env::var("OGIT_PORT") {
            Ok(p) => p
                .parse::<u16>()
                .map_err(|_| format!("OGIT_PORT is not a valid port: {p}"))?,
            Err(_) => 8783,
        };
        let raw_base = env::var("OGIT_BASE_PATH").unwrap_or_else(|_| "/ogit".to_string());
        let trimmed = raw_base.trim().trim_end_matches('/');
        let base_path = if trimmed.is_empty() || trimmed == "/" {
            String::new()
        } else if let Some(stripped) = trimmed.strip_prefix('/') {
            format!("/{stripped}")
        } else {
            format!("/{trimmed}")
        };
        let ostore_url = env_nonempty("OSTORE_URL")
            .unwrap_or_else(|| "http://127.0.0.1:8781".to_string())
            .trim_end_matches('/')
            .to_string();
        let ostore_prefix = env_nonempty("OSTORE_PREFIX")
            .unwrap_or_else(|| "git".to_string())
            .trim_matches('/')
            .to_string();
        if ostore_prefix.is_empty() {
            return Err("OSTORE_PREFIX must not be empty".to_string());
        }
        let cache_root = match env_nonempty("OGIT_CACHE") {
            Some(p) => PathBuf::from(p),
            None => std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join("cache"),
        };
        let totp_secret_file = default_totp_path(&cache_root);
        let auto_gc_max_bytes = match env::var("OGIT_AUTO_GC_MAX_BYTES") {
            Ok(v) => v
                .parse::<u64>()
                .map_err(|_| format!("OGIT_AUTO_GC_MAX_BYTES is not a valid byte count: {v}"))?,
            Err(_) => 512 * 1024 * 1024,
        };
        let disable_static_token = matches!(
            env::var("OGIT_DISABLE_STATIC_TOKEN").as_deref(),
            Ok("1") | Ok("true")
        );
        let accept_shallow_push = !matches!(
            env::var("OGIT_ACCEPT_SHALLOW_PUSH").as_deref(),
            Ok("0") | Ok("false") | Ok("no")
        );
        let deny_non_fast_forward = matches!(
            env::var("OGIT_DENY_NON_FAST_FORWARD").as_deref(),
            Ok("1") | Ok("true")
        );
        Ok(Self {
            host,
            port,
            base_path,
            token,
            ostore_url,
            ostore_token,
            ostore_prefix,
            cache_root,
            git_bin: env_nonempty("GIT_BIN").unwrap_or_else(|| "git".to_string()),
            import_allow_private: matches!(
                env::var("OGIT_IMPORT_ALLOW_PRIVATE").as_deref(),
                Ok("1") | Ok("true")
            ),
            upload_author_name: env_nonempty("OGIT_UPLOAD_AUTHOR_NAME")
                .unwrap_or_else(|| "ogit web upload".to_string()),
            upload_author_email: env_nonempty("OGIT_UPLOAD_AUTHOR_EMAIL")
                .unwrap_or_else(|| "upload@ogit.local".to_string()),
            totp_secret_file,
            auto_gc_max_bytes,
            disable_static_token,
            accept_shallow_push,
            deny_non_fast_forward,
        })
    }
}
