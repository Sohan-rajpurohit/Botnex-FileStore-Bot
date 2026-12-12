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
    time::Duration,
};
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GENLINK_TTL_SECS: i64 = 5 * 60;
const BATCH_TTL_SECS: i64 = 5 * 60;
const BATCH_MAX_MESSAGES: i64 = 200;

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
    mongodb_uri: Option<String>,
    mongodb_db: String,
    webhook_base_url: Option<String>,
    webhook_port: u16,
    log_channel: Option<i64>,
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
                .unwrap_or_else(|_| "https://t.me/Purohit_Bots".into()),
            support_username: std::env::var("SUPPORT_USERNAME")
                .unwrap_or_else(|_| "Purohit_Bots_Support".into()),
            mongodb_uri: std::env::var("MONGODB_URI").ok().filter(|v| !v.trim().is_empty()),
            mongodb_db: std::env::var("MONGODB_DB")
                .unwrap_or_else(|_| "BotnexFileStore".into()),
            webhook_base_url: std::env::var("WEBHOOK_BASE_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(|v| v.trim_end_matches('/').to_string()),
            log_channel: std::env::var("LOG_CHANNEL")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            webhook_port: std::env::var("WEBHOOK_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8080),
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
        for attempt in 0..2 {
            let resp: Value = self
                .http
                .post(&url)
                .json(&body)
                .send()
                .await
                .map_err(|e| anyhow!("{method} request failed: {}", e.without_url()))?
                .json()
                .await
                .with_context(|| format!("{method} response was not JSON"))?;
            if resp["ok"].as_bool() == Some(true) {
                return Ok(resp["result"].clone());
            }
            // Flood wait: respect Telegram's retry_after once, then give up.
            let retry_after = resp["parameters"]["retry_after"].as_u64().unwrap_or(0);
            if attempt == 0 && retry_after > 0 && method != "getUpdates" {
                tokio::time::sleep(Duration::from_secs(retry_after.min(60))).await;
                continue;
            }
            return Err(anyhow!(
                "{method}: {}",
                resp["description"].as_str().unwrap_or("unknown error")
            ));
        }
        unreachable!()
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

    async fn set_commands(&self, commands: &[(&str, &str)], owner_chat: Option<i64>) {
        // Clear command lists left by a previous bot version in every
        // scope first, otherwise stale commands keep showing in the menu.
        let mut scopes = vec![
            json!({ "type": "default" }),
            json!({ "type": "all_private_chats" }),
            json!({ "type": "all_group_chats" }),
            json!({ "type": "all_chat_administrators" }),
        ];
        if let Some(chat_id) = owner_chat {
            scopes.push(json!({ "type": "chat", "chat_id": chat_id }));
        }
        for scope in scopes {
            let _ = self
                .call("deleteMyCommands", json!({ "scope": scope }))
                .await;
            for lang in ["en", "hi"] {
                let _ = self
                    .call(
                        "deleteMyCommands",
                        json!({ "scope": scope, "language_code": lang }),
                    )
                    .await;
            }
        }
        let list: Vec<Value> = commands
            .iter()
            .map(|(c, d)| json!({ "command": c, "description": d }))
            .collect();
        let _ = self.call("setMyCommands", json!({ "commands": list })).await;
    }

    /// Re-send one stored message payload (see `extract_payload`).
    async fn send_stored(
        &self,
        chat_id: i64,
        payload: &Value,
        protect: bool,
    ) -> Result<Option<i64>> {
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
                let sent = self
                    .call(
                        "sendMessage",
                        json!({ "chat_id": chat_id, "text": text, "protect_content": protect }),
                    )
                    .await?;
                return Ok(sent["message_id"].as_i64());
            }
        };
        let mut body = json!({ "chat_id": chat_id, field: file_id, "protect_content": protect });
        if let Some(c) = caption {
            if kind != "sticker" && kind != "video_note" {
                body["caption"] = json!(c);
            }
        }
        let sent = self.call(method, body).await?;
        Ok(sent["message_id"].as_i64())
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

struct SqliteDb(Mutex<Connection>);

#[derive(Clone)]
struct CloneSettings {
    mode: String, // "private" | "public"
    active: bool,
    auto_delete_enabled: bool,
    auto_delete_minutes: i64,
    no_forward: bool,
}

impl Default for CloneSettings {
    fn default() -> Self {
        Self {
            mode: "private".into(),
            active: true,
            auto_delete_enabled: false,
            auto_delete_minutes: 30,
            no_forward: false,
        }
    }
}

#[derive(Clone)]
struct CloneRow {
    id: i64,
    owner_id: i64,
    bot_id: i64,
    username: String,
    name: String,
    token_enc: String,
}

impl SqliteDb {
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
             CREATE INDEX IF NOT EXISTS idx_link_items_code ON link_items(code);
             CREATE TABLE IF NOT EXISTS genlink_sessions (
                 clone_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
                 items TEXT NOT NULL, paused INTEGER NOT NULL DEFAULT 0,
                 counter_message_id INTEGER, expires_at INTEGER NOT NULL,
                 PRIMARY KEY (clone_id, user_id));
             CREATE TABLE IF NOT EXISTS awaiting_token (
                 user_id INTEGER PRIMARY KEY, expires_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS clone_fsubs (
                 clone_id INTEGER NOT NULL, channel_id INTEGER NOT NULL,
                 title TEXT, link TEXT, mode TEXT NOT NULL DEFAULT 'join',
                 PRIMARY KEY (clone_id, channel_id));
             CREATE TABLE IF NOT EXISTS join_requests (
                 clone_id INTEGER NOT NULL, channel_id INTEGER NOT NULL,
                 user_id INTEGER NOT NULL,
                 PRIMARY KEY (clone_id, channel_id, user_id));
             CREATE TABLE IF NOT EXISTS awaiting_action (
                 user_id INTEGER PRIMARY KEY, action TEXT NOT NULL,
                 clone_id INTEGER NOT NULL, expires_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS batch_sessions (
                 clone_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
                 channel_id INTEGER, first_id INTEGER,
                 expires_at INTEGER NOT NULL,
                 PRIMARY KEY (clone_id, user_id));
             CREATE TABLE IF NOT EXISTS clone_settings (
                 clone_id INTEGER PRIMARY KEY,
                 mode TEXT NOT NULL DEFAULT 'private',
                 active INTEGER NOT NULL DEFAULT 1,
                 auto_delete_enabled INTEGER NOT NULL DEFAULT 0,
                 auto_delete_minutes INTEGER NOT NULL DEFAULT 30,
                 no_forward INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS pending_deletes (
                 clone_id INTEGER NOT NULL, chat_id INTEGER NOT NULL,
                 message_id INTEGER NOT NULL, delete_at INTEGER NOT NULL,
                 PRIMARY KEY (clone_id, chat_id, message_id));
             CREATE INDEX IF NOT EXISTS idx_pending_deletes_at
                 ON pending_deletes(delete_at);",
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    async fn user_exists(&self, id: i64) -> bool {
        let conn = self.0.lock().await;
        conn.query_row("SELECT 1 FROM users WHERE id = ?1", params![id], |_| Ok(()))
            .is_ok()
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
        let _ = conn.execute("DELETE FROM batch_sessions WHERE clone_id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM clone_settings WHERE clone_id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM pending_deletes WHERE clone_id = ?1", params![id]);
        let _ = conn.execute("DELETE FROM clones WHERE id = ?1", params![id]);
    }

    async fn touch_clone_user(&self, clone_id: i64, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT OR IGNORE INTO clone_users (clone_id, user_id) VALUES (?1, ?2)",
            params![clone_id, user_id],
        );
    }

    async fn clone_stats(&self, clone_id: i64) -> (i64, i64, i64) {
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
        let items = conn
            .query_row(
                "SELECT COUNT(*) FROM link_items WHERE code IN
                     (SELECT code FROM links WHERE clone_id = ?1)",
                params![clone_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (users, links, items)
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
// Storage backends: SQLite (default, zero setup) or MongoDB (scale).
// Main bot and all clones share one database; clone_id separates data.
// ---------------------------------------------------------------------------


fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl SqliteDb {
    async fn set_awaiting(&self, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO awaiting_token (user_id, expires_at) VALUES (?1, ?2)
             ON CONFLICT(user_id) DO UPDATE SET expires_at=?2",
            params![user_id, now_epoch() + 600],
        );
    }
    async fn clear_awaiting(&self, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute("DELETE FROM awaiting_token WHERE user_id=?1", params![user_id]);
    }
    async fn is_awaiting(&self, user_id: i64) -> bool {
        let conn = self.0.lock().await;
        conn.query_row(
            "SELECT 1 FROM awaiting_token WHERE user_id=?1 AND expires_at>?2",
            params![user_id, now_epoch()],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }
    async fn genlink_get(&self, clone_id: i64, user_id: i64) -> Option<GenlinkSession> {
        let conn = self.0.lock().await;
        let row = conn
            .query_row(
                "SELECT items, paused, counter_message_id, expires_at
                 FROM genlink_sessions WHERE clone_id=?1 AND user_id=?2",
                params![clone_id, user_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()?;
        Some(GenlinkSession {
            items: serde_json::from_str(&row.0).unwrap_or_default(),
            paused: row.1 != 0,
            counter_message_id: row.2,
            expires_at: row.3,
        })
    }
    async fn genlink_put(&self, clone_id: i64, user_id: i64, s: &GenlinkSession) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO genlink_sessions
                 (clone_id, user_id, items, paused, counter_message_id, expires_at)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(clone_id,user_id) DO UPDATE SET
                 items=?3, paused=?4, counter_message_id=?5, expires_at=?6",
            params![
                clone_id,
                user_id,
                serde_json::to_string(&s.items).unwrap_or_else(|_| "[]".into()),
                s.paused as i64,
                s.counter_message_id,
                s.expires_at
            ],
        );
    }
    async fn genlink_delete(&self, clone_id: i64, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "DELETE FROM genlink_sessions WHERE clone_id=?1 AND user_id=?2",
            params![clone_id, user_id],
        );
    }
    async fn batch_get(&self, clone_id: i64, user_id: i64) -> Option<BatchSession> {
        let conn = self.0.lock().await;
        let row = conn
            .query_row(
                "SELECT channel_id, first_id, expires_at
                 FROM batch_sessions WHERE clone_id=?1 AND user_id=?2",
                params![clone_id, user_id],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()?;
        Some(BatchSession {
            channel_id: row.0,
            first_id: row.1,
            expires_at: row.2,
        })
    }
    async fn batch_put(&self, clone_id: i64, user_id: i64, s: &BatchSession) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO batch_sessions
                 (clone_id, user_id, channel_id, first_id, expires_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(clone_id,user_id) DO UPDATE SET
                 channel_id=?3, first_id=?4, expires_at=?5",
            params![clone_id, user_id, s.channel_id, s.first_id, s.expires_at],
        );
    }
    async fn batch_delete(&self, clone_id: i64, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "DELETE FROM batch_sessions WHERE clone_id=?1 AND user_id=?2",
            params![clone_id, user_id],
        );
    }

    async fn list_fsubs(&self, clone_id: i64) -> Vec<(i64, String, String, String)> {
        let conn = self.0.lock().await;
        let mut stmt = match conn.prepare(
            "SELECT channel_id, title, link, mode FROM clone_fsubs
             WHERE clone_id=?1 ORDER BY rowid",
        ) {
            Ok(st) => st,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![clone_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_else(|| "join".into()),
            ))
        });
        match rows {
            Ok(it) => it.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }
    async fn add_fsub(&self, clone_id: i64, channel_id: i64, title: &str, link: &str, mode: &str) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO clone_fsubs (clone_id, channel_id, title, link, mode)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(clone_id, channel_id) DO UPDATE SET
                 title=?3, link=?4, mode=?5",
            params![clone_id, channel_id, title, link, mode],
        );
    }
    async fn remove_fsub(&self, clone_id: i64, channel_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "DELETE FROM clone_fsubs WHERE clone_id=?1 AND channel_id=?2",
            params![clone_id, channel_id],
        );
    }
    async fn set_fsub_mode(&self, clone_id: i64, channel_id: i64, mode: &str) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "UPDATE clone_fsubs SET mode=?3 WHERE clone_id=?1 AND channel_id=?2",
            params![clone_id, channel_id, mode],
        );
    }
    async fn record_join_request(&self, clone_id: i64, channel_id: i64, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT OR IGNORE INTO join_requests (clone_id, channel_id, user_id)
             VALUES (?1,?2,?3)",
            params![clone_id, channel_id, user_id],
        );
    }
    async fn has_join_request(&self, clone_id: i64, channel_id: i64, user_id: i64) -> bool {
        let conn = self.0.lock().await;
        conn.query_row(
            "SELECT 1 FROM join_requests
             WHERE clone_id=?1 AND channel_id=?2 AND user_id=?3",
            params![clone_id, channel_id, user_id],
            |_| Ok(()),
        )
        .is_ok()
    }
    async fn set_awaiting_action(&self, user_id: i64, action: &str, clone_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO awaiting_action (user_id, action, clone_id, expires_at)
             VALUES (?1,?2,?3,?4)
             ON CONFLICT(user_id) DO UPDATE SET
                 action=?2, clone_id=?3, expires_at=?4",
            params![user_id, action, clone_id, now_epoch() + 600],
        );
    }
    async fn get_awaiting_action(&self, user_id: i64) -> Option<(String, i64)> {
        let conn = self.0.lock().await;
        conn.query_row(
            "SELECT action, clone_id FROM awaiting_action
             WHERE user_id=?1 AND expires_at>?2",
            params![user_id, now_epoch()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }
    async fn clear_awaiting_action(&self, user_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "DELETE FROM awaiting_action WHERE user_id=?1",
            params![user_id],
        );
    }
    async fn get_clone_settings(&self, clone_id: i64) -> CloneSettings {
        let conn = self.0.lock().await;
        conn.query_row(
            "SELECT mode, active, auto_delete_enabled, auto_delete_minutes, no_forward
             FROM clone_settings WHERE clone_id=?1",
            params![clone_id],
            |r| {
                Ok(CloneSettings {
                    mode: r.get::<_, Option<String>>(0)?.unwrap_or_else(|| "private".into()),
                    active: r.get::<_, i64>(1)? != 0,
                    auto_delete_enabled: r.get::<_, i64>(2)? != 0,
                    auto_delete_minutes: r.get::<_, i64>(3)?,
                    no_forward: r.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or_default()
    }
    async fn put_clone_settings(&self, clone_id: i64, s: &CloneSettings) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT INTO clone_settings
                 (clone_id, mode, active, auto_delete_enabled, auto_delete_minutes, no_forward)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(clone_id) DO UPDATE SET
                 mode=?2, active=?3, auto_delete_enabled=?4,
                 auto_delete_minutes=?5, no_forward=?6",
            params![
                clone_id,
                s.mode,
                s.active as i64,
                s.auto_delete_enabled as i64,
                s.auto_delete_minutes,
                s.no_forward as i64
            ],
        );
    }
    async fn add_pending_delete(&self, clone_id: i64, chat_id: i64, message_id: i64, delete_at: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "INSERT OR REPLACE INTO pending_deletes
                 (clone_id, chat_id, message_id, delete_at) VALUES (?1,?2,?3,?4)",
            params![clone_id, chat_id, message_id, delete_at],
        );
    }
    async fn due_pending_deletes(&self, now: i64) -> Vec<(i64, i64, i64)> {
        let conn = self.0.lock().await;
        let mut stmt = match conn.prepare(
            "SELECT clone_id, chat_id, message_id FROM pending_deletes
             WHERE delete_at<=?1 ORDER BY delete_at LIMIT 200",
        ) {
            Ok(st) => st,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![now], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        });
        match rows {
            Ok(it) => it.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }
    async fn remove_pending_delete(&self, clone_id: i64, chat_id: i64, message_id: i64) {
        let conn = self.0.lock().await;
        let _ = conn.execute(
            "DELETE FROM pending_deletes
             WHERE clone_id=?1 AND chat_id=?2 AND message_id=?3",
            params![clone_id, chat_id, message_id],
        );
    }
}

// MongoDB backend -------------------------------------------------------------

struct MongoDb {
    db: mongodb::Database,
}

fn doc_to_clone(d: &mongodb::bson::Document) -> Option<CloneRow> {
    Some(CloneRow {
        id: d.get_i64("id").ok()?,
        owner_id: d.get_i64("owner_id").ok()?,
        bot_id: d.get_i64("bot_id").ok()?,
        username: d.get_str("username").ok()?.to_string(),
        name: d.get_str("name").ok()?.to_string(),
        token_enc: d.get_str("token_enc").ok()?.to_string(),
    })
}

impl MongoDb {
    async fn open(uri: &str, db_name: &str) -> Result<Self> {
        let client = mongodb::Client::with_uri_str(uri)
            .await
            .context("MongoDB connection failed")?;
        let db = client.database(db_name);
        // Indexes that keep thousands of clones/users fast.
        use mongodb::{bson::doc, IndexModel};
        let _ = db
            .collection::<mongodb::bson::Document>("clones")
            .create_index(IndexModel::builder().keys(doc! { "bot_id": 1 }).build())
            .await;
        let _ = db
            .collection::<mongodb::bson::Document>("clones")
            .create_index(IndexModel::builder().keys(doc! { "owner_id": 1 }).build())
            .await;
        let _ = db
            .collection::<mongodb::bson::Document>("links")
            .create_index(IndexModel::builder().keys(doc! { "clone_id": 1 }).build())
            .await;
        let _ = db
            .collection::<mongodb::bson::Document>("link_items")
            .create_index(
                IndexModel::builder().keys(doc! { "code": 1, "position": 1 }).build(),
            )
            .await;
        Ok(Self { db })
    }

    fn coll(&self, name: &str) -> mongodb::Collection<mongodb::bson::Document> {
        self.db.collection(name)
    }

    async fn user_exists(&self, id: i64) -> bool {
        use mongodb::bson::doc;
        self.coll("users")
            .find_one(doc! { "_id": id })
            .await
            .ok()
            .flatten()
            .is_some()
    }

    async fn upsert_user(&self, user: &Value) {
        use mongodb::bson::doc;
        let id = user["id"].as_i64().unwrap_or(0);
        let _ = self
            .coll("users")
            .update_one(
                doc! { "_id": id },
                doc! { "$set": {
                    "first_name": user["first_name"].as_str().unwrap_or(""),
                    "username": user["username"].as_str().unwrap_or(""),
                }},
            )
            .upsert(true)
            .await;
    }

    async fn user_count(&self) -> i64 {
        self.coll("users").count_documents(mongodb::bson::doc! {}).await.unwrap_or(0) as i64
    }

    async fn insert_clone(
        &self,
        owner_id: i64,
        bot_id: i64,
        username: &str,
        name: &str,
        token_enc: &str,
    ) -> Result<i64> {
        use mongodb::bson::doc;
        // Clone id = bot id: unique, stable, no counter needed at scale.
        self.coll("clones")
            .insert_one(doc! {
                "_id": bot_id, "id": bot_id, "owner_id": owner_id, "bot_id": bot_id,
                "username": username, "name": name, "token_enc": token_enc, "active": 1,
            })
            .await?;
        Ok(bot_id)
    }

    async fn find_clone(&self, filter: mongodb::bson::Document) -> Option<CloneRow> {
        let d = self.coll("clones").find_one(filter).await.ok().flatten()?;
        doc_to_clone(&d)
    }

    async fn clone_by_bot_id(&self, bot_id: i64) -> Option<CloneRow> {
        self.find_clone(mongodb::bson::doc! { "bot_id": bot_id }).await
    }

    async fn clone_by_id(&self, id: i64) -> Option<CloneRow> {
        self.find_clone(mongodb::bson::doc! { "id": id }).await
    }

    async fn clones_where(&self, filter: mongodb::bson::Document) -> Vec<CloneRow> {
        use futures_util::TryStreamExt;
        let mut out = Vec::new();
        if let Ok(mut cursor) = self.coll("clones").find(filter).await {
            while let Ok(Some(d)) = cursor.try_next().await {
                if let Some(c) = doc_to_clone(&d) {
                    out.push(c);
                }
            }
        }
        out
    }

    async fn clones_of(&self, owner_id: i64) -> Vec<CloneRow> {
        self.clones_where(mongodb::bson::doc! { "owner_id": owner_id }).await
    }

    async fn all_active_clones(&self) -> Vec<CloneRow> {
        self.clones_where(mongodb::bson::doc! { "active": 1 }).await
    }

    async fn delete_clone(&self, id: i64) {
        use futures_util::TryStreamExt;
        use mongodb::bson::doc;
        let mut codes = Vec::new();
        if let Ok(mut cursor) = self.coll("links").find(doc! { "clone_id": id }).await {
            while let Ok(Some(d)) = cursor.try_next().await {
                if let Ok(code) = d.get_str("_id") {
                    codes.push(code.to_string());
                }
            }
        }
        let _ = self
            .coll("link_items")
            .delete_many(doc! { "code": { "$in": codes } })
            .await;
        let _ = self.coll("links").delete_many(doc! { "clone_id": id }).await;
        let _ = self.coll("clone_users").delete_many(doc! { "clone_id": id }).await;
        let _ = self.coll("batch_sessions").delete_many(doc! { "clone_id": id }).await;
        let _ = self.coll("clone_settings").delete_one(doc! { "_id": id }).await;
        let _ = self.coll("pending_deletes").delete_many(doc! { "clone_id": id }).await;
        let _ = self.coll("clones").delete_one(doc! { "id": id }).await;
    }

    async fn touch_clone_user(&self, clone_id: i64, user_id: i64) {
        use mongodb::bson::doc;
        let _ = self
            .coll("clone_users")
            .update_one(
                doc! { "_id": format!("{clone_id}:{user_id}") },
                doc! { "$set": { "clone_id": clone_id, "user_id": user_id } },
            )
            .upsert(true)
            .await;
    }

    async fn clone_stats(&self, clone_id: i64) -> (i64, i64, i64) {
        use futures_util::TryStreamExt;
        use mongodb::bson::doc;
        let users = self
            .coll("clone_users")
            .count_documents(doc! { "clone_id": clone_id })
            .await
            .unwrap_or(0) as i64;
        let links = self
            .coll("links")
            .count_documents(doc! { "clone_id": clone_id })
            .await
            .unwrap_or(0) as i64;
        let mut codes = Vec::new();
        if let Ok(mut cursor) = self.coll("links").find(doc! { "clone_id": clone_id }).await {
            while let Ok(Some(d)) = cursor.try_next().await {
                if let Ok(code) = d.get_str("_id") {
                    codes.push(code.to_string());
                }
            }
        }
        let items = if codes.is_empty() {
            0
        } else {
            self.coll("link_items")
                .count_documents(doc! { "code": { "$in": codes } })
                .await
                .unwrap_or(0) as i64
        };
        (users, links, items)
    }

    async fn save_link(&self, code: &str, clone_id: i64, owner_id: i64, items: &[Value]) -> Result<()> {
        use mongodb::bson::doc;
        self.coll("links")
            .insert_one(doc! { "_id": code, "clone_id": clone_id, "owner_id": owner_id })
            .await?;
        let docs: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, item)| doc! { "code": code, "position": i as i64, "payload": item.to_string() })
            .collect();
        if !docs.is_empty() {
            self.coll("link_items").insert_many(docs).await?;
        }
        Ok(())
    }

    async fn link_items(&self, code: &str, clone_id: i64) -> Option<Vec<Value>> {
        use futures_util::TryStreamExt;
        use mongodb::bson::doc;
        self.coll("links")
            .find_one(doc! { "_id": code, "clone_id": clone_id })
            .await
            .ok()
            .flatten()?;
        let mut out = Vec::new();
        let mut cursor = self
            .coll("link_items")
            .find(doc! { "code": code })
            .sort(doc! { "position": 1 })
            .await
            .ok()?;
        while let Ok(Some(d)) = cursor.try_next().await {
            if let Ok(payload) = d.get_str("payload") {
                if let Ok(v) = serde_json::from_str(payload) {
                    out.push(v);
                }
            }
        }
        Some(out)
    }

    async fn set_awaiting(&self, user_id: i64) {
        use mongodb::bson::doc;
        let _ = self
            .coll("awaiting_token")
            .update_one(
                doc! { "_id": user_id },
                doc! { "$set": { "expires_at": now_epoch() + 600 } },
            )
            .upsert(true)
            .await;
    }
    async fn clear_awaiting(&self, user_id: i64) {
        let _ = self
            .coll("awaiting_token")
            .delete_one(mongodb::bson::doc! { "_id": user_id })
            .await;
    }
    async fn is_awaiting(&self, user_id: i64) -> bool {
        use mongodb::bson::doc;
        self.coll("awaiting_token")
            .find_one(doc! { "_id": user_id, "expires_at": { "$gt": now_epoch() } })
            .await
            .ok()
            .flatten()
            .is_some()
    }
    async fn genlink_get(&self, clone_id: i64, user_id: i64) -> Option<GenlinkSession> {
        use mongodb::bson::doc;
        let d = self
            .coll("genlink_sessions")
            .find_one(doc! { "_id": format!("{clone_id}:{user_id}") })
            .await
            .ok()
            .flatten()?;
        Some(GenlinkSession {
            items: serde_json::from_str(d.get_str("items").unwrap_or("[]")).unwrap_or_default(),
            paused: d.get_i64("paused").unwrap_or(0) != 0,
            counter_message_id: d.get_i64("counter_message_id").ok(),
            expires_at: d.get_i64("expires_at").unwrap_or(0),
        })
    }
    async fn genlink_put(&self, clone_id: i64, user_id: i64, s: &GenlinkSession) {
        use mongodb::bson::doc;
        let mut set = doc! {
            "items": serde_json::to_string(&s.items).unwrap_or_else(|_| "[]".into()),
            "paused": s.paused as i64,
            "expires_at": s.expires_at,
        };
        if let Some(mid) = s.counter_message_id {
            set.insert("counter_message_id", mid);
        }
        let _ = self
            .coll("genlink_sessions")
            .update_one(
                doc! { "_id": format!("{clone_id}:{user_id}") },
                doc! { "$set": set },
            )
            .upsert(true)
            .await;
    }
    async fn genlink_delete(&self, clone_id: i64, user_id: i64) {
        let _ = self
            .coll("genlink_sessions")
            .delete_one(mongodb::bson::doc! { "_id": format!("{clone_id}:{user_id}") })
            .await;
    }
    async fn batch_get(&self, clone_id: i64, user_id: i64) -> Option<BatchSession> {
        use mongodb::bson::doc;
        let d = self
            .coll("batch_sessions")
            .find_one(doc! { "_id": format!("{clone_id}:{user_id}") })
            .await
            .ok()
            .flatten()?;
        Some(BatchSession {
            channel_id: d.get_i64("channel_id").ok(),
            first_id: d.get_i64("first_id").ok(),
            expires_at: d.get_i64("expires_at").unwrap_or(0),
        })
    }
    async fn batch_put(&self, clone_id: i64, user_id: i64, s: &BatchSession) {
        use mongodb::bson::{doc, Bson};
        let opt = |v: Option<i64>| match v {
            Some(n) => Bson::Int64(n),
            None => Bson::Null,
        };
        let _ = self
            .coll("batch_sessions")
            .update_one(
                doc! { "_id": format!("{clone_id}:{user_id}") },
                doc! { "$set": {
                    "clone_id": clone_id,
                    "user_id": user_id,
                    "channel_id": opt(s.channel_id),
                    "first_id": opt(s.first_id),
                    "expires_at": s.expires_at,
                }},
            )
            .upsert(true)
            .await;
    }
    async fn batch_delete(&self, clone_id: i64, user_id: i64) {
        let _ = self
            .coll("batch_sessions")
            .delete_one(mongodb::bson::doc! { "_id": format!("{clone_id}:{user_id}") })
            .await;
    }

    async fn list_fsubs(&self, clone_id: i64) -> Vec<(i64, String, String, String)> {
        use futures_util::TryStreamExt;
        use mongodb::bson::doc;
        let mut out = Vec::new();
        if let Ok(mut cursor) = self
            .coll("clone_fsubs")
            .find(doc! { "clone_id": clone_id })
            .await
        {
            while let Ok(Some(d)) = cursor.try_next().await {
                if let Ok(channel_id) = d.get_i64("channel_id") {
                    out.push((
                        channel_id,
                        d.get_str("title").unwrap_or_default().to_string(),
                        d.get_str("link").unwrap_or_default().to_string(),
                        d.get_str("mode").unwrap_or("join").to_string(),
                    ));
                }
            }
        }
        out
    }
    async fn add_fsub(&self, clone_id: i64, channel_id: i64, title: &str, link: &str, mode: &str) {
        use mongodb::bson::doc;
        let _ = self
            .coll("clone_fsubs")
            .update_one(
                doc! { "_id": format!("{clone_id}:{channel_id}") },
                doc! { "$set": {
                    "clone_id": clone_id,
                    "channel_id": channel_id,
                    "title": title,
                    "link": link,
                    "mode": mode,
                }},
            )
            .upsert(true)
            .await;
    }
    async fn remove_fsub(&self, clone_id: i64, channel_id: i64) {
        let _ = self
            .coll("clone_fsubs")
            .delete_one(mongodb::bson::doc! { "_id": format!("{clone_id}:{channel_id}") })
            .await;
    }
    async fn set_fsub_mode(&self, clone_id: i64, channel_id: i64, mode: &str) {
        use mongodb::bson::doc;
        let _ = self
            .coll("clone_fsubs")
            .update_one(
                doc! { "_id": format!("{clone_id}:{channel_id}") },
                doc! { "$set": { "mode": mode } },
            )
            .await;
    }
    async fn record_join_request(&self, clone_id: i64, channel_id: i64, user_id: i64) {
        use mongodb::bson::doc;
        let _ = self
            .coll("join_requests")
            .update_one(
                doc! { "_id": format!("{clone_id}:{channel_id}:{user_id}") },
                doc! { "$set": {
                    "clone_id": clone_id,
                    "channel_id": channel_id,
                    "user_id": user_id,
                }},
            )
            .upsert(true)
            .await;
    }
    async fn has_join_request(&self, clone_id: i64, channel_id: i64, user_id: i64) -> bool {
        self.coll("join_requests")
            .find_one(mongodb::bson::doc! {
                "_id": format!("{clone_id}:{channel_id}:{user_id}")
            })
            .await
            .ok()
            .flatten()
            .is_some()
    }
    async fn set_awaiting_action(&self, user_id: i64, action: &str, clone_id: i64) {
        use mongodb::bson::doc;
        let _ = self
            .coll("awaiting_action")
            .update_one(
                doc! { "_id": user_id },
                doc! { "$set": {
                    "action": action,
                    "clone_id": clone_id,
                    "expires_at": now_epoch() + 600,
                }},
            )
            .upsert(true)
            .await;
    }
    async fn get_awaiting_action(&self, user_id: i64) -> Option<(String, i64)> {
        use mongodb::bson::doc;
        let d = self
            .coll("awaiting_action")
            .find_one(doc! { "_id": user_id, "expires_at": { "$gt": now_epoch() } })
            .await
            .ok()
            .flatten()?;
        Some((
            d.get_str("action").ok()?.to_string(),
            d.get_i64("clone_id").ok()?,
        ))
    }
    async fn clear_awaiting_action(&self, user_id: i64) {
        let _ = self
            .coll("awaiting_action")
            .delete_one(mongodb::bson::doc! { "_id": user_id })
            .await;
    }
    async fn get_clone_settings(&self, clone_id: i64) -> CloneSettings {
        use mongodb::bson::doc;
        let d = self
            .coll("clone_settings")
            .find_one(doc! { "_id": clone_id })
            .await
            .ok()
            .flatten();
        match d {
            Some(d) => CloneSettings {
                mode: d.get_str("mode").unwrap_or("private").to_string(),
                active: d.get_i64("active").unwrap_or(1) != 0,
                auto_delete_enabled: d.get_i64("auto_delete_enabled").unwrap_or(0) != 0,
                auto_delete_minutes: d.get_i64("auto_delete_minutes").unwrap_or(30),
                no_forward: d.get_i64("no_forward").unwrap_or(0) != 0,
            },
            None => CloneSettings::default(),
        }
    }
    async fn put_clone_settings(&self, clone_id: i64, s: &CloneSettings) {
        use mongodb::bson::doc;
        let _ = self
            .coll("clone_settings")
            .update_one(
                doc! { "_id": clone_id },
                doc! { "$set": {
                    "clone_id": clone_id,
                    "mode": &s.mode,
                    "active": s.active as i64,
                    "auto_delete_enabled": s.auto_delete_enabled as i64,
                    "auto_delete_minutes": s.auto_delete_minutes,
                    "no_forward": s.no_forward as i64,
                }},
            )
            .upsert(true)
            .await;
    }
    async fn add_pending_delete(&self, clone_id: i64, chat_id: i64, message_id: i64, delete_at: i64) {
        use mongodb::bson::doc;
        let _ = self
            .coll("pending_deletes")
            .update_one(
                doc! { "_id": format!("{clone_id}:{chat_id}:{message_id}") },
                doc! { "$set": {
                    "clone_id": clone_id,
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "delete_at": delete_at,
                }},
            )
            .upsert(true)
            .await;
    }
    async fn due_pending_deletes(&self, now: i64) -> Vec<(i64, i64, i64)> {
        use futures_util::TryStreamExt;
        use mongodb::bson::doc;
        let mut out = Vec::new();
        if let Ok(mut cursor) = self
            .coll("pending_deletes")
            .find(doc! { "delete_at": { "$lte": now } })
            .sort(doc! { "delete_at": 1 })
            .limit(200)
            .await
        {
            while let Ok(Some(d)) = cursor.try_next().await {
                if let (Ok(c), Ok(ch), Ok(m)) = (
                    d.get_i64("clone_id"),
                    d.get_i64("chat_id"),
                    d.get_i64("message_id"),
                ) {
                    out.push((c, ch, m));
                }
            }
        }
        out
    }
    async fn remove_pending_delete(&self, clone_id: i64, chat_id: i64, message_id: i64) {
        let _ = self
            .coll("pending_deletes")
            .delete_one(mongodb::bson::doc! {
                "_id": format!("{clone_id}:{chat_id}:{message_id}")
            })
            .await;
    }
}

// Unified Db dispatch ---------------------------------------------------------

enum Db {
    Sqlite(SqliteDb),
    Mongo(MongoDb),
}

macro_rules! delegate {
    ($name:ident, $ret:ty, $($arg:ident : $ty:ty),*) => {
        async fn $name(&self, $($arg: $ty),*) -> $ret {
            match self {
                Db::Sqlite(db) => db.$name($($arg),*).await,
                Db::Mongo(db) => db.$name($($arg),*).await,
            }
        }
    };
}

impl Db {
    async fn open(config: &Config) -> Result<Self> {
        match &config.mongodb_uri {
            Some(uri) => {
                println!("database: MongoDB ({})", config.mongodb_db);
                Ok(Db::Mongo(MongoDb::open(uri, &config.mongodb_db).await?))
            }
            None => {
                println!("database: SQLite ({})", config.database_path);
                Ok(Db::Sqlite(SqliteDb::open(&config.database_path)?))
            }
        }
    }
    delegate!(upsert_user, (), user: &Value);
    delegate!(user_exists, bool, id: i64);
    delegate!(user_count, i64,);
    delegate!(insert_clone, Result<i64>, owner_id: i64, bot_id: i64, username: &str, name: &str, token_enc: &str);
    delegate!(clone_by_bot_id, Option<CloneRow>, bot_id: i64);
    delegate!(clones_of, Vec<CloneRow>, owner_id: i64);
    delegate!(clone_by_id, Option<CloneRow>, id: i64);
    delegate!(all_active_clones, Vec<CloneRow>,);
    delegate!(delete_clone, (), id: i64);
    delegate!(touch_clone_user, (), clone_id: i64, user_id: i64);
    delegate!(clone_stats, (i64, i64, i64), clone_id: i64);
    delegate!(save_link, Result<()>, code: &str, clone_id: i64, owner_id: i64, items: &[Value]);
    delegate!(link_items, Option<Vec<Value>>, code: &str, clone_id: i64);
    delegate!(set_awaiting, (), user_id: i64);
    delegate!(clear_awaiting, (), user_id: i64);
    delegate!(is_awaiting, bool, user_id: i64);
    delegate!(genlink_get, Option<GenlinkSession>, clone_id: i64, user_id: i64);
    delegate!(genlink_put, (), clone_id: i64, user_id: i64, s: &GenlinkSession);
    delegate!(genlink_delete, (), clone_id: i64, user_id: i64);
    delegate!(batch_get, Option<BatchSession>, clone_id: i64, user_id: i64);
    delegate!(batch_put, (), clone_id: i64, user_id: i64, s: &BatchSession);
    delegate!(batch_delete, (), clone_id: i64, user_id: i64);
    delegate!(list_fsubs, Vec<(i64, String, String, String)>, clone_id: i64);
    delegate!(add_fsub, (), clone_id: i64, channel_id: i64, title: &str, link: &str, mode: &str);
    delegate!(remove_fsub, (), clone_id: i64, channel_id: i64);
    delegate!(set_fsub_mode, (), clone_id: i64, channel_id: i64, mode: &str);
    delegate!(record_join_request, (), clone_id: i64, channel_id: i64, user_id: i64);
    delegate!(has_join_request, bool, clone_id: i64, channel_id: i64, user_id: i64);
    delegate!(set_awaiting_action, (), user_id: i64, action: &str, clone_id: i64);
    delegate!(get_awaiting_action, Option<(String, i64)>, user_id: i64);
    delegate!(clear_awaiting_action, (), user_id: i64);
    delegate!(get_clone_settings, CloneSettings, clone_id: i64);
    delegate!(put_clone_settings, (), clone_id: i64, s: &CloneSettings);
    delegate!(add_pending_delete, (), clone_id: i64, chat_id: i64, message_id: i64, delete_at: i64);
    delegate!(due_pending_deletes, Vec<(i64, i64, i64)>, now: i64);
    delegate!(remove_pending_delete, (), clone_id: i64, chat_id: i64, message_id: i64);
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

#[derive(Clone)]
struct BatchSession {
    /// Set once the FIRST message is forwarded; None while waiting for it.
    channel_id: Option<i64>,
    first_id: Option<i64>,
    expires_at: i64,
}

#[derive(Clone)]
struct GenlinkSession {
    items: Vec<Value>,
    paused: bool,
    counter_message_id: Option<i64>,
    expires_at: i64,
}

struct App {
    config: Config,
    db: Db,
    http: reqwest::Client,
    main_username: Mutex<String>,
    /// Clone lifecycle commands go to the supervisor task.
    supervisor_tx: mpsc::Sender<CloneCmd>,
    /// Bounds concurrent update handling across all bots.
    update_semaphore: Arc<Semaphore>,
    /// Clone rows cached for webhook routing (DB stays source of truth).
    clone_cache: RwLock<HashMap<i64, CloneRow>>,
    /// Users already recorded this run: skips a DB write on every update,
    /// so a remote MongoDB never adds latency to replies.
    seen_users: Mutex<HashSet<i64>>,
    seen_clone_users: Mutex<HashSet<(i64, i64)>>,
    /// Cached @Purohit_Bots channel id for the main-bot force-sub gate.
    main_fsub_channel: Mutex<Option<i64>>,
}

// ---------------------------------------------------------------------------
// Screens (SCREENS.md — message text + inline buttons only)
// ---------------------------------------------------------------------------

impl App {
    /// Fire-and-forget log message to the main bot's log channel.
    fn log_main(&self, text: String) {
        let Some(channel) = self.config.log_channel else { return };
        let bot = Bot::new(self.config.main_token.clone(), self.http.clone());
        tokio::spawn(async move {
            if let Err(e) = bot.send(channel, &text, None).await {
                eprintln!("log channel send failed: {e:#}");
            }
        });
    }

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
        match kind {
            BotKind::Main => rows[0].push(cb("Stats", "stats")),
            BotKind::Clone { .. } => rows[0].push(cb("Stats", "cstats")),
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
            sc("Purohit_Bots"),
            self.config.update_channel_url,
            sc("Purohit_Bots"),
            esc(&self.config.support_username),
            sc("Purohit_Bots Support"),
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

    fn clone_settings_screen(&self, settings: &CloneSettings) -> (String, Value) {
        let text = format!("<b>{}</b>", sc("Settings"));
        let keyboard = kb(vec![
            vec![cb("Clone Mode", "cset:mode")],
            vec![cb("Auto Delete", "cset:autodel")],
            vec![cb("No Forward", "cset:noforward")],
            vec![cb(
                if settings.active { "Deactivate" } else { "Activate" },
                "cset:active",
            )],
            vec![cb("❮ Back", "menu:home")],
        ]);
        (text, keyboard)
    }

    fn clone_mode_screen(&self, settings: &CloneSettings) -> (String, Value) {
        let public = settings.mode == "public";
        let text = format!(
            "<b><u>Clone Mode</u></b>\n\n<i>Public Mode: Any telegram user's can generate shareable links using this clone.</i>\n\n<i>Private Mode: Only owner and moderators can generate shareable links using this clone.</i>\n\n<i>- Current Mode: {}</i>",
            if public { "Public" } else { "Private" }
        );
        let keyboard = kb(vec![
            vec![cb(
                if public { "Make Private" } else { "Make Public" },
                "cset:mode:toggle",
            )],
            vec![cb("❮ Back", "cset:home")],
        ]);
        (text, keyboard)
    }

    fn clone_active_screen(&self, settings: &CloneSettings) -> (String, Value) {
        let text = format!(
            "<b><u>{}</u></b>\n\n<i>Deactivate your clone bot without deleting your clone bot and saved data. If you deactivate, your clone bot will no longer work until activating.</i>\n\n<i><b>Note:</b> if your clone is not used by anyone for longer than <b>20 days</b> then your bot will automatically deactivate.</i>\n\n<i>- Current Status: {}</i>",
            if settings.active { "Deactivate" } else { "Activate" },
            if settings.active { "Active" } else { "Deactivated" }
        );
        let keyboard = kb(vec![
            vec![cb(
                if settings.active { "Deactivate" } else { "Activate" },
                "cset:active:toggle",
            )],
            vec![cb("❮ Back", "cset:home")],
        ]);
        (text, keyboard)
    }

    fn clone_autodel_screen(&self, settings: &CloneSettings) -> (String, Value) {
        let text = format!(
            "<b><u>Auto Delete</u></b>\n\n<i>Automatically delete all messages sent to clone users after {} minutes.</i>\n\n<i>- Status: {}</i>",
            settings.auto_delete_minutes,
            if settings.auto_delete_enabled { "Enabled ✅" } else { "Disabled ❌" }
        );
        let keyboard = kb(vec![
            vec![cb(
                if settings.auto_delete_enabled { "Disable ❌" } else { "Enable ✅" },
                "cset:autodel:toggle",
            )],
            vec![cb("Set time", "cset:autodel:time")],
            vec![cb("❮ Back", "cset:home")],
        ]);
        (text, keyboard)
    }

    fn clone_noforward_screen(&self, settings: &CloneSettings) -> (String, Value) {
        let text = format!(
            "<b><u>No Forward</u></b>\n\n<i>Restrict Clone users from forwarding messages from shareable link.</i>\n\n<i>- Status: {}</i>",
            if settings.no_forward { "Enabled ✅" } else { "Disabled ❌" }
        );
        let keyboard = kb(vec![
            vec![cb(
                if settings.no_forward { "Disable ❌" } else { "Enable ✅" },
                "cset:noforward:toggle",
            )],
            vec![cb("❮ Back", "cset:home")],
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

    async fn customize_clone_screen(&self, clone: &CloneRow) -> (String, Value) {
        let settings = self.db.get_clone_settings(clone.id).await;
        let text = format!(
            "<b>{}</b>\n\n@{} — {}",
            sc("Customize clone"),
            esc(&clone.username),
            esc(&clone.name)
        );
        let id = clone.id;
        let keyboard = kb(vec![
            vec![cb("Start msg", "later"), cb("Force sub", &format!("fsub:view:{id}"))],
            vec![cb("Moderators", "later"), cb("Auto delete", "later")],
            vec![cb("No forward", "later"), cb("Access token", "later")],
            vec![
                cb("Mode", "later"),
                cb(
                    if settings.active { "Deactivate" } else { "Activate" },
                    &format!("clone:toggle_active:{id}"),
                ),
            ],
            vec![
                cb("Restart", &format!("clone:restart:{id}")),
                cb("Stats", &format!("clone:stats:{id}")),
            ],
            vec![cb_style("Delete", &format!("clone:del:{id}"), "danger")],
            vec![cb("Back", "clone:list")],
        ]);
        (text, keyboard)
    }

    async fn fsub_screen(&self, clone: &CloneRow) -> (String, Value) {
        let id = clone.id;
        let channels = self.db.list_fsubs(id).await;
        let mut text = format!(
            "<b>{}</b> ({}/10)\n\n@{} — {}\n\nUsers must join these channels\nbefore opening file links.",
            sc("Force sub"),
            channels.len(),
            esc(&clone.username),
            esc(&clone.name)
        );
        if channels.is_empty() {
            text.push_str("\n\nNot set yet. Add a channel to start.");
        }
        let mut rows: Vec<Vec<Value>> = channels
            .iter()
            .map(|(channel_id, title, _link, mode)| {
                let label = if mode == "request" {
                    format!("{title} (request)")
                } else {
                    title.clone()
                };
                vec![cb(&label, &format!("fsub:chan:{id}:{channel_id}"))]
            })
            .collect();
        if channels.len() < 10 {
            rows.push(vec![cb("Add channel", &format!("fsub:add:{id}"))]);
        } else {
            text.push_str("\n\nLimit reached: 10 channels maximum.");
        }
        rows.push(vec![cb("Back", &format!("clone:view:{id}"))]);
        (text, kb(rows))
    }

    async fn fsub_channel_screen(
        &self,
        clone: &CloneRow,
        channel_id: i64,
    ) -> Option<(String, Value)> {
        let id = clone.id;
        let channels = self.db.list_fsubs(id).await;
        let (_, title, _link, mode) = channels
            .iter()
            .find(|(cid, _, _, _)| *cid == channel_id)?;
        let mode_label = if mode == "request" {
            "Request to join"
        } else {
            "Direct join"
        };
        let text = format!(
            "<b>{}</b>\n\nChannel: <b>{}</b>\nID: <code>{}</code>\nMode: <b>{}</b>\n\nDirect join: user must be a member.\nRequest to join: sending a join\nrequest is enough, no approval wait.",
            sc("Force sub channel"),
            esc(title),
            channel_id,
            mode_label
        );
        let keyboard = kb(vec![
            vec![cb(
                "Toggle mode",
                &format!("fsub:mode:{id}:{channel_id}"),
            )],
            vec![cb_style(
                "Remove",
                &format!("fsub:remove:{id}:{channel_id}"),
                "danger",
            )],
            vec![cb("Back", &format!("fsub:view:{id}"))],
        ]);
        Some((text, keyboard))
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

// ---------------------------------------------------------------------------
// Clone lifecycle: supervisor task owns polling tasks (polling mode) or
// webhook registration (webhook mode — the thousands-of-clones path).
// ---------------------------------------------------------------------------

enum CloneCmd {
    Start(CloneRow, tokio::sync::oneshot::Sender<Result<()>>),
    Stop(i64, tokio::sync::oneshot::Sender<()>),
}

fn webhook_secret(app: &App, id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(app.config.encryption_key);
    h.update(id.as_bytes());
    format!("{:x}", h.finalize())
}


/// setWebhook with retries: Telegram's resolver can flap on a new
/// subdomain for a few minutes after the DNS record is created.
async fn set_webhook_retry(bot: &Bot, url: String, secret: String, max_conn: u64) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..6 {
        match bot
            .call(
                "setWebhook",
                json!({
                    "url": url,
                    "secret_token": secret,
                    "allowed_updates": ["message", "callback_query", "chat_join_request"],
                    "max_connections": max_conn,
                }),
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(e) => {
                eprintln!("setWebhook attempt {} failed: {e:#}", attempt + 1);
                last_err = Some(e);
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("setWebhook failed")))
}

async fn start_clone_inner(
    app: &Arc<App>,
    row: &CloneRow,
    tasks: &mut HashMap<i64, tokio::task::JoinHandle<()>>,
) -> Result<()> {
    let token = decrypt_token(&app.config.encryption_key, &row.token_enc)?;
    let mut bot = Bot::new(token, app.http.clone());
    bot.get_me().await.context("clone token check failed")?;
    bot.set_commands(
        &[
            ("start", "Start the bot"),
            ("genlink", "Store files and get a shareable link"),
            ("batch", "Store a range of channel messages"),
            ("settings", "Your settings"),
            ("help", "Help"),
        ],
        Some(row.owner_id),
    )
    .await;
    app.clone_cache.write().await.insert(row.id, row.clone());
    if let Some(base) = &app.config.webhook_base_url {
        // Webhook mode: Telegram pushes updates to one shared HTTPS server.
        // Thousands of clones = one server, no per-clone long polling.
        set_webhook_retry(
            &bot,
            format!("{base}/webhook/{}", row.id),
            webhook_secret(app, &row.id.to_string()),
            40,
        )
        .await
        .context("setWebhook failed")?;
        return Ok(());
    }
    let kind = BotKind::Clone { clone_id: row.id, owner_id: row.owner_id };
    let app2 = app.clone();
    let handle = tokio::spawn(poll(app2, bot, kind));
    if let Some(old) = tasks.insert(row.id, handle) {
        old.abort();
    }
    Ok(())
}

async fn supervisor(app: Arc<App>, mut rx: tokio::sync::mpsc::Receiver<CloneCmd>) {
    let mut tasks: HashMap<i64, tokio::task::JoinHandle<()>> = HashMap::new();
    while let Some(cmd) = rx.recv().await {
        match cmd {
            CloneCmd::Start(row, reply) => {
                let result = start_clone_inner(&app, &row, &mut tasks).await;
                let _ = reply.send(result);
            }
            CloneCmd::Stop(clone_id, reply) => {
                if let Some(handle) = tasks.remove(&clone_id) {
                    handle.abort();
                }
                if app.config.webhook_base_url.is_some() {
                    if let Some(row) = app.clone_cache.read().await.get(&clone_id).cloned() {
                        if let Ok(token) =
                            decrypt_token(&app.config.encryption_key, &row.token_enc)
                        {
                            let bot = Bot::new(token, app.http.clone());
                            let _ = bot.call("deleteWebhook", json!({})).await;
                        }
                    }
                }
                app.clone_cache.write().await.remove(&clone_id);
                let _ = reply.send(());
            }
        }
    }
}

async fn spawn_clone(app: &Arc<App>, row: &CloneRow) -> Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.supervisor_tx
        .send(CloneCmd::Start(row.clone(), tx))
        .await
        .map_err(|_| anyhow!("supervisor is not running"))?;
    rx.await.map_err(|_| anyhow!("supervisor dropped the request"))?
}

async fn stop_clone(app: &Arc<App>, clone_id: i64) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if app.supervisor_tx.send(CloneCmd::Stop(clone_id, tx)).await.is_ok() {
        let _ = rx.await;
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
            "allowed_updates": ["message", "callback_query", "chat_join_request"],
        });
        match bot.call("getUpdates", body).await {
            Ok(updates) => {
                if let Some(list) = updates.as_array() {
                    for update in list {
                        if let Some(id) = update["update_id"].as_i64() {
                            offset = offset.max(id + 1);
                        }
                        // Concurrent updates, bounded by a global semaphore:
                        // one slow user never blocks thousands of others.
                        let app2 = app.clone();
                        let bot2 = bot.clone();
                        let update = update.clone();
                        tokio::spawn(async move {
                            let _permit = app2.update_semaphore.acquire().await;
                            if let Err(e) = handle_update(&app2, &bot2, kind, &update).await {
                                eprintln!("[@{}] update error: {e:#}", bot2.username);
                            }
                        });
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

// Webhook server (raw HTTP/1.1 behind a TLS reverse proxy) -------------------

async fn webhook_server(app: Arc<App>, main_bot: Bot) -> Result<()> {
    let addr = format!("0.0.0.0:{}", app.config.webhook_port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("cannot bind webhook server on {addr}"))?;
    println!("webhook server listening on {addr}");
    loop {
        let (socket, _) = listener.accept().await?;
        let app2 = app.clone();
        let main2 = main_bot.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_webhook_conn(app2, main2, socket).await {
                eprintln!("webhook connection error: {e:#}");
            }
        });
    }
}

async fn handle_webhook_conn(
    app: Arc<App>,
    main_bot: Bot,
    mut socket: tokio::net::TcpStream,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 65536 {
            return Ok(());
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut content_length = 0usize;
    let mut secret = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_lowercase().as_str() {
                "content-length" => content_length = v.trim().parse().unwrap_or(0),
                "x-telegram-bot-api-secret-token" => secret = v.trim().to_string(),
                _ => {}
            }
        }
    }
    while buf.len() - header_end < content_length {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[header_end..header_end + content_length.min(buf.len() - header_end)].to_vec();

    let respond = |status: &str| {
        format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
    };

    if method == "GET" && path == "/health" {
        socket.write_all(respond("200 OK").as_bytes()).await?;
        return Ok(());
    }
    let Some(id_part) = path.strip_prefix("/webhook/") else {
        socket.write_all(respond("404 Not Found").as_bytes()).await?;
        return Ok(());
    };
    if secret != webhook_secret(&app, id_part) {
        socket.write_all(respond("403 Forbidden").as_bytes()).await?;
        return Ok(());
    }
    let update: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    // Resolve which bot this update belongs to.
    let resolved: Option<(Bot, BotKind)> = if id_part == "main" {
        Some((main_bot, BotKind::Main))
    } else if let Ok(clone_id) = id_part.parse::<i64>() {
        let row = {
            let cache = app.clone_cache.read().await;
            cache.get(&clone_id).cloned()
        };
        let row = match row {
            Some(r) => Some(r),
            None => app.db.clone_by_id(clone_id).await,
        };
        match row {
            Some(row) => {
                app.clone_cache.write().await.insert(row.id, row.clone());
                match decrypt_token(&app.config.encryption_key, &row.token_enc) {
                    Ok(token) => {
                        let mut bot = Bot::new(token, app.http.clone());
                        bot.username = row.username.clone();
                        bot.name = row.name.clone();
                        Some((
                            bot,
                            BotKind::Clone { clone_id: row.id, owner_id: row.owner_id },
                        ))
                    }
                    Err(_) => None,
                }
            }
            None => None,
        }
    } else {
        None
    };

    socket.write_all(respond("200 OK").as_bytes()).await?;
    if let Some((bot, kind)) = resolved {
        let _permit = app.update_semaphore.acquire().await;
        if let Err(e) = handle_update(&app, &bot, kind, &update).await {
            eprintln!("[@{}] webhook update error: {e:#}", bot.username);
        }
    }
    Ok(())
}


async fn handle_update(app: &Arc<App>, bot: &Bot, kind: BotKind, update: &Value) -> Result<()> {
    if let Some(req) = update.get("chat_join_request") {
        // Request-to-join force sub: remember the request so the user
        // passes immediately, without waiting for approval.
        let clone_id = match kind {
            BotKind::Main => 0,
            BotKind::Clone { clone_id, .. } => clone_id,
        };
        let channel_id = req["chat"]["id"].as_i64().unwrap_or(0);
        let user_id = req["from"]["id"].as_i64().unwrap_or(0);
        if channel_id != 0 && user_id != 0 {
            app.db
                .record_join_request(clone_id, channel_id, user_id)
                .await;
        }
        return Ok(());
    }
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

/// Definitive membership answer: Some(true/false). None = check failed
/// for a non-membership reason (bot not admin, channel gone): callers
/// fail open so a misconfiguration never locks everyone out.
async fn is_channel_member(bot: &Bot, channel_id: i64, user_id: i64) -> Option<bool> {
    let member = bot
        .call(
            "getChatMember",
            json!({ "chat_id": channel_id, "user_id": user_id }),
        )
        .await;
    match &member {
        Ok(m) => Some(match m["status"].as_str().unwrap_or_default() {
            "member" | "administrator" | "creator" => true,
            "restricted" => m["is_member"].as_bool().unwrap_or(false),
            _ => false,
        }),
        Err(e) => {
            let msg = format!("{e:#}").to_lowercase();
            if msg.contains("not a member")
                || msg.contains("user not found")
                || msg.contains("participant_id_invalid")
            {
                Some(false)
            } else {
                eprintln!("[@{}] fsub check failed, failing open: {e:#}", bot.username);
                None
            }
        }
    }
}

/// Main bot always force-subs @Purohit_Bots. Returns true when the user
/// may proceed (member, join request sent, or check impossible).
async fn main_gate_passes(app: &Arc<App>, bot: &Bot, user_id: i64) -> bool {
    if user_id == app.config.owner_id {
        return true;
    }
    let cached = *app.main_fsub_channel.lock().await;
    let channel_id = match cached {
        Some(id) => id,
        None => {
            match bot.call("getChat", json!({ "chat_id": "@Purohit_Bots" })).await {
                Ok(chat) => {
                    let id = chat["id"].as_i64().unwrap_or(0);
                    if id == 0 {
                        return true;
                    }
                    *app.main_fsub_channel.lock().await = Some(id);
                    id
                }
                Err(e) => {
                    eprintln!("main fsub channel resolve failed, failing open: {e:#}");
                    return true;
                }
            }
        }
    };
    if app.db.has_join_request(0, channel_id, user_id).await {
        return true;
    }
    is_channel_member(bot, channel_id, user_id)
        .await
        .unwrap_or(true)
}

fn main_gate_screen() -> (String, Value) {
    let text = format!(
        "<b>{}</b>\n\nJoin <b>@Purohit_Bots</b> first,\nthen tap Try again to use this bot.",
        sc("Join required")
    );
    let keyboard = kb(vec![
        vec![url_btn("Join @Purohit_Bots", "https://t.me/Purohit_Bots")],
        vec![cb("Try again", "main:retry")],
    ]);
    (text, keyboard)
}

async fn handle_message(app: &Arc<App>, bot: &Bot, kind: BotKind, msg: &Value) -> Result<()> {
    if msg["chat"]["type"].as_str() != Some("private") {
        return Ok(());
    }
    let chat_id = msg["chat"]["id"].as_i64().unwrap_or(0);
    let user = &msg["from"];
    let user_id = user["id"].as_i64().unwrap_or(0);
    {
        let mut seen = app.seen_users.lock().await;
        if seen.len() > 100_000 { seen.clear(); }
        if seen.insert(user_id) {
            drop(seen);
            if kind == BotKind::Main && !app.db.user_exists(user_id).await {
                app.log_main(format!(
                    "🆕 <b>New user</b>\nName: {}\nUsername: @{}\nID: <code>{}</code>",
                    esc(user["first_name"].as_str().unwrap_or("-")),
                    esc(user["username"].as_str().unwrap_or("-")),
                    user_id
                ));
            }
            app.db.upsert_user(user).await;
        }
    }
    if let BotKind::Clone { clone_id, .. } = kind {
        let mut seen = app.seen_clone_users.lock().await;
        if seen.len() > 100_000 { seen.clear(); }
        if seen.insert((clone_id, user_id)) {
            drop(seen);
            app.db.touch_clone_user(clone_id, user_id).await;
        }
    }

    let text = msg["text"].as_str().unwrap_or("").trim().to_string();
    let (command, arg) = parse_command(&text);

    // Main bot always force-subs @Purohit_Bots (owner exempt).
    if kind == BotKind::Main && !main_gate_passes(app, bot, user_id).await {
        let (text, keyboard) = main_gate_screen();
        bot.send(chat_id, &text, Some(keyboard)).await?;
        return Ok(());
    }

    // Clone settings: deactivated clones ignore everything except the
    // owner opening /settings (and its time input) to reactivate.
    let clone_settings = match kind {
        BotKind::Clone { clone_id, .. } => Some(app.db.get_clone_settings(clone_id).await),
        BotKind::Main => None,
    };
    if let (BotKind::Clone { clone_id, owner_id }, Some(settings)) = (kind, &clone_settings) {
        if !settings.active {
            let awaiting_time = command.is_none()
                && user_id == owner_id
                && matches!(
                    app.db.get_awaiting_action(user_id).await,
                    Some((ref action, cid)) if action == "cset_autodel_time" && cid == clone_id
                );
            if !(user_id == owner_id && (command.as_deref() == Some("settings") || awaiting_time)) {
                return Ok(());
            }
        }
        // Auto-delete time input (clone owner, from clone settings).
        if command.is_none() && user_id == owner_id {
            if let Some((action, cid)) = app.db.get_awaiting_action(user_id).await {
                if action == "cset_autodel_time" && cid == clone_id {
                    let back_kb = Some(kb(vec![vec![cb("❮ Back", "cset:autodel")]]));
                    match text.parse::<i64>() {
                        Ok(minutes) if (1..=10080).contains(&minutes) => {
                            app.db.clear_awaiting_action(user_id).await;
                            let mut settings = settings.clone();
                            settings.auto_delete_minutes = minutes;
                            app.db.put_clone_settings(clone_id, &settings).await;
                            let (text, keyboard) = app.clone_autodel_screen(&settings);
                            bot.send(
                                chat_id,
                                &format!("✅ Auto delete time set to {minutes} minutes.\n\n{text}"),
                                Some(keyboard),
                            )
                            .await?;
                        }
                        _ => {
                            bot.send(
                                chat_id,
                                "⚠️ Send the time in minutes\nas a number (1 to 10080).",
                                back_kb,
                            )
                            .await?;
                        }
                    }
                    return Ok(());
                }
            }
        }
    }

    // Force-sub channel submission (main bot, clone owner).
    if kind == BotKind::Main && command.is_none() {
        if let Some((action, clone_id)) = app.db.get_awaiting_action(user_id).await {
            if action == "fsub_add" {
                return handle_fsub_add(app, bot, msg, clone_id).await;
            }
        }
    }

    // Token submission (main bot create-clone flow).
    if kind == BotKind::Main
        && command.is_none()
        && app.db.is_awaiting(user_id).await
    {
        return create_clone_from_token(app, bot, msg, &text).await;
    }

    // Active /batch session waits for forwarded channel messages
    // (clone owner only). Checked before /genlink so forwards meant
    // for the batch are never swallowed by a genlink session.
    if let BotKind::Clone { clone_id, owner_id } = kind {
        let allowed = user_id == owner_id
            || clone_settings.as_ref().map(|s| s.mode == "public").unwrap_or(false);
        if command.is_none() && allowed {
            if let Some(session) = app.db.batch_get(clone_id, user_id).await {
                if now_epoch() > session.expires_at {
                    app.db.batch_delete(clone_id, user_id).await;
                    bot.send(chat_id, "⌛ Your /batch session expired.\nSend /batch to start again.", None)
                        .await?;
                    return Ok(());
                }
                return handle_batch_forward(
                    app, bot, clone_id, owner_id, chat_id, user_id, msg, session,
                )
                .await;
            }
        }
    }

    // Active /genlink session collects stored messages (clone owner only).
    // Sessions live in the database: restart-safe and multi-instance safe.
    if let BotKind::Clone { clone_id, owner_id } = kind {
        let allowed = user_id == owner_id
            || clone_settings.as_ref().map(|s| s.mode == "public").unwrap_or(false);
        if command.is_none() && allowed {
            if let Some(mut session) = app.db.genlink_get(clone_id, user_id).await {
                if now_epoch() > session.expires_at {
                    app.db.genlink_delete(clone_id, user_id).await;
                    bot.send(chat_id, "⌛ Your /genlink session expired.\nSend /genlink to start again.", None)
                        .await?;
                    return Ok(());
                }
                if session.paused {
                    bot.send(chat_id, "⏸ Session is paused.\nTap Resume to keep storing.", None)
                        .await?;
                    return Ok(());
                }
                if let Some(payload) = extract_payload(msg) {
                    session.items.push(payload);
                    session.expires_at = now_epoch() + GENLINK_TTL_SECS;
                    let count = session.items.len();
                    let counter_id = session.counter_message_id;
                    app.db.genlink_put(clone_id, user_id, &session).await;
                    let (text, keyboard) = genlink_counter_screen(count, false);
                    match counter_id {
                        Some(mid) => bot.edit(chat_id, mid, &text, Some(keyboard)).await?,
                        None => {
                            let sent = bot.send(chat_id, &text, Some(keyboard)).await?;
                            session.counter_message_id = sent["message_id"].as_i64();
                            app.db.genlink_put(clone_id, user_id, &session).await;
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
                app.db.set_awaiting(user_id).await;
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
        Some("settings") => match kind {
            BotKind::Main => {
                let (text, keyboard) = app.settings_screen();
                bot.send(chat_id, &text, Some(keyboard)).await?;
            }
            BotKind::Clone { owner_id, .. } => {
                if user_id != owner_id {
                    bot.send(chat_id, "Only the clone owner can change\nsettings here.", None)
                        .await?;
                    return Ok(());
                }
                let settings = clone_settings.clone().unwrap_or_default();
                let (text, keyboard) = app.clone_settings_screen(&settings);
                bot.send(chat_id, &text, Some(keyboard)).await?;
            }
        },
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
                let allowed = user_id == owner_id
                    || clone_settings.as_ref().map(|s| s.mode == "public").unwrap_or(false);
                if !allowed {
                    bot.send(chat_id, "This clone is in Private mode.\nOnly the owner and moderators can\ngenerate shareable links here.", None).await?;
                    return Ok(());
                }
                app.db.batch_delete(clone_id, user_id).await;
                let mut session = GenlinkSession {
                    items: Vec::new(),
                    paused: false,
                    counter_message_id: None,
                    expires_at: now_epoch() + GENLINK_TTL_SECS,
                };
                app.db.genlink_put(clone_id, user_id, &session).await;
                let (text, keyboard) = genlink_counter_screen(0, false);
                let sent = bot
                    .send(
                        chat_id,
                        &format!("Send me the messages you\nwant to store.\n\n{text}"),
                        Some(keyboard),
                    )
                    .await?;
                session.counter_message_id = sent["message_id"].as_i64();
                app.db.genlink_put(clone_id, user_id, &session).await;
            }
        },
        Some("batch") => match kind {
            BotKind::Main => {
                bot.send(
                    chat_id,
                    "Files are stored in clone bots, not here.\nCreate your own clone first.",
                    Some(kb(vec![vec![cb("Create my own clone", "clone:new")]])),
                )
                .await?;
            }
            BotKind::Clone { clone_id, owner_id } => {
                let allowed = user_id == owner_id
                    || clone_settings.as_ref().map(|s| s.mode == "public").unwrap_or(false);
                if !allowed {
                    bot.send(chat_id, "This clone is in Private mode.\nOnly the owner and moderators can\ngenerate shareable links here.", None).await?;
                    return Ok(());
                }
                app.db.genlink_delete(clone_id, user_id).await;
                app.db
                    .batch_put(
                        clone_id,
                        user_id,
                        &BatchSession {
                            channel_id: None,
                            first_id: None,
                            expires_at: now_epoch() + BATCH_TTL_SECS,
                        },
                    )
                    .await;
                let (text, keyboard) = batch_first_screen();
                bot.send(chat_id, &text, Some(keyboard)).await?;
            }
        },
        Some("cancel") => {
            let mut cancelled = false;
            if let BotKind::Clone { clone_id, .. } = kind {
                if app.db.batch_get(clone_id, user_id).await.is_some() {
                    app.db.batch_delete(clone_id, user_id).await;
                    cancelled = true;
                }
            }
            bot.send(
                chat_id,
                if cancelled {
                    "❌ Batch cancelled."
                } else {
                    "Nothing to cancel."
                },
                None,
            )
            .await?;
        }
        Some("shortener" | "special_link" | "universal_link" | "broadcast" | "ban" | "unban") => {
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


fn batch_cancel_kb() -> Value {
    kb(vec![vec![cb("Cancel", "batch:cancel")]])
}

fn batch_first_screen() -> (String, Value) {
    let text = format!(
        "<b>{}</b>\n\nForward the <b>FIRST</b> message of the\nbatch from your channel, then forward\nthe <b>LAST</b> message.\n\nThis bot must be an admin in\nthat channel. Up to {} messages.",
        sc("Batch link"),
        BATCH_MAX_MESSAGES
    );
    (text, batch_cancel_kb())
}

/// Channel + message id a message was forwarded from, if any.
/// Supports both `forward_origin` (current Bot API) and the legacy
/// `forward_from_chat` / `forward_from_message_id` fields.
fn forwarded_channel_ref(msg: &Value) -> Option<(i64, i64, String)> {
    let origin = &msg["forward_origin"];
    if origin["type"].as_str() == Some("channel") {
        let chat = &origin["chat"];
        return Some((
            chat["id"].as_i64()?,
            origin["message_id"].as_i64()?,
            chat["title"].as_str().unwrap_or("Channel").to_string(),
        ));
    }
    let chat = &msg["forward_from_chat"];
    if chat["type"].as_str() == Some("channel") {
        return Some((
            chat["id"].as_i64()?,
            msg["forward_from_message_id"].as_i64()?,
            chat["title"].as_str().unwrap_or("Channel").to_string(),
        ));
    }
    None
}

/// Like `extract_payload`, but channel text posts starting with "/"
/// are stored too (they are content, not commands).
fn extract_batch_payload(msg: &Value) -> Option<Value> {
    if let Some(payload) = extract_payload(msg) {
        return Some(payload);
    }
    msg["text"]
        .as_str()
        .map(|text| json!({ "kind": "text", "text": text }))
}

fn share_url(link: &str) -> String {
    format!(
        "https://t.me/share/url?url={}",
        link.replace(':', "%3A")
            .replace('/', "%2F")
            .replace('?', "%3F")
            .replace('=', "%3D")
    )
}

/// Save a link under a fresh random code, retrying on collision.
async fn save_link_retry(
    app: &Arc<App>,
    clone_id: i64,
    owner_id: i64,
    items: &[Value],
) -> Option<String> {
    for _ in 0..5 {
        let code = random_code(12);
        if app.db.save_link(&code, clone_id, owner_id, items).await.is_ok() {
            return Some(code);
        }
    }
    None
}

/// Owner forwarded a message during /batch: first one pins the channel
/// and start id, second one triggers collection of the whole range.
#[allow(clippy::too_many_arguments)]
async fn handle_batch_forward(
    app: &Arc<App>,
    bot: &Bot,
    clone_id: i64,
    _owner_id: i64,
    chat_id: i64,
    user_id: i64,
    msg: &Value,
    mut session: BatchSession,
) -> Result<()> {
    let waiting_for_first = session.channel_id.is_none();
    let Some((channel_id, message_id, title)) = forwarded_channel_ref(msg) else {
        bot.send(
            chat_id,
            if waiting_for_first {
                "⚠️ That is not a forwarded channel\nmessage. Forward the FIRST message\nof the batch from your channel."
            } else {
                "⚠️ That is not a forwarded channel\nmessage. Forward the LAST message\nfrom the same channel."
            },
            Some(batch_cancel_kb()),
        )
        .await?;
        return Ok(());
    };

    if waiting_for_first {
        session.channel_id = Some(channel_id);
        session.first_id = Some(message_id);
        session.expires_at = now_epoch() + BATCH_TTL_SECS;
        app.db.batch_put(clone_id, user_id, &session).await;
        bot.send(
            chat_id,
            &format!(
                "<b>{}</b>\n\nFirst message noted from <b>{}</b>.\nNow forward the <b>LAST</b> message\nof the batch from the same channel.",
                sc("Batch link"),
                esc(&title)
            ),
            Some(batch_cancel_kb()),
        )
        .await?;
        return Ok(());
    }

    let first_channel = session.channel_id.unwrap_or(0);
    let first_id = session.first_id.unwrap_or(0);
    if channel_id != first_channel {
        bot.send(
            chat_id,
            "⚠️ That message is from a different\nchannel. Forward the LAST message\nfrom the same channel as the first.",
            Some(batch_cancel_kb()),
        )
        .await?;
        return Ok(());
    }
    if message_id < first_id {
        bot.send(
            chat_id,
            "⚠️ The last message comes before\nthe first one. Forward a message\nafter the first, from the same channel.",
            Some(batch_cancel_kb()),
        )
        .await?;
        return Ok(());
    }
    let total = message_id - first_id + 1;
    if total > BATCH_MAX_MESSAGES {
        app.db.batch_delete(clone_id, user_id).await;
        bot.send(
            chat_id,
            &format!(
                "⚠️ That range has {total} messages.\nA batch can hold up to {} messages.\nSend /batch and pick a smaller range.",
                BATCH_MAX_MESSAGES
            ),
            None,
        )
        .await?;
        return Ok(());
    }

    // Session ends here; collection below is one shot.
    app.db.batch_delete(clone_id, user_id).await;
    let progress = bot
        .send(
            chat_id,
            &format!(
                "<b>{}</b>\n\nStoring {total} message(s) from\n<b>{}</b>…",
                sc("Batch link"),
                esc(&title)
            ),
            None,
        )
        .await?;
    let progress_id = progress["message_id"].as_i64().unwrap_or(0);

    // The Bot API cannot read channel history, so each message is
    // forwarded to the owner's chat (forwardMessage returns the full
    // message with its file_id; copyMessage returns only an id), the
    // payload is extracted, and the copy is deleted right away.
    let mut items: Vec<Value> = Vec::new();
    let mut skipped: i64 = 0;
    for mid in first_id..=message_id {
        match bot
            .call(
                "forwardMessage",
                json!({
                    "chat_id": chat_id,
                    "from_chat_id": channel_id,
                    "message_id": mid,
                }),
            )
            .await
        {
            Ok(copied) => {
                if let Some(copy_id) = copied["message_id"].as_i64() {
                    let _ = bot
                        .call(
                            "deleteMessage",
                            json!({ "chat_id": chat_id, "message_id": copy_id }),
                        )
                        .await;
                }
                match extract_batch_payload(&copied) {
                    Some(payload) => items.push(payload),
                    None => skipped += 1,
                }
            }
            // Deleted / service / protected message: skip and count it.
            Err(_) => skipped += 1,
        }
    }

    if items.is_empty() {
        bot.edit(
            chat_id,
            progress_id,
            "⚠️ No messages could be stored.\nMake sure this bot is an admin in\nthe channel, then send /batch again.",
            None,
        )
        .await?;
        return Ok(());
    }
    let stored = items.len();
    let Some(code) = save_link_retry(app, clone_id, user_id, &items).await else {
        bot.edit(
            chat_id,
            progress_id,
            "⚠️ The link could not be saved.\nSend /batch and try again.",
            None,
        )
        .await?;
        return Ok(());
    };
    let link = format!("https://t.me/{}?start={code}", bot.username);
    let skipped_note = if skipped > 0 {
        format!("\nSkipped: {skipped} (deleted or unsupported)")
    } else {
        String::new()
    };
    bot.edit(
        chat_id,
        progress_id,
        &format!(
            "✅ Stored {stored} message(s).{skipped_note}\n\nHere is your link:\n{link}"
        ),
        Some(kb(vec![vec![url_btn("➦ Share URL", &share_url(&link))]])),
    )
    .await?;
    Ok(())
}

/// Owner sent a channel for force-sub: resolve it with the CLONE bot and
/// require the clone to be admin there before saving.
async fn handle_fsub_add(
    app: &Arc<App>,
    bot: &Bot,
    msg: &Value,
    clone_id: i64,
) -> Result<()> {
    let chat_id = msg["chat"]["id"].as_i64().unwrap_or(0);
    let user_id = msg["from"]["id"].as_i64().unwrap_or(0);
    let cancel_kb = || Some(kb(vec![vec![cb("Cancel", "flow:cancel")]]));

    let Some(clone) = app.db.clone_by_id(clone_id).await else {
        app.db.clear_awaiting_action(user_id).await;
        bot.send(chat_id, "⚠️ Clone not found.", None).await?;
        return Ok(());
    };
    if clone.owner_id != user_id {
        app.db.clear_awaiting_action(user_id).await;
        return Ok(());
    }

    // Channel reference: forwarded message, @username, t.me link or -100 id.
    let text = msg["text"].as_str().unwrap_or("").trim().to_string();
    let chat_ref: Value = if let Some(fid) = msg["forward_from_chat"]["id"].as_i64() {
        json!(fid)
    } else if let Some(id) = text.parse::<i64>().ok().filter(|id| *id < 0) {
        json!(id)
    } else {
        let name = text
            .trim()
            .trim_start_matches("https://t.me/")
            .trim_start_matches("http://t.me/")
            .trim_start_matches("t.me/")
            .trim_start_matches('@')
            .split(['/', '?'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty()
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            bot.send(
                chat_id,
                "⚠️ Send the channel @username, its -100… id,\nor forward a message from the channel.",
                cancel_kb(),
            )
            .await?;
            return Ok(());
        }
        json!(format!("@{name}"))
    };

    let token = decrypt_token(&app.config.encryption_key, &clone.token_enc)?;
    let clone_bot = Bot::new(token, app.http.clone());
    let chat = match clone_bot
        .call("getChat", json!({ "chat_id": chat_ref }))
        .await
    {
        Ok(c) => c,
        Err(_) => {
            bot.send(
                chat_id,
                &format!(
                    "⚠️ @{} cannot see that channel.\nMake @{} an admin there first,\nthen send it again.",
                    esc(&clone.username),
                    esc(&clone.username)
                ),
                cancel_kb(),
            )
            .await?;
            return Ok(());
        }
    };
    let channel_id = chat["id"].as_i64().unwrap_or(0);
    let title = chat["title"].as_str().unwrap_or("Channel").to_string();

    let member = clone_bot
        .call(
            "getChatMember",
            json!({ "chat_id": channel_id, "user_id": clone.bot_id }),
        )
        .await;
    let is_admin = member
        .as_ref()
        .map(|m| matches!(m["status"].as_str(), Some("administrator" | "creator")))
        .unwrap_or(false);
    if !is_admin {
        bot.send(
            chat_id,
            &format!(
                "⚠️ @{} is not an admin in <b>{}</b>.\nMake it an admin, then send\nthe channel again.",
                esc(&clone.username),
                esc(&title)
            ),
            cancel_kb(),
        )
        .await?;
        return Ok(());
    }

    let link = match chat["username"].as_str() {
        Some(u) if !u.is_empty() => format!("https://t.me/{u}"),
        _ => chat["invite_link"].as_str().unwrap_or_default().to_string(),
    };
    let existing = app.db.list_fsubs(clone_id).await;
    if existing.iter().any(|(cid, _, _, _)| *cid == channel_id) {
        bot.send(
            chat_id,
            &format!(
                "⚠️ <b>{}</b> is already in the\nforce sub list of @{}.",
                esc(&title),
                esc(&clone.username)
            ),
            cancel_kb(),
        )
        .await?;
        return Ok(());
    }
    if existing.len() >= 10 {
        app.db.clear_awaiting_action(user_id).await;
        bot.send(
            chat_id,
            "⚠️ Limit reached: 10 force sub\nchannels maximum. Remove one first.",
            Some(kb(vec![vec![cb(
                "Force sub",
                &format!("fsub:view:{clone_id}"),
            )]])),
        )
        .await?;
        return Ok(());
    }
    app.db
        .add_fsub(clone_id, channel_id, &title, &link, "join")
        .await;
    app.db.clear_awaiting_action(user_id).await;
    bot.send(
        chat_id,
        &format!(
            "✅ <b>{}</b> ({}/10)\n\n@{} visitors must now join\n<b>{}</b> before opening file links.\n\nMode: Direct join. Change it to\nRequest to join from the Force sub\nscreen if you want.",
            sc("Force sub added"),
            existing.len() + 1,
            esc(&clone.username),
            esc(&title)
        ),
        Some(kb(vec![vec![cb(
            "Force sub",
            &format!("fsub:view:{clone_id}"),
        )]])),
    )
    .await?;
    Ok(())
}

async fn deliver_link(
    app: &Arc<App>,
    bot: &Bot,
    clone_id: i64,
    chat_id: i64,
    code: &str,
) -> Result<()> {
    // Force-sub gate: visitor must satisfy every channel (up to 10).
    // In a private chat chat_id == user_id; the clone owner always passes.
    // Request mode passes as soon as a join request was sent.
    let channels = app.db.list_fsubs(clone_id).await;
    if !channels.is_empty() {
        let owner_id = app
            .db
            .clone_by_id(clone_id)
            .await
            .map(|c| c.owner_id)
            .unwrap_or(0);
        if chat_id != owner_id {
            let mut missing: Vec<&(i64, String, String, String)> = Vec::new();
            for ch in &channels {
                let (channel_id, _title, _link, mode) = ch;
                if mode == "request"
                    && app
                        .db
                        .has_join_request(clone_id, *channel_id, chat_id)
                        .await
                {
                    continue;
                }
                match is_channel_member(bot, *channel_id, chat_id).await {
                    Some(true) => {}
                    Some(false) => missing.push(ch),
                    None => {} // fail open per channel
                }
            }
            if !missing.is_empty() {
                let mut rows: Vec<Vec<Value>> = Vec::new();
                let mut names = String::new();
                for (_channel_id, title, link, _mode) in &missing {
                    names.push_str(&format!("\n• <b>{}</b>", esc(title)));
                    if !link.is_empty() {
                        rows.push(vec![url_btn(&format!("Join {title}"), link)]);
                    }
                }
                rows.push(vec![cb("Try again", &format!("fsub:retry:{code}"))]);
                bot.send(
                    chat_id,
                    &format!(
                        "<b>{}</b>\n\nJoin these channels first:{}\n\nThen tap Try again to get your files.",
                        sc("Join required"),
                        names
                    ),
                    Some(kb(rows)),
                )
                .await?;
                return Ok(());
            }
        }
    }
    match app.db.link_items(code, clone_id).await {
        Some(items) if !items.is_empty() => {
            let settings = app.db.get_clone_settings(clone_id).await;
            for item in &items {
                match bot.send_stored(chat_id, item, settings.no_forward).await {
                    Ok(Some(message_id)) if settings.auto_delete_enabled => {
                        app.db
                            .add_pending_delete(
                                clone_id,
                                chat_id,
                                message_id,
                                now_epoch() + settings.auto_delete_minutes * 60,
                            )
                            .await;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("[@{}] stored send failed: {e:#}", bot.username);
                    }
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
    app.db.clear_awaiting(user_id).await;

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

    app.log_main(format!(
        "🤖 <b>New clone created</b>\nClone: @{} ({})\nOwner ID: <code>{}</code>",
        esc(&row.username),
        esc(&row.name),
        user_id
    ));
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

    // Main bot always force-subs @Purohit_Bots (owner exempt).
    if kind == BotKind::Main
        && data != "main:retry"
        && !main_gate_passes(app, bot, user_id).await
    {
        bot.answer(callback_id, Some("Join @Purohit_Bots first."), true).await;
        let (text, keyboard) = main_gate_screen();
        bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
        return Ok(());
    }

    if data == "settings" {
        if let BotKind::Clone { owner_id, .. } = kind {
            if user_id != owner_id {
                bot.answer(callback_id, Some("Only the clone owner can change settings."), true)
                    .await;
                return Ok(());
            }
        }
    }

    match data.as_str() {
        "cstats" => {
            match kind {
                BotKind::Clone { clone_id, owner_id } => {
                    if user_id != owner_id {
                        bot.answer(
                            callback_id,
                            Some("Only the clone owner can see stats."),
                            true,
                        )
                        .await;
                    } else {
                        let (users, links, items) = app.db.clone_stats(clone_id).await;
                        bot.answer(
                            callback_id,
                            Some(&format!(
                                "@{}\nUsers: {users}\nLinks: {links}\nFiles: {items}",
                                bot.username
                            )),
                            true,
                        )
                        .await;
                    }
                }
                BotKind::Main => {
                    bot.answer(callback_id, Some("Stats are for the bot owner only."), true)
                        .await;
                }
            }
        }
        _ if data.starts_with("cset:") => {
            let (clone_id, owner_id) = match kind {
                BotKind::Clone { clone_id, owner_id } => (clone_id, owner_id),
                BotKind::Main => {
                    bot.answer(callback_id, Some("Open your clone bot for these settings."), true)
                        .await;
                    return Ok(());
                }
            };
            if user_id != owner_id {
                bot.answer(callback_id, Some("Only the clone owner can change settings."), true)
                    .await;
                return Ok(());
            }
            bot.answer(callback_id, None, false).await;
            let mut settings = app.db.get_clone_settings(clone_id).await;
            let (text, keyboard) = match data.as_str() {
                "cset:home" => {
                    app.db.clear_awaiting_action(user_id).await;
                    app.clone_settings_screen(&settings)
                }
                "cset:mode" => app.clone_mode_screen(&settings),
                "cset:mode:toggle" => {
                    settings.mode = if settings.mode == "public" {
                        "private".into()
                    } else {
                        "public".into()
                    };
                    app.db.put_clone_settings(clone_id, &settings).await;
                    app.clone_mode_screen(&settings)
                }
                "cset:active" => app.clone_active_screen(&settings),
                "cset:active:toggle" => {
                    settings.active = !settings.active;
                    app.db.put_clone_settings(clone_id, &settings).await;
                    app.clone_active_screen(&settings)
                }
                "cset:autodel" => {
                    app.db.clear_awaiting_action(user_id).await;
                    app.clone_autodel_screen(&settings)
                }
                "cset:autodel:toggle" => {
                    settings.auto_delete_enabled = !settings.auto_delete_enabled;
                    app.db.put_clone_settings(clone_id, &settings).await;
                    app.clone_autodel_screen(&settings)
                }
                "cset:autodel:time" => {
                    app.db
                        .set_awaiting_action(user_id, "cset_autodel_time", clone_id)
                        .await;
                    (
                        format!(
                            "<b><u>Auto Delete</u></b>\n\n<i>Send the auto delete time in minutes as a number (1 to 10080). Current: {} minutes.</i>",
                            settings.auto_delete_minutes
                        ),
                        kb(vec![vec![cb("❮ Back", "cset:autodel")]]),
                    )
                }
                "cset:noforward" => app.clone_noforward_screen(&settings),
                "cset:noforward:toggle" => {
                    settings.no_forward = !settings.no_forward;
                    app.db.put_clone_settings(clone_id, &settings).await;
                    app.clone_noforward_screen(&settings)
                }
                _ => app.clone_settings_screen(&settings),
            };
            bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
        }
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
                "settings" => match kind {
                    BotKind::Main => app.settings_screen(),
                    BotKind::Clone { clone_id, owner_id } => {
                        if user_id == owner_id {
                            let settings = app.db.get_clone_settings(clone_id).await;
                            app.clone_settings_screen(&settings)
                        } else {
                            app.help_screen(kind)
                        }
                    }
                },
                "clone:list" => app.manage_clones_screen(user_id).await,
                "clone:new" => {
                    app.db.set_awaiting(user_id).await;
                    app.create_clone_screen()
                }
                "flow:cancel" => {
                    app.db.clear_awaiting(user_id).await;
                    app.db.clear_awaiting_action(user_id).await;
                    app.home_screen(user, kind, &main_username)
                }
                _ => app.home_screen(user, kind, &main_username),
            };
            bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
        }
        _ if data.starts_with("clone:view:") => {
            bot.answer(callback_id, None, false).await;
            if let Some(clone) = owned_clone(app, &data, user_id).await {
                let (text, keyboard) = app.customize_clone_screen(&clone).await;
                bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
            }
        }
        _ if data.starts_with("clone:stats:") => {
            match owned_clone(app, &data, user_id).await {
                Some(clone) => {
                    let (users, links, items) = app.db.clone_stats(clone.id).await;
                    bot.answer(
                        callback_id,
                        Some(&format!(
                            "@{}\nUsers: {users}\nLinks: {links}\nFiles: {items}",
                            clone.username
                        )),
                        true,
                    )
                    .await;
                }
                None => bot.answer(callback_id, Some("Clone not found."), true).await,
            }
        }
        _ if data.starts_with("clone:toggle_active:") => {
            match owned_clone(app, &data, user_id).await {
                Some(clone) => {
                    let mut settings = app.db.get_clone_settings(clone.id).await;
                    settings.active = !settings.active;
                    app.db.put_clone_settings(clone.id, &settings).await;
                    bot.answer(
                        callback_id,
                        Some(if settings.active {
                            "Clone activated ✅"
                        } else {
                            "Clone deactivated ❌"
                        }),
                        false,
                    )
                    .await;
                    let (text, keyboard) = app.customize_clone_screen(&clone).await;
                    bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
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
                app.log_main(format!(
                    "🗑 <b>Clone deleted</b>\nClone: @{}\nOwner ID: <code>{}</code>",
                    esc(&clone.username),
                    user_id
                ));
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
        _ if data.starts_with("fsub:retry:") => {
            bot.answer(callback_id, None, false).await;
            if let BotKind::Clone { clone_id, .. } = kind {
                let code = data.trim_start_matches("fsub:retry:").to_string();
                deliver_link(app, bot, clone_id, chat_id, &code).await?;
            }
        }
        _ if data.starts_with("fsub:view:") => {
            bot.answer(callback_id, None, false).await;
            if kind == BotKind::Main {
                if let Some(clone) = owned_clone(app, &data, user_id).await {
                    let (text, keyboard) = app.fsub_screen(&clone).await;
                    bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                }
            }
        }
        _ if data.starts_with("fsub:add:") => {
            bot.answer(callback_id, None, false).await;
            if kind == BotKind::Main {
                if let Some(clone) = owned_clone(app, &data, user_id).await {
                    if app.db.list_fsubs(clone.id).await.len() >= 10 {
                        let (text, keyboard) = app.fsub_screen(&clone).await;
                        bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                        return Ok(());
                    }
                    app.db
                        .set_awaiting_action(user_id, "fsub_add", clone.id)
                        .await;
                    let text = format!(
                        "<b>{}</b>\n\n1. Make @{} an admin in your channel\n2. Forward any message from that\nchannel here — or send its\n@username / -100… id",
                        sc("Add force sub channel"),
                        esc(&clone.username)
                    );
                    bot.edit(
                        chat_id,
                        message_id,
                        &text,
                        Some(kb(vec![vec![cb("Cancel", "flow:cancel")]])),
                    )
                    .await?;
                }
            }
        }
        "main:retry" => {
            if kind == BotKind::Main {
                if main_gate_passes(app, bot, user_id).await {
                    bot.answer(callback_id, Some("Welcome ✅"), false).await;
                    let main_username = app.main_username.lock().await.clone();
                    let (text, keyboard) = app.home_screen(user, kind, &main_username);
                    bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                } else {
                    bot.answer(callback_id, Some("Join the channel first."), true).await;
                }
            } else {
                bot.answer(callback_id, None, false).await;
            }
        }
        _ if data.starts_with("fsub:chan:") => {
            bot.answer(callback_id, None, false).await;
            if kind == BotKind::Main {
                if let Some((clone, channel_id)) =
                    owned_fsub_channel(app, &data, user_id).await
                {
                    if let Some((text, keyboard)) =
                        app.fsub_channel_screen(&clone, channel_id).await
                    {
                        bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                    }
                }
            }
        }
        _ if data.starts_with("fsub:mode:") => {
            bot.answer(callback_id, None, false).await;
            if kind == BotKind::Main {
                if let Some((clone, channel_id)) =
                    owned_fsub_channel(app, &data, user_id).await
                {
                    let channels = app.db.list_fsubs(clone.id).await;
                    if let Some((_, _, _, mode)) =
                        channels.iter().find(|(cid, _, _, _)| *cid == channel_id)
                    {
                        let new_mode = if mode == "request" { "join" } else { "request" };
                        app.db.set_fsub_mode(clone.id, channel_id, new_mode).await;
                    }
                    if let Some((text, keyboard)) =
                        app.fsub_channel_screen(&clone, channel_id).await
                    {
                        bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                    }
                }
            }
        }
        _ if data.starts_with("fsub:remove:") => {
            bot.answer(callback_id, None, false).await;
            if kind == BotKind::Main {
                if let Some((clone, channel_id)) =
                    owned_fsub_channel(app, &data, user_id).await
                {
                    app.db.remove_fsub(clone.id, channel_id).await;
                    let (text, keyboard) = app.fsub_screen(&clone).await;
                    bot.edit(chat_id, message_id, &text, Some(keyboard)).await?;
                }
            }
        }
        "batch:cancel" => {
            if let BotKind::Clone { clone_id, owner_id } = kind {
                let settings = app.db.get_clone_settings(clone_id).await;
                if user_id == owner_id || settings.mode == "public" {
                    app.db.batch_delete(clone_id, user_id).await;
                    bot.answer(callback_id, Some("Cancelled."), false).await;
                    bot.edit(chat_id, message_id, "❌ Batch cancelled.", None).await?;
                } else {
                    bot.answer(callback_id, Some("This clone is in Private mode."), true)
                        .await;
                }
            } else {
                bot.answer(callback_id, Some("Use /batch inside your clone bot."), true)
                    .await;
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

/// Resolve `fsub:<action>:<clone_id>:<channel_id>` with ownership check.
async fn owned_fsub_channel(
    app: &Arc<App>,
    data: &str,
    user_id: i64,
) -> Option<(CloneRow, i64)> {
    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 4 {
        return None;
    }
    let clone_id: i64 = parts[2].parse().ok()?;
    let channel_id: i64 = parts[3].parse().ok()?;
    let clone = app.db.clone_by_id(clone_id).await?;
    (clone.owner_id == user_id).then_some((clone, channel_id))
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
    let settings = app.db.get_clone_settings(clone_id).await;
    if user_id != owner_id && settings.mode != "public" {
        bot.answer(callback_id, Some("This clone is in Private mode."), true).await;
        return Ok(());
    }
    match data {
        "genlink:pause" | "genlink:resume" => {
            let paused = data == "genlink:pause";
            match app.db.genlink_get(clone_id, user_id).await {
                Some(mut session) => {
                    session.paused = paused;
                    session.expires_at = now_epoch() + GENLINK_TTL_SECS;
                    let count = session.items.len();
                    app.db.genlink_put(clone_id, user_id, &session).await;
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
            app.db.genlink_delete(clone_id, user_id).await;
            bot.answer(callback_id, Some("Cancelled."), false).await;
            bot.edit(chat_id, message_id, "❌ Storing cancelled.", None).await?;
        }
        "genlink:generate" => {
            let session = app.db.genlink_get(clone_id, user_id).await;
            match session {
                Some(s) if !s.items.is_empty() => {
                    app.db.genlink_delete(clone_id, user_id).await;
                    // Random code (never a raw file_id), retry on collision.
                    let Some(code) =
                        save_link_retry(app, clone_id, user_id, &s.items).await
                    else {
                        bot.answer(
                            callback_id,
                            Some("The link could not be saved. Try again."),
                            true,
                        )
                        .await;
                        return Ok(());
                    };
                    let link = format!("https://t.me/{}?start={code}", bot.username);
                    let share = share_url(&link);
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

/// Deletes delivered messages whose auto-delete time has come.
/// Schedule lives in the DB, so restarts never lose a pending delete.
async fn auto_delete_worker(app: Arc<App>) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        for (clone_id, chat_id, message_id) in app.db.due_pending_deletes(now_epoch()).await {
            if let Some(clone) = app.db.clone_by_id(clone_id).await {
                if let Ok(token) = decrypt_token(&app.config.encryption_key, &clone.token_enc) {
                    let bot = Bot::new(token, app.http.clone());
                    let _ = bot
                        .call(
                            "deleteMessage",
                            json!({ "chat_id": chat_id, "message_id": message_id }),
                        )
                        .await;
                }
            }
            app.db
                .remove_pending_delete(clone_id, chat_id, message_id)
                .await;
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let db = Db::open(&config).await?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(64)
        .build()?;

    let (supervisor_tx, supervisor_rx) = mpsc::channel::<CloneCmd>(1024);
    let app = Arc::new(App {
        config,
        db,
        http: http.clone(),
        main_username: Mutex::new(String::new()),
        supervisor_tx,
        update_semaphore: Arc::new(Semaphore::new(512)),
        clone_cache: RwLock::new(HashMap::new()),
        seen_users: Mutex::new(HashSet::new()),
        seen_clone_users: Mutex::new(HashSet::new()),
        main_fsub_channel: Mutex::new(None),
    });
    tokio::spawn(supervisor(app.clone(), supervisor_rx));
    tokio::spawn(auto_delete_worker(app.clone()));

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
        .set_commands(
            &[
                ("start", "Start the bot"),
                ("settings", "Your settings"),
                ("help", "Help"),
            ],
            Some(app.config.owner_id),
        )
        .await;

    // Bring every saved clone back online.
    let clones = app.db.all_active_clones().await;
    println!("starting {} saved clone(s)", clones.len());
    for row in &clones {
        if let Err(e) = spawn_clone(&app, row).await {
            eprintln!("clone @{} could not start: {e:#}", row.username);
        }
    }

    if let Some(base) = &app.config.webhook_base_url {
        println!("mode: webhook ({base})");
        set_webhook_retry(
            &main_bot,
            format!("{base}/webhook/main"),
            webhook_secret(&app, "main"),
            100,
        )
        .await
        .context("main bot setWebhook failed")?;
        webhook_server(app, main_bot).await
    } else {
        println!("mode: polling (set WEBHOOK_BASE_URL for thousands of clones)");
        poll(app, main_bot, BotKind::Main).await;
        Ok(())
    }
}
