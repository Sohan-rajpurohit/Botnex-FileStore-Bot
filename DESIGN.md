# Botnex FileStore Bot — MVP Design

Open-source Telegram File Store bot written in Rust, by BotNex.
License: AGPL-3.0 (default choice, pending owner confirmation).

## Core idea

Two kinds of bots, one Rust program:

1. **Main bot (Clone Manager)** — has NO file store of its own.
   Its only job: let any user create and manage their own clone bot
   by sending a BotFather token.
2. **Clone bots** — each user's own File Store bot.
   Only clones store files and generate links.

## MVP scope (v0.1)

### Main bot
- `/start` — welcome screen with inline buttons
  - `Create Clone`
  - `My Clones`
  - `How it works`
  - `Help`
- Create Clone flow: ask for BotFather token -> validate with `getMe`
  -> save encrypted -> clone starts instantly, no restart
- My Clones: list own clones with status, open / stop / delete
- Duplicate token and invalid token are rejected with a clear message
- Clone tokens are stored encrypted (AES-256-GCM, key from env)

### Clone bot
- `/start` for the owner: explains how to store a file
- Owner sends any file/message -> bot stores it and replies with a
  shareable link (`https://t.me/<clone>?start=<code>`)
- Anyone opening the link receives the file
- `/genlink` (reply to a file) and basic `/batch` come after v0.1
  core is verified

### Out of scope for v0.1
Force Sub, access token, special/universal links, broadcast,
moderators, auto-delete, protect content, stats. These come in
later versions, one at a time.

## Tech choices

- Rust + Tokio, Telegram Bot API over HTTPS
- Polling mode first (zero setup for self-hosters);
  webhook mode later for many clones
- SQLite for v0.1 (single file, no external database setup);
  MongoDB/Postgres can be added behind the same storage layer
- One binary + `.env` config; Docker image for easy deploy
- No secrets in the repo: `.env.example` only

## Frontend (bot UI) principles

- English button labels, short messages, one job per screen
- Every screen reachable by buttons; commands are a bonus
- Errors say what went wrong and what to do next
- BotNex identity: navy/cyan, clean spacing, minimal emoji
