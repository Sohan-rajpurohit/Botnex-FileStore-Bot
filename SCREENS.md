# Bot Screens — v0.1

Designed with the telegram-bot-ui skill: message text + inline buttons only.

MVP = core only. Panels marked (later) are in the layout plan but ship
in later versions.

Font: small-caps Unicode (ꜰɪʟᴇ sᴛᴏʀᴇ ʙᴏᴛ style) for bot name and headings. Body text stays
normal for readability. Sohan's order 2026-12-11: "Font bhi same rakhna".

Reference style (Sohan's screenshots 2026-12-11, "Ese bana"): Start/Help use
`<blockquote>` sections with italic body text; About uses ✨ ABOUT ME with
☆ rows and linked small-caps values (BotNex branding, not the reference
bot's). All buttons are CAPS labels with green (`success`) style, Delete
stays red (`danger`).

## Main bot (Clone Manager — no file store here)

### 1. /start
```
Hello {mention} ✨

I am a permanent File Store bot. Create your own clone bot and
store files with shareable links — no coding needed.

To know more, click the Help button.
```
Buttons:
- [HELP] [ABOUT]
- [CREATE MY OWN CLONE]        (full width, primary)
- [📟 UPDATE CHANNEL]          (full width, url)

### 2. HELP
```
Help

Commands:
 /start — start the bot
 /genlink — store single or multiple messages (moderators only)
 /batch — store multiple messages from a channel (moderators only)
 /settings — your settings

Moderator commands:
 /special_link — store multiple messages in an editable link (later)
 /universal_link — link that works on all your clones (later)
 /broadcast — broadcast a message (later)
 /ban, /unban — ban or unban a user (later)
```
Buttons: [SETTINGS] [STATS] / [BACK] (both bots)
(Main STATS = total users, main owner only; clone STATS =
this clone's users/links/files, clone owner only)

### 3. ABOUT
```
About

Bot: BotNex File Store
Owner: BotNex
Updates: @botnex_official
Version: 0.1.0
```
Buttons: [BACK]

### 4. CREATE MY OWN CLONE
```
Create your clone

1. Open @BotFather and create a new bot
2. Copy the token BotFather gives you
3. Send the token here

That is all — your clone goes live instantly.
🔒 Your token is stored encrypted.
```
Buttons: [Open @BotFather] (url) / [CANCEL]
Nothing else is asked at creation — no storage channel, no database.

### 5. Clone created
```
✅ Your clone is live

@YourFileStoreBot is ready.
Open it and use /genlink to store your first files.
```
Buttons: [🚀 Open @YourFileStoreBot] (url) / [MY CLONE BOT]

### 6. Token errors
Invalid: "⚠️ That token did not work. Copy the full token from
@BotFather and send it again." Buttons: [CANCEL]
Duplicate: "⚠️ @YourFileStoreBot is already a clone here. Send a
token for a different bot." Buttons: [MY CLONE BOT] [CANCEL]

### 7. SETTINGS — main bot (/settings or HELP → SETTINGS)
Clone bot /settings is different: see §17 (only Mode,
Auto Delete, No Forward, Deactivate/Activate).
Full-width rows, Layout:
- [MY CLONE BOT 🤖]
- [LINK SHORTENER 📎]      (later)
- [CUSTOM CAPTION 🖌]      (later)
- [CUSTOM BUTTON ❇️]       (later)
- [PROTECT CONTENT ☂️]     (later)
- [BACK]
(No Google Backup in v0.1.)

### 8. MY CLONE BOT → Manage Clones
```
Manage Clones

Tap a clone to customize it, or add a new one.
```
Buttons:
- [@YourFileStoreBot]   (one row per clone)
- [✚ Add Clone]
- [BACK]

### 9. Customize Clone (tap a clone)
Grid layout; v0.1 ships the marked ones, rest come later:
- [START MSG] (later) [FORCE SUB]    (live)
- [MODERATORS] [AUTO DELETE]         (later)
- [NO FORWARD] [ACCESS TOKEN]        (later)
- [MODE] (later) [DEACTIVATE|ACTIVATE] (live toggle)
- [RESTART] [STATS]                  (v0.1)
- [DELETE]                           (v0.1, confirm Yes Sure | No)
- [BACK]

## Clone bot (file store lives here)

### 10. /start (everyone)
Same greeting style as the manager:
```
Hello {mention} ✨

I am a permanent File Store bot.
To know more, click the Help button.
```
Buttons:
- [HELP] [ABOUT]
- [CREATE MY OWN CLONE]   (url → main bot)
- [📟 UPDATE CHANNEL]     (url)

Clone ABOUT shows: bot name / Clone Of: main bot / owner /
updates / support / version.

### 11. /genlink (owner/moderators only)
```
Send me the messages you want to store.
```
Each message sent/forwarded updates the counter:
```
Stored Messages: 2
```
Buttons: [GENERATE LINK] / [CANCEL] [PAUSE]
Session expires after 5 minutes.

### 12. Link generated
```
Here is your link:
https://t.me/YourFileStoreBot?start=<code>
```
Buttons: [➦ SHARE URL]
(Code is our own random code, not a raw file_id — retrieval must
always work.)

### 13. Visitor opens link
Bot sends the stored file(s) directly. No extra buttons in v0.1.

### 13a. Force sub (clone owner, main bot → Customize → Force sub)
Up to 10 channels per clone. List shows count (x/10) and one button
per channel (title, "(request)" suffix in request mode).
Buttons: [channel…], [ADD CHANNEL] (hidden at 10), [BACK]
Channel screen: title, id, mode; [TOGGLE MODE], [REMOVE] (danger), [BACK]
Modes: Direct join = user must be a member. Request to join = sending
a join request passes immediately, no approval wait (bot records
chat_join_request updates; clone must be admin in the channel).
Add flow: make the clone bot admin in the channel, then forward a
message from it to the main bot or send @username / -100… id.
Clone must be admin or the channel is rejected. Duplicates rejected.

### 13b. Force sub gate (visitor, clone bot)
If channels are set and the visitor has not satisfied all of them
(owner exempt):
```
Join required

Join these channels first:
• {channel title}
...

Then tap Try again to get your files.
```
Buttons: [JOIN {title}] (url, per missing channel) / [TRY AGAIN]
(fsub:retry:<code>)

### 13c. Main bot force sub (everyone except owner)
Main bot always requires membership of @Purohit_Bots. Non-members get
the join screen on any message/button: [JOIN @PUROHIT_BOTS] (url) /
[TRY AGAIN] (main:retry). A sent join request also passes. If the bot
cannot check membership it fails open.

### 14. Invalid link
```
⚠️ This link is not valid. Ask the person who shared it for a fresh link.
```

### 15. Bare file sent to clone
Ignored silently, Storing happens only
through /genlink and /batch.

### 16. /batch (clone owner; anyone in Public mode)
```
Batch link

Forward the FIRST message of the
batch from your channel, then forward
the LAST message.

This bot must be an admin in
that channel. Up to 200 messages.
```
Buttons: [CANCEL] (batch:cancel; /cancel also aborts)
First forward pins channel + start id, bot asks for the LAST
message from the same channel. Non-forwarded / wrong-channel /
earlier messages get a hint and the session keeps waiting.
Range over 200 messages: error, session aborted.
Collection: each message in range is forwarded to the owner,
payload extracted, copy deleted; deleted/unsupported messages
are skipped and counted. Result edits the progress message:
```
✅ Stored {n} message(s).
Skipped: {k} (deleted or unsupported)

Here is your link:
https://t.me/YourFileStoreBot?start=<code>
```
Buttons: [➦ SHARE URL]
Session expires after 5 minutes (refreshed after the first
forward). In Private mode (default) only the owner can use
/genlink and /batch; in Public mode any user can. Main bot
/batch replies files are stored in clones. Force sub gate
applies on delivery like any other link.

### 17. Clone settings (clone bot, owner only)
Clone Help shows [SETTINGS] [STATS] like the main bot. Clone
Stats is a popup with this clone's users/links/files, owner
only (others: "Only the clone owner can see stats.").
Clone /settings has ONLY four settings:
[CLONE MODE] [AUTO DELETE] [NO FORWARD] [DEACTIVATE|ACTIVATE]
[❮ BACK]. Each sub-screen: underlined heading, italic
explanation, status line, action button, [❮ BACK].
- Clone Mode: Public (any user can generate links) / Private
  (owner + moderators), "- Current Mode: X",
  [MAKE PRIVATE|MAKE PUBLIC]. Default: Private.
- Auto Delete: delete delivered messages after X minutes
  (default 30, customizable 1-10080 via Set time),
  "- Status: Enabled ✅/Disabled ❌", [ENABLE ✅|DISABLE ❌]
  [SET TIME]. Schedule persisted; background worker deletes.
- No Forward: delivered messages use protect_content,
  "- Status: Enabled ✅/Disabled ❌", [ENABLE ✅|DISABLE ❌].
- Deactivate/Activate: deactivated clone ignores all updates
  except owner /settings + settings callbacks (reactivate)
  and main-bot management. Note text mentions 20-day
  auto-deactivate (not implemented). Main bot Customize also
  has an Activate/Deactivate toggle for the clone.

## Callback data (stable, <=64 bytes)
menu:home, help, about, settings, stats, clone:new, clone:list,
clone:view:<id>, clone:restart:<id>, clone:stats:<id>,
clone:toggle_active:<id>, cstats, cset:home, cset:mode,
cset:mode:toggle, cset:active, cset:active:toggle,
cset:autodel, cset:autodel:toggle, cset:autodel:time,
cset:noforward, cset:noforward:toggle,
clone:del:<id>, clone:del_yes:<id>, flow:cancel, later,
genlink:generate, genlink:cancel, genlink:pause, genlink:resume,
fsub:view:<id>, fsub:add:<id>, fsub:chan:<clone>:<channel>,
fsub:mode:<clone>:<channel>, fsub:remove:<clone>:<channel>,
fsub:retry:<code>, main:retry, batch:cancel
Deep-link payload: file code only.

## Commands (BotFather list)
Main bot: start, settings, help
Clone bot: start, genlink, batch, settings, help
