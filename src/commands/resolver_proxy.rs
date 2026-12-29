use std::collections::{HashMap, HashSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::resolver::USER_AGENT;

const DEFAULT_PROXY_SOURCE: &str = "https://api.proxyscrape.com/v4/free-proxy-list/get?request=display_proxies&proxy_format=protocolipport&format=text&country=id";
const DEFAULT_REFRESH_SECS: u64 = 1800;
const SOURCE_FAILURE_RETRY_SECS: u64 = 60;
const BASE_COOLDOWN_SECS: u64 = 45;
const MAX_COOLDOWN_SECS: u64 = 900;
const DEFAULT_MAX_CANDIDATES: usize = 4;
const MAX_SOURCE_BYTES: u64 = 512 * 1024;
const SOURCE_TIMEOUT_SECS: u64 = 10;
const LIVENESS_SCAN_LIMIT: usize = 96;
const LIVENESS_THREADS: usize = 12;
const LIVENESS_TIMEOUT_MS: u64 = 900;

#[derive(Debug, Clone)]
struct Config {
    disabled: bool,
    explicit: Vec<String>,
    source: Option<String>,
    refresh: Duration,
    max_candidates: usize,
    check_liveness: bool,
}

impl Config {
    fn from_env() -> Self {
        let explicit_raw = env_trim("WA_MEDIA_PROXY").or_else(|| env_trim("WA_MEDIA_PROXIES"));
        let explicit = explicit_raw
            .as_deref()
            .map(parse_proxy_list)
            .unwrap_or_default();
        let disabled = env_flag("WA_MEDIA_PROXY_DISABLE") || env_flag("WA_MEDIA_PROXY_OFF");
        let source = if explicit_raw.is_some() {
            None
        } else {
            match env_trim("WA_MEDIA_PROXY_SOURCE") {
                Some(v) if is_disabled_value(&v) => None,
                Some(v) => Some(v),
                None => Some(DEFAULT_PROXY_SOURCE.to_string()),
            }
        };
        let refresh_secs = env_trim("WA_MEDIA_PROXY_REFRESH_SECS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_REFRESH_SECS)
            .max(30);
        let max_candidates = env_trim("WA_MEDIA_PROXY_MAX_CANDIDATES")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_CANDIDATES)
            .clamp(1, 8);
        let check_liveness = env_trim("WA_MEDIA_PROXY_CHECK")
            .map(|v| !is_disabled_value(&v))
            .unwrap_or(true)
            && !env_flag("WA_MEDIA_PROXY_NO_CHECK");
        Self {
            disabled,
            explicit,
            source,
            refresh: Duration::from_secs(refresh_secs),
            max_candidates,
            check_liveness,
        }
    }
}

fn env_trim(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_flag(name: &str) -> bool {
    env_trim(name)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn is_disabled_value(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "off" | "0" | "false" | "none" | "disable"
    )
}

#[derive(Debug, Clone)]
struct Entry {
    url: String,
    failures: u32,
    cooldown_until: Option<Instant>,
    last_success: Option<Instant>,
}

impl Entry {
    fn new(url: String) -> Self {
        Self {
            url,
            failures: 0,
            cooldown_until: None,
            last_success: None,
        }
    }

    fn is_available(&self, now: Instant) -> bool {
        self.cooldown_until.map_or(true, |until| now >= until)
    }

    fn score(&self) -> (u32, u8) {
        (
            self.failures,
            if self.last_success.is_some() { 0 } else { 1 },
        )
    }
}

#[derive(Debug, Default)]
struct ProxyPool {
    entries: Vec<Entry>,
    fetched_at: Option<Instant>,
    refreshing: bool,
}

impl ProxyPool {
    fn needs_refresh(&self, now: Instant, refresh: Duration) -> bool {
        self.entries.is_empty()
            || self.fetched_at.map_or(true, |fetched| {
                now.saturating_duration_since(fetched) >= refresh
            })
    }

    fn replace(&mut self, urls: &[String]) {
        let previous: HashMap<&str, &Entry> =
            self.entries.iter().map(|e| (e.url.as_str(), e)).collect();
        self.entries = urls
            .iter()
            .map(|url| match previous.get(url.as_str()) {
                Some(old) => Entry {
                    url: url.clone(),
                    failures: old.failures,
                    cooldown_until: old.cooldown_until,
                    last_success: old.last_success,
                },
                None => Entry::new(url.clone()),
            })
            .collect();
    }

    fn candidate_urls(&self, now: Instant, limit: usize) -> Vec<String> {
        let mut available: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|entry| entry.is_available(now))
            .collect();
        available.sort_by_key(|entry| entry.score());
        available
            .into_iter()
            .take(limit)
            .map(|entry| entry.url.clone())
            .collect()
    }

    fn entry_mut(&mut self, url: &str) -> &mut Entry {
        if let Some(index) = self.entries.iter().position(|entry| entry.url == url) {
            return &mut self.entries[index];
        }
        self.entries.push(Entry::new(url.to_string()));
        self.entries.last_mut().expect("just pushed")
    }

    fn record_success(&mut self, url: &str, now: Instant) {
        let entry = self.entry_mut(url);
        entry.failures = 0;
        entry.cooldown_until = None;
        entry.last_success = Some(now);
    }

    fn record_failure(&mut self, url: &str, now: Instant) {
        let entry = self.entry_mut(url);
        entry.failures = entry.failures.saturating_add(1);
        let exponent = entry.failures.saturating_sub(1).min(4);
        let secs = BASE_COOLDOWN_SECS
            .saturating_mul(1u64 << exponent)
            .min(MAX_COOLDOWN_SECS);
        entry.cooldown_until = now.checked_add(Duration::from_secs(secs));
    }
}

static POOL: OnceLock<Mutex<ProxyPool>> = OnceLock::new();

fn pool() -> MutexGuard<'static, ProxyPool> {
    POOL.get_or_init(|| Mutex::new(ProxyPool::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(bracketed) = hostport.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn host_matches(host: &str, suffixes: &[&str]) -> bool {
    suffixes
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

/// True when the URL is TikTok/YouTube and its Worker resolution can use the optional proxy path.
pub fn url_uses_proxy(url: &str) -> bool {
    let Some(host) = url_host(url) else {
        return false;
    };
    host_matches(
        &host,
        &[
            "tiktok.com",
            "tiktokv.com",
            "tiktokv.us",
            "youtube.com",
            "youtu.be",
            "youtube-nocookie.com",
        ],
    )
}

/// True when the URL is YouTube (parallel direct retries first, proxy only as fallback).
pub fn url_is_youtube(url: &str) -> bool {
    let Some(host) = url_host(url) else {
        return false;
    };
    host_matches(&host, &["youtube.com", "youtu.be", "youtube-nocookie.com"])
}

/// Choose up to `max_candidates` healthy proxies for the next resolver request.
pub fn select_candidates(agent: &ureq::Agent) -> Vec<String> {
    let cfg = Config::from_env();
    if cfg.disabled {
        return Vec::new();
    }
    let now = Instant::now();

    if !cfg.explicit.is_empty() {
        let mut pool = pool();
        if pool.entries.is_empty() {
            pool.replace(&cfg.explicit);
        }
        return pool.candidate_urls(now, cfg.max_candidates);
    }

    let Some(source) = cfg.source.as_deref() else {
        return Vec::new();
    };

    let should_fetch = {
        let mut pool = pool();
        if pool.needs_refresh(now, cfg.refresh) && !pool.refreshing {
            pool.refreshing = true;
            true
        } else {
            false
        }
    };

    if should_fetch {
        let fetched = fetch_proxy_source(agent, source).map(|urls| {
            if cfg.check_liveness {
                filter_reachable(urls)
            } else {
                urls
            }
        });
        let mut pool = pool();
        pool.refreshing = false;
        match fetched {
            Ok(urls) if !urls.is_empty() => {
                pool.replace(&urls);
                pool.fetched_at = Some(now);
            }
            _ => {
                let retry = cfg
                    .refresh
                    .min(Duration::from_secs(SOURCE_FAILURE_RETRY_SECS));
                pool.fetched_at = now.checked_sub(cfg.refresh.saturating_sub(retry));
            }
        }
    }

    pool().candidate_urls(now, cfg.max_candidates)
}

/// Record that a proxy served a request the Worker had to route through it.
pub fn report_success(proxy: &str) {
    pool().record_success(proxy, Instant::now());
}

/// Put a failed proxy on exponential cooldown so rotation picks another one.
pub fn report_failure(proxy: &str) {
    pool().record_failure(proxy, Instant::now());
}

fn fetch_proxy_source(agent: &ureq::Agent, source: &str) -> Result<Vec<String>, String> {
    let mut resp = agent
        .get(source)
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(SOURCE_TIMEOUT_SECS)))
        .build()
        .header("User-Agent", USER_AGENT)
        .header("Accept", "text/plain")
        .call()
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("status {status}"));
    }
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_SOURCE_BYTES)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let urls = parse_proxy_list(&body);
    if urls.is_empty() {
        return Err("daftar proxy kosong".to_string());
    }
    Ok(urls)
}

fn proxy_host_port(proxy: &str) -> Option<(String, u16)> {
    let (_, rest) = proxy.split_once("://")?;
    let hostport = rest.rsplit('@').next()?;
    let (host, port_raw) = hostport.rsplit_once(':')?;
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let port: u16 = port_raw.parse().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

fn tcp_reachable(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
}

/// Keep only proxies accepting a TCP connection right now, checking a bounded prefix in parallel.
fn filter_reachable(urls: Vec<String>) -> Vec<String> {
    let candidates: Vec<String> = urls.into_iter().take(LIVENESS_SCAN_LIMIT).collect();
    if candidates.is_empty() {
        return candidates;
    }
    let timeout = Duration::from_millis(LIVENESS_TIMEOUT_MS);
    let next = AtomicUsize::new(0);
    let flags: Vec<AtomicBool> = (0..candidates.len())
        .map(|_| AtomicBool::new(false))
        .collect();
    std::thread::scope(|scope| {
        let workers = LIVENESS_THREADS.min(candidates.len()).max(1);
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= candidates.len() {
                    break;
                }
                if let Some((host, port)) = proxy_host_port(&candidates[index]) {
                    if tcp_reachable(&host, port, timeout) {
                        flags[index].store(true, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let reachable: Vec<String> = candidates
        .into_iter()
        .zip(flags)
        .filter_map(|(url, flag)| flag.load(Ordering::Relaxed).then_some(url))
        .collect();
    crate::trim_process_memory();
    reachable
}

fn parse_proxy_list(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(proxy) = normalize_proxy_entry(line) {
            if seen.insert(proxy.clone()) {
                out.push(proxy);
            }
        }
    }
    out
}

fn normalize_proxy_entry(line: &str) -> Option<String> {
    let (scheme_raw, rest) = line.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if !matches!(
        scheme.as_str(),
        "socks4" | "socks4a" | "socks5" | "socks5h" | "http"
    ) {
        return None;
    }
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() || rest.len() > 300 {
        return None;
    }
    if rest
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\\'))
    {
        return None;
    }
    let hostport = rest.rsplit('@').next()?;
    let (host, port_raw) = hostport.rsplit_once(':')?;
    if host.is_empty() || host.starts_with(':') {
        return None;
    }
    let port: u16 = port_raw.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some(format!("{scheme}://{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_and_normalizes_proxy_list() {
        let text = "# comment\r\nSOCKS4://1.2.3.4:1080\r\nsocks5://5.6.7.8:1080/\r\nhttp://user:pass@9.9.9.9:8080\r\nftp://1.1.1.1:21\r\nsocks5://bad\r\nsocks4://1.2.3.4:1080\r\n";
        assert_eq!(
            parse_proxy_list(text),
            vec![
                "socks4://1.2.3.4:1080".to_string(),
                "socks5://5.6.7.8:1080".to_string(),
                "http://user:pass@9.9.9.9:8080".to_string(),
            ]
        );
    }

    #[test]
    fn rejects_invalid_proxy_entries() {
        assert!(normalize_proxy_entry("socks5://").is_none());
        assert!(normalize_proxy_entry("socks5://1.2.3.4").is_none());
        assert!(normalize_proxy_entry("socks5://1.2.3.4:0").is_none());
        assert!(normalize_proxy_entry("socks5://1.2.3.4:99999").is_none());
        assert!(normalize_proxy_entry("socks5://1.2.3.4:1080/path").is_none());
        assert!(normalize_proxy_entry("socks5://1.2.3.4:1080?x=1").is_none());
        assert!(normalize_proxy_entry("https://1.2.3.4:1080").is_none());
    }

    #[test]
    fn detects_proxy_urls() {
        assert!(url_uses_proxy("https://www.tiktok.com/@a/video/1"));
        assert!(url_uses_proxy("https://vt.tiktok.com/ZSG7PxE17/"));
        assert!(url_uses_proxy("https://www.tiktokv.us/x"));
        assert!(url_uses_proxy("https://youtu.be/-SEKt_0pdHM"));
        assert!(url_uses_proxy(
            "https://www.youtube.com/watch?v=-SEKt_0pdHM"
        ));
        assert!(url_uses_proxy(
            "https://music.youtube.com/watch?v=-SEKt_0pdHM"
        ));
        assert!(url_is_youtube("https://youtu.be/-SEKt_0pdHM"));
        assert!(url_is_youtube(
            "https://www.youtube.com/watch?v=-SEKt_0pdHM"
        ));
        assert!(!url_is_youtube("https://www.tiktok.com/@a/video/1"));
        assert!(!url_is_youtube("https://notyoutube.com/x"));
        assert!(!url_is_youtube("not a url"));
        assert!(!url_uses_proxy("https://www.facebook.com/share/v/1/"));
        assert!(!url_uses_proxy("https://not-tiktok.com/x"));
        assert!(!url_uses_proxy("https://notyoutube.com/x"));
        assert!(!url_uses_proxy("not a url"));
    }

    #[test]
    fn extracts_proxy_host_and_port() {
        assert_eq!(
            proxy_host_port("socks4://1.2.3.4:1080"),
            Some(("1.2.3.4".to_string(), 1080))
        );
        assert_eq!(
            proxy_host_port("http://user:pass@9.9.9.9:8080"),
            Some(("9.9.9.9".to_string(), 8080))
        );
        assert_eq!(
            proxy_host_port("socks5://[::1]:1080"),
            Some(("::1".to_string(), 1080))
        );
        assert_eq!(proxy_host_port("socks4://1.2.3.4"), None);
        assert_eq!(proxy_host_port("not a proxy"), None);
    }

    #[test]
    fn pool_candidates_skip_cooled_down_proxies() {
        let mut pool = ProxyPool::default();
        pool.replace(&urls(&["socks4://a:1080", "socks4://b:1080"]));
        let now = Instant::now();
        assert_eq!(
            pool.candidate_urls(now, 3),
            urls(&["socks4://a:1080", "socks4://b:1080"])
        );

        pool.record_failure("socks4://a:1080", now);
        assert_eq!(pool.candidate_urls(now, 3), urls(&["socks4://b:1080"]));
        assert_eq!(
            pool.candidate_urls(now + Duration::from_secs(60), 3),
            urls(&["socks4://b:1080", "socks4://a:1080"])
        );
    }

    #[test]
    fn pool_prefers_proven_proxies_and_limits_candidates() {
        let mut pool = ProxyPool::default();
        pool.replace(&urls(&[
            "socks4://a:1080",
            "socks4://b:1080",
            "socks4://c:1080",
        ]));
        let now = Instant::now();
        pool.record_success("socks4://c:1080", now);
        assert_eq!(
            pool.candidate_urls(now, 2),
            urls(&["socks4://c:1080", "socks4://a:1080"])
        );
    }

    #[test]
    fn pool_replace_preserves_health_state() {
        let mut pool = ProxyPool::default();
        pool.replace(&urls(&["socks4://a:1080", "socks4://b:1080"]));
        let now = Instant::now();
        pool.record_success("socks4://b:1080", now);
        pool.record_failure("socks4://a:1080", now);
        pool.replace(&urls(&[
            "socks4://a:1080",
            "socks4://b:1080",
            "socks4://c:1080",
        ]));
        assert_eq!(
            pool.candidate_urls(now, 3),
            urls(&["socks4://b:1080", "socks4://c:1080"])
        );
    }

    #[test]
    fn failure_cooldown_grows_and_caps() {
        let mut pool = ProxyPool::default();
        pool.replace(&urls(&["socks4://a:1080"]));
        let now = Instant::now();
        for expected in [45u64, 90, 180, 360, 720, 720, 720] {
            pool.record_failure("socks4://a:1080", now);
            assert!(pool
                .candidate_urls(now + Duration::from_secs(expected - 1), 1)
                .is_empty());
            assert_eq!(
                pool.candidate_urls(now + Duration::from_secs(expected), 1),
                urls(&["socks4://a:1080"])
            );
        }
    }
}
