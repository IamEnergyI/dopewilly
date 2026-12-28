# Deploy to Render (free) + cron-job.org keep-alive

Runs the `dopewilly-2m` strategy (0xdopewilly 2-minute BTC snap-back) as a Render
free web service, kept awake by cron-job.org, with an optional Supabase trade ledger.

> ⚠️ This is real-money trading on an unofficial SDK. Start with `paper`, fund only
> what you can afford to lose, and never commit secrets.

## 1. Push to GitHub

```bash
cd tiny-git
git init
git add .
git commit -m "dopewilly-2m bot"
git remote add origin <YOUR_REPO_URL>
git push -u origin main
```

`.env`, `logs/`, and `target/` are git-ignored — your keys never leave your machine's
`.env` (they go into Render's encrypted env vars instead).

## 2. Render — create the service

1. Render → **New → Web Service** → connect your GitHub repo.
2. **Runtime:** Docker. **Branch:** `main`.
3. Build command: *(blank — the Dockerfile handles it)*.
4. Start command: `tinyxyz-run live --config /app/tiny.toml`
   *(test first with `tinyxyz-run paper --config /app/tiny.toml`)*.
5. Under **Environment**, add the variables listed below.
6. Deploy.

### Environment variables (values are your own — see `.env.example`)

| Name | Required? |
|---|---|
| `TINY_ADDRESS` | yes |
| `TINY_API_KEY` | yes |
| `TINY_SECRET` | yes |
| `TINY_SIGNER_KEY` | yes (live) |
| `TINY_WALLET` | yes (live) |
| `TELEGRAM_BOT_TOKEN` | optional (status bot) |
| `TELEGRAM_CHAT_ID` | optional (status bot) |
| `TELEGRAM_HEARTBEAT_MIN` | optional (default `30`) |
| `SUPABASE_URL` | optional (fast-resume after restart) |
| `SUPABASE_KEY` | optional (fast-resume after restart) |
| `RUST_LOG` | optional (`info`) |
| `PORT` | Render sets this automatically — do NOT add |

## Telegram status bot (optional)

With `TELEGRAM_BOT_TOKEN` + `TELEGRAM_CHAT_ID` set, the engine starts **paused** and waits
for you to activate it. The bot DMs you:
- ⏸ on startup (standby — send `/run` to start)
- ✅ "alive" every `TELEGRAM_HEARTBEAT_MIN` minutes (default 30)
- ⛔ on graceful stop / error

### Telegram commands (owner-only — only `TELEGRAM_CHAT_ID` is honored)

| Command | Action |
|---|---|
| `/run` | Resume trading (activate the bot) |
| `/stop` | Pause trading (no new entries; existing positions keep their stop-losses) |
| `/status` (or `/ping`) | Report state: running/paused, W-L, PnL, open positions |

If the ✅ heartbeats stop arriving, the bot is dead. Create a bot with
[@BotFather](https://t.me/BotFather), message it once, and get your chat id
(from a prior bot it's usually your Telegram user id).

## 3. cron-job.org — keep it awake

Render free web services sleep after ~15 min idle. Add a job that GETs your service
URL (`https://<your-service>.onrender.com/`) every **10 minutes**. The bot serves
`GET /` as its health check, so this keeps it from spinning down.

## 4. Supabase (optional — fast-resume after a brief restart)

The bot "learns first" (warms up over 16 consecutive windows) before betting. To skip
that after a *brief* restart (< 15 min offline), it stores a `last_seen` timestamp in
Supabase and, on startup, backfills the last 15 settled strikes from Tiny's API.

Create the tables in the Supabase **SQL Editor**:

```sql
create table if not exists bot_state (
  key text primary key,
  value text not null,
  updated_at timestamptz default now()
);

-- Persistent trade ledger: every signal/fill/settlement/stop is appended here.
create table if not exists trades (
  id bigint generated always as identity primary key,
  ts_ms bigint not null,
  kind text not null,        -- signal | event | risk_halt
  data jsonb not null,       -- full record (for backtesting)
  created_at timestamptz default now()
);
create index if not exists trades_ts_idx on trades (ts_ms desc);
create index if not exists trades_kind_idx on trades (kind);
```

The bot writes a `last_seen` timestamp and uploads every journal record to `trades`.

- **Offline < 15 min** → backfills 15 strikes and resumes immediately.
- **Offline ≥ 15 min** (or Supabase unset) → warms up fresh (learns first).
