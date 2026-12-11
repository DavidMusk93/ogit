//! Push/pull telemetry: cheap atomic counters for Prometheus scraping plus a
//! bounded ring buffer of per-event records for post-hoc analysis.
//!
//! Why this exists: without server-side numbers a failing push is invisible —
//! the client uploads a multi-hundred-MB pack, the server rejects one ref, and
//! nobody can tell *why* without re-running the whole transfer. Every push now
//! records: protocol version, client git version, bytes accepted, how many
//! `shallow` boundary lines the client declared, per-ref outcome + reject
//! reason, and the time split between sync-in / receive-pack / gc / sync-out.
//!
//! Nothing here is authoritative state; it is in-process and resets on restart
//! (uptime is exported so scrape gaps are obvious).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::json;

/// One ref update as reported by `git receive-pack` on the push report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefUpdate {
    pub r#ref: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A single git-receive-pack (push) request, fully accounted.
#[derive(Debug, Clone, Serialize)]
pub struct PushEvent {
    pub ts: String,
    pub repo: String,
    /// `git/2.20.1` parsed from User-Agent, or "unknown".
    pub client: String,
    /// `Git-Protocol` header (e.g. "version=2"), or "v0".
    pub protocol: String,
    /// Content-Length announced by the client, if any.
    pub content_length: Option<u64>,
    /// Bytes actually streamed into receive-pack.
    pub bytes_in: u64,
    /// Number of `shallow <oid>` boundary lines declared by the client.
    /// >0 means the client's history is incomplete (shallow clone).
    pub shallow_lines: u64,
    /// `unpack ok` from the report.
    pub unpack_ok: bool,
    pub refs: Vec<RefUpdate>,
    pub updated: u64,
    pub rejected: u64,
    pub status: u16,
    /// Wall time of the whole request, ms.
    pub ms_total: u64,
    pub ms_sync_in: u64,
    pub ms_backend: u64,
    pub ms_gc: u64,
    pub ms_sync_out: u64,
    pub gc_skipped: bool,
    /// Bare repo size after the push, bytes.
    pub repo_bytes: u64,
}

/// A single clone/fetch (upload-pack) request.
#[derive(Debug, Clone, Serialize)]
pub struct FetchEvent {
    pub ts: String,
    pub repo: String,
    pub client: String,
    pub protocol: String,
    pub service: String,
    pub status: u16,
    pub ms_total: u64,
    pub ms_sync_in: u64,
    pub ms_backend: u64,
}

const RING_CAP: usize = 512;

pub struct Metrics {
    started: Instant,
    // transport
    pub http_requests: AtomicU64,
    pub http_errors: AtomicU64,
    pub bytes_in: AtomicU64,
    // git
    pub git_receives: AtomicU64,
    pub git_uploads: AtomicU64,
    pub push_ok: AtomicU64,
    pub push_failed: AtomicU64,
    pub push_bytes: AtomicU64,
    pub push_ms: AtomicU64,
    pub sync_in_ms: AtomicU64,
    pub sync_out_ms: AtomicU64,
    pub gc_ms: AtomicU64,
    pub refs_updated: AtomicU64,
    pub refs_rejected: AtomicU64,
    pub shallow_push: AtomicU64,
    pub shallow_lines: AtomicU64,
    pub gc_skipped: AtomicU64,
    // lfs
    pub lfs_batch_upload: AtomicU64,
    pub lfs_batch_download: AtomicU64,
    pub lfs_upload_ok: AtomicU64,
    pub lfs_upload_bytes: AtomicU64,
    pub lfs_upload_failed: AtomicU64,
    pub lfs_download_ok: AtomicU64,
    pub lfs_download_bytes: AtomicU64,
    // auth
    pub auth_denied: AtomicU64,
    pub login_ok: AtomicU64,
    pub login_failed: AtomicU64,
    // detail
    reject_reasons: Mutex<BTreeMap<String, u64>>,
    pushes: Mutex<VecDeque<PushEvent>>,
    fetches: Mutex<VecDeque<FetchEvent>>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            http_requests: AtomicU64::new(0),
            http_errors: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            git_receives: AtomicU64::new(0),
            git_uploads: AtomicU64::new(0),
            push_ok: AtomicU64::new(0),
            push_failed: AtomicU64::new(0),
            push_bytes: AtomicU64::new(0),
            push_ms: AtomicU64::new(0),
            sync_in_ms: AtomicU64::new(0),
            sync_out_ms: AtomicU64::new(0),
            gc_ms: AtomicU64::new(0),
            refs_updated: AtomicU64::new(0),
            refs_rejected: AtomicU64::new(0),
            shallow_push: AtomicU64::new(0),
            shallow_lines: AtomicU64::new(0),
            gc_skipped: AtomicU64::new(0),
            lfs_batch_upload: AtomicU64::new(0),
            lfs_batch_download: AtomicU64::new(0),
            lfs_upload_ok: AtomicU64::new(0),
            lfs_upload_bytes: AtomicU64::new(0),
            lfs_upload_failed: AtomicU64::new(0),
            lfs_download_ok: AtomicU64::new(0),
            lfs_download_bytes: AtomicU64::new(0),
            auth_denied: AtomicU64::new(0),
            login_ok: AtomicU64::new(0),
            login_failed: AtomicU64::new(0),
            reject_reasons: Mutex::new(BTreeMap::new()),
            pushes: Mutex::new(VecDeque::with_capacity(RING_CAP)),
            fetches: Mutex::new(VecDeque::with_capacity(RING_CAP)),
        }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn record_reject(&self, reason: &str) {
        let key = normalize_reject_reason(reason);
        if let Ok(mut m) = self.reject_reasons.lock() {
            *m.entry(key).or_insert(0) += 1;
        }
    }

    pub fn record_push(&self, ev: PushEvent) {
        self.push_ok
            .fetch_add(u64::from(ev.rejected == 0), Ordering::Relaxed);
        self.push_failed
            .fetch_add(u64::from(ev.rejected > 0), Ordering::Relaxed);
        self.push_bytes.fetch_add(ev.bytes_in, Ordering::Relaxed);
        self.push_ms.fetch_add(ev.ms_total, Ordering::Relaxed);
        self.sync_in_ms.fetch_add(ev.ms_sync_in, Ordering::Relaxed);
        self.sync_out_ms
            .fetch_add(ev.ms_sync_out, Ordering::Relaxed);
        self.gc_ms.fetch_add(ev.ms_gc, Ordering::Relaxed);
        self.refs_updated.fetch_add(ev.updated, Ordering::Relaxed);
        self.refs_rejected.fetch_add(ev.rejected, Ordering::Relaxed);
        if ev.shallow_lines > 0 {
            self.shallow_push.fetch_add(1, Ordering::Relaxed);
            self.shallow_lines
                .fetch_add(ev.shallow_lines, Ordering::Relaxed);
        }
        if ev.gc_skipped {
            self.gc_skipped.fetch_add(1, Ordering::Relaxed);
        }
        for r in &ev.refs {
            if !r.ok {
                if let Some(reason) = &r.reason {
                    self.record_reject(reason);
                }
            }
        }
        if let Ok(mut q) = self.pushes.lock() {
            if q.len() >= RING_CAP {
                q.pop_front();
            }
            q.push_back(ev);
        }
    }

    pub fn record_fetch(&self, ev: FetchEvent) {
        if let Ok(mut q) = self.fetches.lock() {
            if q.len() >= RING_CAP {
                q.pop_front();
            }
            q.push_back(ev);
        }
    }

    pub fn recent_pushes(&self, limit: usize) -> Vec<PushEvent> {
        let q = match self.pushes.lock() {
            Ok(q) => q,
            Err(p) => p.into_inner(),
        };
        let skip = q.len().saturating_sub(limit.min(RING_CAP));
        q.iter().skip(skip).cloned().collect()
    }

    pub fn recent_fetches(&self, limit: usize) -> Vec<FetchEvent> {
        let q = match self.fetches.lock() {
            Ok(q) => q,
            Err(p) => p.into_inner(),
        };
        let skip = q.len().saturating_sub(limit.min(RING_CAP));
        q.iter().skip(skip).cloned().collect()
    }

    /// Prometheus text exposition (no external crate).
    pub fn prometheus(&self) -> String {
        let mut s = String::with_capacity(4096);
        let g = |n: &AtomicU64| n.load(Ordering::Relaxed);
        s.push_str("# HELP ogit_up 1 while the ogit process is up\n# TYPE ogit_up gauge\n");
        s.push_str("ogit_up 1\n");
        s.push_str("# HELP ogit_uptime_seconds Process uptime\n# TYPE ogit_uptime_seconds gauge\n");
        s.push_str(&format!("ogit_uptime_seconds {}\n", self.uptime_secs()));
        s.push_str("# HELP ogit_http_requests_total HTTP requests handled\n# TYPE ogit_http_requests_total counter\n");
        s.push_str(&format!("ogit_http_requests_total {}\n", g(&self.http_requests)));
        s.push_str("# HELP ogit_http_errors_total Responses with status >= 500\n# TYPE ogit_http_errors_total counter\n");
        s.push_str(&format!("ogit_http_errors_total {}\n", g(&self.http_errors)));
        s.push_str("# HELP ogit_bytes_in_total Request body bytes accepted\n# TYPE ogit_bytes_in_total counter\n");
        s.push_str(&format!("ogit_bytes_in_total {}\n", g(&self.bytes_in)));
        s.push_str("# HELP ogit_git_receive_requests_total git-receive-pack requests (pushes)\n# TYPE ogit_git_receive_requests_total counter\n");
        s.push_str(&format!(
            "ogit_git_receive_requests_total {}\n",
            g(&self.git_receives)
        ));
        s.push_str("# HELP ogit_git_upload_requests_total git-upload-pack requests (clone/fetch)\n# TYPE ogit_git_upload_requests_total counter\n");
        s.push_str(&format!(
            "ogit_git_upload_requests_total {}\n",
            g(&self.git_uploads)
        ));
        s.push_str("# HELP ogit_push_total Pushes by outcome\n# TYPE ogit_push_total counter\n");
        s.push_str(&format!(
            "ogit_push_total{{result=\"ok\"}} {}\n",
            g(&self.push_ok)
        ));
        s.push_str(&format!(
            "ogit_push_total{{result=\"partial_or_rejected\"}} {}\n",
            g(&self.push_failed)
        ));
        s.push_str("# HELP ogit_push_bytes_total Pack bytes accepted from clients\n# TYPE ogit_push_bytes_total counter\n");
        s.push_str(&format!("ogit_push_bytes_total {}\n", g(&self.push_bytes)));
        s.push_str("# HELP ogit_push_duration_ms_total Cumulative push wall time\n# TYPE ogit_push_duration_ms_total counter\n");
        s.push_str(&format!("ogit_push_duration_ms_total {}\n", g(&self.push_ms)));
        s.push_str("# HELP ogit_push_phase_ms_total Push time split in ms (sync_in=ostore->local, backend=receive-pack, gc, sync_out=local->ostore)\n# TYPE ogit_push_phase_ms_total counter\n");
        s.push_str(&format!(
            "ogit_push_phase_ms_total{{phase=\"sync_in\"}} {}\n",
            g(&self.sync_in_ms)
        ));
        s.push_str(&format!(
            "ogit_push_phase_ms_total{{phase=\"gc\"}} {}\n",
            g(&self.gc_ms)
        ));
        s.push_str(&format!(
            "ogit_push_phase_ms_total{{phase=\"sync_out\"}} {}\n",
            g(&self.sync_out_ms)
        ));
        s.push_str("# HELP ogit_push_refs_total Ref updates by outcome\n# TYPE ogit_push_refs_total counter\n");
        s.push_str(&format!(
            "ogit_push_refs_total{{result=\"updated\"}} {}\n",
            g(&self.refs_updated)
        ));
        s.push_str(&format!(
            "ogit_push_refs_total{{result=\"rejected\"}} {}\n",
            g(&self.refs_rejected)
        ));
        s.push_str("# HELP ogit_push_shallow_total Pushes whose client declared shallow boundaries (>0 = client history incomplete)\n# TYPE ogit_push_shallow_total counter\n");
        s.push_str(&format!(
            "ogit_push_shallow_total {}\n",
            g(&self.shallow_push)
        ));
        s.push_str("# HELP ogit_push_shallow_lines_total Total shallow boundary lines declared\n# TYPE ogit_push_shallow_lines_total counter\n");
        s.push_str(&format!(
            "ogit_push_shallow_lines_total {}\n",
            g(&self.shallow_lines)
        ));
        s.push_str("# HELP ogit_push_gc_skipped_total Pushes where full gc was skipped (large repo)\n# TYPE ogit_push_gc_skipped_total counter\n");
        s.push_str(&format!(
            "ogit_push_gc_skipped_total {}\n",
            g(&self.gc_skipped)
        ));
        s.push_str("# HELP ogit_push_rejects_total Ref rejections by reason\n# TYPE ogit_push_rejects_total counter\n");
        if let Ok(m) = self.reject_reasons.lock() {
            for (reason, n) in m.iter() {
                s.push_str(&format!(
                    "ogit_push_rejects_total{{reason=\"{}\"}} {}\n",
                    escape_label(reason),
                    n
                ));
            }
        }
        s.push_str("# HELP ogit_lfs_batch_total LFS batch API calls by operation\n# TYPE ogit_lfs_batch_total counter\n");
        s.push_str(&format!(
            "ogit_lfs_batch_total{{operation=\"upload\"}} {}\n",
            g(&self.lfs_batch_upload)
        ));
        s.push_str(&format!(
            "ogit_lfs_batch_total{{operation=\"download\"}} {}\n",
            g(&self.lfs_batch_download)
        ));
        s.push_str("# HELP ogit_lfs_transfer_total LFS object transfers by direction/result\n# TYPE ogit_lfs_transfer_total counter\n");
        s.push_str(&format!(
            "ogit_lfs_transfer_total{{direction=\"upload\",result=\"ok\"}} {}\n",
            g(&self.lfs_upload_ok)
        ));
        s.push_str(&format!(
            "ogit_lfs_transfer_total{{direction=\"upload\",result=\"error\"}} {}\n",
            g(&self.lfs_upload_failed)
        ));
        s.push_str(&format!(
            "ogit_lfs_transfer_total{{direction=\"download\",result=\"ok\"}} {}\n",
            g(&self.lfs_download_ok)
        ));
        s.push_str("# HELP ogit_lfs_bytes_total LFS object bytes transferred\n# TYPE ogit_lfs_bytes_total counter\n");
        s.push_str(&format!(
            "ogit_lfs_bytes_total{{direction=\"upload\"}} {}\n",
            g(&self.lfs_upload_bytes)
        ));
        s.push_str(&format!(
            "ogit_lfs_bytes_total{{direction=\"download\"}} {}\n",
            g(&self.lfs_download_bytes)
        ));
        s.push_str("# HELP ogit_auth_total Auth outcomes\n# TYPE ogit_auth_total counter\n");
        s.push_str(&format!(
            "ogit_auth_total{{result=\"denied\"}} {}\n",
            g(&self.auth_denied)
        ));
        s.push_str(&format!(
            "ogit_auth_total{{result=\"login_ok\"}} {}\n",
            g(&self.login_ok)
        ));
        s.push_str(&format!(
            "ogit_auth_total{{result=\"login_failed\"}} {}\n",
            g(&self.login_failed)
        ));
        s
    }
}

/// Collapse receive-pack reject reasons into bounded-cardinality labels:
/// `ng refs/heads/x non-fast-forward` and `ng refs/heads/y non-fast-forward`
/// must land in the same bucket.
pub fn normalize_reject_reason(reason: &str) -> String {
    let r = reason.trim();
    if r.is_empty() {
        return "unknown".to_string();
    }
    let known = [
        "non-fast-forward",
        "shallow update not allowed",
        "deny deleting a hidden ref",
        "branch is currently checked out",
        "hook declined",
        "missing necessary objects",
        "unpacker error",
        "bad pack",
    ];
    for k in known {
        if r.contains(k) {
            return k.to_string();
        }
    }
    // Fall back to the first three words to keep label cardinality bounded.
    let head: Vec<&str> = r.split_whitespace().take(3).collect();
    head.join(" ")
}

fn escape_label(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ")
}

/// Extract `git/<version>` from a `User-Agent` header value.
pub fn client_from_ua(ua: Option<&str>) -> String {
    let Some(ua) = ua else {
        return "unknown".to_string();
    };
    for part in ua.split_whitespace() {
        if part.starts_with("git/") {
            return part.trim_matches(|c| c == '(' || c == ')').to_string();
        }
    }
    "unknown".to_string()
}

/// Count `shallow <oid>` pkt-lines in the leading bytes of a push request.
///
/// The protocol is length-prefixed, so the payload is preceded by a 4-hex-digit
/// length that counts itself: `0035shallow <40-hex>\n`. A naive text search
/// would also match the `shallow` *capability* on the ref-update line, so both
/// the pkt framing and the oid width are required.
pub fn count_shallow_lines(head: &[u8]) -> u64 {
    const NEEDLE: &[u8] = b"shallow ";
    let mut n = 0u64;
    let mut i = 0usize;
    while i + NEEDLE.len() <= head.len() {
        let Some(rel) = head[i..]
            .windows(NEEDLE.len())
            .position(|w| w == NEEDLE)
        else {
            break;
        };
        let at = i + rel;
        let hex_len = head[at + NEEDLE.len()..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        if (hex_len == 40 || hex_len == 64) && at >= 4 {
            let framing_ok = head[at - 4..at].iter().all(|b| b.is_ascii_hexdigit());
            if framing_ok {
                let declared = std::str::from_utf8(&head[at - 4..at])
                    .ok()
                    .and_then(|s| usize::from_str_radix(s, 16).ok())
                    .unwrap_or(0);
                // payload = "shallow " + oid, optionally plus '\n', plus the
                // 4 framing bytes.
                let payload = NEEDLE.len() + hex_len;
                if declared == payload + 4 || declared == payload + 5 {
                    n += 1;
                }
            }
        }
        i = at + NEEDLE.len();
    }
    n
}

/// Drop a pkt-line length prefix (`000e`) if present.
fn strip_pkt_len(line: &str) -> &str {
    if line.len() >= 4 && line.as_bytes()[..4].iter().all(|b| b.is_ascii_hexdigit()) {
        &line[4..]
    } else {
        line
    }
}

/// Parse a `git receive-pack` report into (unpack_ok, ref updates).
/// Lines: `unpack ok` | `unpack <error>`, `ok <ref>`, `ng <ref> <reason>`.
pub fn parse_push_report(report: &str) -> (bool, Vec<RefUpdate>) {
    let mut unpack_ok = true;
    let mut refs = Vec::new();
    for line in report.lines() {
        // The report is pkt-line framed (`000eunpack ok`), so strip the
        // 4-hex-digit length prefix before interpreting the payload.
        let line = strip_pkt_len(line.trim());
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("unpack ") {
            unpack_ok = rest.trim() == "ok";
            continue;
        }
        if let Some(rest) = line.strip_prefix("ok ") {
            let r = rest.split_whitespace().next().unwrap_or("");
            let r = r.strip_prefix("refs/heads/").map(|s| s.to_string()).unwrap_or_else(|| r.to_string());
            refs.push(RefUpdate {
                r#ref: r,
                ok: true,
                reason: None,
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("ng ") {
            let mut it = rest.splitn(2, ' ');
            let r = it.next().unwrap_or("");
            let r = r.strip_prefix("refs/heads/").map(|s| s.to_string()).unwrap_or_else(|| r.to_string());
            let reason = it.next().unwrap_or("rejected").trim().to_string();
            refs.push(RefUpdate {
                r#ref: r,
                ok: false,
                reason: Some(reason),
            });
        }
    }
    (unpack_ok, refs)
}

/// JSON view for humans/scripts: totals + the recent event rings.
pub fn summary_json(m: &Metrics, limit: usize) -> serde_json::Value {
    let g = |n: &AtomicU64| n.load(Ordering::Relaxed);
    json!({
        "uptime_seconds": m.uptime_secs(),
        "transport": {
            "http_requests": g(&m.http_requests),
            "http_errors": g(&m.http_errors),
            "bytes_in": g(&m.bytes_in),
        },
        "git": {
            "receive_requests": g(&m.git_receives),
            "upload_requests": g(&m.git_uploads),
            "push_ok": g(&m.push_ok),
            "push_partial_or_rejected": g(&m.push_failed),
            "push_bytes": g(&m.push_bytes),
            "push_ms": g(&m.push_ms),
            "refs_updated": g(&m.refs_updated),
            "refs_rejected": g(&m.refs_rejected),
            "shallow_pushes": g(&m.shallow_push),
            "shallow_lines": g(&m.shallow_lines),
            "gc_skipped": g(&m.gc_skipped),
            "phase_ms": {
                "sync_in": g(&m.sync_in_ms),
                "gc": g(&m.gc_ms),
                "sync_out": g(&m.sync_out_ms),
            },
            "reject_reasons": m.reject_reasons.lock().map(|m| m.clone()).unwrap_or_default(),
        },
        "lfs": {
            "batch_upload": g(&m.lfs_batch_upload),
            "batch_download": g(&m.lfs_batch_download),
            "upload_ok": g(&m.lfs_upload_ok),
            "upload_failed": g(&m.lfs_upload_failed),
            "download_ok": g(&m.lfs_download_ok),
            "upload_bytes": g(&m.lfs_upload_bytes),
            "download_bytes": g(&m.lfs_download_bytes),
        },
        "auth": {
            "denied": g(&m.auth_denied),
            "login_ok": g(&m.login_ok),
            "login_failed": g(&m.login_failed),
        },
        "pushes": m.recent_pushes(limit),
        "fetches": m.recent_fetches(limit),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_receive_pack_report() {
        let report = "unpack ok\nok refs/heads/main\nng refs/heads/dev non-fast-forward\n";
        let (ok, refs) = parse_push_report(report);
        assert!(ok);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].r#ref, "main");
        assert!(refs[0].ok);
        assert!(!refs[1].ok);
        assert_eq!(refs[1].reason.as_deref(), Some("non-fast-forward"));
    }

    #[test]
    fn parses_pkt_line_framed_report() {
        // Exactly what receive-pack writes on the wire.
        let report = "000eunpack ok\n0014ok refs/heads/main\n002fng refs/heads/dev non-fast-forward\n0000";
        let (ok, refs) = parse_push_report(report);
        assert!(ok);
        assert_eq!(refs.len(), 2);
        assert!(refs[0].ok);
        assert_eq!(refs[0].r#ref, "main");
        assert_eq!(refs[1].reason.as_deref(), Some("non-fast-forward"));
    }

    #[test]
    fn parses_unpack_failure() {
        let (ok, refs) = parse_push_report("unpack index-pack failed\n");
        assert!(!ok);
        assert!(refs.is_empty());
    }

    #[test]
    fn detects_shallow_lines_in_request_head() {
        // pkt-len(4) + "shallow " + 40-hex + "\n" = 53 = 0x35
        let mut body = Vec::new();
        body.extend_from_slice(b"0032aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/main\0report-status shallow\n");
        body.extend_from_slice(b"0035shallow 1234567890123456789012345678901234567890\n");
        body.extend_from_slice(b"0035shallow abcdef1234567890123456789012345678901234\n");
        body.extend_from_slice(b"0000PACK");
        assert_eq!(count_shallow_lines(&body), 2);

        // The ref-update line carries the `shallow` capability, not a boundary.
        let only_caps = b"00b2aaaaaaaa refs/heads/main\0report-status shallow\n0000";
        assert_eq!(count_shallow_lines(only_caps), 0);

        // 64-hex (sha256) object ids: 4 + 8 + 64 + 1 = 77 = 0x4d
        let mut sha256_body = Vec::new();
        sha256_body
            .extend_from_slice(b"004dshallow 1234567890123456789012345678901234567890123456789012345678901234\n");
        assert_eq!(count_shallow_lines(&sha256_body), 1);
    }

    #[test]
    fn normalizes_reject_reasons() {
        assert_eq!(
            normalize_reject_reason("shallow update not allowed"),
            "shallow update not allowed"
        );
        assert_eq!(normalize_reject_reason("non-fast-forward"), "non-fast-forward");
        assert_eq!(normalize_reject_reason(""), "unknown");
    }

    #[test]
    fn parses_client_from_user_agent() {
        assert_eq!(client_from_ua(Some("git/2.20.1")), "git/2.20.1");
        assert_eq!(client_from_ua(Some("git/2.39.5 (Apple Git-154)")), "git/2.39.5");
        assert_eq!(client_from_ua(None), "unknown");
    }

    #[test]
    fn prometheus_contains_core_series() {
        let m = Metrics::new();
        m.record_push(PushEvent {
            ts: "now".into(),
            repo: "demo".into(),
            client: "git/2.20.1".into(),
            protocol: "v0".into(),
            content_length: Some(10),
            bytes_in: 10,
            shallow_lines: 2,
            unpack_ok: true,
            refs: vec![RefUpdate {
                r#ref: "main".into(),
                ok: false,
                reason: Some("shallow update not allowed".into()),
            }],
            updated: 0,
            rejected: 1,
            status: 200,
            ms_total: 5,
            ms_sync_in: 1,
            ms_backend: 2,
            ms_gc: 1,
            ms_sync_out: 1,
            gc_skipped: false,
            repo_bytes: 100,
        });
        let text = m.prometheus();
        assert!(text.contains("ogit_push_total{result=\"partial_or_rejected\"} 1"));
        assert!(text.contains("ogit_push_shallow_total 1"));
        assert!(text.contains("ogit_push_rejects_total{reason=\"shallow update not allowed\"} 1"));
        assert_eq!(m.recent_pushes(10).len(), 1);
    }

    #[test]
    fn ring_buffer_is_bounded() {
        let m = Metrics::new();
        for i in 0..(RING_CAP + 7) {
            m.record_fetch(FetchEvent {
                ts: format!("t{i}"),
                repo: "r".into(),
                client: "c".into(),
                protocol: "v0".into(),
                service: "git-upload-pack".into(),
                status: 200,
                ms_total: 0,
                ms_sync_in: 0,
                ms_backend: 0,
            });
        }
        assert_eq!(m.recent_fetches(RING_CAP * 2).len(), RING_CAP);
    }
}
