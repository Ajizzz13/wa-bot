use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use whatsapp_rust::bot::MessageContext;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::MediaType;

use super::{is_group_chat, normalize_phone_number, BotContext, BoxFut, Command, CommandResult};

const SCORES_FILE: &str = "game_scores.json";

fn scores_path() -> std::path::PathBuf {
    crate::cli::data_file(SCORES_FILE)
}
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";

static RNG_SEED: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_session_id() -> u64 {
    SESSION_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn next_rand(max: usize) -> usize {
    if max <= 1 {
        return 0;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let prev = RNG_SEED.fetch_add(0x9e37_79b9_7f4a_7c15 ^ now, Ordering::Relaxed);
    let mut x = prev ^ now.rotate_left(17);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    (x.wrapping_mul(0x2545_f491_4f6c_dd1d) as usize) % max
}

// ─── Offline Datasets (Lazy-loaded dari binary) ───────────────────────────────

struct QuizItem {
    question: String,
    answer: String,
    extra: Option<String>,
}

struct FamilyItem {
    question: String,
    answers: Vec<String>,
}

struct ImageQuizItem {
    img_url: String,
    answer: String,
    extra: Option<String>,
}

const FAMILY100_RAW: &str = include_str!("../../assets/games/family100.json");
const CAKLONTONG_RAW: &str = include_str!("../../assets/games/caklontong.json");
const ASAHOTAK_RAW: &str = include_str!("../../assets/games/asahotak.json");
const SUSUNKATA_RAW: &str = include_str!("../../assets/games/susunkata.json");
const SIAPAKAHAKU_RAW: &str = include_str!("../../assets/games/siapakahaku.json");
const TEBAKKATA_RAW: &str = include_str!("../../assets/games/tebakkata.json");
const TEBAKTEBAKAN_RAW: &str = include_str!("../../assets/games/tebaktebakan.json");
const LENGKAPI_RAW: &str = include_str!("../../assets/games/lengkapikalimat.json");
const KIMIA_RAW: &str = include_str!("../../assets/games/tebakkimia.json");
const TEBAKGAMBAR_RAW: &str = include_str!("../../assets/games/tebakgambar.json");
const TEBAKBENDERA_RAW: &str = include_str!("../../assets/games/tebakbendera.json");

/// Memilih satu objek JSON top-level secara acak seragam (reservoir sampling 1-pass)
/// langsung dari `&'static str` di `.rodata` tanpa membangun Vec/Value DOM di heap.
fn sample_json_object(raw: &'static str) -> Option<&'static str> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len && bytes[i] != b'[' {
        i += 1;
    }
    if i >= len {
        return None;
    }
    i += 1;

    let mut chosen: Option<&'static str> = None;
    let mut count = 0usize;
    let mut depth = 0usize;
    let mut obj_start: Option<usize> = None;
    let mut in_str = false;
    let mut escaped = false;

    while i < len {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => {
                    if depth == 0 {
                        obj_start = Some(i);
                    }
                    depth += 1;
                }
                b'}' => {
                    if depth > 0 {
                        depth -= 1;
                        if depth == 0 {
                            if let Some(start) = obj_start.take() {
                                count += 1;
                                if count == 1 || next_rand(count) == 0 {
                                    chosen = Some(&raw[start..=i]);
                                }
                            }
                        }
                    }
                }
                b']' if depth == 0 => break,
                _ => {}
            }
        }
        i += 1;
    }

    chosen
}

fn parse_qa_item(obj_str: &str, q_key: &str, a_key: &str, extra_key: Option<&str>) -> Option<QuizItem> {
    let v: Value = serde_json::from_str(obj_str).ok()?;
    let q = v.get(q_key)?.as_str()?.trim().to_string();
    let a = v.get(a_key)?.as_str()?.trim().to_string();
    let extra = extra_key
        .and_then(|k| v.get(k))
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if q.is_empty() || a.is_empty() {
        None
    } else {
        Some(QuizItem { question: q, answer: a, extra })
    }
}

fn pick_qa_item(raw: &'static str, q_key: &str, a_key: &str, extra_key: Option<&str>) -> Option<QuizItem> {
    for _ in 0..4 {
        if let Some(obj) = sample_json_object(raw) {
            if let Some(item) = parse_qa_item(obj, q_key, a_key, extra_key) {
                return Some(item);
            }
        }
    }
    None
}

fn pick_family100() -> Option<FamilyItem> {
    for _ in 0..4 {
        let Some(obj) = sample_json_object(FAMILY100_RAW) else {
            return None;
        };
        let Ok(v) = serde_json::from_str::<Value>(obj) else {
            continue;
        };
        let Some(q) = v.get("soal").and_then(|x| x.as_str()).map(|s| s.trim().to_string()) else {
            continue;
        };
        let Some(arr) = v.get("jawaban").and_then(|x| x.as_array()) else {
            continue;
        };
        let ans: Vec<String> = arr
            .iter()
            .filter_map(|a| a.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        if !q.is_empty() && !ans.is_empty() {
            return Some(FamilyItem { question: q, answers: ans });
        }
    }
    None
}

fn pick_caklontong() -> Option<QuizItem> {
    pick_qa_item(CAKLONTONG_RAW, "soal", "jawaban", Some("deskripsi"))
}
fn pick_asahotak() -> Option<QuizItem> {
    pick_qa_item(ASAHOTAK_RAW, "soal", "jawaban", None)
}
fn pick_susunkata() -> Option<QuizItem> {
    pick_qa_item(SUSUNKATA_RAW, "soal", "jawaban", Some("tipe"))
}
fn pick_siapakahaku() -> Option<QuizItem> {
    pick_qa_item(SIAPAKAHAKU_RAW, "soal", "jawaban", None)
}
fn pick_tebakkata() -> Option<QuizItem> {
    pick_qa_item(TEBAKKATA_RAW, "soal", "jawaban", None)
}
fn pick_tebaktebakan() -> Option<QuizItem> {
    pick_qa_item(TEBAKTEBAKAN_RAW, "soal", "jawaban", None)
}
fn pick_lengkapi() -> Option<QuizItem> {
    pick_qa_item(LENGKAPI_RAW, "soal", "jawaban", None)
}
fn pick_kimia() -> Option<QuizItem> {
    let mut item = pick_qa_item(KIMIA_RAW, "lambang", "unsur", None)?;
    item.question = format!("Apa nama unsur kimia dengan lambang *{}*?", item.question);
    Some(item)
}

fn pick_tebakgambar() -> Option<ImageQuizItem> {
    for _ in 0..4 {
        let Some(obj) = sample_json_object(TEBAKGAMBAR_RAW) else {
            return None;
        };
        let Ok(v) = serde_json::from_str::<Value>(obj) else {
            continue;
        };
        let Some(img_url) = v.get("img").and_then(|x| x.as_str()).map(|s| s.trim().to_string()) else {
            continue;
        };
        let Some(answer) = v.get("jawaban").and_then(|x| x.as_str()).map(|s| s.trim().to_string()) else {
            continue;
        };
        let extra = v
            .get("deskripsi")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if !img_url.is_empty() && !answer.is_empty() {
            return Some(ImageQuizItem { img_url, answer, extra });
        }
    }
    None
}

fn pick_tebakbendera() -> Option<ImageQuizItem> {
    for _ in 0..4 {
        let Some(obj) = sample_json_object(TEBAKBENDERA_RAW) else {
            return None;
        };
        let Ok(v) = serde_json::from_str::<Value>(obj) else {
            continue;
        };
        let Some(code) = v.get("flag").and_then(|x| x.as_str()).map(|s| s.trim().to_lowercase()) else {
            continue;
        };
        let Some(answer) = v.get("name").and_then(|x| x.as_str()).map(|s| s.trim().to_string()) else {
            continue;
        };
        if !code.is_empty() && !answer.is_empty() {
            return Some(ImageQuizItem {
                img_url: format!("https://flagcdn.com/w320/{code}.png"),
                answer,
                extra: None,
            });
        }
    }
    None
}

// ─── Skor & Leaderboard ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct PlayerStats {
    pub name: String,
    pub points: i64,
    pub wins: u32,
}

fn load_scores() -> HashMap<String, PlayerStats> {
    let mut map = HashMap::new();
    let Ok(content) = std::fs::read_to_string(scores_path()) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&content) else {
        return map;
    };
    if let Some(obj) = val.as_object() {
        for (k, v) in obj {
            let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(k).to_string();
            let points = v.get("points").and_then(|x| x.as_i64()).unwrap_or(0);
            let wins = v.get("wins").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            map.insert(k.clone(), PlayerStats { name, points, wins });
        }
    }
    map
}

fn save_scores(scores: &HashMap<String, PlayerStats>) {
    use std::io::{BufWriter, Write};

    let Ok(file) = std::fs::File::create(scores_path()) else {
        return;
    };
    let mut w = BufWriter::new(file);
    let _ = w.write_all(b"{\n");
    let total = scores.len();
    for (idx, (k, st)) in scores.iter().enumerate() {
        let _ = w.write_all(b"  ");
        if serde_json::to_writer(&mut w, k).is_err() {
            return;
        }
        let _ = w.write_all(b": {\n    \"name\": ");
        if serde_json::to_writer(&mut w, &st.name).is_err() {
            return;
        }
        let _ = write!(
            w,
            ",\n    \"points\": {},\n    \"wins\": {}\n  }}",
            st.points, st.wins
        );
        if idx + 1 < total {
            let _ = w.write_all(b",");
        }
        let _ = w.write_all(b"\n");
    }
    let _ = w.write_all(b"}\n");
    let _ = w.flush();
}

// ─── Game Session State ───────────────────────────────────────────────────────

#[derive(Clone)]
struct SingleQuizSession {
    title: &'static str,
    answer: String,
    extra: Option<String>,
    reward: i64,
    expires_at: Instant,
}

#[derive(Clone)]
struct FamilySession {
    question: String,
    answers: Vec<String>,
    found: Vec<Option<String>>, // nama penebak tiap slot
    expires_at: Instant,
}

#[derive(Clone)]
struct BombSession {
    bomb_pos: usize, // 0..9
    opened: [bool; 9],
    safe_opened: usize,
    expires_at: Instant,
}

#[derive(Clone)]
struct MinesweeperSession {
    mines: [bool; 25],
    opened: [bool; 25],
    safe_left: usize,
    expires_at: Instant,
}

#[derive(Clone)]
struct HangmanSession {
    word: String,
    hint_label: Option<String>,
    guessed: HashSet<char>,
    lives: u8,
    expires_at: Instant,
}

#[derive(Clone)]
struct AngkaSession {
    target: u32,
    attempts_left: u8,
    min_bound: u32,
    max_bound: u32,
    expires_at: Instant,
}

#[derive(Clone)]
struct BlackjackSession {
    player_id: String,
    player_name: String,
    bet: i64,
    player_cards: Vec<u8>,
    dealer_cards: Vec<u8>,
    expires_at: Instant,
}

#[derive(Clone)]
enum ActiveGame {
    Quiz(SingleQuizSession),
    Family(FamilySession),
    Bomb(BombSession),
    Minesweeper(MinesweeperSession),
    Hangman(HangmanSession),
    Angka(AngkaSession),
    Blackjack(BlackjackSession),
}

impl ActiveGame {
    fn expires_at(&self) -> Instant {
        match self {
            ActiveGame::Quiz(s) => s.expires_at,
            ActiveGame::Family(s) => s.expires_at,
            ActiveGame::Bomb(s) => s.expires_at,
            ActiveGame::Minesweeper(s) => s.expires_at,
            ActiveGame::Hangman(s) => s.expires_at,
            ActiveGame::Angka(s) => s.expires_at,
            ActiveGame::Blackjack(s) => s.expires_at,
        }
    }
}

struct SessionCancel(std::sync::Arc<tokio::sync::Notify>);

impl Drop for SessionCancel {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[derive(Clone)]
pub struct SuitPvpRoom {
    pub id: u64,
    pub chat: String,
    pub p1_id: String,
    pub p1_name: String,
    pub p2_id: String,
    pub p2_lid: Option<String>,
    pub p2_name: String,
    pub accepted: bool,
    pub p1_choice: Option<&'static str>,
    pub p2_choice: Option<&'static str>,
    pub expires_at: Instant,
    cancel_guard: std::sync::Arc<SessionCancel>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WwRole {
    Werewolf,
    Seer,
    Guardian,
    Villager,
}

impl WwRole {
    fn label(self) -> &'static str {
        match self {
            WwRole::Werewolf => "Werewolf",
            WwRole::Seer => "Seer",
            WwRole::Guardian => "Guardian",
            WwRole::Villager => "Villager",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WwPhase {
    Lobby,
    Night,
    DayVote,
}

#[derive(Clone)]
pub struct WwPlayer {
    pub id: String,
    pub name: String,
    pub role: WwRole,
    pub alive: bool,
}

#[derive(Clone)]
pub struct WwSession {
    pub chat: String,
    pub host_id: String,
    pub phase: WwPhase,
    pub day: u32,
    pub players: Vec<WwPlayer>,
    pub wolf_target: Option<usize>,
    pub guard_target: Option<usize>,
    pub seer_done: bool,
    pub votes: HashMap<String, usize>,
    pub expires_at: Instant,
}

#[derive(Clone)]
struct SessionEntry {
    id: u64,
    game: ActiveGame,
    cancel_guard: std::sync::Arc<SessionCancel>,
}

pub struct GameManager {
    sessions: RwLock<HashMap<String, SessionEntry>>,
    scores: RwLock<HashMap<String, PlayerStats>>,
    suit_rooms: RwLock<Vec<SuitPvpRoom>>,
    ww_sessions: RwLock<HashMap<String, WwSession>>,
}

impl GameManager {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            scores: RwLock::new(load_scores()),
            suit_rooms: RwLock::new(Vec::new()),
            ww_sessions: RwLock::new(HashMap::new()),
        }
    }

    fn add_points(&self, player_id: &str, player_name: &str, delta: i64, win: bool) -> i64 {
        let mut new_total = 0;
        if let Ok(mut map) = self.scores.write() {
            let entry = map.entry(player_id.to_string()).or_default();
            if !player_name.is_empty() {
                entry.name = player_name.to_string();
            }
            entry.points = (entry.points + delta).max(0);
            if win {
                entry.wins += 1;
            }
            new_total = entry.points;
            save_scores(&map);
        }
        new_total
    }

    fn get_points(&self, player_id: &str) -> i64 {
        self.scores
            .read()
            .ok()
            .and_then(|m| m.get(player_id).map(|s| s.points))
            .unwrap_or(0)
    }

    fn has_session(&self, chat: &str) -> bool {
        self.sessions.read().unwrap().contains_key(chat)
    }

    pub fn cleanup_all_expired(&self) {
        let now = Instant::now();
        if let Ok(mut map) = self.sessions.write() {
            map.retain(|_, sess| now < sess.game.expires_at());
            if map.is_empty() || (map.capacity() > 16 && map.capacity() > map.len() * 4) {
                map.shrink_to_fit();
            }
        }
        if let Ok(mut rooms) = self.suit_rooms.write() {
            rooms.retain(|r| now < r.expires_at);
            if rooms.is_empty() || (rooms.capacity() > 16 && rooms.capacity() > rooms.len() * 4) {
                rooms.shrink_to_fit();
            }
        }
        if let Ok(mut wws) = self.ww_sessions.write() {
            wws.retain(|_, s| now < s.expires_at);
            if wws.is_empty() || (wws.capacity() > 16 && wws.capacity() > wws.len() * 4) {
                wws.shrink_to_fit();
            }
        }
    }

    fn cleanup_expired(&self, chat: &str) {
        if let Ok(mut map) = self.sessions.write() {
            if let Some(sess) = map.get(chat) {
                if Instant::now() >= sess.game.expires_at() {
                    map.remove(chat);
                }
            }
        }
        if let Ok(mut rooms) = self.suit_rooms.write() {
            rooms.retain(|r| Instant::now() < r.expires_at);
        }
        if let Ok(mut wws) = self.ww_sessions.write() {
            wws.retain(|_, s| Instant::now() < s.expires_at);
        }
    }

    fn start_session(
        self: &std::sync::Arc<Self>,
        chat: String,
        game: ActiveGame,
        client: std::sync::Arc<whatsapp_rust::prelude::Client>,
        timeout_secs: u64,
    ) {
        let id = next_session_id();
        let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
        let cancel_guard = std::sync::Arc::new(SessionCancel(std::sync::Arc::clone(&cancel)));
        self.sessions.write().unwrap().insert(
            chat.clone(),
            SessionEntry {
                id,
                game,
                cancel_guard,
            },
        );

        let mgr = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => {},
                _ = cancel.notified() => return,
            }
            let expired = {
                let mut map = mgr.sessions.write().unwrap();
                match map.get(&chat) {
                    Some(entry) if entry.id == id => map.remove(&chat).map(|e| e.game),
                    _ => None,
                }
            };
            if let Some(game) = expired {
                let notice = match game {
                    ActiveGame::Quiz(q) => {
                        let desc = q.extra.as_deref().map(|d| format!("\nInfo : {d}")).unwrap_or_default();
                        format!("*WAKTU HABIS*\n────────────────\nJawaban {} : *{}*{desc}", q.title, q.answer)
                    }
                    ActiveGame::Family(f) => {
                        let list = f
                            .answers
                            .iter()
                            .enumerate()
                            .map(|(i, a)| format!("{}. {a}", i + 1))
                            .collect::<Vec<_>>()
                            .join("\n");
                        format!("*WAKTU HABIS — FAMILY 100*\n────────────────\n{list}")
                    }
                    ActiveGame::Bomb(b) => {
                        format!("*WAKTU HABIS — BOMB*\n────────────────\nBom ada di kotak *{}*.", b.bomb_pos + 1)
                    }
                    ActiveGame::Minesweeper(_) => "*WAKTU HABIS — MINESWEEPER*\n────────────────\nSesi berakhir.".to_string(),
                    ActiveGame::Hangman(h) => {
                        format!("*WAKTU HABIS — HANGMAN*\n────────────────\nKata yang benar : *{}*", h.word)
                    }
                    ActiveGame::Angka(a) => {
                        format!("*WAKTU HABIS — TEBAK ANGKA*\n────────────────\nAngka yang benar : *{}*", a.target)
                    }
                    ActiveGame::Blackjack(_) => "*WAKTU HABIS — BLACKJACK*\n────────────────\nSesi dibatalkan.".to_string(),
                };
                if let Ok(jid) = Jid::from_str(&chat) {
                    let mut msg = wa::Message::default();
                    msg.conversation = Some(notice);
                    let _ = client.send_message(jid, msg).await;
                }
            }
        });
    }
}

// ─── Helper Umum ──────────────────────────────────────────────────────────────

async fn resolve_player(ctx: &MessageContext) -> (String, String) {
    let sender = &ctx.info.source.sender;
    let mut id = sender.user_base().to_string();
    if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(sender).await {
        id = entry.phone_number.to_string();
    }
    let name = if ctx.info.push_name.trim().is_empty() {
        id.clone()
    } else {
        ctx.info.push_name.trim().to_string()
    };
    (id, name)
}

fn normalize_ans(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn make_hint(answer: &str) -> String {
    let chars: Vec<char> = answer.chars().collect();
    let mut out = String::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() || i == 0 || i + 1 == chars.len() || i % 3 == 0 {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out
}

fn format_family_board(s: &FamilySession) -> String {
    let mut out = format!("*FAMILY 100*\n────────────────\n{}\n\n", s.question);
    for (i, ans) in s.answers.iter().enumerate() {
        match &s.found[i] {
            Some(who) => out.push_str(&format!("{}. {} — _{}_\n", i + 1, ans, who)),
            None => out.push_str(&format!("{}. _____\n", i + 1)),
        }
    }
    out.push_str("\n_Ketik jawaban di chat, atau `/nyerah` untuk akhiri._");
    out
}

fn format_bomb_board(s: &BombSession) -> String {
    const NUMS: [&str; 9] = ["1️⃣", "2️⃣", "3️⃣", "4️⃣", "5️⃣", "6️⃣", "7️⃣", "8️⃣", "9️⃣"];
    let mut out = String::from("*BOMB*\n────────────────\n");
    for row in 0..3 {
        for col in 0..3 {
            let idx = row * 3 + col;
            if s.opened[idx] {
                out.push_str(if idx == s.bomb_pos { "💥" } else { "✅" });
            } else {
                out.push_str(NUMS[idx]);
            }
        }
        out.push('\n');
    }
    out.push_str("\nKetik angka *1-9* untuk membuka kotak.");
    out
}

fn count_adjacent_mines(mines: &[bool; 25], idx: usize) -> u8 {
    let r = (idx / 5) as isize;
    let c = (idx % 5) as isize;
    let mut count = 0;
    for dr in -1..=1 {
        for dc in -1..=1 {
            if dr == 0 && dc == 0 {
                continue;
            }
            let nr = r + dr;
            let nc = c + dc;
            if (0..5).contains(&nr) && (0..5).contains(&nc) {
                if mines[(nr as usize) * 5 + (nc as usize)] {
                    count += 1;
                }
            }
        }
    }
    count
}

fn format_minesweeper_board(s: &MinesweeperSession, reveal_all: bool) -> String {
    const DIGIT_EMOJIS: [&str; 9] = ["🟦", "1️⃣", "2️⃣", "3️⃣", "4️⃣", "5️⃣", "6️⃣", "7️⃣", "8️⃣"];
    let mut out = String::from("*MINESWEEPER 5x5*\n────────────────\n     1  2  3  4  5\n");
    let rows = ['A', 'B', 'C', 'D', 'E'];
    for r in 0..5 {
        out.push(rows[r]);
        out.push(' ');
        for c in 0..5 {
            let idx = r * 5 + c;
            if s.opened[idx] || reveal_all {
                if s.mines[idx] {
                    out.push_str("💥");
                } else {
                    let adj = count_adjacent_mines(&s.mines, idx) as usize;
                    out.push_str(DIGIT_EMOJIS[adj]);
                }
            } else {
                out.push_str("⬜");
            }
        }
        out.push('\n');
    }
    if !reveal_all {
        out.push_str(&format!("\nSisa aman : {} kotak\nKetik koordinat misal *A1* atau *C3*.", s.safe_left));
    }
    out
}

fn parse_ms_coord(text: &str) -> Option<usize> {
    let t = text.trim().to_uppercase();
    let bytes = t.as_bytes();
    if bytes.len() != 2 {
        return None;
    }
    let row = match bytes[0] {
        b'A' => 0,
        b'B' => 1,
        b'C' => 2,
        b'D' => 3,
        b'E' => 4,
        _ => return None,
    };
    let col = match bytes[1] {
        b'1' => 0,
        b'2' => 1,
        b'3' => 2,
        b'4' => 3,
        b'5' => 4,
        _ => return None,
    };
    Some(row * 5 + col)
}

fn format_hangman_board(s: &HangmanSession) -> String {
    let masked: String = s
        .word
        .chars()
        .map(|c| {
            if !c.is_alphabetic() || s.guessed.contains(&c.to_ascii_uppercase()) {
                c
            } else {
                '_'
            }
        })
        .collect::<Vec<_>>()
        .chunks(1)
        .map(|ch| ch.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ");

    let mut used: Vec<char> = s.guessed.iter().copied().collect();
    used.sort();
    let used_str = if used.is_empty() {
        "-".to_string()
    } else {
        used.into_iter().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")
    };

    let cat = s.hint_label.as_deref().unwrap_or("Umum");
    format!(
        "*HANGMAN*\n────────────────\nKategori : {cat}\nKata : `{masked}`\nNyawa : {} tersisa\nHuruf dicoba : {used_str}\n\nKetik *1 huruf* A-Z di chat.",
        s.lives
    )
}

fn bj_hand_value(cards: &[u8]) -> u8 {
    let mut total: u8 = 0;
    let mut aces = 0u8;
    for &c in cards {
        match c {
            1 => {
                aces += 1;
                total += 11;
            }
            10..=13 => total += 10,
            _ => total += c,
        }
    }
    while total > 21 && aces > 0 {
        total -= 10;
        aces -= 1;
    }
    total
}

fn bj_cards_str(cards: &[u8]) -> String {
    cards
        .iter()
        .map(|&c| match c {
            1 => "A".to_string(),
            11 => "J".to_string(),
            12 => "Q".to_string(),
            13 => "K".to_string(),
            _ => c.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn draw_card() -> u8 {
    (next_rand(13) + 1) as u8
}

fn phone_to_jid(phone: &str) -> Option<Jid> {
    let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    Jid::from_str(&format!("{digits}@s.whatsapp.net")).ok()
}

fn normalize_image_bytes(bytes: Vec<u8>) -> (Vec<u8>, &'static str) {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return (bytes, "image/jpeg");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"\x89PNG" {
        return (bytes, "image/png");
    }
    if let Ok(img) = image::load_from_memory(&bytes) {
        let rgb = img.to_rgb8();
        drop(img);
        let mut out = Vec::new();
        if rgb
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .is_ok()
            && !out.is_empty()
        {
            return (out, "image/jpeg");
        }
    }
    (bytes, "image/jpeg")
}

async fn start_text_quiz(
    ctx: &MessageContext,
    bot: &BotContext,
    title: &'static str,
    item: QuizItem,
    extra_label: Option<&str>,
    reward: i64,
) -> CommandResult {
    let chat = ctx.info.source.chat.to_string();
    bot.games.cleanup_expired(&chat);

    if bot.games.has_session(&chat) {
        ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk mengakhirinya.")
            .await?;
        return Ok(());
    }

    let extra_line = match (&item.extra, extra_label) {
        (Some(ex), Some(lbl)) => format!("\n{lbl} : {ex}"),
        _ => String::new(),
    };

    let msg = format!(
        "*{title}*\n────────────────\n{}{extra_line}\n\nWaktu : 2 menit • Hadiah : +{reward} poin\n_Ketik jawaban di chat, `/hint` untuk bantuan, atau `/nyerah`._",
        item.question
    );

    bot.games.start_session(
        chat,
        ActiveGame::Quiz(SingleQuizSession {
            title,
            answer: item.answer,
            extra: item.extra,
            reward,
            expires_at: Instant::now() + Duration::from_secs(120),
        }),
        std::sync::Arc::clone(&ctx.client),
        120,
    );

    ctx.reply_quoting(msg).await?;
    Ok(())
}

async fn start_image_quiz(
    ctx: &MessageContext,
    bot: &BotContext,
    title: &'static str,
    item: ImageQuizItem,
    reward: i64,
) -> CommandResult {
    let chat = ctx.info.source.chat.to_string();
    bot.games.cleanup_expired(&chat);

    if bot.games.has_session(&chat) {
        ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk mengakhirinya.")
            .await?;
        return Ok(());
    }

    let _ = ctx.react("⏳").await;
    let agent = bot.http.clone();
    let url = item.img_url;
    let img_res = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str), String> {
        let mut resp = agent
            .get(&url)
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|e| format!("gagal mengunduh gambar soal: {e}"))?;
        let raw = resp
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| format!("gagal membaca gambar soal: {e}"))?;
        if raw.is_empty() {
            return Err("gambar soal kosong".to_string());
        }
        Ok(normalize_image_bytes(raw))
    })
    .await;

    let (bytes, mime) = match img_res {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => {
            ctx.reply_quoting(format!("Gagal memuat soal gambar: {e}")).await?;
            return Ok(());
        }
        Err(e) => {
            ctx.reply_quoting(format!("Gagal memuat soal gambar: {e}")).await?;
            return Ok(());
        }
    };

    let upload = ctx.client.upload(bytes, MediaType::Image, Default::default()).await?;

    let mut img_msg = wa::message::ImageMessage::default();
    img_msg.url = Some(upload.url);
    img_msg.direct_path = Some(upload.direct_path);
    img_msg.media_key = Some(upload.media_key.to_vec());
    img_msg.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    img_msg.file_sha256 = Some(upload.file_sha256.to_vec());
    img_msg.file_length = Some(upload.file_length);
    img_msg.media_key_timestamp = Some(upload.media_key_timestamp);
    img_msg.mimetype = Some(mime.to_string());
    img_msg.caption = Some(format!(
        "*{title}*\n────────────────\nWaktu : 2 menit • Hadiah : +{reward} poin\n_Ketik jawaban di chat, `/hint`, atau `/nyerah`._"
    ));

    bot.games.start_session(
        chat,
        ActiveGame::Quiz(SingleQuizSession {
            title,
            answer: item.answer.clone(),
            extra: item.extra.clone(),
            reward,
            expires_at: Instant::now() + Duration::from_secs(120),
        }),
        std::sync::Arc::clone(&ctx.client),
        120,
    );

    let mut message = wa::Message::default();
    message.image_message = MessageField::some(img_msg);
    ctx.send_message(message).await?;
    let _ = ctx.react("✅").await;
    Ok(())
}

// ─── Handler Jawaban Natural di Chat ──────────────────────────────────────────

pub async fn handle_game_input(ctx: &MessageContext, bot: &BotContext, text: &str) -> bool {
    let chat = ctx.info.source.chat.to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. Cek apakah DM berisi pilihan Suit PvP atau aksi malam Werewolf
    if !is_group_chat(&ctx.info.source.chat) {
        if handle_dm_game_input(ctx, bot, trimmed).await {
            return true;
        }
    }

    // 2. Cek apakah grup punya sesi Suit PvP menunggu persetujuan ("terima" / "tolak")
    if is_group_chat(&ctx.info.source.chat) {
        let lower = trimmed.to_lowercase();
        if lower == "terima" || lower == "tolak" {
            let (player_id, _) = resolve_player(ctx).await;
            enum SuitAction {
                Accepted(SuitPvpRoom),
                Declined(String),
            }
            let action = {
                let mut rooms = bot.games.suit_rooms.write().unwrap();
                let sender_raw = ctx.info.source.sender.user_base();
                if let Some(pos) = rooms.iter().position(|r| {
                    r.chat == chat
                        && !r.accepted
                        && (r.p2_id == player_id
                            || r.p2_id == sender_raw
                            || r.p2_lid.as_deref() == Some(sender_raw)
                            || r.p2_lid.as_deref() == Some(player_id.as_str()))
                })
                {
                    if lower == "tolak" {
                        let p1 = rooms[pos].p1_name.clone();
                        rooms.remove(pos);
                        Some(SuitAction::Declined(p1))
                    } else {
                        rooms[pos].p2_id = player_id.clone();
                        if !ctx.info.push_name.trim().is_empty() {
                            rooms[pos].p2_name = ctx.info.push_name.trim().to_string();
                        }
                        rooms[pos].accepted = true;
                        rooms[pos].expires_at = Instant::now() + Duration::from_secs(90);
                        Some(SuitAction::Accepted(rooms[pos].clone()))
                    }
                } else {
                    None
                }
            };
            match action {
                Some(SuitAction::Declined(p1)) => {
                    let _ = ctx
                        .reply_quoting(format!("Tantangan Suit dari {p1} ditolak."))
                        .await;
                    return true;
                }
                Some(SuitAction::Accepted(room)) => {
                    let _ = ctx
                        .reply_quoting(
                            "*SUIT PvP DIMULAI*\n────────────────\nCek DM dari bot dan balas `batu`, `gunting`, atau `kertas`.",
                        )
                        .await;
                    let dm_text = format!(
                        "*SUIT PvP*\n────────────────\nLawan : {}\nBalas pesan ini dengan `batu`, `gunting`, atau `kertas`.",
                        room.p2_name
                    );
                    let mut dm1 = wa::Message::default();
                    dm1.conversation = Some(dm_text);
                    if let Some(j1) = phone_to_jid(&room.p1_id) {
                        let _ = ctx.client.send_message(j1, dm1).await;
                    }
                    let dm2_text = format!(
                        "*SUIT PvP*\n────────────────\nLawan : {}\nBalas pesan ini dengan `batu`, `gunting`, atau `kertas`.",
                        room.p1_name
                    );
                    let mut dm2 = wa::Message::default();
                    dm2.conversation = Some(dm2_text);
                    if let Some(j2) = phone_to_jid(&room.p2_id) {
                        let _ = ctx.client.send_message(j2, dm2).await;
                    }
                    return true;
                }
                None => {}
            }
        }
    }

    bot.games.cleanup_expired(&chat);
    let session = {
        let map = bot.games.sessions.read().unwrap();
        map.get(&chat).cloned()
    };

    let Some(entry) = session else {
        return false;
    };
    let sess_id = entry.id;
    let active = entry.game;

    let (player_id, player_name) = resolve_player(ctx).await;

    match active {
        ActiveGame::Quiz(q) => {
            if normalize_ans(trimmed) == normalize_ans(&q.answer) {
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    map.remove(&chat);
                }
                let total = bot.games.add_points(&player_id, &player_name, q.reward, true);
                let desc = q
                    .extra
                    .as_deref()
                    .map(|d| format!("\nInfo : {d}"))
                    .unwrap_or_default();
                let _ = ctx
                    .reply_quoting(format!(
                        "*BENAR*\n────────────────\nPenjawab : {player_name}\nJawaban : *{}*{desc}\nPoin : +{} — Total {total}",
                        q.answer, q.reward
                    ))
                    .await;
                return true;
            }
            false
        }
        ActiveGame::Family(mut fam) => {
            let norm_guess = normalize_ans(trimmed);
            if norm_guess.is_empty() {
                return false;
            }
            let mut matched_idx = None;
            for (i, ans) in fam.answers.iter().enumerate() {
                if fam.found[i].is_none() && normalize_ans(ans) == norm_guess {
                    matched_idx = Some(i);
                    break;
                }
            }
            if let Some(idx) = matched_idx {
                fam.found[idx] = Some(player_name.clone());
                let all_found = fam.found.iter().all(|f| f.is_some());
                let total = bot.games.add_points(&player_id, &player_name, 50, all_found);
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    if all_found {
                        map.remove(&chat);
                    } else if let Some(entry) = map.get_mut(&chat) {
                        if entry.id == sess_id {
                            entry.game = ActiveGame::Family(fam.clone());
                        }
                    }
                }
                let mut board = format_family_board(&fam);
                if all_found {
                    board.push_str(&format!("\n\nSemua terjawab! +50 poin untuk {player_name} (Total {total})."));
                } else {
                    board.push_str(&format!("\n+50 poin untuk {player_name} (Total {total})."));
                }
                let _ = ctx.reply_quoting(board).await;
                return true;
            }
            false
        }
        ActiveGame::Bomb(mut b) => {
            let Ok(num) = trimmed.parse::<usize>() else {
                return false;
            };
            if !(1..=9).contains(&num) {
                return false;
            }
            let idx = num - 1;
            if b.opened[idx] {
                let _ = ctx.reply_quoting("Kotak itu sudah dibuka. Pilih angka lain 1-9.").await;
                return true;
            }
            b.opened[idx] = true;
            if idx == b.bomb_pos {
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    map.remove(&chat);
                }
                let total = bot.games.add_points(&player_id, &player_name, -50, false);
                let mut board = String::from("*DUAR! KENA BOM*\n────────────────\n");
                for row in 0..3 {
                    for col in 0..3 {
                        let i = row * 3 + col;
                        if i == b.bomb_pos {
                            board.push_str("💥");
                        } else if b.opened[i] {
                            board.push_str("✅");
                        } else {
                            board.push_str("⬜");
                        }
                    }
                    board.push('\n');
                }
                board.push_str(&format!("\n{player_name} membuka kotak bom! -50 poin — Total {total}."));
                let _ = ctx.reply_quoting(board).await;
            } else {
                b.safe_opened += 1;
                let won = b.safe_opened >= 8;
                let reward = if won { 120 } else { 25 };
                let total = bot.games.add_points(&player_id, &player_name, reward, won);
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    if won {
                        map.remove(&chat);
                    } else if let Some(entry) = map.get_mut(&chat) {
                        if entry.id == sess_id {
                            entry.game = ActiveGame::Bomb(b.clone());
                        }
                    }
                }
                let mut board = format_bomb_board(&b);
                if won {
                    board = format!(
                        "*SELAMAT! SEMUA KOTAK AMAN TERBUKA*\n────────────────\n{player_name} menang! +{reward} poin — Total {total}."
                    );
                } else {
                    board.push_str(&format!("\n\nAman! +{reward} poin untuk {player_name} (Total {total})."));
                }
                let _ = ctx.reply_quoting(board).await;
            }
            true
        }
        ActiveGame::Minesweeper(mut ms) => {
            let Some(idx) = parse_ms_coord(trimmed) else {
                return false;
            };
            if ms.opened[idx] {
                let _ = ctx.reply_quoting("Kotak itu sudah terbuka.").await;
                return true;
            }
            ms.opened[idx] = true;
            if ms.mines[idx] {
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    map.remove(&chat);
                }
                let total = bot.games.add_points(&player_id, &player_name, -40, false);
                let board = format_minesweeper_board(&ms, true);
                let _ = ctx
                    .reply_quoting(format!("{board}\n{player_name} menginjak ranjau! -40 poin — Total {total}."))
                    .await;
            } else {
                ms.safe_left = ms.safe_left.saturating_sub(1);
                let won = ms.safe_left == 0;
                let reward = if won { 200 } else { 20 };
                let total = bot.games.add_points(&player_id, &player_name, reward, won);
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    if won {
                        map.remove(&chat);
                    } else if let Some(entry) = map.get_mut(&chat) {
                        if entry.id == sess_id {
                            entry.game = ActiveGame::Minesweeper(ms.clone());
                        }
                    }
                }
                let board = format_minesweeper_board(&ms, won);
                let suffix = if won {
                    format!("\n\nSemua kotak aman terbuka! +{reward} poin untuk {player_name} (Total {total}).")
                } else {
                    format!("\n+{reward} poin untuk {player_name} (Total {total}).")
                };
                let _ = ctx.reply_quoting(format!("{board}{suffix}")).await;
            }
            true
        }
        ActiveGame::Hangman(mut hm) => {
            let chars: Vec<char> = trimmed.chars().collect();
            if chars.len() != 1 || !chars[0].is_ascii_alphabetic() {
                return false;
            }
            let ch = chars[0].to_ascii_uppercase();
            if hm.guessed.contains(&ch) {
                let _ = ctx.reply_quoting(format!("Huruf `{ch}` sudah dicoba.")).await;
                return true;
            }
            hm.guessed.insert(ch);
            let hit = hm.word.chars().any(|c| c.to_ascii_uppercase() == ch);
            if !hit {
                hm.lives = hm.lives.saturating_sub(1);
            }
            let won = hm
                .word
                .chars()
                .filter(|c| c.is_alphabetic())
                .all(|c| hm.guessed.contains(&c.to_ascii_uppercase()));
            let lost = hm.lives == 0 && !won;

            {
                let mut map = bot.games.sessions.write().unwrap();
                if won || lost {
                    map.remove(&chat);
                } else if let Some(entry) = map.get_mut(&chat) {
                    if entry.id == sess_id {
                        entry.game = ActiveGame::Hangman(hm.clone());
                    }
                }
            }

            if won {
                let total = bot.games.add_points(&player_id, &player_name, 100, true);
                let _ = ctx
                    .reply_quoting(format!(
                        "*HANGMAN MENANG*\n────────────────\nKata : *{}*\nPenebak : {player_name}\nPoin : +100 — Total {total}",
                        hm.word
                    ))
                    .await;
            } else if lost {
                let _ = ctx
                    .reply_quoting(format!(
                        "*HANGMAN KALAH*\n────────────────\nNyawa habis. Kata yang benar : *{}*",
                        hm.word
                    ))
                    .await;
            } else {
                let _ = ctx.reply_quoting(format_hangman_board(&hm)).await;
            }
            true
        }
        ActiveGame::Angka(mut ag) => {
            let Ok(guess) = trimmed.parse::<u32>() else {
                return false;
            };
            if !(1..=100).contains(&guess) {
                return false;
            }
            ag.attempts_left = ag.attempts_left.saturating_sub(1);
            if guess == ag.target {
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    map.remove(&chat);
                }
                let reward = 50 + (ag.attempts_left as i64 * 15);
                let total = bot.games.add_points(&player_id, &player_name, reward, true);
                let _ = ctx
                    .reply_quoting(format!(
                        "*TEPAT SEKALI*\n────────────────\nAngka : *{}*\nPenebak : {player_name}\nPoin : +{reward} — Total {total}",
                        ag.target
                    ))
                    .await;
            } else if ag.attempts_left == 0 {
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    map.remove(&chat);
                }
                let _ = ctx
                    .reply_quoting(format!("Kesempatan habis! Angka yang benar : *{}*", ag.target))
                    .await;
            } else {
                let clue = if guess < ag.target {
                    ag.min_bound = ag.min_bound.max(guess + 1);
                    "Terlalu kecil"
                } else {
                    ag.max_bound = ag.max_bound.min(guess - 1);
                    "Terlalu besar"
                };
                {
                    let mut map = bot.games.sessions.write().unwrap();
                    if let Some(entry) = map.get_mut(&chat) {
                        if entry.id == sess_id {
                            entry.game = ActiveGame::Angka(ag.clone());
                        }
                    }
                }
                let _ = ctx
                    .reply_quoting(format!(
                        "{clue}! Rentang : {} - {}\nSisa kesempatan : {}",
                        ag.min_bound, ag.max_bound, ag.attempts_left
                    ))
                    .await;
            }
            true
        }
        ActiveGame::Blackjack(mut bj) => {
            if player_id != bj.player_id {
                return false;
            }
            let lower = trimmed.to_lowercase();
            if lower != "hit" && lower != "stand" {
                return false;
            }
            if lower == "hit" {
                bj.player_cards.push(draw_card());
                let p_val = bj_hand_value(&bj.player_cards);
                if p_val > 21 {
                    {
                        let mut map = bot.games.sessions.write().unwrap();
                        map.remove(&chat);
                    }
                    let total = bot.games.add_points(&bj.player_id, &bj.player_name, -bj.bet, false);
                    let _ = ctx
                        .reply_quoting(format!(
                            "*BLACKJACK — BUST*\n────────────────\nKartu kamu : {} ({p_val})\nKalah -{} poin — Total {total}",
                            bj_cards_str(&bj.player_cards),
                            bj.bet
                        ))
                        .await;
                } else {
                    {
                        let mut map = bot.games.sessions.write().unwrap();
                        if let Some(entry) = map.get_mut(&chat) {
                            if entry.id == sess_id {
                                entry.game = ActiveGame::Blackjack(bj.clone());
                            }
                        }
                    }
                    let _ = ctx
                        .reply_quoting(format!(
                            "*BLACKJACK*\n────────────────\nKartu kamu : {} ({p_val})\nDealer : {} ?\n\nKetik `hit` untuk tambah kartu atau `stand`.",
                            bj_cards_str(&bj.player_cards),
                            bj_cards_str(&bj.dealer_cards[..1])
                        ))
                        .await;
                }
                return true;
            }

            // Stand -> giliran dealer
            while bj_hand_value(&bj.dealer_cards) < 17 {
                bj.dealer_cards.push(draw_card());
            }
            {
                let mut map = bot.games.sessions.write().unwrap();
                map.remove(&chat);
            }
            let p_val = bj_hand_value(&bj.player_cards);
            let d_val = bj_hand_value(&bj.dealer_cards);
            let (outcome, delta, win) = if d_val > 21 || p_val > d_val {
                ("MENANG", bj.bet, true)
            } else if p_val == d_val {
                ("SERI", 0, false)
            } else {
                ("KALAH", -bj.bet, false)
            };
            let total = bot.games.add_points(&bj.player_id, &bj.player_name, delta, win);
            let delta_str = if delta > 0 {
                format!("+{delta}")
            } else {
                delta.to_string()
            };
            let _ = ctx
                .reply_quoting(format!(
                    "*BLACKJACK — {outcome}*\n────────────────\nKamu : {} ({p_val})\nDealer : {} ({d_val})\nPoin : {delta_str} — Total {total}",
                    bj_cards_str(&bj.player_cards),
                    bj_cards_str(&bj.dealer_cards),
                ))
                .await;
            true
        }
    }
}

async fn handle_dm_game_input(ctx: &MessageContext, bot: &BotContext, trimmed: &str) -> bool {
    let (player_id, _) = resolve_player(ctx).await;
    // Identifier bisa berubah antara saat join (LID/PN) dan saat kirim aksi.
    // Kumpulkan semua alias yang diketahui agar lookup pemain tetap cocok.
    let mut player_ids = vec![player_id.clone(), ctx.info.source.sender.user_base().to_string()];
    if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&ctx.info.source.sender).await {
        player_ids.push(entry.lid.to_string());
        player_ids.push(entry.phone_number.to_string());
    }
    player_ids.retain(|id| !id.is_empty());
    player_ids.dedup();

    let lower = trimmed.to_lowercase();

    // 1. Suit PvP choice via DM
    if matches!(lower.as_str(), "batu" | "gunting" | "kertas") {
        let choice = match lower.as_str() {
            "batu" => "batu",
            "gunting" => "gunting",
            _ => "kertas",
        };
        let done_room = {
            let mut rooms = bot.games.suit_rooms.write().unwrap();
            let mut finished_idx = None;
            for (idx, r) in rooms.iter_mut().enumerate() {
                if !r.accepted {
                    continue;
                }
                if r.p1_id == player_id {
                    r.p1_choice = Some(choice);
                } else if r.p2_id == player_id {
                    r.p2_choice = Some(choice);
                } else {
                    continue;
                }
                if r.p1_choice.is_some() && r.p2_choice.is_some() {
                    finished_idx = Some(idx);
                }
                break;
            }
            finished_idx.map(|i| rooms.remove(i))
        };

        let _ = ctx
            .reply_quoting(format!("Pilihan *{choice}* tercatat."))
            .await;

        if let Some(room) = done_room {
            let c1 = room.p1_choice.unwrap_or("batu");
            let c2 = room.p2_choice.unwrap_or("batu");
            let (res_line, w1, w2) = match (c1, c2) {
                (a, b) if a == b => ("Hasil : Seri!", 0i64, 0i64),
                ("batu", "gunting") | ("gunting", "kertas") | ("kertas", "batu") => {
                    ("Pemenang : ", 100, -30)
                }
                _ => ("Pemenang : ", -30, 100),
            };
            if w1 != 0 {
                bot.games.add_points(&room.p1_id, &room.p1_name, w1, w1 > 0);
                bot.games.add_points(&room.p2_id, &room.p2_name, w2, w2 > 0);
            }
            let winner_str = if w1 > 0 {
                format!("{res_line}{} (+100 poin)", room.p1_name)
            } else if w2 > 0 {
                format!("{res_line}{} (+100 poin)", room.p2_name)
            } else {
                res_line.to_string()
            };
            if let Ok(gc_jid) = Jid::from_str(&room.chat) {
                let mut msg = wa::Message::default();
                msg.conversation = Some(format!(
                    "*HASIL SUIT PvP*\n────────────────\n{} : {c1}\n{} : {c2}\n{winner_str}",
                    room.p1_name, room.p2_name
                ));
                let _ = ctx.client.send_message(gc_jid, msg).await;
            }
        }
        return true;
    }

    // 2. Werewolf night action via DM: "kill <no>", "lindung <no>", "cek <no>"
    //    Format diterima: kill 2, kill2, kill<2>, kill (2), kill nomor 2, /lindung<1>, dll.
    if let Some((act, num)) = parse_ww_night_action(trimmed) {
        let idx = num - 1;
            enum WwNightOutcome {
                Reply(String),
                ResolveDay(WwSession),
            }
            let mut seer_report: Option<String> = None;
            let outcome = {
                let mut wws = bot.games.ww_sessions.write().unwrap();
                let mut res = None;
                for (_, s) in wws.iter_mut() {
                    let Some(me) = s
                        .players
                        .iter()
                        .find(|p| p.alive && player_ids.iter().any(|id| id == &p.id))
                    else {
                        continue;
                    };
                    if s.phase != WwPhase::Night {
                        res = Some(WwNightOutcome::Reply("Saat ini bukan fase malam.".to_string()));
                        break;
                    }
                    if idx >= s.players.len() || !s.players[idx].alive {
                        res = Some(WwNightOutcome::Reply("Target tidak valid atau sudah gugur.".to_string()));
                        break;
                    }
                    let my_role = me.role;
                    match (act, my_role) {
                        ("kill", WwRole::Werewolf) => {
                            s.wolf_target = Some(idx);
                            let t_name = s.players[idx].name.clone();
                            let _ = t_name;
                        }
                        ("lindung", WwRole::Guardian) => {
                            s.guard_target = Some(idx);
                        }
                        ("cek", WwRole::Seer) => {
                            s.seer_done = true;
                            let t_name = s.players[idx].name.clone();
                            let t_role = s.players[idx].role.label();
                            seer_report = Some(format!("Hasil terawang *{t_name}* : {t_role}"));
                        }
                        _ => {
                            res = Some(WwNightOutcome::Reply("Aksi tidak sesuai peran kamu.".to_string()));
                            break;
                        }
                    }

                    let need_wolf = s.players.iter().any(|p| p.alive && p.role == WwRole::Werewolf);
                    let need_guard = s.players.iter().any(|p| p.alive && p.role == WwRole::Guardian);
                    let need_seer = s.players.iter().any(|p| p.alive && p.role == WwRole::Seer);
                    let ready = (!need_wolf || s.wolf_target.is_some())
                        && (!need_guard || s.guard_target.is_some())
                        && (!need_seer || s.seer_done);

                    if ready {
                        res = Some(WwNightOutcome::ResolveDay(s.clone()));
                    } else {
                        res = Some(WwNightOutcome::Reply("Aksi malam tercatat. Menunggu pemain lain.".to_string()));
                    }
                    break;
                }
                res
            };

            if let Some(rep) = seer_report {
                let _ = ctx.reply_quoting(rep).await;
            }
            match outcome {
                Some(WwNightOutcome::Reply(msg)) => {
                    let _ = ctx.reply_quoting(msg).await;
                    return true;
                }
                Some(WwNightOutcome::ResolveDay(mut s)) => {
                    let _ = ctx.reply_quoting("Aksi malam tercatat. Siang segera dimulai.").await;
                    let killed_name = if let Some(wt) = s.wolf_target {
                        if s.guard_target == Some(wt) {
                            None
                        } else {
                            s.players[wt].alive = false;
                            Some(s.players[wt].name.clone())
                        }
                    } else {
                        None
                    };
                    s.phase = WwPhase::DayVote;
                    s.wolf_target = None;
                    s.guard_target = None;
                    s.seer_done = false;
                    s.votes.clear();

                    let win_msg = check_ww_winner(&s);
                    {
                        let mut wws = bot.games.ww_sessions.write().unwrap();
                        if win_msg.is_some() {
                            wws.remove(&s.chat);
                        } else {
                            wws.insert(s.chat.clone(), s.clone());
                        }
                    }

                    if let Ok(gc_jid) = Jid::from_str(&s.chat) {
                        let event_txt = match killed_name {
                            Some(n) => format!("Malam berlalu. *{n}* ditemukan tewas!"),
                            None => "Malam berlalu. Tidak ada korban jiwa!".to_string(),
                        };
                        let text = if let Some(win) = win_msg {
                            format!("*WEREWOLF SELESAI*\n────────────────\n{event_txt}\n{win}")
                        } else {
                            let roster = format_ww_roster(&s);
                            format!(
                                "*WEREWOLF — SIANG {}*\n────────────────\n{event_txt}\n\n{roster}\n\nKetik `/ww vote <nomor>` untuk voting.",
                                s.day
                            )
                        };
                        let mut msg = wa::Message::default();
                        msg.conversation = Some(text);
                        let _ = ctx.client.send_message(gc_jid, msg).await;
                    }
                    return true;
                }
                None => {}
            }
        }

    false
}

// ─── Parser target aksi Werewolf ──────────────────────────────────────────────
// Dimanfaatkan baik untuk aksi malam di DM maupun voting siang di grup.
// Format yang diterima antara lain:
//   "kill 2", "kill2", "kill<2>", "kill (2)", "kill nomor 2", "/lindung<1>",
//   "Lindung1", "cek (3)", "vote no. 4".
fn parse_ww_number(text: &str) -> Option<usize> {
    let mut digits = String::new();
    let mut started = false;
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            started = true;
        } else if started {
            break;
        }
    }
    if !started {
        return None;
    }
    digits.parse::<usize>().ok()
}

fn parse_ww_night_action(text: &str) -> Option<(&'static str, usize)> {
    let s = text.trim().trim_start_matches('/').trim().to_ascii_lowercase();
    const VERBS: &[(&str, &str)] = &[
        ("bunuh", "kill"),
        ("lindung", "lindung"),
        ("guard", "lindung"),
        ("seer", "cek"),
        ("kill", "kill"),
        ("cek", "cek"),
    ];
    for (prefix, canonical) in VERBS {
        if let Some(rest) = s.strip_prefix(*prefix) {
            let num = parse_ww_number(rest)?;
            if num == 0 {
                return None;
            }
            return Some((*canonical, num));
        }
    }
    None
}

fn split_ww_command(args: &str) -> (String, String) {
    let mut s = args.trim().trim_start_matches('/').trim().to_ascii_lowercase();
    // Args Biasanya sudah tanpa "/ww", tapi terima juga "/ww join" / "werewolf vote 2".
    if let Some((first, rest)) = s.split_once(char::is_whitespace) {
        if first == "ww" || first == "werewolf" {
            s = rest.trim().to_string();
        }
    }
    const CMDS: &[&str] = &[
        "create", "buat", "join", "masuk", "start", "mulai", "vote", "stop", "bubar",
    ];
    for cmd in CMDS {
        if let Some(rest) = s.strip_prefix(*cmd) {
            return (cmd.to_string(), rest.trim().to_string());
        }
    }
    (String::new(), String::new())
}

fn format_ww_roster(s: &WwSession) -> String {
    s.players
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let st = if p.alive { "Hidup" } else { "Gugur" };
            format!("{}. {} — {st}", i + 1, p.name)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn check_ww_winner(s: &WwSession) -> Option<String> {
    let wolves = s.players.iter().filter(|p| p.alive && p.role == WwRole::Werewolf).count();
    let goods = s.players.iter().filter(|p| p.alive && p.role != WwRole::Werewolf).count();
    if wolves == 0 {
        Some("Semua Werewolf tertangkap! *Tim Warga Menang!*".to_string())
    } else if wolves >= goods {
        Some("Jumlah Werewolf mendominasi desa! *Tim Werewolf Menang!*".to_string())
    } else {
        None
    }
}

// ─── Definisi Command Individual ──────────────────────────────────────────────

pub struct Family100;
impl Command for Family100 {
    fn name(&self) -> &'static str { "family100" }
    fn aliases(&self) -> &'static [&'static str] { &["f100"] }
    fn description(&self) -> &'static str { "Kuis Family 100 multi-jawaban" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            bot.games.cleanup_expired(&chat);
            if bot.games.has_session(&chat) {
                ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk akhiri.").await?;
                return Ok(());
            }
            let Some(item) = pick_family100() else {
                ctx.reply_quoting("Dataset Family 100 tidak tersedia.").await?;
                return Ok(());
            };
            let found_len = item.answers.len();
            let fam = FamilySession {
                question: item.question,
                answers: item.answers,
                found: vec![None; found_len],
                expires_at: Instant::now() + Duration::from_secs(180),
            };
            let board = format_family_board(&fam);
            bot.games.start_session(chat, ActiveGame::Family(fam), std::sync::Arc::clone(&ctx.client), 180);
            ctx.reply_quoting(board).await?;
            Ok(())
        })
    }
}

macro_rules! simple_quiz_cmd {
    ($struct_name:ident, $cmd_name:expr, $aliases:expr, $desc:expr, $title:expr, $picker:ident, $extra_lbl:expr, $reward:expr) => {
        pub struct $struct_name;
        impl Command for $struct_name {
            fn name(&self) -> &'static str { $cmd_name }
            fn aliases(&self) -> &'static [&'static str] { $aliases }
            fn description(&self) -> &'static str { $desc }
            fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
                Box::pin(async move {
                    let Some(item) = $picker() else {
                        ctx.reply_quoting("Dataset soal tidak tersedia.").await?;
                        return Ok(());
                    };
                    start_text_quiz(ctx, bot, $title, item, $extra_lbl, $reward).await
                })
            }
        }
    };
}

simple_quiz_cmd!(CakLontong, "caklontong", &["cak"], "Teka-teki Cak Lontong", "CAK LONTONG", pick_caklontong, None, 100);
simple_quiz_cmd!(AsahOtak, "asahotak", &["ao"], "Kuis asah otak", "ASAH OTAK", pick_asahotak, None, 100);
simple_quiz_cmd!(SusunKata, "susunkata", &["sk"], "Tebak kata acak", "SUSUN KATA", pick_susunkata, Some("Kategori"), 100);
simple_quiz_cmd!(SiapakahAku, "siapakahaku", &["sa"], "Tebak tokoh atau benda", "SIAPAKAH AKU", pick_siapakahaku, None, 100);
simple_quiz_cmd!(TebakKata, "tebakkata", &["tk"], "Tebak kata dari petunjuk", "TEBAK KATA", pick_tebakkata, None, 100);
simple_quiz_cmd!(TebakTebakan, "tebaktebakan", &["ttb"], "Tebak-tebakan santai", "TEBAK-TEBAKAN", pick_tebaktebakan, None, 80);
simple_quiz_cmd!(LengkapiKalimat, "lengkapikalimat", &["lk"], "Lengkapi kalimat rumpang", "LENGKAPI KALIMAT", pick_lengkapi, None, 80);
simple_quiz_cmd!(TebakKimia, "tebakkimia", &["kimia"], "Tebak unsur kimia", "TEBAK KIMIA", pick_kimia, None, 100);

pub struct TebakGambar;
impl Command for TebakGambar {
    fn name(&self) -> &'static str { "tebakgambar" }
    fn aliases(&self) -> &'static [&'static str] { &["tg"] }
    fn description(&self) -> &'static str { "Kuis tebak gambar" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let Some(item) = pick_tebakgambar() else {
                ctx.reply_quoting("Dataset Tebak Gambar tidak tersedia.").await?;
                return Ok(());
            };
            start_image_quiz(ctx, bot, "TEBAK GAMBAR", item, 120).await
        })
    }
}

pub struct TebakBendera;
impl Command for TebakBendera {
    fn name(&self) -> &'static str { "tebakbendera" }
    fn aliases(&self) -> &'static [&'static str] { &["tb"] }
    fn description(&self) -> &'static str { "Tebak bendera negara" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let Some(item) = pick_tebakbendera() else {
                ctx.reply_quoting("Dataset Tebak Bendera tidak tersedia.").await?;
                return Ok(());
            };
            start_image_quiz(ctx, bot, "TEBAK BENDERA", item, 100).await
        })
    }
}

pub struct Bomb;
impl Command for Bomb {
    fn name(&self) -> &'static str { "bomb" }
    fn aliases(&self) -> &'static [&'static str] { &["bom"] }
    fn description(&self) -> &'static str { "Game buka kotak hindari bom" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            bot.games.cleanup_expired(&chat);
            if bot.games.has_session(&chat) {
                ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk akhiri.").await?;
                return Ok(());
            }
            let sess = BombSession {
                bomb_pos: next_rand(9),
                opened: [false; 9],
                safe_opened: 0,
                expires_at: Instant::now() + Duration::from_secs(180),
            };
            let board = format_bomb_board(&sess);
            bot.games.start_session(chat, ActiveGame::Bomb(sess), std::sync::Arc::clone(&ctx.client), 180);
            ctx.reply_quoting(board).await?;
            Ok(())
        })
    }
}

pub struct Minesweeper;
impl Command for Minesweeper {
    fn name(&self) -> &'static str { "minesweeper" }
    fn aliases(&self) -> &'static [&'static str] { &["ms"] }
    fn description(&self) -> &'static str { "Game Minesweeper 5x5" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            bot.games.cleanup_expired(&chat);
            if bot.games.has_session(&chat) {
                ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk akhiri.").await?;
                return Ok(());
            }
            let mut mines = [false; 25];
            let mut placed = 0;
            while placed < 5 {
                let p = next_rand(25);
                if !mines[p] {
                    mines[p] = true;
                    placed += 1;
                }
            }
            let sess = MinesweeperSession {
                mines,
                opened: [false; 25],
                safe_left: 20,
                expires_at: Instant::now() + Duration::from_secs(240),
            };
            let board = format_minesweeper_board(&sess, false);
            bot.games.start_session(chat, ActiveGame::Minesweeper(sess), std::sync::Arc::clone(&ctx.client), 240);
            ctx.reply_quoting(board).await?;
            Ok(())
        })
    }
}

pub struct Hangman;
impl Command for Hangman {
    fn name(&self) -> &'static str { "hangman" }
    fn aliases(&self) -> &'static [&'static str] { &["hm"] }
    fn description(&self) -> &'static str { "Tebak kata per huruf" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            bot.games.cleanup_expired(&chat);
            if bot.games.has_session(&chat) {
                ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk akhiri.").await?;
                return Ok(());
            }
            let Some(pick) = pick_susunkata() else {
                ctx.reply_quoting("Dataset kata tidak tersedia.").await?;
                return Ok(());
            };
            let sess = HangmanSession {
                word: pick.answer,
                hint_label: pick.extra,
                guessed: HashSet::new(),
                lives: 6,
                expires_at: Instant::now() + Duration::from_secs(180),
            };
            let board = format_hangman_board(&sess);
            bot.games.start_session(chat, ActiveGame::Hangman(sess), std::sync::Arc::clone(&ctx.client), 180);
            ctx.reply_quoting(board).await?;
            Ok(())
        })
    }
}

pub struct Angka;
impl Command for Angka {
    fn name(&self) -> &'static str { "angka" }
    fn aliases(&self) -> &'static [&'static str] { &["tebakangka"] }
    fn description(&self) -> &'static str { "Tebak angka 1-100" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            bot.games.cleanup_expired(&chat);
            if bot.games.has_session(&chat) {
                ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk akhiri.").await?;
                return Ok(());
            }
            let sess = AngkaSession {
                target: (next_rand(100) + 1) as u32,
                attempts_left: 7,
                min_bound: 1,
                max_bound: 100,
                expires_at: Instant::now() + Duration::from_secs(120),
            };
            bot.games.start_session(chat, ActiveGame::Angka(sess), std::sync::Arc::clone(&ctx.client), 120);
            ctx.reply_quoting("*TEBAK ANGKA*\n────────────────\nTebak angka antara *1 - 100*.\nKesempatan : 7 kali\n\nKetik angka langsung di chat.").await?;
            Ok(())
        })
    }
}

pub struct Suit;
impl Command for Suit {
    fn name(&self) -> &'static str { "suit" }
    fn aliases(&self) -> &'static [&'static str] { &["suitpvp", "janken"] }
    fn description(&self) -> &'static str { "Suit lawan bot atau @user" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let (p1_id, p1_name) = resolve_player(ctx).await;
            let clean = args.trim().to_lowercase();

            // 1. Lawan bot langsung: /suit batu|gunting|kertas
            if matches!(clean.as_str(), "batu" | "gunting" | "kertas") {
                let choices = ["batu", "gunting", "kertas"];
                let bot_choice = choices[next_rand(3)];
                let (res, delta, win) = match (clean.as_str(), bot_choice) {
                    (a, b) if a == b => ("Seri", 10, false),
                    ("batu", "gunting") | ("gunting", "kertas") | ("kertas", "batu") => ("Kamu Menang", 40, true),
                    _ => ("Kamu Kalah", 0, false),
                };
                let total = bot.games.add_points(&p1_id, &p1_name, delta, win);
                ctx.reply_quoting(format!(
                    "*SUIT*\n────────────────\nKamu : {clean}\nBot : {bot_choice}\nHasil : *{res}*\nPoin : +{delta} — Total {total}"
                ))
                .await?;
                return Ok(());
            }

            // 2. Tantang member grup (PvP): /suit @user atau reply pesan user
            if is_group_chat(&ctx.info.source.chat) {
                let raw_target: Option<String> = ctx
                    .message
                    .get_base_message()
                    .extended_text_message
                    .as_option()
                    .and_then(|e| e.context_info.as_option())
                    .and_then(|c| {
                        c.mentioned_jid
                            .first()
                            .cloned()
                            .or_else(|| c.participant.clone())
                    });

                let (p2_id_opt, p2_lid_opt) = if let Some(ref raw_jid_str) = raw_target {
                    let mut resolved_phone: Option<String> = None;
                    let mut raw_lid: Option<String> = None;
                    if let Ok(jid) = raw_jid_str.parse::<whatsapp_rust::Jid>() {
                        raw_lid = Some(jid.user_base().to_string());
                        if let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&jid).await {
                            resolved_phone = Some(entry.phone_number.to_string());
                        }
                    }
                    let fallback = normalize_phone_number(raw_jid_str);
                    (resolved_phone.or(fallback), raw_lid)
                } else {
                    (normalize_phone_number(args), None)
                };

                if let Some(p2_id) = p2_id_opt {
                    if p2_id == p1_id {
                        ctx.reply_quoting("Tidak bisa menantang diri sendiri.").await?;
                        return Ok(());
                    }
                    let chat = ctx.info.source.chat.to_string();
                    let room_id = next_session_id();
                    bot.games.cleanup_expired(&chat);
                    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
                    let cancel_guard =
                        std::sync::Arc::new(SessionCancel(std::sync::Arc::clone(&cancel)));
                    {
                        let mut rooms = bot.games.suit_rooms.write().unwrap();
                        rooms.retain(|r| r.chat != chat);
                        rooms.push(SuitPvpRoom {
                            id: room_id,
                            chat: chat.clone(),
                            p1_id,
                            p1_name: p1_name.clone(),
                            p2_id: p2_id.clone(),
                            p2_lid: p2_lid_opt,
                            p2_name: format!("@{p2_id}"),
                            accepted: false,
                            p1_choice: None,
                            p2_choice: None,
                            expires_at: Instant::now() + Duration::from_secs(60),
                            cancel_guard,
                        });
                    }
                    // Timer 60 detik jika tantangan tidak direspons
                    let mgr = std::sync::Arc::clone(&bot.games);
                    let client_clone = std::sync::Arc::clone(&ctx.client);
                    let chat_clone = chat.clone();
                    let p2_display = p2_id.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(60)) => {},
                            _ = cancel.notified() => return,
                        }
                        let expired = {
                            let mut rooms = mgr.suit_rooms.write().unwrap();
                            if let Some(pos) = rooms.iter().position(|r| r.id == room_id && !r.accepted) {
                                rooms.remove(pos);
                                true
                            } else {
                                false
                            }
                        };
                        if expired {
                            if let Ok(jid) = Jid::from_str(&chat_clone) {
                                let mut msg = wa::Message::default();
                                msg.conversation = Some(format!(
                                    "*SUIT PvP DIBATALKAN*\n────────────────\nTantangan ke @{p2_display} tidak direspons dalam 60 detik."
                                ));
                                let _ = client_clone.send_message(jid, msg).await;
                            }
                        }
                    });

                    ctx.reply_quoting(format!(
                        "*TANTANGAN SUIT PvP*\n────────────────\n{p1_name} menantang @{p2_id}.\nKetik `terima` atau `tolak` dalam 60 detik."
                    ))
                    .await?;
                    return Ok(());
                }
            }

            ctx.reply_quoting("Gunakan `/suit batu|gunting|kertas` atau tag teman `/suit @user`.").await?;
            Ok(())
        })
    }
}

pub struct Slot;
impl Command for Slot {
    fn name(&self) -> &'static str { "slot" }
    fn aliases(&self) -> &'static [&'static str] { &["spin", "jackpot"] }
    fn description(&self) -> &'static str { "Putar slot poin keberuntungan" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let (pid, pname) = resolve_player(ctx).await;
            let current = bot.games.get_points(&pid);
            let bet = args.trim().parse::<i64>().unwrap_or(20).clamp(10, 500);

            // Bonus modal harian sederhana jika poin habis
            let effective_pts = if current < bet {
                bot.games.add_points(&pid, &pname, 100, false)
            } else {
                current
            };
            let _ = effective_pts;

            const SYMS: [&str; 5] = ["🍒", "🍋", "🍇", "💎", "7️⃣"];
            let r1 = next_rand(SYMS.len());
            let r2 = next_rand(SYMS.len());
            let r3 = next_rand(SYMS.len());

            let (status, delta, win) = if r1 == r2 && r2 == r3 {
                let mult = if r1 == 4 { 10 } else { 5 };
                ("JACKPOT!", bet * mult, true)
            } else if r1 == r2 || r2 == r3 || r1 == r3 {
                ("Menang 2 Sama", bet, true)
            } else {
                ("Belum Beruntung", -bet, false)
            };

            let total = bot.games.add_points(&pid, &pname, delta, win);
            let d_str = if delta >= 0 { format!("+{delta}") } else { delta.to_string() };
            ctx.reply_quoting(format!(
                "*SLOT*\n────────────────\n[ {} | {} | {} ]\nHasil : *{status}*\nPoin : {d_str} — Total {total}",
                SYMS[r1], SYMS[r2], SYMS[r3]
            ))
            .await?;
            Ok(())
        })
    }
}

pub struct Blackjack;
impl Command for Blackjack {
    fn name(&self) -> &'static str { "blackjack" }
    fn aliases(&self) -> &'static [&'static str] { &["bj"] }
    fn description(&self) -> &'static str { "Main kartu Blackjack 21" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            bot.games.cleanup_expired(&chat);
            if bot.games.has_session(&chat) {
                ctx.reply_quoting("Masih ada game aktif di chat ini. Ketik `/nyerah` untuk akhiri.").await?;
                return Ok(());
            }
            let (pid, pname) = resolve_player(ctx).await;
            let bet = args.trim().parse::<i64>().unwrap_or(50).clamp(10, 500);
            if bot.games.get_points(&pid) < bet {
                bot.games.add_points(&pid, &pname, 100, false);
            }

            let p_cards = vec![draw_card(), draw_card()];
            let d_cards = vec![draw_card(), draw_card()];
            let p_val = bj_hand_value(&p_cards);

            if p_val == 21 {
                let win_pts = (bet * 3) / 2;
                let total = bot.games.add_points(&pid, &pname, win_pts, true);
                ctx.reply_quoting(format!(
                    "*BLACKJACK ALAMI!*\n────────────────\nKartu kamu : {} (21)\nPoin : +{win_pts} — Total {total}",
                    bj_cards_str(&p_cards)
                ))
                .await?;
                return Ok(());
            }

            let sess = BlackjackSession {
                player_id: pid,
                player_name: pname,
                bet,
                player_cards: p_cards.clone(),
                dealer_cards: d_cards.clone(),
                expires_at: Instant::now() + Duration::from_secs(120),
            };
            bot.games.start_session(chat, ActiveGame::Blackjack(sess), std::sync::Arc::clone(&ctx.client), 120);

            ctx.reply_quoting(format!(
                "*BLACKJACK*\n────────────────\nKartu kamu : {} ({p_val})\nDealer : {} ?\nTaruhan : {bet} poin\n\nKetik `hit` atau `stand`.",
                bj_cards_str(&p_cards),
                bj_cards_str(&d_cards[..1])
            ))
            .await?;
            Ok(())
        })
    }
}

pub struct Werewolf;
impl Command for Werewolf {
    fn name(&self) -> &'static str { "ww" }
    fn aliases(&self) -> &'static [&'static str] { &["werewolf"] }
    fn description(&self) -> &'static str { "Game Werewolf multi-pemain grup" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            if !is_group_chat(&ctx.info.source.chat) {
                ctx.reply_quoting("Game Werewolf dimainkan di dalam grup.").await?;
                return Ok(());
            }
            let chat = ctx.info.source.chat.to_string();
            let (pid, pname) = resolve_player(ctx).await;
            let (sub, rest) = split_ww_command(args);

            match sub.as_str() {
                "create" | "buat" => {
                    let created = {
                        let mut wws = bot.games.ww_sessions.write().unwrap();
                        if wws.contains_key(&chat) {
                            false
                        } else {
                            wws.insert(
                                chat.clone(),
                                WwSession {
                                    chat,
                                    host_id: pid.clone(),
                                    phase: WwPhase::Lobby,
                                    day: 0,
                                    players: vec![WwPlayer {
                                        id: pid,
                                        name: pname.clone(),
                                        role: WwRole::Villager,
                                        alive: true,
                                    }],
                                    wolf_target: None,
                                    guard_target: None,
                                    seer_done: false,
                                    votes: HashMap::new(),
                                    expires_at: Instant::now() + Duration::from_secs(900),
                                },
                            );
                            true
                        }
                    };
                    if !created {
                        ctx.reply_quoting("Sudah ada lobby Werewolf di grup ini. Ketik `/ww join`.").await?;
                        return Ok(());
                    }
                    ctx.reply_quoting(format!(
                        "*WEREWOLF LOBBY*\n────────────────\nHost : {pname}\nPemain : 1 (minimal 4 pemain)\n\nKetik `/ww join` untuk bergabung, lalu `/ww start`."
                    ))
                    .await?;
                }
                "join" | "masuk" => {
                    let join_res: Result<usize, &'static str> = {
                        let mut wws = bot.games.ww_sessions.write().unwrap();
                        if let Some(s) = wws.get_mut(&chat) {
                            if s.phase != WwPhase::Lobby {
                                Err("Game sudah berjalan.")
                            } else if s.players.iter().any(|p| p.id == pid) {
                                Err("Kamu sudah terdaftar di lobby.")
                            } else {
                                s.players.push(WwPlayer {
                                    id: pid,
                                    name: pname.clone(),
                                    role: WwRole::Villager,
                                    alive: true,
                                });
                                Ok(s.players.len())
                            }
                        } else {
                            Err("Belum ada lobby. Ketik `/ww create` dulu.")
                        }
                    };
                    match join_res {
                        Ok(count) => {
                            ctx.reply_quoting(format!("{pname} bergabung. Total pemain : {count}.")).await?;
                        }
                        Err(msg) => {
                            ctx.reply_quoting(msg).await?;
                        }
                    }
                }
                "start" | "mulai" => {
                    let start_res: Result<WwSession, String> = {
                        let mut wws = bot.games.ww_sessions.write().unwrap();
                        if let Some(s) = wws.get_mut(&chat) {
                            if s.players.len() < 4 {
                                Err(format!("Minimal 4 pemain untuk mulai (saat ini {}).", s.players.len()))
                            } else {
                        let n = s.players.len();
                        let wolf_cnt = if n >= 7 { 2 } else { 1 };
                        let mut roles = Vec::with_capacity(n);
                        for _ in 0..wolf_cnt {
                            roles.push(WwRole::Werewolf);
                        }
                        roles.push(WwRole::Seer);
                        roles.push(WwRole::Guardian);
                        while roles.len() < n {
                            roles.push(WwRole::Villager);
                        }
                        // Fisher-Yates shuffle
                        for i in (1..roles.len()).rev() {
                            let j = next_rand(i + 1);
                            roles.swap(i, j);
                        }
                        for (p, r) in s.players.iter_mut().zip(roles) {
                            p.role = r;
                            p.alive = true;
                        }
                                s.phase = WwPhase::Night;
                                s.day = 1;
                                Ok(s.clone())
                            }
                        } else {
                            Err("Belum ada lobby Werewolf.".to_string())
                        }
                    };
                    let started = match start_res {
                        Ok(s) => s,
                        Err(msg) => {
                            ctx.reply_quoting(msg).await?;
                            return Ok(());
                        }
                    };

                    let roster = format_ww_roster(&started);
                    ctx.reply_quoting(format!(
                        "*WEREWOLF DIMULAI — MALAM 1*\n────────────────\nPeran telah dikirim ke DM masing-masing.\n\n{roster}"
                    ))
                    .await?;

                    for p in &started.players {
                        let instr = match p.role {
                            WwRole::Werewolf => "\nBalas di sini : `kill <nomor>`",
                            WwRole::Seer => "\nBalas di sini : `cek <nomor>`",
                            WwRole::Guardian => "\nBalas di sini : `lindung <nomor>`",
                            WwRole::Villager => "\nTunggu malam selesai lalu diskusi di grup.",
                        };
                        let mut dm = wa::Message::default();
                        dm.conversation = Some(format!(
                            "*PERAN WEREWOLF*\n────────────────\nPeran kamu : *{}*{instr}\n\nDaftar Pemain:\n{roster}",
                            p.role.label()
                        ));
                        if let Some(jid) = phone_to_jid(&p.id) {
                            let _ = ctx.client.send_message(jid, dm).await;
                        }
                    }
                }
                "vote" => {
                    let Some(target_num) = parse_ww_number(&rest) else {
                        ctx.reply_quoting("Gunakan `/ww vote <nomor pemain>`.").await?;
                        return Ok(());
                    };
                    if target_num == 0 {
                        ctx.reply_quoting("Nomor pemain mulai dari 1.").await?;
                        return Ok(());
                    }
                    let idx = target_num - 1;
                    enum VoteOutcome {
                        Err(String),
                        Waiting(usize, usize),
                        Executed(String, Option<String>, WwSession),
                    }
                    let outcome = {
                        let mut wws = bot.games.ww_sessions.write().unwrap();
                        if let Some(s) = wws.get_mut(&chat) {
                        if s.phase != WwPhase::DayVote {
                            VoteOutcome::Err("Saat ini bukan fase voting siang.".to_string())
                        } else if !s.players.iter().any(|p| p.id == pid && p.alive) {
                            VoteOutcome::Err("Hanya pemain yang masih hidup yang bisa vote.".to_string())
                        } else if idx >= s.players.len() || !s.players[idx].alive {
                            VoteOutcome::Err("Nomor target tidak valid atau sudah gugur.".to_string())
                        } else {
                            s.votes.insert(pid, idx);
                            let alive_cnt = s.players.iter().filter(|p| p.alive).count();
                            if s.votes.len() >= alive_cnt {
                                let mut tally: HashMap<usize, usize> = HashMap::new();
                                for &t in s.votes.values() {
                                    *tally.entry(t).or_insert(0) += 1;
                                }
                                let top_idx = tally.into_iter().max_by_key(|(_, c)| *c).map(|(i, _)| i).unwrap_or(0);
                                s.players[top_idx].alive = false;
                                let exec_name = s.players[top_idx].name.clone();
                                let win = check_ww_winner(s);
                                if win.is_none() {
                                    s.phase = WwPhase::Night;
                                    s.day += 1;
                                    s.votes.clear();
                                }
                                let snap = s.clone();
                                if win.is_some() {
                                    wws.remove(&chat);
                                }
                                VoteOutcome::Executed(exec_name, win, snap)
                            } else {
                                VoteOutcome::Waiting(s.votes.len(), alive_cnt)
                            }
                        }
                        } else {
                            VoteOutcome::Err("Tidak ada game Werewolf aktif.".to_string())
                        }
                    };
                    match outcome {
                        VoteOutcome::Err(e) => { ctx.reply_quoting(e).await?; }
                        VoteOutcome::Waiting(cur, tot) => {
                            ctx.reply_quoting(format!("Vote tercatat ({cur}/{tot}).")).await?;
                        }
                        VoteOutcome::Executed(name, Some(win), _) => {
                            ctx.reply_quoting(format!("*HASIL VOTING*\n────────────────\n*{name}* dieksekusi warga!\n{win}")).await?;
                        }
                        VoteOutcome::Executed(name, None, snap) => {
                            let roster = format_ww_roster(&snap);
                            ctx.reply_quoting(format!(
                                "*HASIL VOTING*\n────────────────\n*{name}* dieksekusi warga!\n\nMemasuki *Malam {}*. Werewolf, Seer, dan Guardian cek DM.",
                                snap.day
                            )).await?;
                            for p in snap.players.iter().filter(|p| p.alive) {
                                let instr = match p.role {
                                    WwRole::Werewolf => "Balas di sini : `kill <nomor>`",
                                    WwRole::Seer => "Balas di sini : `cek <nomor>`",
                                    WwRole::Guardian => "Balas di sini : `lindung <nomor>`",
                                    WwRole::Villager => continue,
                                };
                                let mut dm = wa::Message::default();
                                dm.conversation = Some(format!("*MALAM {}*\n{instr}\n\n{roster}", snap.day));
                                if let Some(jid) = phone_to_jid(&p.id) {
                                    let _ = ctx.client.send_message(jid, dm).await;
                                }
                            }
                        }
                    }
                }
                "stop" | "bubar" => {
                    let removed = bot.games.ww_sessions.write().unwrap().remove(&chat).is_some();
                    if removed {
                        ctx.reply_quoting("Game Werewolf dihentikan.").await?;
                    } else {
                        ctx.reply_quoting("Tidak ada game Werewolf aktif.").await?;
                    }
                }
                _ => {
                    ctx.reply_quoting(
                        "*WEREWOLF*\n────────────────\n• `/ww create` — Buat lobby\n• `/ww join` — Gabung game\n• `/ww start` — Mulai game\n• `/ww vote <no>` — Voting siang\n• `/ww stop` — Akhiri game",
                    )
                    .await?;
                }
            }
            Ok(())
        })
    }
}

pub struct Hint;
impl Command for Hint {
    fn name(&self) -> &'static str { "hint" }
    fn aliases(&self) -> &'static [&'static str] { &["bantuan", "clue"] }
    fn description(&self) -> &'static str { "Minta petunjuk jawaban kuis" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            let hint_msg = {
                let map = bot.games.sessions.read().unwrap();
                match map.get(&chat).map(|e| &e.game) {
                    Some(ActiveGame::Quiz(q)) => Some(format!("Clue {} : `{}`", q.title, make_hint(&q.answer))),
                    Some(ActiveGame::Family(f)) => {
                        let first_missing = f.answers.iter().enumerate().find(|(i, _)| f.found[*i].is_none());
                        first_missing.map(|(i, a)| format!("Clue jawaban #{}: `{}`", i + 1, make_hint(a)))
                    }
                    _ => None,
                }
            };
            match hint_msg {
                Some(m) => { ctx.reply_quoting(m).await?; }
                None => { ctx.reply_quoting("Tidak ada kuis yang bisa diberi hint saat ini.").await?; }
            }
            Ok(())
        })
    }
}

pub struct Nyerah;
impl Command for Nyerah {
    fn name(&self) -> &'static str { "nyerah" }
    fn aliases(&self) -> &'static [&'static str] { &["skip", "stopgame"] }
    fn description(&self) -> &'static str { "Akhiri game yang sedang berjalan" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let chat = ctx.info.source.chat.to_string();
            let removed = bot.games.sessions.write().unwrap().remove(&chat).map(|e| e.game);
            let msg = match removed {
                Some(ActiveGame::Quiz(q)) => {
                    let desc = q.extra.as_deref().map(|d| format!("\nInfo : {d}")).unwrap_or_default();
                    format!("*SOAL DIAKHIRI*\n────────────────\nJawaban : *{}*{desc}", q.answer)
                }
                Some(ActiveGame::Family(f)) => {
                    let list = f
                        .answers
                        .iter()
                        .enumerate()
                        .map(|(i, a)| format!("{}. {a}", i + 1))
                        .collect::<Vec<_>>()
                        .join("\n");
                    format!("*FAMILY 100 DIAKHIRI*\n────────────────\n{list}")
                }
                Some(ActiveGame::Bomb(b)) => format!("Game Bomb diakhiri. Bom ada di kotak *{}*.", b.bomb_pos + 1),
                Some(ActiveGame::Minesweeper(_)) => "Game Minesweeper diakhiri.".to_string(),
                Some(ActiveGame::Hangman(h)) => format!("Hangman diakhiri. Kata yang benar : *{}*", h.word),
                Some(ActiveGame::Angka(a)) => format!("Tebak Angka diakhiri. Angka yang benar : *{}*", a.target),
                Some(ActiveGame::Blackjack(_)) => "Sesi Blackjack diakhiri.".to_string(),
                None => "Tidak ada game aktif di chat ini.".to_string(),
            };
            ctx.reply_quoting(msg).await?;
            Ok(())
        })
    }
}

pub struct TopLeaderboard;
impl Command for TopLeaderboard {
    fn name(&self) -> &'static str { "top" }
    fn aliases(&self) -> &'static [&'static str] { &["rank", "leaderboard"] }
    fn description(&self) -> &'static str { "Lihat peringkat poin pemain" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let mut list: Vec<PlayerStats> = bot
                .games
                .scores
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect();
            list.sort_by(|a, b| b.points.cmp(&a.points).then_with(|| b.wins.cmp(&a.wins)));

            if list.is_empty() {
                ctx.reply_quoting("Belum ada skor tercatat. Mulai main game seperti `/family100` atau `/bomb`!").await?;
                return Ok(());
            }

            let mut out = String::from("*LEADERBOARD POIN*\n────────────────\n");
            for (i, st) in list.iter().take(10).enumerate() {
                out.push_str(&format!("{}. {} — {} poin • {} menang\n", i + 1, st.name, st.points, st.wins));
            }
            ctx.reply_quoting(out.trim_end()).await?;
            Ok(())
        })
    }
}

pub struct Poin;
impl Command for Poin {
    fn name(&self) -> &'static str { "poin" }
    fn aliases(&self) -> &'static [&'static str] { &["cekpoin", "saldo"] }
    fn description(&self) -> &'static str { "Cek poin game kamu" }
    fn execute<'a>(&'a self, ctx: &'a MessageContext, _args: &'a str, bot: &'a BotContext) -> BoxFut<'a, CommandResult> {
        Box::pin(async move {
            let (pid, pname) = resolve_player(ctx).await;
            let st = bot
                .games
                .scores
                .read()
                .unwrap()
                .get(&pid)
                .cloned()
                .unwrap_or(PlayerStats {
                    name: pname.clone(),
                    points: 0,
                    wins: 0,
                });
            ctx.reply_quoting(format!(
                "*POIN PEMAIN*\n────────────────\nNama : {pname}\nPoin : {}\nMenang : {} kali",
                st.points, st.wins
            ))
            .await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_all_embedded_datasets() {
        assert!(pick_family100().is_some());
        assert!(pick_caklontong().is_some());
        assert!(pick_asahotak().is_some());
        assert!(pick_susunkata().is_some());
        assert!(pick_siapakahaku().is_some());
        assert!(pick_tebakkata().is_some());
        assert!(pick_tebaktebakan().is_some());
        assert!(pick_lengkapi().is_some());
        assert!(pick_kimia().is_some());
        assert!(pick_tebakgambar().is_some());
        assert!(pick_tebakbendera().is_some());
    }

    #[test]
    fn parses_minesweeper_coords() {
        assert_eq!(parse_ms_coord("A1"), Some(0));
        assert_eq!(parse_ms_coord("e5"), Some(24));
        assert_eq!(parse_ms_coord("Z9"), None);
    }

    #[test]
    fn normalizes_quiz_answers() {
        assert_eq!(normalize_ans("  Bunglon!! "), "bunglon");
        assert_eq!(normalize_ans("Ayam   Goreng"), "ayam goreng");
    }

    #[test]
    fn parses_ww_night_actions_leniently() {
        // Werewolf / kill
        for input in [
            "kill 3", "kill 4", "kill 1", "kill<2>", "kill (1)", "kill nomor 1", "kill2",
            "bunuh 2", "BUNUH<3>", "/kill 4", "/cek 4", "/lindung<1>",
        ] {
            assert!(parse_ww_night_action(input).is_some(), "gagal parse: {input}");
        }
        assert_eq!(parse_ww_night_action("kill 3"), Some(("kill", 3)));
        assert_eq!(parse_ww_night_action("kill<2>"), Some(("kill", 2)));
        assert_eq!(parse_ww_night_action("kill nomor 1"), Some(("kill", 1)));

        // Guardian / lindung
        for input in [
            "Lindung1", "/lindung<1>", "lindung<1>", "Lindung 1", "lindung (1)",
            "guard 2", "GUARD<4>", "lindung no. 3",
        ] {
            assert_eq!(parse_ww_night_action(input), Some(("lindung", parse_ww_number(input).unwrap())));
        }

        // Seer / cek
        assert_eq!(parse_ww_night_action("cek 2"), Some(("cek", 2)));
        assert_eq!(parse_ww_night_action("seer<3>"), Some(("cek", 3)));

        // Invalid
        assert_eq!(parse_ww_night_action("eh gimana sih"), None);
        assert_eq!(parse_ww_night_action("kill"), None);
        assert_eq!(parse_ww_night_action("kill 0"), None);
        assert_eq!(parse_ww_night_action("lindung nomor"), None);
    }

    #[test]
    fn parses_ww_subcommands_and_vote_targets() {
        assert_eq!(split_ww_command("create"), ("create".to_string(), String::new()));
        assert_eq!(split_ww_command("/ww join"), ("join".to_string(), String::new()));
        assert_eq!(split_ww_command("werewolf vote 2"), ("vote".to_string(), "2".to_string()));
        assert_eq!(split_ww_command("vote 2"), ("vote".to_string(), "2".to_string()));
        assert_eq!(split_ww_command("VOTE<3>"), ("vote".to_string(), "<3>".to_string()));
        assert_eq!(split_ww_command("vote nomor 4"), ("vote".to_string(), "nomor 4".to_string()));

        assert_eq!(parse_ww_number("2"), Some(2));
        assert_eq!(parse_ww_number("<3>"), Some(3));
        assert_eq!(parse_ww_number("(4)"), Some(4));
        assert_eq!(parse_ww_number("nomor 5"), Some(5));
        assert_eq!(parse_ww_number("no. 6"), Some(6));
        assert_eq!(parse_ww_number("abc"), None);
    }
}
