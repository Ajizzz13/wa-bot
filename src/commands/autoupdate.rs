use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;

use super::{is_owner, BotContext, BoxFut, Command, CommandResult};

pub struct AutoUpdate;

pub const BUILD_SHA: &str = match option_env!("WA_BOT_BUILD_SHA") {
    Some(s) if !s.is_empty() => s,
    _ => "dev",
};

const GITHUB_REPO: &str = "Ajizzz13/wa-bot";
const RELEASE_JSON_URL: &str =
    "https://github.com/Ajizzz13/wa-bot/releases/download/latest/release.json";
const RELEASE_BIN_URL: &str =
    "https://github.com/Ajizzz13/wa-bot/releases/download/latest/wa-bot-linux-x86_64-musl";

const CHECK_INTERVAL_SECS: u64 = 600;
const DEFAULT_WEBHOOK_PORT: u16 = 9876;
const MAX_BINARY_BYTES: u64 = 120 * 1024 * 1024;
const USER_AGENT: &str = "wa-bot-updater/1.0";

static SECRET_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub sha: String,
    pub short_sha: String,
    pub sha256: String,
    pub built_at: String,
    pub etag: Option<String>,
}

pub enum ReleaseCheck {
    NotModified,
    Available(ReleaseInfo),
}

pub fn webhook_bind_addr() -> String {
    if let Ok(addr) = std::env::var("UPDATE_WEBHOOK_ADDR") {
        let trimmed = addr.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let port = std::env::var("UPDATE_WEBHOOK_PORT")
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_WEBHOOK_PORT);
    format!("0.0.0.0:{port}")
}

pub fn webhook_port() -> u16 {
    webhook_bind_addr()
        .rsplit(':')
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_WEBHOOK_PORT)
}

pub fn generate_webhook_secret() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = SECRET_SEQ.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{now}:{pid}:{seq}:{}", std::ptr::addr_of!(SECRET_SEQ) as usize);
    sha256_hex(seed.as_bytes())[..32].to_string()
}

fn short_sha(sha: &str) -> &str {
    if sha.len() >= 7 {
        &sha[..7]
    } else {
        sha
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256Hasher {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buf_len != 56 {
            self.update(&[0x00]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut out = String::with_capacity(64);
        for word in self.state {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

pub fn fetch_release_conditional(
    agent: &ureq::Agent,
    if_none_match: Option<&str>,
) -> Result<ReleaseCheck, String> {
    let mut req = agent
        .get(RELEASE_JSON_URL)
        .header("User-Agent", USER_AGENT)
        .header("Cache-Control", "no-cache");

    if let Some(etag) = if_none_match {
        req = req.header("If-None-Match", etag);
    }

    let mut resp = req
        .call()
        .map_err(|e| format!("gagal memeriksa release terbaru: {e}"))?;

    if resp.status() == 304 {
        return Ok(ReleaseCheck::NotModified);
    }

    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let text = resp
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .map_err(|e| format!("gagal membaca release.json: {e}"))?;

    let v: Value = serde_json::from_str(&text).map_err(|e| format!("release.json tidak valid: {e}"))?;
    let sha = v
        .get("sha")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "field sha kosong di release.json".to_string())?
        .to_string();
    let short = v
        .get("short_sha")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| short_sha(&sha).to_string());

    let sha256 = v
        .get("sha256")
        .and_then(|x| x.as_str())
        .filter(|s| s.len() == 64)
        .ok_or_else(|| "field sha256 tidak valid di release.json".to_string())?
        .to_lowercase();
    let built_at = v
        .get("built_at")
        .and_then(|x| x.as_str())
        .unwrap_or("-")
        .to_string();

    Ok(ReleaseCheck::Available(ReleaseInfo {
        sha,
        short_sha: short,
        sha256,
        built_at,
        etag,
    }))
}

pub fn fetch_latest_release(agent: &ureq::Agent) -> Result<ReleaseInfo, String> {
    match fetch_release_conditional(agent, None)? {
        ReleaseCheck::Available(info) => Ok(info),
        ReleaseCheck::NotModified => Err("respons 304 tanpa If-None-Match".to_string()),
    }
}

pub fn download_and_swap_binary(agent: &ureq::Agent, expected_sha256: &str) -> Result<PathBuf, String> {
    use std::io::{BufWriter, Write};

    let exe_path = std::env::current_exe().map_err(|e| format!("gagal membaca path binary: {e}"))?;
    let new_path = exe_path.with_extension("new");
    let bak_path = crate::cli::data_file("wa-bot.bak");

    let file = fs::File::create(&new_path)
        .map_err(|e| format!("gagal membuat file sementara binary: {e}"))?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let mut hasher = Sha256Hasher::new();
    let mut downloaded: u64 = 0;
    let mut expected_total: Option<u64> = None;
    let mut magic = [0u8; 4];
    let mut last_err = String::new();
    let mut completed = false;

    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2));
        }

        let mut req = agent
            .get(RELEASE_BIN_URL)
            .header("User-Agent", USER_AGENT)
            .header("Accept-Encoding", "identity");

        if downloaded > 0 {
            req = req.header("Range", &format!("bytes={downloaded}-"));
        }

        let mut resp = match req
            .config()
            .timeout_global(Some(Duration::from_secs(180)))
            .build()
            .call()
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("gagal mengunduh binary terbaru: {e}");
                continue;
            }
        };

        let status = resp.status();
        let content_len = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        if downloaded > 0 && status == 200 {
            let _ = writer.flush();
            let fresh = match fs::File::create(&new_path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = fs::remove_file(&new_path);
                    return Err(format!("gagal mereset file sementara binary: {e}"));
                }
            };
            writer = BufWriter::with_capacity(64 * 1024, fresh);
            hasher = Sha256Hasher::new();
            downloaded = 0;
            magic = [0u8; 4];
            expected_total = content_len;
        } else if downloaded == 0 {
            expected_total = content_len;
        } else if status != 206 {
            last_err = format!("respons server tidak terduga saat resume: HTTP {status}");
            continue;
        }

        let mut reader = resp.body_mut().as_reader();
        let mut chunk = [0u8; 64 * 1024];
        let mut stream_err: Option<String> = None;

        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let slice = &chunk[..n];
                    if downloaded < 4 {
                        let start = downloaded as usize;
                        let copy_len = (4 - start).min(n);
                        magic[start..start + copy_len].copy_from_slice(&slice[..copy_len]);
                    }
                    downloaded = downloaded.saturating_add(n as u64);
                    if downloaded > MAX_BINARY_BYTES {
                        drop(writer);
                        let _ = fs::remove_file(&new_path);
                        return Err("ukuran binary melebihi batas aman".to_string());
                    }
                    hasher.update(slice);
                    if let Err(e) = writer.write_all(slice) {
                        drop(writer);
                        let _ = fs::remove_file(&new_path);
                        return Err(format!("gagal menulis binary baru: {e}"));
                    }
                }
                Err(e) => {
                    stream_err = Some(format!("gagal membaca stream binary: {e}"));
                    break;
                }
            }
        }

        let _ = writer.flush();

        if let Some(err) = stream_err {
            last_err = err;
            continue;
        }

        if let Some(total) = expected_total {
            if downloaded < total {
                last_err = format!("unduhan terputus pada {downloaded}/{total} byte");
                continue;
            }
        }

        completed = true;
        break;
    }

    drop(writer);

    if !completed {
        let _ = fs::remove_file(&new_path);
        return Err(if last_err.is_empty() {
            "gagal mengunduh binary terbaru".to_string()
        } else {
            last_err
        });
    }

    if downloaded < 4 || &magic != b"\x7fELF" {
        let _ = fs::remove_file(&new_path);
        return Err("file yang diunduh bukan binary ELF Linux yang valid".to_string());
    }

    let actual_sha = hasher.finalize();
    if actual_sha != expected_sha256 {
        let _ = fs::remove_file(&new_path);
        return Err(format!(
            "verifikasi SHA-256 gagal (diharapkan {}, dapat {})",
            &expected_sha256[..12],
            &actual_sha[..12]
        ));
    }

    let mut perms = fs::metadata(&new_path)
        .map_err(|e| {
            let _ = fs::remove_file(&new_path);
            format!("gagal membaca permission: {e}")
        })?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&new_path, perms).map_err(|e| {
        let _ = fs::remove_file(&new_path);
        format!("gagal set chmod +x: {e}")
    })?;

    let _ = fs::copy(&exe_path, &bak_path);
    fs::rename(&new_path, &exe_path).map_err(|e| {
        let _ = fs::remove_file(&new_path);
        format!("gagal mengganti binary aktif: {e}")
    })?;

    Ok(exe_path)
}

pub fn restart_self(exe_path: PathBuf) -> ! {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new(&exe_path).args(&args).exec();
    eprintln!("[AutoUpdate] gagal exec binary baru: {err}");
    std::process::exit(1);
}

fn phone_to_jid(phone: &str) -> Option<Jid> {
    let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    Jid::from_str(&format!("{digits}@s.whatsapp.net")).ok()
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query_secret: Option<String>,
    header_secret: Option<String>,
    force: bool,
}

fn parse_http_request(raw: &str) -> Option<ParsedHttpRequest> {
    let mut lines = raw.split("\r\n");
    let request_line = lines.next()?.trim();
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let target = parts.next()?;

    let (path, query_secret) = match target.split_once('?') {
        Some((p, q)) => {
            let mut sec = None;
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "secret" && !v.is_empty() {
                        sec = Some(v.to_string());
                    }
                }
            }
            (p.to_string(), sec)
        }
        None => (target.to_string(), None),
    };

    let mut header_secret = None;
    let mut force = false;

    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim();
            let v = val.trim();
            if key.eq_ignore_ascii_case("x-update-secret") {
                header_secret = Some(v.to_string());
            } else if key.eq_ignore_ascii_case("x-update-force") {
                force = v == "1" || v.eq_ignore_ascii_case("true");
            }
        }
    }

    Some(ParsedHttpRequest {
        method,
        path,
        query_secret,
        header_secret,
        force,
    })
}

async fn write_http_json(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn handle_webhook_conn(
    mut stream: TcpStream,
    auto_update_flag: Arc<AtomicBool>,
    webhook_secret: Arc<RwLock<String>>,
    update_notify: Arc<Notify>,
) {
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };

    let raw = String::from_utf8_lossy(&buf[..n]);
    let Some(req) = parse_http_request(&raw) else {
        write_http_json(&mut stream, "400 Bad Request", r#"{"ok":false,"error":"bad_request"}"#).await;
        return;
    };

    if req.method == "GET" && (req.path == "/" || req.path == "/health") {
        let enabled = auto_update_flag.load(Ordering::Relaxed);
        let body = format!(
            r#"{{"ok":true,"sha":"{}","auto_update":{enabled}}}"#,
            short_sha(BUILD_SHA)
        );
        write_http_json(&mut stream, "200 OK", &body).await;
        return;
    }

    if req.method == "POST"
        && (req.path == "/webhook" || req.path == "/update" || req.path == "/")
    {
        let expected = webhook_secret
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let provided = req.header_secret.or(req.query_secret).unwrap_or_default();

        if expected.is_empty() || !constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
            write_http_json(
                &mut stream,
                "401 Unauthorized",
                r#"{"ok":false,"error":"invalid_secret"}"#,
            )
            .await;
            return;
        }

        if !req.force && !auto_update_flag.load(Ordering::Relaxed) {
            write_http_json(
                &mut stream,
                "200 OK",
                r#"{"ok":true,"status":"auto_update_disabled"}"#,
            )
            .await;
            return;
        }

        eprintln!("[AutoUpdate] webhook diterima, memicu pengecekan update instan...");
        update_notify.notify_one();
        write_http_json(
            &mut stream,
            "202 Accepted",
            r#"{"ok":true,"status":"triggered"}"#,
        )
        .await;
        return;
    }

    write_http_json(&mut stream, "404 Not Found", r#"{"ok":false,"error":"not_found"}"#).await;
}

pub async fn run_webhook_server(
    auto_update_flag: Arc<AtomicBool>,
    webhook_secret: Arc<RwLock<String>>,
    update_notify: Arc<Notify>,
) {
    let bind_addr = webhook_bind_addr();
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(8));
    loop {
        match TcpListener::bind(&bind_addr).await {
            Ok(listener) => {
                eprintln!("[AutoUpdate] webhook listener aktif di http://{bind_addr}");
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                                drop(stream);
                                continue;
                            };
                            let flag = Arc::clone(&auto_update_flag);
                            let sec = Arc::clone(&webhook_secret);
                            let notify = Arc::clone(&update_notify);
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    handle_webhook_conn(stream, flag, sec, notify),
                                )
                                .await;
                            });
                        }
                        Err(e) => {
                            eprintln!("[AutoUpdate] accept webhook error: {e}");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("[AutoUpdate] gagal bind webhook {bind_addr}: {e}");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    }
}

pub async fn run_auto_updater(
    client_slot: Arc<Mutex<Option<Arc<whatsapp_rust::prelude::Client>>>>,
    auto_update_flag: Arc<AtomicBool>,
    extra_owners: Arc<RwLock<Vec<String>>>,
    http: ureq::Agent,
    update_notify: Arc<Notify>,
) {
    let start_at = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut ticker = tokio::time::interval_at(start_at, Duration::from_secs(CHECK_INTERVAL_SECS));
    let mut cached_etag: Option<String> = None;

    loop {
        let triggered_by_webhook = tokio::select! {
            _ = ticker.tick() => false,
            _ = update_notify.notified() => true,
        };

        if !auto_update_flag.load(Ordering::Relaxed) {
            continue;
        }

        let mut release_opt: Option<ReleaseInfo> = None;
        let attempts = if triggered_by_webhook { 2 } else { 1 };

        for attempt in 0..attempts {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            let agent = http.clone();
            let etag_param = if triggered_by_webhook {
                None
            } else {
                cached_etag.clone()
            };

            match tokio::task::spawn_blocking(move || {
                fetch_release_conditional(&agent, etag_param.as_deref())
            })
            .await
            {
                Ok(Ok(ReleaseCheck::NotModified)) => break,
                Ok(Ok(ReleaseCheck::Available(rel))) => {
                    if rel.etag.is_some() {
                        cached_etag = rel.etag.clone();
                    }
                    if rel.sha != BUILD_SHA {
                        release_opt = Some(rel);
                        break;
                    }
                }
                Ok(Err(e)) => {
                    eprintln!("[AutoUpdate] cek release gagal: {e}");
                }
                Err(_) => {}
            }
        }

        let Some(release) = release_opt else {
            continue;
        };

        eprintln!(
            "[AutoUpdate] versi baru terdeteksi: {} -> {}",
            short_sha(BUILD_SHA),
            release.short_sha
        );

        let agent2 = http.clone();
        let expected = release.sha256.clone();
        let exe_path = match tokio::task::spawn_blocking(move || {
            download_and_swap_binary(&agent2, &expected)
        })
        .await
        {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                eprintln!("[AutoUpdate] gagal memperbarui binary: {e}");
                continue;
            }
            Err(_) => continue,
        };

        let client_opt = client_slot.lock().ok().and_then(|g| g.clone());
        if let Some(client) = client_opt {
            let trigger_label = if triggered_by_webhook {
                "Webhook Instan"
            } else {
                "Polling Berkala"
            };
            let notice = format!(
                "*AUTO UPDATE*\n\
                 ────────────────\n\
                 Versi : {} -> {}\n\
                 Pemicu : {trigger_label}\n\
                 Status : Memulai ulang bot...",
                short_sha(BUILD_SHA),
                release.short_sha
            );
            let mut msg = wa::Message::default();
            msg.conversation = Some(notice);

            let mut target_jids = Vec::new();
            if let Some(pn) = client.pn() {
                if let Some(j) = phone_to_jid(pn.user_base()) {
                    target_jids.push(j);
                }
            }
            if let Ok(owners) = extra_owners.read() {
                for num in owners.iter() {
                    if let Some(j) = phone_to_jid(num) {
                        if !target_jids.contains(&j) {
                            target_jids.push(j);
                        }
                    }
                }
            }

            for jid in target_jids {
                let _ = client.send_message(jid, msg.clone()).await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        restart_self(exe_path);
    }
}

fn extended_path() -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let current = std::env::var("PATH").unwrap_or_default();
    if current.is_empty() {
        format!("{home}/.local/bin:/usr/local/bin:/usr/bin:/bin")
    } else {
        format!("{home}/.local/bin:/usr/local/bin:{current}")
    }
}

fn find_opentunnel_bin() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let candidates = [
        PathBuf::from(format!("{home}/.local/bin/opentunnel")),
        PathBuf::from("/usr/local/bin/opentunnel"),
        PathBuf::from("/usr/bin/opentunnel"),
    ];
    for path in candidates {
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(':') {
            if dir.is_empty() {
                continue;
            }
            let p = PathBuf::from(dir).join("opentunnel");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn find_host_in_line(line: &str) -> Option<String> {
    for raw_tok in line.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '/' | '"' | '\'' | ',' | '(' | ')' | '[' | ']' | ':' | '@' | ';' | '<' | '>'
            )
    }) {
        let tok = raw_tok.trim_matches(|c: char| c == '.' || c == '-').to_ascii_lowercase();
        if tok.len() > ".opentunnel.xyz".len()
            && tok.ends_with(".opentunnel.xyz")
            && tok
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            return Some(tok);
        }
    }
    None
}

fn extract_opentunnel_host(raw: &str, target_port: Option<u16>) -> Option<String> {
    let cleaned = strip_ansi(raw);
    if let Some(port) = target_port {
        let needle = format!(":{port}");
        for line in cleaned.lines() {
            if line.contains(&needle) {
                if let Some(host) = find_host_in_line(line) {
                    return Some(host);
                }
            }
        }
    }
    for line in cleaned.lines() {
        if let Some(host) = find_host_in_line(line) {
            return Some(host);
        }
    }
    None
}

async fn ensure_opentunnel_cli() -> Result<PathBuf, String> {
    if let Some(bin) = find_opentunnel_bin() {
        return Ok(bin);
    }

    let path_env = extended_path();
    let mut install_cmd = tokio::process::Command::new("sh");
    install_cmd
        .args(["-c", "curl -fsSL https://opentunnel.xyz/install | sh"])
        .env("PATH", &path_env)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), install_cmd.output())
        .await
        .map_err(|_| "instalasi OpenTunnel melewati batas waktu (60 detik)".to_string())?
        .map_err(|e| format!("gagal menjalankan installer OpenTunnel: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "instalasi OpenTunnel gagal".to_string()
        } else {
            err
        });
    }

    find_opentunnel_bin()
        .ok_or_else(|| "binary opentunnel tidak ditemukan setelah instalasi".to_string())
}

async fn provision_opentunnel_url(port: u16) -> Result<String, String> {
    let bin = ensure_opentunnel_cli().await?;
    let path_env = extended_path();

    let mut list_cmd = tokio::process::Command::new(&bin);
    list_cmd
        .args(["route", "list"])
        .env("PATH", &path_env)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Ok(Ok(list_out)) =
        tokio::time::timeout(Duration::from_secs(15), list_cmd.output()).await
    {
        if list_out.status.success() {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&list_out.stdout),
                String::from_utf8_lossy(&list_out.stderr)
            );
            if let Some(host) = extract_opentunnel_host(&combined, Some(port)) {
                return Ok(format!("http://{host}"));
            }
        }
    }

    let target = format!("127.0.0.1:{port}");
    let mut add_cmd = tokio::process::Command::new(&bin);
    add_cmd
        .args(["route", "add", &target, "--name", "@"])
        .env("PATH", &path_env)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let add_out = tokio::time::timeout(Duration::from_secs(20), add_cmd.output())
        .await
        .map_err(|_| "opentunnel route add melewati batas waktu (20 detik)".to_string())?
        .map_err(|e| format!("gagal menjalankan opentunnel route add: {e}"))?;

    let combined_add = format!(
        "{}\n{}",
        String::from_utf8_lossy(&add_out.stdout),
        String::from_utf8_lossy(&add_out.stderr)
    );
    if let Some(host) = extract_opentunnel_host(&combined_add, None) {
        return Ok(format!("http://{host}"));
    }

    let mut list_cmd2 = tokio::process::Command::new(&bin);
    list_cmd2
        .args(["route", "list"])
        .env("PATH", &path_env)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Ok(Ok(list_out)) =
        tokio::time::timeout(Duration::from_secs(15), list_cmd2.output()).await
    {
        let combined_list = format!(
            "{}\n{}",
            String::from_utf8_lossy(&list_out.stdout),
            String::from_utf8_lossy(&list_out.stderr)
        );
        if let Some(host) = extract_opentunnel_host(&combined_list, Some(port)) {
            return Ok(format!("http://{host}"));
        }
    }

    let detail = strip_ansi(&combined_add).trim().to_string();
    if detail.is_empty() {
        Err("hostname OpenTunnel tidak muncul dari output CLI".to_string())
    } else {
        Err(format!("gagal mendapatkan domain OpenTunnel: {detail}"))
    }
}

fn parse_public_ipv4(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let ip: std::net::Ipv4Addr = trimmed.parse().ok()?;
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
    {
        return None;
    }
    Some(ip.to_string())
}

fn detect_public_ipv4(agent: &ureq::Agent) -> Result<String, String> {
    if let Ok(env_ip) = std::env::var("UPDATE_PUBLIC_IP") {
        if let Some(ip) = parse_public_ipv4(&env_ip) {
            return Ok(ip);
        }
    }

    let endpoints = [
        "https://api4.ipify.org",
        "https://ipv4.icanhazip.com",
        "https://checkip.amazonaws.com",
        "https://ifconfig.me/ip",
    ];

    for url in endpoints {
        let Ok(mut resp) = agent
            .get(url)
            .header("User-Agent", USER_AGENT)
            .config()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .call()
        else {
            continue;
        };

        let Ok(body) = resp
            .body_mut()
            .with_config()
            .limit(256)
            .read_to_string()
        else {
            continue;
        };

        if let Some(ip) = parse_public_ipv4(&body) {
            return Ok(ip);
        }
    }

    Err("gagal mendeteksi IPv4 publik VPS".to_string())
}

async fn provision_default_webhook_url(agent: ureq::Agent, port: u16) -> Result<String, String> {
    let ip_res = tokio::task::spawn_blocking(move || detect_public_ipv4(&agent))
        .await
        .map_err(|e| format!("task deteksi IP gagal: {e}"))?;

    if let Ok(ip) = ip_res {
        return Ok(format!("http://{ip}:{port}"));
    }

    provision_opentunnel_url(port).await
}

async fn sync_github_secrets(url: Option<&str>, secret: &str) -> Result<(), String> {
    let mut pairs: Vec<(&str, String)> = vec![("UPDATE_WEBHOOK_SECRET", secret.to_string())];
    if let Some(u) = url {
        pairs.push(("UPDATE_WEBHOOK_URL", u.to_string()));
    }

    for (key, val) in pairs {
        let mut cmd = tokio::process::Command::new("gh");
        cmd.args(["secret", "set", key, "-R", GITHUB_REPO, "--body", &val])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        if std::env::var_os("GH_CONFIG_DIR").is_none()
            && std::path::Path::new("/workspace/.config/gh").exists()
        {
            cmd.env("GH_CONFIG_DIR", "/workspace/.config/gh");
        }
        let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
            .await
            .map_err(|_| format!("gh secret set {key} melewati batas waktu (20 detik)"))?
            .map_err(|e| format!("gh CLI tidak tersedia: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                format!("gh secret set {key} gagal")
            } else {
                err
            });
        }
    }
    Ok(())
}

impl Command for AutoUpdate {
    fn name(&self) -> &'static str {
        "autoupdate"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["update", "up"]
    }

    fn description(&self) -> &'static str {
        "Atur auto-update instan atau update manual"
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            if !is_owner(ctx, bot).await {
                ctx.reply_quoting("Perintah ini khusus untuk *Owner* bot.").await?;
                return Ok(());
            }

            let trimmed = args.trim();
            let (subcmd, rest) = match trimmed.split_once(char::is_whitespace) {
                Some((s, r)) => (s.trim().to_lowercase(), r.trim()),
                None => (trimmed.to_lowercase(), ""),
            };

            match subcmd.as_str() {
                "on" | "aktif" | "1" | "enable" => {
                    bot.set_auto_update(true);
                    let port = webhook_port();
                    let secret = bot.get_webhook_secret();

                    if let Some(existing) = bot.get_webhook_url() {
                        let sync_note = match sync_github_secrets(Some(&existing), &secret).await {
                            Ok(()) => "Sinkron GitHub Secrets : Berhasil".to_string(),
                            Err(e) => format!("Sinkron GitHub Secrets : Gagal - {e}"),
                        };
                        ctx.reply_quoting(format!(
                            "*AUTO UPDATE AKTIF*\n\
                             ────────────────\n\
                             Webhook : `{existing}`\n\
                             {sync_note}\n\
                             Cadangan : Polling ETag tiap 10 menit"
                        ))
                        .await?;
                        return Ok(());
                    }

                    let _ = ctx.react("⏳").await;
                    let http_clone = bot.http.clone();
                    match provision_default_webhook_url(http_clone, port).await {
                        Ok(url) => {
                            bot.set_webhook_url(Some(url.clone()));
                            let sync_note = match sync_github_secrets(Some(&url), &secret).await {
                                Ok(()) => "Sinkron GitHub Secrets : Berhasil".to_string(),
                                Err(e) => format!("Sinkron GitHub Secrets : Gagal - {e}"),
                            };
                            let _ = ctx.react("✅").await;
                            ctx.reply_quoting(format!(
                                "*AUTO UPDATE AKTIF*\n\
                                 ────────────────\n\
                                 Webhook : `{url}`\n\
                                 {sync_note}\n\
                                 Cadangan : Polling ETag tiap 10 menit"
                            ))
                            .await?;
                        }
                        Err(e) => {
                            let _ = ctx.react("⚠️").await;
                            ctx.reply_quoting(format!(
                                "*AUTO UPDATE AKTIF*\n\
                                 ────────────────\n\
                                 Listener : `0.0.0.0:{port}`\n\
                                 Auto Webhook : Gagal - {e}\n\
                                 Cadangan : Polling ETag tiap 10 menit\n\n\
                                 _Coba ulang dengan `/update webhook auto` atau isi manual `/update webhook <url>`._"
                            ))
                            .await?;
                        }
                    }
                }
                "off" | "mati" | "0" | "disable" => {
                    bot.set_auto_update(false);
                    ctx.reply_quoting(
                        "*AUTO UPDATE NONAKTIF*\n\
                         ────────────────\n\
                         Gunakan `/update now` untuk memperbarui secara manual.",
                    )
                    .await?;
                }
                "rotate" | "rotatesecret" => {
                    let new_secret = generate_webhook_secret();
                    bot.set_webhook_secret(new_secret.clone());
                    let url = bot.get_webhook_url();
                    let sync_note = match sync_github_secrets(url.as_deref(), &new_secret).await {
                        Ok(()) => "Sinkron GitHub Secrets : Berhasil".to_string(),
                        Err(e) => format!("Sinkron GitHub Secrets : Gagal - {e}"),
                    };
                    ctx.reply_quoting(format!(
                        "*WEBHOOK SECRET DIPERBARUI*\n\
                         ────────────────\n\
                         Secret : `{new_secret}`\n\
                         {sync_note}"
                    ))
                    .await?;
                }
                "webhook" | "tunnel" | "hook" => {
                    let port = webhook_port();
                    let secret = bot.get_webhook_secret();

                    if rest.is_empty() {
                        let current_url = bot
                            .get_webhook_url()
                            .unwrap_or_else(|| "Belum diatur".to_string());
                        let text = format!(
                            "*WEBHOOK AUTO UPDATE*\n\
                             ────────────────\n\
                             Listener : `0.0.0.0:{port}`\n\
                             URL Webhook : `{current_url}`\n\
                             Secret : `{secret}`\n\n\
                             *Perintah:*\n\
                             • `/update webhook auto` — Auto-deteksi IPv4 publik VPS\n\
                             • `/update webhook opentunnel` — Generate domain OpenTunnel\n\
                             • `/update webhook <url>` — Set URL webhook manual\n\
                             • `/update webhook off` — Hapus URL webhook"
                        );
                        ctx.reply_quoting(text).await?;
                        return Ok(());
                    }

                    let lower_rest = rest.to_lowercase();
                    if lower_rest == "off" || lower_rest == "clear" || lower_rest == "hapus" {
                        bot.set_webhook_url(None);
                        ctx.reply_quoting("URL webhook dihapus. Bot memakai polling cadangan.").await?;
                        return Ok(());
                    }

                    if lower_rest == "opentunnel" || lower_rest == "tunnel" {
                        let _ = ctx.react("⏳").await;
                        match provision_opentunnel_url(port).await {
                            Ok(url) => {
                                bot.set_webhook_url(Some(url.clone()));
                                let sync_msg = match sync_github_secrets(Some(&url), &secret).await {
                                    Ok(()) => "GitHub Secrets `UPDATE_WEBHOOK_URL` & `UPDATE_WEBHOOK_SECRET` otomatis tersinkron.".to_string(),
                                    Err(e) => format!(
                                        "Tersimpan lokal, tapi sinkron `gh` gagal: {e}\n\n\
                                         Set manual di GitHub Secrets:\n\
                                         • `UPDATE_WEBHOOK_URL` = `{url}`\n\
                                         • `UPDATE_WEBHOOK_SECRET` = `{secret}`"
                                    ),
                                };
                                let _ = ctx.react("✅").await;
                                ctx.reply_quoting(format!(
                                    "*WEBHOOK OPENTUNNEL AKTIF*\n\
                                     ────────────────\n\
                                     Target : `127.0.0.1:{port}`\n\
                                     URL : `{url}`\n\
                                     {sync_msg}"
                                ))
                                .await?;
                            }
                            Err(e) => {
                                let _ = ctx.react("❌").await;
                                ctx.reply_quoting(format!("Gagal auto-generate OpenTunnel: {e}"))
                                    .await?;
                            }
                        }
                        return Ok(());
                    }

                    if lower_rest == "auto"
                        || lower_rest == "generate"
                        || lower_rest == "gen"
                        || lower_rest == "ip"
                        || lower_rest == "vps"
                    {
                        let _ = ctx.react("⏳").await;
                        let http_clone = bot.http.clone();
                        match provision_default_webhook_url(http_clone, port).await {
                            Ok(url) => {
                                bot.set_webhook_url(Some(url.clone()));
                                let sync_msg = match sync_github_secrets(Some(&url), &secret).await {
                                    Ok(()) => "GitHub Secrets `UPDATE_WEBHOOK_URL` & `UPDATE_WEBHOOK_SECRET` otomatis tersinkron.".to_string(),
                                    Err(e) => format!(
                                        "Tersimpan lokal, tapi sinkron `gh` gagal: {e}\n\n\
                                         Set manual di GitHub Secrets:\n\
                                         • `UPDATE_WEBHOOK_URL` = `{url}`\n\
                                         • `UPDATE_WEBHOOK_SECRET` = `{secret}`"
                                    ),
                                };
                                let _ = ctx.react("✅").await;
                                ctx.reply_quoting(format!(
                                    "*WEBHOOK VPS AKTIF*\n\
                                     ────────────────\n\
                                     Listener : `0.0.0.0:{port}`\n\
                                     URL : `{url}`\n\
                                     {sync_msg}"
                                ))
                                .await?;
                            }
                            Err(e) => {
                                let _ = ctx.react("❌").await;
                                ctx.reply_quoting(format!("Gagal auto-deteksi URL webhook: {e}"))
                                    .await?;
                            }
                        }
                        return Ok(());
                    }

                    let clean_url = rest.trim().trim_end_matches('/').to_string();
                    if !clean_url.starts_with("http://") && !clean_url.starts_with("https://") {
                        ctx.reply_quoting(
                            "URL harus diawali `https://` atau `http://`.\nGunakan `/update webhook auto` untuk generate otomatis.",
                        )
                        .await?;
                        return Ok(());
                    }

                    bot.set_webhook_url(Some(clean_url.clone()));
                    let sync_msg = match sync_github_secrets(Some(&clean_url), &secret).await {
                        Ok(()) => "GitHub Secrets `UPDATE_WEBHOOK_URL` & `UPDATE_WEBHOOK_SECRET` otomatis tersinkron.".to_string(),
                        Err(e) => format!(
                            "Tersimpan lokal, tapi sinkron `gh` gagal: {e}\n\n\
                             Set manual di GitHub Secrets:\n\
                             • `UPDATE_WEBHOOK_URL` = `{clean_url}`\n\
                             • `UPDATE_WEBHOOK_SECRET` = `{secret}`"
                        ),
                    };

                    ctx.reply_quoting(format!(
                        "*WEBHOOK TERSIMPAN*\n\
                         ────────────────\n\
                         URL : `{clean_url}`\n\
                         {sync_msg}"
                    ))
                    .await?;
                }
                "now" | "cek" | "check" | "force" => {
                    let force = subcmd == "force";
                    let _ = ctx.react("⏳").await;

                    let agent = bot.http.clone();
                    let release = match tokio::task::spawn_blocking(move || {
                        fetch_latest_release(&agent)
                    })
                    .await
                    {
                        Ok(Ok(r)) => r,
                        Ok(Err(e)) => {
                            ctx.reply_quoting(format!("Gagal mengecek update: {e}")).await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Task update gagal: {e}")).await?;
                            return Ok(());
                        }
                    };

                    if !force && release.sha == BUILD_SHA {
                        ctx.reply_quoting(format!(
                            "*UPDATE*\n\
                             ────────────────\n\
                             Versi : `{}`\n\
                             Status : Sudah versi terbaru",
                            short_sha(BUILD_SHA)
                        ))
                        .await?;
                        let _ = ctx.react("✅").await;
                        return Ok(());
                    }

                    ctx.reply_quoting(format!(
                        "*MENGUNDUH UPDATE*\n\
                         ────────────────\n\
                         Versi : `{}` -> `{}`\n\
                         Build : {}",
                        short_sha(BUILD_SHA),
                        release.short_sha,
                        release.built_at
                    ))
                    .await?;

                    let agent2 = bot.http.clone();
                    let expected = release.sha256.clone();
                    let exe_path = match tokio::task::spawn_blocking(move || {
                        download_and_swap_binary(&agent2, &expected)
                    })
                    .await
                    {
                        Ok(Ok(p)) => p,
                        Ok(Err(e)) => {
                            ctx.reply_quoting(format!("Update gagal: {e}")).await?;
                            return Ok(());
                        }
                        Err(e) => {
                            ctx.reply_quoting(format!("Task update gagal: {e}")).await?;
                            return Ok(());
                        }
                    };

                    let _ = ctx
                        .reply_quoting("Update selesai diverifikasi. Memulai ulang bot...")
                        .await;
                    let _ = ctx.react("✅").await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    restart_self(exe_path);
                }
                _ => {
                    let status = if bot.is_auto_update() {
                        "Aktif — Webhook instan + polling 10m"
                    } else {
                        "Nonaktif"
                    };
                    let url_str = bot
                        .get_webhook_url()
                        .unwrap_or_else(|| "Belum diatur".to_string());
                    let text = format!(
                        "*AUTO UPDATE*\n\
                         ────────────────\n\
                         Status : {status}\n\
                         Versi : `{}`\n\
                         Webhook : `{url_str}`\n\n\
                         • `/autoupdate on` — Aktifkan + auto IPv4 VPS\n\
                         • `/autoupdate off` — Matikan auto-update\n\
                         • `/update webhook auto` — Auto-deteksi IPv4 VPS\n\
                         • `/update webhook opentunnel` — Pakai OpenTunnel\n\
                         • `/update webhook <url>` — Set URL manual\n\
                         • `/update rotate` — Ganti secret webhook\n\
                         • `/update now` — Cek & update sekarang\n\
                         • `/update force` — Paksa pasang ulang latest",
                        short_sha(BUILD_SHA)
                    );
                    ctx.reply_quoting(text).await?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h = Sha256Hasher::new();
        h.update(b"a");
        h.update(b"bc");
        assert_eq!(
            h.finalize(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_webhook_headers_and_query() {
        let raw = "POST /webhook?secret=abc HTTP/1.1\r\nHost: localhost\r\nX-Update-Secret: topsecret\r\nX-Update-Force: 1\r\n\r\n";
        let req = parse_http_request(raw).expect("valid request");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/webhook");
        assert_eq!(req.query_secret.as_deref(), Some("abc"));
        assert_eq!(req.header_secret.as_deref(), Some("topsecret"));
        assert!(req.force);
    }

    #[test]
    fn constant_time_secret_check() {
        assert!(constant_time_eq(b"secret123", b"secret123"));
        assert!(!constant_time_eq(b"secret123", b"secret124"));
        assert!(!constant_time_eq(b"secret123", b"secret12"));
    }

    #[test]
    fn validates_public_ipv4() {
        assert_eq!(parse_public_ipv4(" 194.233.81.167\n").as_deref(), Some("194.233.81.167"));
        assert!(parse_public_ipv4("127.0.0.1").is_none());
        assert!(parse_public_ipv4("10.0.0.5").is_none());
        assert!(parse_public_ipv4("192.168.1.10").is_none());
        assert!(parse_public_ipv4("not-an-ip").is_none());
    }

    #[test]
    fn extracts_opentunnel_host_for_target_port() {
        let output = "\
            127.0.0.1:8080 -> \x1b[32malpha-node.opentunnel.xyz\x1b[0m\n\
            127.0.0.1:9876 -> \x1b[32mbot-hook-99.opentunnel.xyz\x1b[0m\n";
        assert_eq!(
            extract_opentunnel_host(output, Some(9876)).as_deref(),
            Some("bot-hook-99.opentunnel.xyz")
        );
        assert_eq!(
            extract_opentunnel_host("Route created: fresh-123.opentunnel.xyz", None).as_deref(),
            Some("fresh-123.opentunnel.xyz")
        );
    }
}
