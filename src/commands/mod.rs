use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Semaphore;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::MessageExt;

pub mod autoupdate;
pub mod brat;
pub mod facebook;
pub mod games;
pub mod group_access;
pub mod hd;
pub mod help;
pub mod instagram;
pub mod ping;
pub mod sticker;
pub mod sticker_video;
pub mod swgc;
pub mod tiktok;
pub mod uptime;
pub mod youtube;
pub mod private_mode;
pub mod ytmp3;
pub mod owner;
pub mod online;
pub mod rate_limit;
pub mod rvo;
pub mod resolver;
pub mod resolver_proxy;

pub type CommandResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone)]
pub struct CommandMeta {
    pub name: &'static str,
    pub description: &'static str,
}

const SETTINGS_FILE: &str = "bot_settings.json";
pub(crate) const FONT_DATA: &[u8] = include_bytes!("../../assets/RobotoCondensed-Bold.ttf");

fn settings_path() -> std::path::PathBuf {
    crate::cli::data_file(SETTINGS_FILE)
}

pub fn normalize_phone_number(raw: &str) -> Option<String> {
    let mut digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }

    if digits.starts_with('0') {
        digits = format!("62{}", &digits[1..]);
    } else if digits.starts_with('8') && digits.len() >= 9 && digits.len() <= 13 {
        digits = format!("62{}", digits);
    }

    if digits.len() < 8 || digits.len() > 16 {
        return None;
    }

    Some(digits)
}

struct BotSettings {
    private_mode: bool,
    auto_update: bool,
    owners: Vec<String>,
    group_mode: group_access::GroupMode,
    group_whitelist: Vec<String>,
    group_blacklist: Vec<String>,
    webhook_secret: String,
    webhook_url: Option<String>,
}

impl Default for BotSettings {
    fn default() -> Self {
        Self {
            private_mode: false,
            auto_update: false,
            owners: Vec::new(),
            group_mode: group_access::GroupMode::All,
            group_whitelist: Vec::new(),
            group_blacklist: Vec::new(),
            webhook_secret: String::new(),
            webhook_url: None,
        }
    }
}

fn load_settings() -> BotSettings {
    let mut st = BotSettings::default();
    let mut needs_persist = false;
    if let Ok(content) = std::fs::read_to_string(settings_path()) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
            st.private_mode = val.get("private_mode").and_then(|v| v.as_bool()).unwrap_or(false);
            st.auto_update = val.get("auto_update").and_then(|v| v.as_bool()).unwrap_or(false);
            let parse_list = |key: &str| -> Vec<String> {
                val.get(key)
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let parse_group_list = |key: &str| -> Vec<String> {
                let mut out: Vec<String> = Vec::new();
                if let Some(arr) = val.get(key).and_then(|v| v.as_array()) {
                    for item in arr.iter().filter_map(|x| x.as_str()) {
                        let norm = normalize_group_key(item);
                        if !norm.is_empty() && !out.contains(&norm) {
                            out.push(norm);
                        }
                    }
                }
                out
            };
            st.owners = parse_list("owners");
            st.group_mode = val
                .get("group_mode")
                .and_then(|v| v.as_str())
                .map(group_access::GroupMode::from_str_lossy)
                .unwrap_or(group_access::GroupMode::All);
            st.group_whitelist = parse_group_list("group_whitelist");
            st.group_blacklist = parse_group_list("group_blacklist");
            st.webhook_secret = val
                .get("webhook_secret")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            st.webhook_url = val
                .get("webhook_url")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
    }
    if let Ok(env_secret) = std::env::var("UPDATE_WEBHOOK_SECRET") {
        let trimmed = env_secret.trim();
        if !trimmed.is_empty() {
            st.webhook_secret = trimmed.to_string();
        }
    }
    if st.webhook_secret.is_empty() {
        st.webhook_secret = autoupdate::generate_webhook_secret();
        needs_persist = true;
    }
    if st.webhook_url.is_none() {
        if let Ok(env_url) = std::env::var("UPDATE_WEBHOOK_URL") {
            let trimmed = env_url.trim();
            if !trimmed.is_empty() {
                st.webhook_url = Some(trimmed.to_string());
            }
        }
    }
    if needs_persist {
        save_settings(&st);
    }
    st
}

fn save_settings(st: &BotSettings) {
    let val = serde_json::json!({
        "private_mode": st.private_mode,
        "auto_update": st.auto_update,
        "owners": st.owners,
        "group_mode": st.group_mode.as_str(),
        "group_whitelist": st.group_whitelist,
        "group_blacklist": st.group_blacklist,
        "webhook_secret": st.webhook_secret,
        "webhook_url": st.webhook_url,
    });
    if let Ok(j) = serde_json::to_string_pretty(&val) {
        let _ = std::fs::write(settings_path(), j);
    }
}

pub struct BotContext {
    pub start_time: Instant,
    pub commands: Vec<CommandMeta>,
    pub rate_limiter: Arc<rate_limit::RateLimiter>,
    pub media_permits: Arc<Semaphore>,
    pub http: ureq::Agent,
    pub private_mode: Arc<AtomicBool>,
    pub auto_update: Arc<AtomicBool>,
    pub bot_number: Option<String>,
    pub extra_owners: Arc<std::sync::RwLock<Vec<String>>>,
    pub group_mode: Arc<std::sync::RwLock<group_access::GroupMode>>,
    pub group_whitelist: Arc<std::sync::RwLock<Vec<String>>>,
    pub group_blacklist: Arc<std::sync::RwLock<Vec<String>>>,
    pub webhook_secret: Arc<std::sync::RwLock<String>>,
    pub webhook_url: Arc<std::sync::RwLock<Option<String>>>,
    pub update_notify: Arc<tokio::sync::Notify>,
    pub games: Arc<games::GameManager>,
    pub schedules: Arc<std::sync::RwLock<Vec<online::OnlineSchedule>>>,
    pub last_view_once: Arc<
        std::sync::RwLock<
            std::collections::HashMap<String, (Arc<whatsapp_rust::prelude::wa::Message>, Instant)>,
        >,
    >,
}

impl BotContext {
    fn persist_settings(&self) {
        let st = BotSettings {
            private_mode: self.is_private_mode(),
            auto_update: self.is_auto_update(),
            owners: self.get_owners(),
            group_mode: self.get_group_mode(),
            group_whitelist: self.get_whitelist(),
            group_blacklist: self.get_blacklist(),
            webhook_secret: self.get_webhook_secret(),
            webhook_url: self.get_webhook_url(),
        };
        save_settings(&st);
    }

    pub fn is_private_mode(&self) -> bool {
        self.private_mode.load(Ordering::Relaxed)
    }

    pub fn set_private_mode(&self, enabled: bool) {
        self.private_mode.store(enabled, Ordering::Relaxed);
        self.persist_settings();
    }

    pub fn is_auto_update(&self) -> bool {
        self.auto_update.load(Ordering::Relaxed)
    }

    pub fn set_auto_update(&self, enabled: bool) {
        self.auto_update.store(enabled, Ordering::Relaxed);
        self.persist_settings();
    }

    pub fn get_webhook_secret(&self) -> String {
        self.webhook_secret.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn set_webhook_secret(&self, secret: String) {
        if let Ok(mut g) = self.webhook_secret.write() {
            *g = secret;
        }
        self.persist_settings();
    }

    pub fn get_webhook_url(&self) -> Option<String> {
        self.webhook_url.read().ok().and_then(|g| g.clone())
    }

    pub fn set_webhook_url(&self, url: Option<String>) {
        if let Ok(mut g) = self.webhook_url.write() {
            *g = url;
        }
        self.persist_settings();
    }

    pub fn get_owners(&self) -> Vec<String> {
        self.extra_owners.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn add_owner(&self, num: String) -> bool {
        if let Ok(mut g) = self.extra_owners.write() {
            if !g.contains(&num) {
                g.push(num);
                drop(g);
                self.persist_settings();
                return true;
            }
        }
        false
    }

    pub fn remove_owner(&self, num: &str) -> bool {
        if let Ok(mut g) = self.extra_owners.write() {
            let initial_len = g.len();
            g.retain(|x| x != num);
            if g.len() != initial_len {
                drop(g);
                self.persist_settings();
                return true;
            }
        }
        false
    }

    pub fn get_group_mode(&self) -> group_access::GroupMode {
        self.group_mode.read().map(|g| *g).unwrap_or(group_access::GroupMode::All)
    }

    pub fn set_group_mode(&self, mode: group_access::GroupMode) {
        if let Ok(mut g) = self.group_mode.write() {
            *g = mode;
        }
        self.persist_settings();
    }

    pub fn get_whitelist(&self) -> Vec<String> {
        self.group_whitelist.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn get_blacklist(&self) -> Vec<String> {
        self.group_blacklist.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn allow_groups(&self, ids: &[String]) -> usize {
        let normalized: Vec<String> = ids
            .iter()
            .map(|id| normalize_group_key(id))
            .filter(|id| !id.is_empty())
            .collect();
        let mut added = 0;
        if let Ok(mut wl) = self.group_whitelist.write() {
            for id in &normalized {
                if !wl.contains(id) {
                    wl.push(id.clone());
                    added += 1;
                }
            }
        }
        if let Ok(mut bl) = self.group_blacklist.write() {
            bl.retain(|x| !normalized.contains(x));
        }
        self.persist_settings();
        added
    }

    pub fn unallow_groups(&self, ids: &[String]) -> usize {
        let normalized: Vec<String> = ids
            .iter()
            .map(|id| normalize_group_key(id))
            .filter(|id| !id.is_empty())
            .collect();
        let mut removed = 0;
        if let Ok(mut wl) = self.group_whitelist.write() {
            let before = wl.len();
            wl.retain(|x| !normalized.contains(x));
            removed = before.saturating_sub(wl.len());
        }
        self.persist_settings();
        removed
    }

    pub fn block_groups(&self, ids: &[String]) -> usize {
        let normalized: Vec<String> = ids
            .iter()
            .map(|id| normalize_group_key(id))
            .filter(|id| !id.is_empty())
            .collect();
        let mut added = 0;
        if let Ok(mut bl) = self.group_blacklist.write() {
            for id in &normalized {
                if !bl.contains(id) {
                    bl.push(id.clone());
                    added += 1;
                }
            }
        }
        if let Ok(mut wl) = self.group_whitelist.write() {
            wl.retain(|x| !normalized.contains(x));
        }
        self.persist_settings();
        added
    }

    pub fn unblock_groups(&self, ids: &[String]) -> usize {
        let normalized: Vec<String> = ids
            .iter()
            .map(|id| normalize_group_key(id))
            .filter(|id| !id.is_empty())
            .collect();
        let mut removed = 0;
        if let Ok(mut bl) = self.group_blacklist.write() {
            let before = bl.len();
            bl.retain(|x| !normalized.contains(x));
            removed = before.saturating_sub(bl.len());
        }
        self.persist_settings();
        removed
    }

    pub fn is_group_allowed(&self, chat_jid: &str) -> bool {
        let target = normalize_group_key(chat_jid);
        match self.get_group_mode() {
            group_access::GroupMode::All => true,
            group_access::GroupMode::Whitelist => self
                .group_whitelist
                .read()
                .map(|wl| wl.iter().any(|g| g == &target))
                .unwrap_or(false),
            group_access::GroupMode::Blacklist => self
                .group_blacklist
                .read()
                .map(|bl| !bl.iter().any(|g| g == &target))
                .unwrap_or(true),
        }
    }
    pub fn store_view_once(&self, chat: String, msg: Arc<whatsapp_rust::prelude::wa::Message>) {
        const MAX_VIEW_ONCE_ENTRIES: usize = 32;
        if let Ok(mut g) = self.last_view_once.write() {
            let now = Instant::now();
            g.retain(|_, (_, ts)| now.saturating_duration_since(*ts) < std::time::Duration::from_secs(30 * 60));
            if !g.contains_key(&chat) && g.len() >= MAX_VIEW_ONCE_ENTRIES {
                if let Some(oldest_key) = g
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| k.clone())
                {
                    g.remove(&oldest_key);
                }
            }
            g.insert(chat, (msg, now));
        }
    }

    pub fn prune_view_once(&self, max_age: std::time::Duration) {
        if let Ok(mut g) = self.last_view_once.write() {
            let now = Instant::now();
            g.retain(|_, (_, ts)| now.saturating_duration_since(*ts) < max_age);
            if g.is_empty() || (g.capacity() > 16 && g.capacity() > g.len() * 4) {
                g.shrink_to_fit();
            }
        }
    }

    pub fn get_last_view_once(&self, chat: &str) -> Option<Arc<whatsapp_rust::prelude::wa::Message>> {
        self.last_view_once
            .read()
            .ok()?
            .get(chat)
            .map(|(msg, _)| Arc::clone(msg))
    }
}
fn normalize_group_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(norm) = group_access::normalize_group_id(trimmed) {
        return norm;
    }
    trimmed.to_ascii_lowercase()
}

pub fn is_group_chat(chat: &whatsapp_rust::Jid) -> bool {
    chat.server == whatsapp_rust::Server::Group || chat.to_string().to_ascii_lowercase().ends_with("@g.us")
}

pub fn is_status_broadcast(chat: &whatsapp_rust::Jid) -> bool {
    chat.to_string().eq_ignore_ascii_case("status@broadcast")
        || (chat.server == whatsapp_rust::Server::Broadcast
            && chat.user_base().eq_ignore_ascii_case("status"))
}

pub fn is_broadcast_chat(chat: &whatsapp_rust::Jid) -> bool {
    chat.server == whatsapp_rust::Server::Broadcast
        || chat.to_string().to_ascii_lowercase().ends_with("@broadcast")
}

pub fn is_newsletter_chat(chat: &whatsapp_rust::Jid) -> bool {
    chat.server == whatsapp_rust::Server::Newsletter
        || chat.to_string().to_ascii_lowercase().ends_with("@newsletter")
}

pub async fn is_owner(ctx: &MessageContext, bot: &BotContext) -> bool {
    // 1. Pesan dikirim dari akun bot itu sendiri (is_from_me)
    if ctx.info.source.is_from_me {
        return true;
    }

    let sender = &ctx.info.source.sender;
    let sender_user = sender.user_base();

    // 2. Sender sama dengan nomor pairing terdaftar di sesi client
    if let Some(bot_pn) = ctx.client.pn() {
        if sender_user == bot_pn.user_base() {
            return true;
        }
    }
    if let Some(bot_lid) = ctx.client.lid() {
        if sender_user == bot_lid.user_base() {
            return true;
        }
    }

    // 3. Sender sama dengan nomor bot yang diberikan saat startup
    if let Some(num) = &bot.bot_number {
        if sender_user == num.as_str() {
            return true;
        }
    }

    // 4. Optional environment variable OWNER_NUMBER
    if let Ok(owner_env) = std::env::var("OWNER_NUMBER") {
        let clean: String = owner_env.chars().filter(|c| c.is_ascii_digit()).collect();
        if !clean.is_empty() && sender_user == clean.as_str() {
            return true;
        }
    }

    // 5. Cek langsung sender_user di daftar extra_owners
    if let Ok(owners) = bot.extra_owners.read() {
        if owners.iter().any(|o| o == sender_user) {
            return true;
        }
    }

    // 6. Jika sender adalah LID (@lid) atau format lain, lookup nomor HP via get_lid_pn_entry
    if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(sender).await {
        let phone = &entry.phone_number;
        let lid = &entry.lid;

        if let Some(bot_pn) = ctx.client.pn() {
            if phone.as_ref() == bot_pn.user_base() {
                return true;
            }
        }
        if let Some(num) = &bot.bot_number {
            if phone.as_ref() == num.as_str() {
                return true;
            }
        }

        if let Ok(owners) = bot.extra_owners.read() {
            if owners.iter().any(|o| o == phone.as_ref() || o == lid.as_ref()) {
                return true;
            }
        }
    }

    false
}
pub trait Command: Send + Sync {
    fn name(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str] {
        &[]
    }
    fn description(&self) -> &'static str;
    fn execute<'a>(
        &'a self,
        ctx: &'a MessageContext,
        args: &'a str,
        bot: &'a BotContext,
    ) -> BoxFut<'a, CommandResult>;
}

/// Mengekstrak teks dari pesan biasa atau caption media (gambar/video/dokumen)
pub fn extract_message_text(msg: &whatsapp_rust::prelude::wa::Message) -> Option<&str> {
    if let Some(text) = msg.text_content() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if let Some(caption) = msg.get_caption() {
        let trimmed = caption.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

pub struct MediaHeapGuard;

impl Drop for MediaHeapGuard {
    fn drop(&mut self) {
        crate::trim_process_memory();
    }
}

pub struct CommandRegistry {
    commands: Vec<Box<dyn Command>>,
    pub bot_ctx: BotContext,
}

impl CommandRegistry {
    pub fn new(bot_number: Option<String>) -> Self {
        let cmd_list: Vec<Box<dyn Command>> = vec![
            Box::new(ping::Ping),
            Box::new(uptime::Uptime),
            Box::new(sticker::Sticker),
            Box::new(tiktok::TikTok),
            Box::new(facebook::Facebook),
            Box::new(help::Help),
            Box::new(brat::Brat),
            Box::new(youtube::Youtube),
            Box::new(instagram::Instagram),
            Box::new(ytmp3::YtMp3),
            Box::new(private_mode::PrivateMode),
            Box::new(owner::Owner),
            Box::new(online::Online),
            Box::new(rvo::Rvo),
            Box::new(hd::Hd),
            Box::new(autoupdate::AutoUpdate),
            Box::new(group_access::GroupAccess),
            Box::new(swgc::SwGc),
            Box::new(games::Family100),
            Box::new(games::CakLontong),
            Box::new(games::AsahOtak),
            Box::new(games::SusunKata),
            Box::new(games::SiapakahAku),
            Box::new(games::TebakKata),
            Box::new(games::TebakTebakan),
            Box::new(games::LengkapiKalimat),
            Box::new(games::TebakKimia),
            Box::new(games::TebakGambar),
            Box::new(games::TebakBendera),
            Box::new(games::Bomb),
            Box::new(games::Minesweeper),
            Box::new(games::Hangman),
            Box::new(games::Angka),
            Box::new(games::Suit),
            Box::new(games::Slot),
            Box::new(games::Blackjack),
            Box::new(games::Werewolf),
            Box::new(games::Hint),
            Box::new(games::Nyerah),
            Box::new(games::TopLeaderboard),
            Box::new(games::Poin),
        ];

        let meta = cmd_list
            .iter()
            .map(|c| CommandMeta {
                name: c.name(),
                description: c.description(),
            })
            .collect();

        let st = load_settings();
        let http: ureq::Agent = ureq::config::Config::builder()
            .timeout_global(Some(std::time::Duration::from_secs(60)))
            .max_idle_connections(6)
            .max_idle_connections_per_host(2)
            .max_idle_age(std::time::Duration::from_secs(15))
            .build()
            .into();
        Self {
            commands: cmd_list,
            bot_ctx: BotContext {
                start_time: Instant::now(),
                commands: meta,
                rate_limiter: Arc::new(rate_limit::RateLimiter::new()),
                media_permits: Arc::new(Semaphore::new(2)),
                http,
                private_mode: Arc::new(AtomicBool::new(st.private_mode)),
                auto_update: Arc::new(AtomicBool::new(st.auto_update)),
                bot_number,
                extra_owners: Arc::new(std::sync::RwLock::new(st.owners)),
                group_mode: Arc::new(std::sync::RwLock::new(st.group_mode)),
                group_whitelist: Arc::new(std::sync::RwLock::new(st.group_whitelist)),
                group_blacklist: Arc::new(std::sync::RwLock::new(st.group_blacklist)),
                webhook_secret: Arc::new(std::sync::RwLock::new(st.webhook_secret)),
                webhook_url: Arc::new(std::sync::RwLock::new(st.webhook_url)),
                update_notify: Arc::new(tokio::sync::Notify::new()),
                games: Arc::new(games::GameManager::new()),
                schedules: Arc::new(std::sync::RwLock::new(online::load_schedules())),
                last_view_once: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            },
        }
    }

    pub async fn dispatch(&self, ctx: &MessageContext) -> bool {
        if is_broadcast_chat(&ctx.info.source.chat) || is_newsletter_chat(&ctx.info.source.chat) {
            return false;
        }

        // Ambil teks baik dari percakapan maupun dari caption media
        let text = match extract_message_text(&ctx.message) {
            Some(t) => t,
            None => return false,
        };

        let is_group = is_group_chat(&ctx.info.source.chat);
        let owner = is_owner(ctx, &self.bot_ctx).await;
        if is_group && !owner {
            if self.bot_ctx.is_private_mode() {
                return false;
            }
            let chat_jid = ctx.info.source.chat.to_string();
            if !self.bot_ctx.is_group_allowed(&chat_jid) {
                return false;
            }
        }

        // Cek input game lebih dulu, termasuk aksi malam yang diawali "/"
        // seperti `/cek 4` atau `/kill<1>`. Kalau bukan input game, baru
        // lanjut ke dispatcher command biasa.
        if games::handle_game_input(ctx, &self.bot_ctx, &text).await {
            return true;
        }

        if !text.starts_with('/') {
            return false;
        }

        let (cmd_trigger, args) = match text.split_once(' ') {
            Some((c, a)) => (c.trim(), a.trim()),
            None => {
                if let Some(pos) = text.find('|') {
                    (text[..pos].trim(), text[pos..].trim())
                } else {
                    (text, "")
                }
            }
        };

        let normalized = cmd_trigger.trim_start_matches('/').to_lowercase();
        if normalized.is_empty() {
            return false;
        }

        for cmd in &self.commands {
            let matches = cmd.name().eq_ignore_ascii_case(&normalized)
                || cmd
                    .aliases()
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&normalized));

            if matches {
                let sender_user = ctx.info.source.sender.user_base();
                let key = if sender_user.is_empty() {
                    ctx.info.source.sender.to_string()
                } else {
                    sender_user.to_string()
                };
                let decision = self.bot_ctx.rate_limiter.check(&key, Instant::now());
                if !owner && decision != rate_limit::Decision::Allow {
                    eprintln!("[RATE] {key} {decision:?}");
                    return true;
                }

                if let Err(e) = cmd.execute(ctx, args, &self.bot_ctx).await {
                    let err_text = e.to_string();
                    eprintln!("command {} failed: {err_text}", cmd.name());
                    let is_group_bad_req =
                        is_group && err_text.contains("code=400") && err_text.contains("bad-request");
                    if let Err(reply_err) = ctx.reply(format!("Terjadi kesalahan: {err_text}")).await {
                        eprintln!(
                            "command {} fallback reply failed (chat={}): {reply_err}",
                            cmd.name(),
                            ctx.info.source.chat
                        );
                        if is_group_bad_req {
                            eprintln!(
                                "[Diag] Server WhatsApp menolak IQ kirim grup ({}). Jalankan dengan RUST_LOG=whatsapp_rust=debug,wacore=debug untuk melihat stanza yang gagal, atau perbarui rev whatsapp-rust di Cargo.toml.",
                                ctx.info.source.chat
                            );
                        }
                    }
                }
                return true;
            }
        }
        false
    }
}

struct TempEncryptedFile {
    path: std::path::PathBuf,
    len: u64,
}

impl Drop for TempEncryptedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl whatsapp_rust::wacore::upload::UploadSource for TempEncryptedFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn reader_from(&self, offset: u64) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        use std::io::{Seek, SeekFrom};
        let mut f = std::fs::File::open(&self.path)?;
        if offset > 0 {
            f.seek(SeekFrom::Start(offset))?;
        }
        Ok(Box::new(f))
    }
}

static STREAM_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Unduh stream HTTP sambil langsung mengenkripsi secara streaming ke file sementara,
/// lalu upload ke CDN WhatsApp via `upload_stream` (hemat RAM & lebih cepat).
pub async fn stream_download_and_upload(
    client: &Arc<whatsapp_rust::prelude::Client>,
    agent: ureq::Agent,
    url: String,
    user_agent: &'static str,
    headers: Vec<(String, String)>,
    max_bytes: u64,
    media_type: whatsapp_rust::wacore::download::MediaType,
) -> Result<whatsapp_rust::upload::UploadResponse, String> {
    let (source, info) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        use std::io::{BufWriter, Read, Write};

        let mut req = agent.get(&url).header("User-Agent", user_agent);
        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("user-agent") {
                continue;
            }
            req = req.header(name.as_str(), value.as_str());
        }
        let mut resp = req
            .call()
            .map_err(|e| format!("gagal mengunduh stream: {e}"))?;

        let seq = STREAM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = std::env::temp_dir().join(format!(
            "wabot_enc_{}_{seq}.bin",
            std::process::id()
        ));

        let file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("gagal membuat file sementara: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let reader = resp.body_mut().as_reader().take(max_bytes + 1);

        let enc_res =
            whatsapp_rust::wacore::upload::encrypt_media_streaming(reader, &mut writer, media_type);
        let info = match enc_res {
            Ok(i) => i,
            Err(e) => {
                drop(writer);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(format!("gagal mengenkripsi stream: {e}"));
            }
        };

        if let Err(e) = writer.flush() {
            drop(writer);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("gagal menulis file terenkripsi: {e}"));
        }
        drop(writer);

        if info.file_length == 0 {
            let _ = std::fs::remove_file(&tmp_path);
            return Err("stream media kosong".to_string());
        }
        if info.file_length > max_bytes {
            let _ = std::fs::remove_file(&tmp_path);
            let mb = max_bytes / (1024 * 1024);
            return Err(format!("ukuran media melebihi batas {mb} MB"));
        }

        let enc_len = std::fs::metadata(&tmp_path)
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp_path);
                format!("gagal membaca metadata file: {e}")
            })?
            .len();

        Ok((
            TempEncryptedFile {
                path: tmp_path,
                len: enc_len,
            },
            info,
        ))
    })
    .await
    .map_err(|e| format!("task download gagal: {e}"))??;

    client
        .upload_stream(source, info, media_type)
        .await
        .map_err(|e| format!("gagal mengunggah media ke WhatsApp: {e}"))
}

/// Enkripsi file lokal secara streaming ke file sementara, lalu unggah ke CDN WhatsApp
/// via `upload_stream` tanpa memuat payload penuh ke RAM.
pub async fn stream_file_and_upload(
    client: &Arc<whatsapp_rust::prelude::Client>,
    src_path: std::path::PathBuf,
    max_bytes: u64,
    media_type: whatsapp_rust::wacore::download::MediaType,
    delete_src: bool,
) -> Result<whatsapp_rust::upload::UploadResponse, String> {
    let (source, info) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        use std::io::{BufReader, BufWriter, Read, Write};

        struct SrcCleanup(Option<std::path::PathBuf>);
        impl Drop for SrcCleanup {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let _src_guard = SrcCleanup(if delete_src { Some(src_path.clone()) } else { None });

        let src_file = std::fs::File::open(&src_path)
            .map_err(|e| format!("gagal membuka file media: {e}"))?;
        let reader = BufReader::with_capacity(64 * 1024, src_file).take(max_bytes + 1);

        let seq = STREAM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = std::env::temp_dir().join(format!(
            "wabot_enc_{}_{seq}.bin",
            std::process::id()
        ));

        let file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("gagal membuat file sementara: {e}"))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);

        let enc_res =
            whatsapp_rust::wacore::upload::encrypt_media_streaming(reader, &mut writer, media_type);
        let info = match enc_res {
            Ok(i) => i,
            Err(e) => {
                drop(writer);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(format!("gagal mengenkripsi file media: {e}"));
            }
        };

        if let Err(e) = writer.flush() {
            drop(writer);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("gagal menulis file terenkripsi: {e}"));
        }
        drop(writer);

        if info.file_length == 0 {
            let _ = std::fs::remove_file(&tmp_path);
            return Err("file media kosong".to_string());
        }
        if info.file_length > max_bytes {
            let _ = std::fs::remove_file(&tmp_path);
            let mb = max_bytes / (1024 * 1024);
            return Err(format!("ukuran media melebihi batas {mb} MB"));
        }

        let enc_len = std::fs::metadata(&tmp_path)
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp_path);
                format!("gagal membaca metadata file: {e}")
            })?
            .len();

        Ok((
            TempEncryptedFile {
                path: tmp_path,
                len: enc_len,
            },
            info,
        ))
    })
    .await
    .map_err(|e| format!("task enkripsi media gagal: {e}"))??;

    client
        .upload_stream(source, info, media_type)
        .await
        .map_err(|e| format!("gagal mengunggah media ke WhatsApp: {e}"))
}

struct ChildProcessGuard(Option<std::process::Child>);

impl ChildProcessGuard {
    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildProcessGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

pub(crate) fn run_command_status_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> bool {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(child) = cmd.spawn() else {
        return false;
    };
    let mut guard = ChildProcessGuard(Some(child));
    let deadline = Instant::now() + timeout;
    loop {
        let Some(ref mut ch) = guard.0 else {
            return false;
        };
        match ch.try_wait() {
            Ok(Some(status)) => {
                guard.0 = None;
                return status.success();
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.kill_and_wait();
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => {
                guard.kill_and_wait();
                return false;
            }
        }
    }
}

pub(crate) fn run_command_stdout_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Option<Vec<u8>> {
    use std::io::Read;

    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take();
    let reader_handle = stdout_pipe.map(|pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.take(256 * 1024).read_to_end(&mut buf);
            buf
        })
    });

    let mut guard = ChildProcessGuard(Some(child));
    let deadline = Instant::now() + timeout;
    let success = loop {
        let Some(ref mut ch) = guard.0 else {
            break false;
        };
        match ch.try_wait() {
            Ok(Some(status)) => {
                guard.0 = None;
                break status.success();
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.kill_and_wait();
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(_) => {
                guard.kill_and_wait();
                break false;
            }
        }
    };

    let bytes = reader_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if success {
        Some(bytes)
    } else {
        None
    }
}