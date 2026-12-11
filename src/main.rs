//! BotNex FileStore Bot — open-source Rust Telegram File Store bot.
//!
//! One binary runs two kinds of bots:
//! * the **main bot** (Clone Manager) — no file store of its own, it only
//!   lets users create and manage clone bots from a BotFather token;
//! * **clone bots** — each user's own File Store bot (`/genlink` + links).
//!
//! Screens follow `SCREENS.md`; scope follows `DESIGN.md` (v0.1 core only).

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::Rng;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GENLINK_TTL: Duration = Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

struct Config {
    main_token: String,
    owner_id: i64,
    encryption_key: [u8; 32],
    database_path: String,
    update_channel_url: String,
    support_username: String,
}

impl Config {
    fn from_env() -> Result<Self> {
        let _ = dotenvy::dotenv();
        let main_token = std::env::var("BOT_TOKEN").context("BOT_TOKEN is not set")?;
        let owner_id: i64 = std::env::var("OWNER_ID")
            .context("OWNER_ID is not set")?
            .trim()
            .parse()
            .context("OWNER_ID must be a numeric Telegram user id")?;
        let key_b64 = std::env::var("ENCRYPTION_KEY").context(
            "ENCRYPTION_KEY is not set (generate one: openssl rand -base64 32)",
        )?;
        let key_bytes = B64
            .decode(key_b64.trim())
            .context("ENCRYPTION_KEY must be base64")?;
        let encryption_key: [u8; 32] = key_bytes
            .try_into()
            .map_err(|_| anyhow!("ENCRYPTION_KEY must decode to exactly 32 bytes"))?;
        Ok(Self {
            main_token,
            owner_id,
            encryption_key,
            database_path: std::env::var("DATABASE_PATH")
                .unwrap_or_else(|_| "filestore.db".into()),
            update_channel_url: std::env::var("UPDATE_CHANNEL_URL")
                .unwrap_or_else(|_| "https://t.me/botnex_official".into()),
            support_username: std::env::var("SUPPORT_USERNAME")
                .unwrap_or_else(|_| "botnex_official".into()),
        })
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Small-caps Unicode font for headings and button labels (body stays normal).
fn sc(text: &str) -> String {
    text.chars()
        .map(|c| match c.to_ascii_uppercase() {
            'A' => 'ᴀ', 'B' => 'ʙ', 'C' => 'ᴄ', 'D' => 'ᴅ', 'E' => 'ᴇ',
            'F' => 'ꜰ', 'G' => 'ɢ', 'H' => 'ʜ', 'I' => 'ɪ', 'J' => 'ᴊ',
            'K' => 'ᴋ', 'L' => 'ʟ', 'M' => 'ᴍ', 'N' => 'ɴ', 'O' => 'ᴏ',
            'P' => 'ᴘ', 'Q' => 'ǫ', 'R' => 'ʀ', 'S' => 'ꜱ', 'T' => 'ᴛ',
            'U' => 'ᴜ', 'V' => 'ᴠ', 'W' => 'ᴡ', 'X' => 'x', 'Y' => 'ʏ',
            'Z' => 'ᴢ',
            _ => c,
        })
        .collect()
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn mention(user: &Value) -> String {
    let id = user["id"].as_i64().unwrap_or(0);
    let name = user["first_name"].as_str().unwrap_or("there");
    format!("<a href=\"tg://user?id={id}\">{}</a>", esc(&sc(name)))
}

fn random_code(len: usize) -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

// Inline keyboard builders ---------------------------------------------------

fn cb(text: &str, data: &str) -> Value {
    json!({ "text": sc(text), "callback_data": data })
}
fn cb_style(text: &str, data: &str, style: &str) -> Value {
    json!({ "text": sc(text), "callback_data": data, "style": style })
}
fn url_btn(text: &str, url: &str) -> Value {
    json!({ "text": sc(text), "url": url })
}
fn kb(rows: Vec<Vec<Value>>) -> Value {
    json!({ "inline_keyboard": rows })
}




/// Collapse runs of spaces outside HTML tags to a single space, so
/// source-code indentation can never leak into a message as big gaps.
fn gap_fix(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    let mut last_was_space = false;
    for c in text.chars() {
        match c {
            '<' => { in_tag = true; last_was_space = false; out.push(c); }
            '>' => { in_tag = false; out.push(c); }
            ' ' if !in_tag => {
                if !last_was_space { out.push(' '); }
                last_was_space = true;
            }
            _ => { last_was_space = false; out.push(c); }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Telegram Bot API client (raw HTTPS, no framework lock-in)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Bot {
    token: String,
    http: reqwest::Client,
    username: String,
    name: String,
}

impl Bot {
    fn new(token: String, http: reqwest::Client) -> Self {
        Self { token, http, username: String::new(), name: String::new() }
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let url = format!("https://api.telegram.org/bot{}/{method}", self.token);
        let resp: Value = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("{method} request failed"))?
            .json()
            .await
            .with_context(|| format!("{method} response was not JSON"))?;
        if resp["ok"].as_bool() == Some(true) {
            Ok(resp["result"].clone())
        } else {
            Err(anyhow!(
                "{method}: {}",
                resp["description"].as_str().unwrap_or("unknown error")
            ))
        }
    }

    async fn get_me(&mut self) -> Result<Value> {
        let me = self.call("getMe", json!({})).await?;
        self.username = me["username"].as_str().unwrap_or_default().to_string();
        self.name = me["first_name"].as_str().unwrap_or_default().to_string();
        Ok(me)
    }

    async fn send(&self, chat_id: i64, text: &str, keyboard: Option<Value>) -> Result<Value> {
        let mut body = json!({
            "chat_id": chat_id, "text": gap_fix(text), "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        if let Some(k) = keyboard {
            body["reply_markup"] = k;
        }
        self.call("sendMessage", body).await
    }

    async fn edit(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        keyboard: Option<Value>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id, "message_id": message_id,
            "text": gap_fix(text), "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        if let Some(k) = &keyboard {
            body["reply_markup"] = k.clone();
        }
        match self.call("editMessageText", body).await {
            Ok(_) => Ok(()),
            // Stale / unchanged message: fall back to a fresh message.
            Err(_) => self.send(chat_id, text, keyboard).await.map(|_| ()),
        }
    }

    async fn answer(&self, callback_id: &str, text: Option<&str>, alert: bool) {
        let mut body = json!({ "callback_query_id": callback_id });
        if let Some(t) = text {
            body["text"] = json!(t);
            body["show_alert"] = json!(alert);
        }
        let _ = self.call("answerCallbackQuery", body).await;
    }

    async fn set_commands(&self, commands: &[(&str, &str)]) {
        let list: Vec<Value> = commands
            .iter()
            .map(|(c, d)| json!({ "command": c, "description": d }))
            .collect();
        let _ = self.call("setMyCommands", json!({ "commands": list })).await;
    }

    /// Re-send one stored message payload (see `extract_payload`).
    async fn send_stored(&self, chat_id: i64, payload: &Value) -> Result<()> {
        let kind = payload["kind"].as_str().unwrap_or("text");
        let caption = payload["caption"].as_str();
        let file_id = payload["file_id"].as_str().unwrap_or_default();
        let (method, field) = match kind {
            "photo" => ("sendPhoto", "photo"),
            "video" => ("sendVideo", "video"),
            "document" => ("sendDocument", "document"),
            "audio" => ("sendAudio", "audio"),
            "voice" => ("sendVoice", "voice"),
            "animation" => ("sendAnimation", "animation"),
            "sticker" => ("sendSticker", "sticker"),
            "video_note" => ("sendVideoNote", "video_note"),
            _ => {
                let text = payload["text"].as_str().unwrap_or_default();
                return self
                    .call("sendMessage", json!({ "chat_id": chat_id, "text": text }))
                    .await
                    .map(|_| ());
            }
        };
        let mut body = json!({ "chat_id": chat_id, field: file_id });
        if let Some(c) = caption {
            if kind != "sticker" && kind != "video_note" {
                body["caption"] = json!(c);
            }
        }
        self.call(method, body).await.map(|_| ())
    }
}

/// Turn an incoming message into a storable payload, if it carries content.
fn extract_payload(msg: &Value) -> Option<Value> {
    let caption = msg["caption"].as_str().map(str::to_string);
    let make = |kind: &str, file_id: &str| {
        let mut p = json!({ "kind": kind, "file_id": file_id });
        if let Some(c) = &caption {
            p["caption"] = json!(c);
        }
        Some(p)
    };
    if let Some(photos) = msg["photo"].as_array() {
        if let Some(largest) = photos.last() {
            return make("photo", largest["file_id"].as_str()?);
        }
    }
    for kind in ["video", "document", "audio", "voice", "animation", "sticker", "video_note"] {
        if let Some(fid) = msg[kind]["file_id"].as_str() {
            return make(kind, fid);
        }
    }
    if let Some(text) = msg["text"].as_str() {
        if !text.starts_with('/') {
            return Some(json!({ "kind": "text", "text": text }));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Storage (SQLite, single file — zero setup for self-hosters)
// ---------------------------------------------------------------------------

struct Db(Mutex<Connection>);

#[derive(Clone)]
struct CloneRow {
    id: i64,
    owner_id: i64,
    bot_id: i64,
    username: String,
    name: String,
    token_enc: String,
}

impl Db {
    fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path).context("cannot open database")?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS users (
                 id INTEGER PRIMARY KEY, first_name TEXT, username TEXT,
                 created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')));
             CREATE TABLE IF NOT EXISTS clones (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 owner_id INTEGER NOT NULL, bot_id INTEGER NOT NULL UNIQUE,
                 username TEXT NOT NULL, name TEXT NOT NULL,
                 token_enc TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1,
                 created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')));
             CREATE TABLE IF NOT EXISTS clone_users (
                 clone_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
                 PRIMARY KEY (clone_id, user_id));
             CREATE TABLE IF NOT EXISTS links (
                 code TEXT PRIMARY KEY, clone_id INTEGER NOT NULL,
                 owner_id INTEGER NOT NULL,
                 created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')));
             CREATE TABLE IF NOT EXISTS link_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 code TEXT NOT NULL, position INTEGER NOT NULL, payload TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_link_items_code ON link_items(code);",
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    async fn upsert_user(&self, user: &Value) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO users (id, first_name, username) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET first_name=?2, username=?3",
            params![
                user["id"].as_i64().unwrap_or(0),
                user["first_name"].as_str().unwrap_or(""),
                user["username"].as_str().unwrap_or("")
            ],
        );
    }

    async fn user_count(&self) -> i64 {
        let conn = self.0.lock().await;
        conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .unwrap_or(0)
    }

    async fn insert_clone(
        &self,
        owner_id: i64,
        bot_id: i64,
        username: &str,
        name: &str,
        token_enc: &str,
    ) -> Result<i64> {
        let conn = self.0.lock().await;
        conn.execute(
            "INSERT INTO clones (owner_id, bot_id, username, name, token_enc)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![owner_id, bot_id, username, name, token_enc],
        )?;
        Ok(conn.last_insert_rowid())
    }

    async fn clone_by_bot_id(&self, bot_id: i64) -> Option<CloneRow> {
        let conn = self.0.lock().await;
        conn.query_row(
            "SELECT id, owner_id, bot_id, username, name, token_enc
             FROM clones WHERE bot_id = ?1",
            params![bot_id],
            row_to_clone,
        )
        .optional()
        .ok()
        .flatten()
    }

    async fn clones_of(&self, owner_id: i64) -> Vec<CloneRow> {
        let conn = self.0.lock().await;
        let mut stmt = match conn.prepare(
            "SELECT id, owner_id, bot_id, username, name, token_enc
             FROM clones WHERE owner_id = ?1 ORDER BY id",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![owner_id], row_to_clone);
        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    async fn clone_by_id(&self, id: i64) -> Option<CloneRow> {
        let conn = self.0.lock().await;
        conn.query_row(
            "SELECT id, owner_id, bot_id, username, name, token_enc
             FROM clones WHERE id = ?1",
            params![id],
            row_to_clone,
        )
        .optional()
        .ok()
        .flatten()
    }

    async fn all_active_clones(&self) -> Vec<CloneRow> {
        let conn = self.0.lock().await;
        let mut stmt = match conn.prepare(
            "SELECT id, owner_id, bot_id, username, name, token_enc
             FROM clones WHERE active = 1 ORDER BY id",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map([], row_to_clone);
        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    async fn delete_clone(&self, id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "DELETE FROM link_items WHERE code IN
                 (SELECT code FROM links WHERE clone_id = ?1)",
            params![id],
        );
        let _ = conn.execute("DELETE FROM links WHERE clone_id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM clone_users WHERE clone_id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM clones WHERE id = ?1", params![id]);
    }

    async fn touch_clone_user(&self, clone_id: i64, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT OR IGNORE INTO clone_users (clone_id, user_id) VALUES (?1, ?2)",
            params![clone_id, user_id],
        );
    }

    async fn clone_stats(&self, clone_id: i64) -> (i64, i64) {
        let conn = self.0.lock().await;
        let users = conn
            .query_row(
                "SELECT COUNT(*) FROM clone_users WHERE clone_id = ?1",
                params![clone_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let links = conn
            .query_row(
                "SELECT COUNT(*) FROM links WHERE clone_id = ?1",
                params![clone_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (users, links)
    }

    async fn save_link(&self, code: &str, clone_id: i64, owner_id: i64, items: &[Value]) -> Result<()> {
        let mut conn = self.0.lock().await;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO links (code, clone_id, owner_id) VALUES (?1, ?2, ?3)",
            params![code, clone_id, owner_id],
        )?;
        for (i, item) in items.iter().enumerate() {
            tx.execute(
                "INSERT INTO link_items (code, position, payload) VALUES (?1, ?2, ?3)",
                params![code, i as i64, item.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    async fn link_items(&self, code: &str, clone_id: i64) -> Option<Vec<Value>> {
        let conn = self.0.lock().await;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM links WHERE code = ?1 AND clone_id = ?2",
                params![code, clone_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        exists?;
        let mut stmt = conn
            .prepare("SELECT payload FROM link_items WHERE code = ?1 ORDER BY position")
            .ok()?;
        let rows = stmt.query_map(params![code], |r| r.get::<_, String>(0)).ok()?;
        Some(
            rows.filter_map(|r| r.ok())
                .filter_map(|s| serde_json::from_str(&s).ok())
                .collect(),
        )
    }
}

fn row_to_clone(row: &rusqlite::Row) -> rusqlite::Result<CloneRow> {
    Ok(CloneRow {
        id: row.get(0)?,
        owner_id: row.get(1)?,
        bot_id: row.get(2)?,
        username: row.get(3)?,
        name: row.get(4)?,
        token_enc: row.get(5)?,
    })
}

// ---------------------------------------------------------------------------
// Token encryption (AES-256-GCM, key from env — tokens never stored plain)
// ---------------------------------------------------------------------------

fn encrypt_token(key: &[u8; 32], token: &str) -> Result<String> {
    let cipher = Aes256Gcm::new(key.into());
    let nonce_bytes: [u8; 12] = rand::random();
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), token.as_bytes())
        .map_err(|_| anyhow!("token encryption failed"))?;
    let mut blob = nonce_bytes.to_vec();
    blob.extend_from_slice(&ciphertext);
    Ok(B64.encode(blob))
}

fn decrypt_token(key: &[u8; 32], stored: &str) -> Result<String> {
    let blob = B64.decode(stored).context("stored token is not base64")?;
    if blob.len() <= 12 {
        return Err(anyhow!("stored token is too short"));
    }
    let cipher = Aes256Gcm::new(key.into());
    let plain = cipher
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .map_err(|_| anyhow!("token decryption failed (wrong ENCRYPTION_KEY?)"))?;
    String::from_utf8(plain).context("decrypted token is not UTF-8")
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum BotKind {
    Main,
    Clone { clone_id: i64, owner_id: i64 },
}

struct GenlinkSession {
    items: Vec<Value>,
    paused: bool,
    started: Instant,
    counter_message_id: Option<i64>,
}

struct App {
    config: Config,
    db: Db,
    http: reqwest::Client,
    main_username: Mutex<String>,
    /// Running clone polling tasks, by clone id.
    clone_tasks: Mutex<HashMap<i64, tokio::task::JoinHandle<()>>>,
    /// Users currently expected to send a BotFather token (main bot).
    awaiting_token: Mutex<HashSet<i64>>,
    /// Active /genlink sessions, by (clone id, user id).
    genlink: Mutex<HashMap<(i64, i64), GenlinkSession>>,
}

// ---------------------------------------------------------------------------
// Screens (SCREENS.md — message text + inline buttons only)
// ---------------------------------------------------------------------------

impl App {
    fn home_screen(&self, user: &Value, kind: BotKind, main_username: &str) -> (String, Value) {
        let text = format!(
            "<blockquote>Hello {} ✨</blockquote>\n\n<i>{}</i>\n\n<i>To know more click help button</i>",
            mention(user),
            "I am a permanent file store bot and users can\naccess stored messages by using a shareable link\ngiven by me"
        );
        let create_row = match kind {
            BotKind::Main => vec![cb("Create my own clone", "clone:new")],
            BotKind::Clone { .. } => vec![url_btn(
                "Create my own clone",
                &format!("https://t.me/{main_username}?start=create"),
            )],
        };
        let keyboard = kb(vec![
            vec![cb("Help", "help"), cb("About", "about")],
            create_row,
            vec![url_btn("📟 Update channel", &self.config.update_channel_url)],
        ]);
        (text, keyboard)
    }

    fn help_screen(&self, kind: BotKind) -> (String, Value) {
        let text = concat!(
            "<blockquote>🌵 <b>Help Menu</b></blockquote>

",
            "<blockquote><i>I am a permanent file store bot. you can store files ",
            "from your public channel without i am admin in there. Either your ",
            "channel or group is private first make me admin in there. Then you ",
            "can store your files by using below mentioned commands and you can ",
            "access stored files by using shareable link given by me</i></blockquote>

",
            "<blockquote>📚 <b><i>Available Commands:</i></b></blockquote>
",
            "<blockquote>➔ /start - <i>check i am alive.</i>
",
            "➔ /genlink - <i>To store single or multiple random messages (moderators only).</i>
",
            "➔ /batch - <i>To store multiple messages from a channel (moderators only).</i>
",
            "➔ /shortener - <i>To shorten any shareable links (moderators only).</i>
",
            "➔ /settings - <i>Customize Your settings as your need.</i></blockquote>

",
            "<blockquote>🛡 <b><i>Moderators Commands:</i></b></blockquote>
",
            "<blockquote>➔ /special_link - <i>store multiple messages and get an editable link.</i>
",
            "➔ /universal_link - <i>stores multiple messages that can be accessed from any of your clones.</i>
",
            "➔ /broadcast - <i>Broadcast a messages to users.</i>
",
            "➔ /ban - <i>ban a user.</i>
",
            "➔ /unban - <i>unban a user.</i></blockquote>"
        );
        let mut rows = vec![vec![cb("Settings", "settings")]];
        if kind == BotKind::Main {
            rows[0].push(cb("Stats", "stats"));
        }
        rows.push(vec![cb("Back", "menu:home")]);
        (text.to_string(), kb(rows))
    }

    fn about_screen(&self, bot: &Bot, kind: BotKind, main_username: &str) -> (String, Value) {
        let _ = kind;
        let _ = main_username;
        let text = format!(
            "✨ <b><u>ABOUT ME</u></b>

☆ <i>MY NAME:</i> <a href=\"https://t.me/{}\">{}</a>

☆ <i>MY OWNER:</i> <a href=\"{}\">{}</a>

☆ <i>UPDATES:</i> <a href=\"{}\">{}</a>

☆ <i>SUPPORT:</i> <a href=\"https://t.me/{}\">{}</a>

☆ <i>VERSION:</i> {VERSION} [V0.1]",
            esc(&bot.username),
            sc(&bot.name),
            self.config.update_channel_url,
            sc("BotNex"),
            self.config.update_channel_url,
            sc("BotNex Official"),
            esc(&self.config.support_username),
            sc("BotNex Support"),
        );
        (text, kb(vec![vec![cb("Back", "menu:home")]]))
    }

    fn settings_screen(&self) -> (String, Value) {
        let text = format!("<b>{}</b>", sc("Settings"));
        let keyboard = kb(vec![
            vec![cb("My clone bot 🤖", "clone:list")],
            vec![cb("Link shortener 📎", "later")],
            vec![cb("Custom caption 🖌", "later")],
            vec![cb("Custom button ❇️", "later")],
            vec![cb("Protect content ☂️", "later")],
            vec![cb("Back", "menu:home")],
        ]);
        (text, keyboard)
    }

    async fn manage_clones_screen(&self, owner_id: i64) -> (String, Value) {
        let clones = self.db.clones_of(owner_id).await;
        let text = if clones.is_empty() {
            format!(
                "<b>{}</b>\n\nYou have no clone yet.\nAdd one to get your own \
                 File Store bot.",
                sc("Manage clones")
            )
        } else {
            format!(
                "<b>{}</b>\n\nTap a clone to customize it,\nor add a new one.",
                sc("Manage clones")
            )
        };
        let mut rows: Vec<Vec<Value>> = clones
            .iter()
            .map(|c| vec![cb(&format!("@{}", c.username), &format!("clone:view:{}", c.id))])
            .collect();
        rows.push(vec![cb("✚ Add clone", "clone:new")]);
        rows.push(vec![cb("Back", "settings")]);
        (text, kb(rows))
    }

    fn customize_clone_screen(&self, clone: &CloneRow) -> (String, Value) {
        let text = format!(
            "<b>{}</b>\n\n@{} — {}",
            sc("Customize clone"),
            esc(&clone.username),
            esc(&clone.name)
        );
        let id = clone.id;
        let keyboard = kb(vec![
            vec![cb("Start msg", "later"), cb("Force sub", "later")],
            vec![cb("Moderators", "later"), cb("Auto delete", "later")],
            vec![cb("No forward", "later"), cb("Access token", "later")],
            vec![cb("Mode", "later"), cb("Deactivate", "later")],
            vec![
                cb("Restart", &format!("clone:restart:{id}")),
                cb("Stats", &format!("clone:stats:{id}")),
            ],
            vec![cb_style("Delete", &format!("clone:del:{id}"), "danger")],
            vec![cb("Back", "clone:list")],
        ]);
        (text, keyboard)
    }

    fn create_clone_screen(&self) -> (String, Value) {
        let text = format!(
            "<b>{}</b>\n\n1. Open @BotFather and create a new bot\n\
             2. Copy the token BotFather gives you\n\
             3. Send the token here\n\n\
             That is all — your clone goes\nlive instantly.\n\
             🔒 Your token is stored encrypted.",
            sc("Create your clone")
        );
        let keyboard = kb(vec![
            vec![url_btn("Open @BotFather", "https://t.me/BotFather")],
            vec![cb("Cancel", "flow:cancel")],
        ]);
        (text, keyboard)
    }
}

// ---------------------------------------------------------------------------
// Clone lifecycle + polling
// ---------------------------------------------------------------------------

async fn spawn_clone(app: &Arc<App>, row: &CloneRow) -> Result<()> {
    let token = decrypt_token(&app.config.encryption_key, &row.token_enc)?;
    let mut bot = Bot::new(token, app.http.clone());
    bot.get_me().await.context("clone token check failed")?;
    bot.set_commands(&[
        ("start", "Start the bot"),
        ("genlink", "Store files and get a shareable link"),
        ("settings", "Your settings"),
        ("help", "Help"),
    ])
    .await;
    let kind = BotKind::Clone { clone_id: row.id, owner_id: row.owner_id };
    let app2 = app.clone();
    let handle = tokio::task::spawn_local(poll(app2, bot, kind));
    let mut tasks = app.clone_tasks.lock().await;
    if let Some(old) = tasks.insert(row.id, handle) {
        old.abort();
    }
    Ok(())
}

async fn stop_clone(app: &Arc<App>, clone_id: i64) {
    if let Some(handle) = app.clone_tasks.lock().await.remove(&clone_id) {
        handle.abort();
    }
}

async fn poll(app: Arc<App>, bot: Bot, kind: BotKind) {
    // Polling mode: clear any webhook left by a previous deployment.
    let _ = bot
        .call("deleteWebhook", json!({ "drop_pending_updates": false }))
        .await;
    let mut offset: i64 = 0;
    loop {
        let body = json!({
            "offset": offset, "timeout": 30,
            "allowed_updates": ["message", "callback_query"],
        });
        match bot.call("getUpdates", body).await {
            Ok(updates) => {
                if let Some(list) = updates.as_array() {
                    for update in list {
                        if let Some(id) = update["update_id"].as_i64() {
                            offset = offset.max(id + 1);
                        }
                        if let Err(e) = handle_update(&app, &bot, kind, update).await {
                            eprintln!("[@{}] update error: {e:#}", bot.username);
                        }
                    }
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                eprintln!("[@{}] polling error: {msg}", bot.username);
                if msg.contains("Unauthorized") {
                    eprintln!("[@{}] token revoked, stopping this bot", bot.username);
                    return;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}

async fn handle_update(app: &Arc<App>, bot: &Bot, kind: BotKind, update: &Value) -> Result<()> {
    if let Some(cbq) = update.get("callback_query") {
        return handle_callback(app, bot, kind, cbq).await;
    }
    if let Some(msg) = update.get("message") {
        return handle_message(app, bot, kind, msg).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

async fn handle_message(app: &Arc<App>, bot: &Bot, kind: BotKind, msg: &Value) -> Result<()> {
    if msg["chat"]["type"].as_str() != Some("private") {
        return Ok(());
    }
    let chat_id = msg["chat"]["id"].as_i64().unwrap_or(0);
    let user = &msg["from"];
    let user_id = user["id"].as_i64().unwrap_or(0);
    app.db.upsert_user(user).await;
    if let BotKind::Clone { clone_id, .. } = kind {
        app.db.touch_clone_user(clone_id, user_id).await;
    }

    let text = msg["text"].as_str().unwrap_or("").trim().to_string();
    let (command, arg) = parse_command(&text);

    // Token submission (main bot create-clone flow).
    if kind == BotKind::Main
        && command.is_none()
        && app.awaiting_token.lock().await.contains(&user_id)
    {
        return create_clone_from_token(app, bot, msg, &text).await;
    }

    // Active /genlink session collects stored messages (clone owner only).
    if let BotKind::Clone { clone_id, owner_id } = kind {
        if command.is_none() && user_id == owner_id {
            let key = (clone_id, user_id);
            let mut sessions = app.genlink.lock().await;
            if let Some(session) = sessions.get_mut(&key) {
                if session.started.elapsed() > GENLINK_TTL {
                    sessions.remove(&key);
                    drop(sessions);
                    bot.send(chat_id, "⌛ Your /genlink session expired.\nSend /genlink to start again.", None)
                        .await?;
                    return Ok(());
                }
                if session.paused {
                    drop(sessions);
                    bot.send(chat_id, "⏸ Session is paused.\nTap Resume to keep storing.", None)
                        .await?;
                    return Ok(());
                }
                if let Some(payload) = extract_payload(msg) {
                    session.items.push(payload);
                    let count = session.items.len();
                    let counter_id = session.counter_message_id;
                    drop(sessions);
                    let (text, keyboard) = genlink_counter_screen(count, false);
                    match counter_id {
                        Some(mid) => bot.edit(chat_id, mid, &text, Some(keyboard)).await?,
                        None => {
                            let sent = bot.send(chat_id, &text, Some(keyboard)).await?;
                            if let Some(s) = app.genlink.lock().await.get_mut(&key) {
                                s.counter_message_id = sent["message_id"].as_i64();
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
    }

    let main_username = app.main_username.lock().await.clone();
    match command.as_deref() {
        Some("start") => {
            if let BotKind::Clone { clone_id, .. } = kind {
                if !arg.is_empty() {
                    return deliver_link(app, bot, clone_id, chat_id, &arg).await;
                }
            }
            if kind == BotKind::Main && arg == "create" {
                app.awaiting_token.lock().await.insert(user_id);
                let (text, keyboard) = app.create_clone_screen();
                bot.send(chat_id, &text, Some(keyboard)).await?;
                return Ok(());
            }
            let (text, keyboard) = app.home_screen(user, kind, &main_username);
            bot.send(chat_id, &text, Some(keyboard)).await?;
        }
        Some("help") => {
            let (text, keyboard) = app.help_screen(kind);
            bot.send(chat_id, &text, Some(keyboard)).await?;
        }
        Some("settings") => {
            let (text, keyboard) = app.settings_screen();
            bot.send(chat_id, &text, Some(keyboard)).await?;
        }
        Some("genlink") => match kind {
            BotKind::Main => {
                bot.send(
                    chat_id,
                    "Files are stored in clone bots, not here.\nCreate your own clone first.",
                    Some(kb(vec![vec![cb("Create my own clone", "clone:new")]])),
                )
                .await?;
            }
            BotKind::Clone { clone_id, owner_id } => {
                if user_id != owner_id {
                    bot.send(chat_id, "Only the bot owner can store\nfiles here.", None).await?;
                    return Ok(());
                }
                app.genlink.lock().await.insert(
                    (clone_id, user_id),
                    GenlinkSession {
                        items: Vec::new(),
                        paused: false,
                        started: Instant::now(),
                        counter_message_id: None,
                    },
                );
                let (text, keyboard) = genlink_counter_screen(0, false);
                let sent = bot
                    .send(
                        chat_id,
                        &format!("Send me the messages you\nwant to store.\n\n{text}"),
                        Some(keyboard),
                    )
                    .await?;
                if let Some(s) = app.genlink.lock().await.get_mut(&(clone_id, user_id)) {
                    s.counter_message_id = sent["message_id"].as_i64();
                }
            }
        },
        Some("batch" | "shortener" | "special_link" | "universal_link" | "broadcast" | "ban" | "unban") => {
            bot.send(chat_id, "This feature is coming in a\nlater update.", None).await?;
        }
        Some(_) => {
            bot.send(chat_id, "Unknown command. Tap Help to\nsee what I can do.", None).await?;
        }
        None => {
            // Bare files/messages outside /genlink are ignored (SCREENS.md #15).
        }
    }
    Ok(())
}

fn parse_command(text: &str) -> (Option<String>, String) {
    if !text.starts_with('/') {
        return (None, String::new());
    }
    let mut parts = text.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim().to_string();
    let name = head[1..].split('@').next().unwrap_or("").to_lowercase();
    (Some(name), arg)
}

fn genlink_counter_screen(count: usize, paused: bool) -> (String, Value) {
    let text = format!("<b>{}</b> {count}", sc("Stored messages:"));
    let pause_btn = if paused {
        cb("Resume", "genlink:resume")
    } else {
        cb("Pause", "genlink:pause")
    };
    let keyboard = kb(vec![
        vec![cb("Generate link", "genlink:generate")],
        vec![cb("Cancel", "genlink:cancel"), pause_btn],
    ]);
    (text, keyboard)
}

async fn deliver_link(
    app: &Arc<App>,
    bot: &Bot,
    clone_id: i64,
    chat_id: i64,
    code: &str,
) -> Result<()> {
    match app.db.link_items(code, clone_id).await {
        Some(items) if !items.is_empty() => {
            for item in &items {
                if let Err(e) = bot.send_stored(chat_id, item).await {
                    eprintln!("[@{}] stored send failed: {e:#}", bot.username);
                }
            }
        }
        _ => {
            bot.send(
                chat_id,
                "⚠️ This link is not valid.\nAsk the person who shared it\nfor a fresh link.",
                None,
            )
            .await?;
        }
    }
    Ok(())
}

async fn create_clone_from_token(
    app: &Arc<App>,
    bot: &Bot,
    msg: &Value,
    token: &str,
) -> Result<()> {
    let chat_id = msg["chat"]["id"].as_i64().unwrap_or(0);
    let user_id = msg["from"]["id"].as_i64().unwrap_or(0);
    // Remove the token from the chat right away.
    if let Some(mid) = msg["message_id"].as_i64() {
        let _ = bot
            .call("deleteMessage", json!({ "chat_id": chat_id, "message_id": mid }))
            .await;
    }

    let invalid = |bot: &Bot| {
        let bot = bot.clone();
        async move {
            bot.send(
                chat_id,
                "⚠️ That token did not work.\nCopy the full token from @BotFather\nand send it again.",
                Some(kb(vec![vec![cb("Cancel", "flow:cancel")]])),
            )
            .await
            .map(|_| ())
        }
    };

    if !token.contains(':') || token.len() < 30 {
        return invalid(bot).await;
    }
    let mut clone_bot = Bot::new(token.to_string(), app.http.clone());
    let me = match clone_bot.get_me().await {
        Ok(me) => me,
        Err(_) => return invalid(bot).await,
    };
    let bot_id = me["id"].as_i64().unwrap_or(0);
    if let Some(existing) = app.db.clone_by_bot_id(bot_id).await {
        let _ = existing;
        bot.send(
            chat_id,
            &format!(
                "⚠️ @{} is already a clone here.\nSend a token for a different bot.",
                esc(&clone_bot.username)
            ),
            Some(kb(vec![vec![cb("My clone bot", "clone:list"), cb("Cancel", "flow:cancel")]])),
        )
        .await?;
        return Ok(());
    }

    let token_enc = encrypt_token(&app.config.encryption_key, token)?;
    let clone_id = app
        .db
        .insert_clone(user_id, bot_id, &clone_bot.username, &clone_bot.name, &token_enc)
        .await?;
    app.awaiting_token.lock().await.remove(&user_id);

    let row = app.db.clone_by_id(clone_id).await.expect("clone just inserted");
    if let Err(e) = spawn_clone(app, &row).await {
        eprintln!("clone @{} failed to start: {e:#}", row.username);
        bot.send(
            chat_id,
            &format!(
                "⚠️ @{} was saved but could not start.\nOpen Manage Clones and tap Restart.",
                esc(&row.username)
            ),
            Some(kb(vec![vec![cb("My clone bot", "clone:list")]])),
        )
        .await?;
        return Ok(());
    }

    bot.send(
        chat_id,
        &format!(
            "✅ <b>{}</b>\n\n@{} is ready.\nOpen it and use /genlink to store\nyour first files.",
            sc("Your clone is live"),
            esc(&row.username)
        ),
        Some(kb(vec![
            vec![url_btn(
                &format!("🚀 Open @{}", row.username),
                &format!("https://t.me/{}", row.username),
            )],
            vec![cb("My clone bot", "clone:list")],
        ])),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Callback queries (every tap gets feedback first)
// ---------------------------------------------------------------------------

async fn handle_callback(
    app: &Arc<App>,
    bot: &Bot,
    kind: BotKind,
    cbq: &Value,
) -> Result<()> {
    let callback_id = cbq["id"].as_str().unwrap_or_default();
    let data = cbq["data"].as_str().unwrap_or_default().to_string();
    let user = &cbq["from"];
    let user_id = user["id"].as_i64().unwrap_or(0);
    let chat_id = cbq["message"]["chat"]["id"].as_i64().unwrap_or(0);
    let message_id = cbq["message"]["message_id"].as_i64().unwrap_or(0);
    app.db.upsert_user(user).await;

    // Clone management lives in the main bot only.
    if kind != BotKind::Main && data.starts_with("clone:") {
        bot.answer(callback_id, Some("Manage your clones from the main bot."), true).await;
        return Ok(());
    }

    match data.as_str() {
        "later" => {
            bot.answer(callback_id, Some("Coming in a later update."), false).await;
        }
        "stats" => {
            if user_id != app.config.owner_id {
                bot.answer(callback_id, Some("Stats are for the bot owner only."), true).await;
            } else {
                let users = app.db.user_count().await;
                let clones = app.db.all_active_clones().await.len();
                bot.answer(
                    callback_id,
                    Some(&format!("Total users: {users}\nActive clones: {clones}")),
                    true,
                )
                .await;
            }
        }
        "menu:home" | "help" | "about" | "settings" | "clone:list" | "clone:new"
        | "flow:cancel" => {
            bot.answer(callback_id, None, false).await;
            let main_username = app.main_username.lock().await.clone();
            let (text, keyboard) = match data.as_str() {
                "help" => app.help_screen(kind),
                "about" => app.about_screen(bot, kind, &main_username),
                "settings" => app.settings_screen(),
                "clone:list" => app.manage_clones_screen(user_id).await,
                "clone:new" => {
                    app.awaiting_token.lock().await.insert(user_id);
                    app.create_clone_screen()
                }
                "flow:cancel" => {
                    app.awaiting_token.lock().await.remove(&user_id);
                    app.home_screen(user, kind, &main_username)
                }
                _ => app.home_screen(user, kind, &main_username),
            };
            bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
        }
        _ if data.starts_with("clone:view:") => {
            bot.answer(callback_id, None, false).await;
            if let Some(clone) = owned_clone(app, &data, user_id).await {
                let (text, keyboard) = app.customize_clone_screen(&clone);
                bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
            }
        }
        _ if data.starts_with("clone:stats:") => {
            match owned_clone(app, &data, user_id).await {
                Some(clone) => {
                    let (users, links) = app.db.clone_stats(clone.id).await;
                    bot.answer(
                        callback_id,
                        Some(&format!("@{}\nUsers: {users}\nLinks: {links}", clone.username)),
                        true,
                    )
                    .await;
                }
                None => bot.answer(callback_id, Some("Clone not found."), true).await,
            }
        }
        _ if data.starts_with("clone:restart:") => {
            match owned_clone(app, &data, user_id).await {
                Some(clone) => {
                    stop_clone(app, clone.id).await;
                    match spawn_clone(app, &clone).await {
                        Ok(()) => {
                            bot.answer(
                                callback_id,
                                Some(&format!("@{} restarted ✅", clone.username)),
                                false,
                            )
                            .await
                        }
                        Err(e) => {
                            eprintln!("clone restart failed: {e:#}");
                            bot.answer(
                                callback_id,
                                Some("Restart failed. Check the token in @BotFather."),
                                true,
                            )
                            .await
                        }
                    }
                }
                None => bot.answer(callback_id, Some("Clone not found."), true).await,
            }
        }
        _ if data.starts_with("clone:del_yes:") => {
            bot.answer(callback_id, None, false).await;
            if let Some(clone) = owned_clone(app, &data, user_id).await {
                stop_clone(app, clone.id).await;
                app.db.delete_clone(clone.id).await;
                let (text, keyboard) = app.manage_clones_screen(user_id).await;
                bot.edit(
                    chat_id,
                    message_id,
                    &format!("🗑 @{} deleted.\n\n{text}", esc(&clone.username)),
                    Some(keyboard),
                )
                .await?;
            }
        }
        _ if data.starts_with("clone:del:") => {
            bot.answer(callback_id, None, false).await;
            if let Some(clone) = owned_clone(app, &data, user_id).await {
                let text = format!(
                    "Delete @{}?\n\nIts links will stop working.\nThis cannot be undone.",
                    esc(&clone.username)
                );
                let keyboard = kb(vec![vec![
                    cb_style("Yes, sure", &format!("clone:del_yes:{}", clone.id), "danger"),
                    cb("No", &format!("clone:view:{}", clone.id)),
                ]]);
                bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
            }
        }
        _ if data.starts_with("genlink:") => {
            handle_genlink_callback(app, bot, kind, callback_id, &data, user_id, chat_id, message_id)
                .await?;
        }
        _ => {
            bot.answer(callback_id, Some("This button is outdated. Send /start."), false).await;
        }
    }
    Ok(())
}

/// Resolve `clone:<action>:<id>` and verify the tapper owns that clone.
async fn owned_clone(app: &Arc<App>, data: &str, user_id: i64) -> Option<CloneRow> {
    let id: i64 = data.rsplit(':').next()?.parse().ok()?;
    let clone = app.db.clone_by_id(id).await?;
    (clone.owner_id == user_id).then_some(clone)
}

async fn handle_genlink_callback(
    app: &Arc<App>,
    bot: &Bot,
    kind: BotKind,
    callback_id: &str,
    data: &str,
    user_id: i64,
    chat_id: i64,
    message_id: i64,
) -> Result<()> {
    let (clone_id, owner_id) = match kind {
        BotKind::Clone { clone_id, owner_id } => (clone_id, owner_id),
        BotKind::Main => {
            bot.answer(callback_id, Some("Use /genlink inside your clone bot."), true).await;
            return Ok(());
        }
    };
    if user_id != owner_id {
        bot.answer(callback_id, Some("Only the bot owner can do this."), true).await;
        return Ok(());
    }
    let key = (clone_id, user_id);

    match data {
        "genlink:pause" | "genlink:resume" => {
            let paused = data == "genlink:pause";
            let count = {
                let mut sessions = app.genlink.lock().await;
                match sessions.get_mut(&key) {
                    Some(s) => {
                        s.paused = paused;
                        Some(s.items.len())
                    }
                    None => None,
                }
            };
            match count {
                Some(count) => {
                    bot.answer(callback_id, Some(if paused { "Paused ⏸" } else { "Resumed ▶️" }), false)
                        .await;
                    let (text, keyboard) = genlink_counter_screen(count, paused);
                    bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                }
                None => {
                    bot.answer(callback_id, Some("Session expired. Send /genlink again."), true).await
                }
            }
        }
        "genlink:cancel" => {
            app.genlink.lock().await.remove(&key);
            bot.answer(callback_id, Some("Cancelled."), false).await;
            bot.edit(chat_id, message_id, "❌ Storing cancelled.", None).await?;
        }
        "genlink:generate" => {
            let session = app.genlink.lock().await.remove(&key);
            match session {
                Some(s) if !s.items.is_empty() => {
                    // Random code (never a raw file_id), retry on collision.
                    let mut code = random_code(12);
                    for _ in 0..5 {
                        match app.db.save_link(&code, clone_id, owner_id, &s.items).await {
                            Ok(()) => break,
                            Err(_) => code = random_code(12),
                        }
                    }
                    let link = format!("https://t.me/{}?start={code}", bot.username);
                    let share = format!(
                        "https://t.me/share/url?url={}",
                        link.replace(':', "%3A").replace('/', "%2F")
                            .replace('?', "%3F").replace('=', "%3D")
                    );
                    bot.answer(callback_id, Some("Link generated ✅"), false).await;
                    bot.edit(
                        chat_id,
                        message_id,
                        &format!("Here is your link:\n{link}"),
                        Some(kb(vec![vec![url_btn("➦ Share URL", &share)]])),
                    )
                    .await?;
                }
                Some(_) => {
                    bot.answer(callback_id, Some("Send at least one message first."), true).await;
                    // Put the empty session back so the owner can keep going.
                    app.genlink.lock().await.insert(
                        key,
                        GenlinkSession {
                            items: Vec::new(),
                            paused: false,
                            started: Instant::now(),
                            counter_message_id: Some(message_id),
                        },
                    );
                }
                None => {
                    bot.answer(callback_id, Some("Session expired. Send /genlink again."), true).await
                }
            }
        }
        _ => bot.answer(callback_id, None, false).await,
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let db = Db::open(&config.database_path)?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()?;

    let app = Arc::new(App {
        config,
        db,
        http: http.clone(),
        main_username: Mutex::new(String::new()),
        clone_tasks: Mutex::new(HashMap::new()),
        awaiting_token: Mutex::new(HashSet::new()),
        genlink: Mutex::new(HashMap::new()),
    });

    let mut main_bot = Bot::new(app.config.main_token.clone(), http);
    let me = main_bot
        .get_me()
        .await
        .context("main bot token check failed — is BOT_TOKEN correct?")?;
    *app.main_username.lock().await = main_bot.username.clone();
    println!(
        "BotNex FileStore Bot v{VERSION} — main bot @{} (id {})",
        main_bot.username,
        me["id"].as_i64().unwrap_or(0)
    );
    main_bot
        .set_commands(&[
            ("start", "Start the bot"),
            ("settings", "Your settings"),
            ("help", "Help"),
        ])
        .await;

    // Clone polling tasks are local tasks (one thread, all I/O-bound).
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            // Bring every saved clone back online.
            let clones = app.db.all_active_clones().await;
            println!("starting {} saved clone(s)", clones.len());
            for row in &clones {
                if let Err(e) = spawn_clone(&app, row).await {
                    eprintln!("clone @{} could not start: {e:#}", row.username);
                }
            }
            poll(app, main_bot, BotKind::Main).await;
        })
        .await;
    Ok(())
}

