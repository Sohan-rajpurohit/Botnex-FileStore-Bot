# BotNex FileStore Bot

Open-source Telegram File Store bot written in **Rust**, by BotNex.

Create your own File Store bot from a BotFather token — no coding needed.
The main bot is only a **Clone Manager**; the file store lives in your clone.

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

Coming later, one at a time: Force Sub, access token, special/universal
links, `/batch`, broadcast, moderators, auto-delete, protect content,
custom caption/button, link shortener.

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
