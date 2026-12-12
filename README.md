# BotNex FileStore Bot — Telegram File Store Bot in Rust

![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue)
![Rust](https://img.shields.io/badge/built%20with-Rust-orange)
![Telegram Bot](https://img.shields.io/badge/Telegram-Bot-2CA5E0)

Open-source **Telegram File Store bot** written in **Rust**, by Purohit_Bots.
Create your own file store clone bot from a BotFather token — no coding
needed. Store files, generate shareable `/genlink` and `/batch` links, and
protect them with **force-sub** (up to 10 channels, Join and Request to
Join modes). Webhook mode with MongoDB or SQLite scales to thousands of
users and thousands of clones from a single binary.

The main bot is only a **Clone Manager**; the file store lives in your clone.

**Keywords:** telegram file store bot, file store bot, clone bot, genlink,
batch link, force sub bot, request to join, telegram file sharing bot,
rust telegram bot, open source telegram bot.

## Try the live bot

🤖 **[@Files_Store_botbot](https://t.me/Files_Store_botbot)** — the official live bot.
Open it and create your own clone in seconds.

📢 Updates: [@Purohit_Bots](https://t.me/Purohit_Bots)

## How it works

1. Open the main bot and tap **Create my own clone**.
2. Create a bot in [@BotFather](https://t.me/BotFather) and send its token to the main bot.
3. Your clone goes live instantly. Open it and send `/genlink`.
4. Send the files/messages you want to store, tap **Generate link**.
5. Anyone opening your link receives the stored files.

Clone tokens are stored encrypted (AES-256-GCM). Links use random codes,
never raw `file_id`s.

## v0.1 (core)

- Main bot: create / list / restart / delete clones, owner stats
- Clone bot: `/genlink` storing (text, photo, video, document, audio,
  voice, animation, sticker, video note), shareable links
- One binary, SQLite database, polling mode — zero external services

## Scale mode (thousands of users / clones)

The same binary scales up with two env switches:

- **MongoDB**: set `MONGODB_URI` (and optionally `MONGODB_DB`). Main bot
  and all clones share one database; indexes keep clone/link lookups fast.
  Without it, SQLite is used (zero setup for small self-hosts).
- **Webhooks**: set `WEBHOOK_BASE_URL` to a public HTTPS URL routed to
  `WEBHOOK_PORT` (TLS via Caddy/Nginx reverse proxy). Every clone gets its
  own webhook path on one shared server — no per-clone long polling, which
  is what makes thousands of clones practical.

Also built in: multi-threaded runtime, concurrent update handling (bounded
at 512 in flight), database-backed `/genlink` sessions (restart-safe,
multi-instance safe), flood-wait (`retry_after`) handling, and a clone
cache for webhook routing. Run multiple instances behind a load balancer
with MongoDB + webhooks for horizontal scale.

## Batch links

Clone owners can run `/batch`, forward the first and last message from
their channel, and get one shareable link for the whole range (up to 200
messages). Files are delivered in order, behind the same force-sub gate.

## Clone settings

Clone owners get `/settings` inside their own clone bot: **Mode**
(Public — anyone can generate links, or Private — owner only),
**Auto Delete** (delivered files delete themselves after a set time,
30 minutes by default), **No Forward** (protect content on delivery),
and **Deactivate/Activate** without deleting data. Clone stats are in
the clone's Help screen, visible to the owner only.

## Force Sub

Every clone can force-sub up to **10 channels**. Each channel has its own
mode — **Join** or **Request to Join** (in request mode, sending the join
request is enough to get the files). Users see a Join button for every
channel they have not joined yet, plus Try Again. The main bot itself
always force-subs its update channel.

Coming later, one at a time: access token, special/universal links,
`/batch`, broadcast, moderators, custom caption/button, link shortener.

## Run it yourself

```bash
cp .env.example .env   # fill BOT_TOKEN, OWNER_ID, ENCRYPTION_KEY
cargo run --release
```

Generate the encryption key with `openssl rand -base64 32` and keep it
safe: changing it makes saved clones unreadable.

Docker:

```bash
docker build -t botnex-filestore-bot .
docker run --env-file .env -v filestore-data:/app/data botnex-filestore-bot
```

## Docs

- [`DESIGN.md`](DESIGN.md) — architecture and scope
- [`SCREENS.md`](SCREENS.md) — every bot screen (message text + buttons)

## License

[AGPL-3.0](LICENSE) © Sohan Rajpurohit. If you run a modified version of
this bot as a service, you must make your source code available under the
same license.
