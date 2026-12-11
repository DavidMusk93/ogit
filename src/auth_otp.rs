//! Authenticator TOTP (RFC 6238) + session tokens, following the ostore /
//! oterm family practice with hardening over both:
//!
//! - The TOTP secret lives only in a server-side file (0600), enrolled via
//!   the `ogit otp init|show` CLI on the server — never served over HTTP.
//! - OTP verification is replay-protected: each time step can be consumed
//!   at most once (monotonic last-used step, persisted).
//! - Login attempts are rate-limited per client IP (5 failures / 5 min).
//! - Session tokens are 256-bit CSPRNG values; only their SHA-256 hashes
//!   are persisted server-side (0600), with a 14-day absolute expiry and
//!   server-side revocation (logout / secret rotation).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::Digest;
use tokio::sync::RwLock;

type HmacSha1 = Hmac<Sha1>;

pub const SESSION_TTL_SECS: u64 = 14 * 86400;
const TOTP_STEP_SECS: u64 = 30;
const MAX_FAILED_ATTEMPTS: usize = 5;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(300);

// --------------------------------------------------------------- base32

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(data: &[u8]) -> String {
    let mut result = String::new();
    let mut buffer: u32 = 0;
    let mut bits_left = 0;
    for &b in data {
        buffer = (buffer << 8) | (b as u32);
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            let index = ((buffer >> bits_left) & 0x1F) as usize;
            result.push(BASE32_ALPHABET[index] as char);
        }
    }
    if bits_left > 0 {
        let index = ((buffer << (5 - bits_left)) & 0x1F) as usize;
        result.push(BASE32_ALPHABET[index] as char);
    }
    result
}

pub fn base32_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut result = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits_left = 0;
    for c in s.chars() {
        if c.is_whitespace() || c == '=' {
            continue;
        }
        let val = match c.to_ascii_uppercase() {
            'A'..='Z' => (c.to_ascii_uppercase() as u8 - b'A') as u32,
            '2'..='7' => (c as u8 - b'2' + 26) as u32,
            _ => return Err(format!("invalid base32 char: {c}")),
        };
        buffer = (buffer << 5) | val;
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            result.push((buffer >> bits_left) as u8);
        }
    }
    Ok(result)
}

/// CSPRNG bytes from /dev/urandom (unix); sha256 fallback elsewhere.
pub fn random_bytes(n: usize) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut buf = vec![0u8; n];
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mut hasher = sha2::Sha256::new();
    hasher.update(now.to_be_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let mut out = Vec::new();
    let mut counter = 0u32;
    while out.len() < n {
        let mut h = hasher.clone();
        h.update(counter.to_le_bytes());
        out.extend_from_slice(&h.finalize());
        counter += 1;
    }
    out.truncate(n);
    out
}

fn write_secret_file(path: &Path, base32: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(base32.as_bytes())?;
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, base32.as_bytes())
    }
}

/// Generate a fresh 160-bit secret, persist it (0600), return base32 form.
pub fn generate_and_store_secret(path: &Path) -> Result<String, String> {
    let bytes = random_bytes(20);
    let encoded = base32_encode(&bytes);
    write_secret_file(path, &encoded).map_err(|e| e.to_string())?;
    Ok(encoded)
}

pub fn load_secret_file(path: &Path) -> Result<(Vec<u8>, String), String> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read TOTP secret at {}: {e}", path.display()))?;
    let trimmed = content.trim().to_uppercase();
    let bytes = base32_decode(&trimmed).map_err(|e| format!("TOTP secret is not valid base32: {e}"))?;
    if bytes.len() < 16 {
        return Err("TOTP secret too short (need at least 128 bits)".to_string());
    }
    Ok((bytes, trimmed))
}

// ----------------------------------------------------------------- TOTP

fn compute_totp(secret: &[u8], time_step: u64) -> Option<String> {
    let mut mac = HmacSha1::new_from_slice(secret).ok()?;
    mac.update(&time_step.to_be_bytes());
    let result = mac.finalize().into_bytes();
    let offset = (result[19] & 0x0f) as usize;
    let code = (((result[offset] & 0x7f) as u32) << 24)
        | (((result[offset + 1]) as u32) << 16)
        | (((result[offset + 2]) as u32) << 8)
        | ((result[offset + 3]) as u32);
    Some(format!("{:06}", code % 1_000_000))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

pub struct TotpAuth {
    secret_bytes: Vec<u8>,
    secret_base32: String,
}

impl TotpAuth {
    /// Load the server-side secret file, generating it (0600) if missing.
    pub fn load_or_generate(path: &Path) -> Result<Self, String> {
        if path.exists() {
            let (bytes, b32) = load_secret_file(path)?;
            return Ok(Self {
                secret_bytes: bytes,
                secret_base32: b32,
            });
        }
        let encoded = generate_and_store_secret(path)?;
        let bytes = base32_decode(&encoded).map_err(|e| e)?;
        tracing::warn!(
            path = %path.display(),
            "no TOTP secret found; generated a new one — enroll it with `ogit otp show` on the server"
        );
        Ok(Self {
            secret_bytes: bytes,
            secret_base32: encoded,
        })
    }

    pub fn secret_base32(&self) -> &str {
        &self.secret_base32
    }

    pub fn otpauth_uri(&self) -> String {
        format!(
            "otpauth://totp/ogit:admin?secret={}&issuer=ogit&algorithm=SHA1&digits=6&period=30",
            self.secret_base32
        )
    }

    /// Match a code against steps -1/0/+1 (clock skew), return the step.
    fn match_step(&self, code: &str, now_secs: u64) -> Option<i64> {
        let code = code.trim();
        if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let current = (now_secs / TOTP_STEP_SECS) as i64;
        for step in [current - 1, current, current + 1] {
            if step < 0 {
                continue;
            }
            if let Some(expected) = compute_totp(&self.secret_bytes, step as u64) {
                if ct_eq(expected.as_bytes(), code.as_bytes()) {
                    return Some(step);
                }
            }
        }
        None
    }
}

// -------------------------------------------------------------- sessions

fn hash_token(token: &str) -> String {
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

pub struct SessionStore {
    /// sha256(token) -> expiry unix secs
    sessions: RwLock<HashMap<String, u64>>,
    file_path: PathBuf,
}

impl SessionStore {
    pub fn load(file_path: &Path) -> Self {
        let mut map = HashMap::new();
        if let Ok(content) = std::fs::read_to_string(file_path) {
            if let Ok(loaded) = serde_json::from_str::<HashMap<String, u64>>(&content) {
                let now = unix_now();
                for (tok, exp) in loaded {
                    if exp > now {
                        map.insert(tok, exp);
                    }
                }
            }
        }
        Self {
            sessions: RwLock::new(map),
            file_path: file_path.to_path_buf(),
        }
    }

    fn persist_locked(&self, sessions: &HashMap<String, u64>) {
        if let Ok(json) = serde_json::to_string(sessions) {
            let tmp = self.file_path.with_extension("json.tmp");
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)
                {
                    if f.write_all(json.as_bytes()).is_ok() {
                        let _ = std::fs::rename(&tmp, &self.file_path);
                    }
                    return;
                }
            }
            #[cfg(not(unix))]
            {
                if std::fs::write(&tmp, json.as_bytes()).is_ok() {
                    let _ = std::fs::rename(tmp, &self.file_path);
                }
            }
        }
    }

    pub async fn create(&self) -> (String, u64) {
        let token = hex::encode(random_bytes(32));
        let exp = unix_now() + SESSION_TTL_SECS;
        let mut lock = self.sessions.write().await;
        lock.insert(hash_token(&token), exp);
        self.persist_locked(&lock);
        (token, exp)
    }

    pub async fn verify(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let hashed = hash_token(token);
        let now = unix_now();
        let mut lock = self.sessions.write().await;
        match lock.get(&hashed) {
            Some(&exp) if exp > now => true,
            Some(_) => {
                lock.remove(&hashed);
                self.persist_locked(&lock);
                false
            }
            None => false,
        }
    }

    pub async fn expiry(&self, token: &str) -> Option<u64> {
        let hashed = hash_token(token);
        let lock = self.sessions.read().await;
        match lock.get(&hashed) {
            Some(&exp) if exp > unix_now() => Some(exp),
            _ => None,
        }
    }

    pub async fn revoke(&self, token: &str) {
        let hashed = hash_token(token);
        let mut lock = self.sessions.write().await;
        if lock.remove(&hashed).is_some() {
            self.persist_locked(&lock);
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ------------------------------------------------------------- OTP auth

#[derive(Debug)]
pub enum LoginError {
    Invalid,
    RateLimited(u64),
}

pub struct OtpAuth {
    totp: TotpAuth,
    pub sessions: SessionStore,
    failures: RwLock<HashMap<String, VecDeque<Instant>>>,
    last_used_step: RwLock<Option<i64>>,
    state_path: PathBuf,
}

impl OtpAuth {
    pub fn load(secret_path: &Path, sessions_path: &Path) -> Result<Self, String> {
        let totp = TotpAuth::load_or_generate(secret_path)?;
        let state_path = secret_path
            .parent()
            .map(|p| p.join("totp-state.json"))
            .unwrap_or_else(|| PathBuf::from("totp-state.json"));
        let last_used_step = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
            .and_then(|v| v.get("last_used_step").and_then(|x| x.as_i64()));
        Ok(Self {
            totp,
            sessions: SessionStore::load(sessions_path),
            failures: RwLock::new(HashMap::new()),
            last_used_step: RwLock::new(last_used_step),
            state_path,
        })
    }

    pub fn secret_base32(&self) -> &str {
        self.totp.secret_base32()
    }

    pub fn otpauth_uri(&self) -> String {
        self.totp.otpauth_uri()
    }

    async fn check_rate_limit(&self, ip: &str) -> Result<(), LoginError> {
        let now = Instant::now();
        let mut map = self.failures.write().await;
        if let Some(q) = map.get_mut(ip) {
            while let Some(front) = q.front() {
                if now.duration_since(*front) >= RATE_LIMIT_WINDOW {
                    q.pop_front();
                } else {
                    break;
                }
            }
            if q.len() >= MAX_FAILED_ATTEMPTS {
                let retry = RATE_LIMIT_WINDOW
                    .saturating_sub(now.duration_since(*q.front().unwrap()))
                    .as_secs()
                    .max(1);
                return Err(LoginError::RateLimited(retry));
            }
        }
        Ok(())
    }

    async fn record_failure(&self, ip: &str) {
        let now = Instant::now();
        let mut map = self.failures.write().await;
        let q = map.entry(ip.to_string()).or_default();
        while let Some(front) = q.front() {
            if now.duration_since(*front) >= RATE_LIMIT_WINDOW {
                q.pop_front();
            } else {
                break;
            }
        }
        q.push_back(now);
    }

    /// Verify an OTP code (with replay + rate-limit protection) and mint a
    /// session token. Returns (token, expires_at_unix).
    pub async fn login(&self, code: &str, client_ip: &str) -> Result<(String, u64), LoginError> {
        self.check_rate_limit(client_ip).await?;
        let step = match self.totp.match_step(code, unix_now()) {
            Some(s) => s,
            None => {
                self.record_failure(client_ip).await;
                return Err(LoginError::Invalid);
            }
        };
        // Replay protection: a step can be consumed only once, monotonically.
        {
            let mut last = self.last_used_step.write().await;
            if let Some(prev) = *last {
                if step <= prev {
                    // do not record_failure while holding last.lock? record takes failures lock — fine order (failures not held here)
                    drop(last);
                    self.record_failure(client_ip).await;
                    return Err(LoginError::Invalid);
                }
            }
            *last = Some(step);
            let payload = serde_json::json!({ "last_used_step": step }).to_string();
            let tmp = self.state_path.with_extension("json.tmp");
            if std::fs::write(&tmp, payload.as_bytes()).is_ok() {
                let _ = std::fs::rename(&tmp, &self.state_path);
            }
        }
        self.failures.write().await.remove(client_ip);
        Ok(self.sessions.create().await)
    }

    pub async fn verify_session(&self, token: &str) -> Option<u64> {
        self.sessions.expiry(token).await
    }

    pub async fn revoke_session(&self, token: &str) {
        self.sessions.revoke(token).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 4226 test secret "12345678901234567890" (ASCII).
    #[test]
    fn rfc4226_hotps() {
        let secret = b"12345678901234567890";
        let expected = [
            "755224", "287082", "359152", "969429", "338314",
            "254676", "287922", "162583", "399871", "520489",
        ];
        for (counter, want) in expected.iter().enumerate() {
            assert_eq!(compute_totp(secret, counter as u64).unwrap(), *want);
        }
    }

    #[test]
    fn base32_roundtrip() {
        let raw = b"12345678901234567890";
        let enc = base32_encode(raw);
        assert_eq!(enc, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(base32_decode(&enc).unwrap(), raw.to_vec());
    }

    #[tokio::test]
    async fn login_replay_and_session_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("totp.secret"),
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
        )
        .unwrap();
        let auth = OtpAuth::load(
            &dir.path().join("totp.secret"),
            &dir.path().join("sessions.json"),
        )
        .unwrap();
        let secret = b"12345678901234567890";
        // pick a step safely inside the window: current step
        let step = unix_now() / TOTP_STEP_SECS;
        let code = compute_totp(secret, step).unwrap();
        let (token, exp) = auth.login(&code, "203.0.113.1").await.unwrap();
        assert!(exp > unix_now());
        assert_eq!(token.len(), 64);
        // same code again → replay rejected
        assert!(matches!(
            auth.login(&code, "203.0.113.1").await,
            Err(LoginError::Invalid)
        ));
        // session verifies, then revokes
        assert!(auth.verify_session(&token).await.is_some());
        auth.revoke_session(&token).await;
        assert!(auth.verify_session(&token).await.is_none());
        // stored file must contain only hashes, never the raw token
        let stored = std::fs::read_to_string(dir.path().join("sessions.json")).unwrap_or_default();
        assert!(!stored.contains(&token));
    }

    #[tokio::test]
    async fn bad_codes_rate_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("totp.secret"),
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
        )
        .unwrap();
        let auth = OtpAuth::load(
            &dir.path().join("totp.secret"),
            &dir.path().join("sessions.json"),
        )
        .unwrap();
        for _ in 0..MAX_FAILED_ATTEMPTS {
            assert!(matches!(
                auth.login("000000", "198.51.100.9").await,
                Err(LoginError::Invalid)
            ));
        }
        assert!(matches!(
            auth.login("000000", "198.51.100.9").await,
            Err(LoginError::RateLimited(_))
        ));
    }
}
