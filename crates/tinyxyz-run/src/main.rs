//! Zero-code multi-asset CLI runner, replayer, parameter sweeper, and journal analyzer
//! powered by `tinyxyz-engine`.
//!
//! Zero `Mutex`, zero `unsafe`.

#![forbid(unsafe_code)]
#![deny(dead_code, unused_imports, unused_variables, unused_mut)]

use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use tinyxyz::units::{cents_to_ppm, dollars_to_micro, micro_to_dollars, ppm_to_cents};
use tinyxyz_engine::catalog::{parse_rfc3339_utc_ms, MarketFilter};
use tinyxyz_engine::engine::{Engine, EngineConfig, EngineHandle};
use tinyxyz_engine::env_config::EnvConfig;
use tinyxyz_engine::feeds::{CompositeSpotFeed, MarketSignalFeed, probe_pyth_entitlement};
use tinyxyz_engine::journal::summarize_jsonl_file;
use tinyxyz_engine::live::TinyLiveVenue;
use tinyxyz_engine::paper::PaperVenue;
use tinyxyz_engine::presets::{
    Dopewilly2m, Dopewilly2mConfig, Favorite15m, Favorite15mConfig, Underdog2m, Underdog2mConfig,
};
use tinyxyz_engine::recorder::load_recorded_ticks;
use tinyxyz_engine::replay::{run_replay, sweep_favorite_15m};
use tinyxyz_engine::risk::RiskConfig;
use tinyxyz_engine::strategy::Strategy;
use tinyxyz_engine::types::AssetId;
use tinyxyz_engine::venue::ExecutionVenue;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Init,
    Doctor,
    Paper,
    Live,
    Replay,
    Sweep,
    Stats,
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    preset: Option<String>,
    assets: Option<Vec<String>>,
    stake_usd: Option<String>,
    min_price_cents: Option<String>,
    max_price_cents: Option<String>,
    stop_bid_cents: Option<String>,
    edge_gate: Option<bool>,
    max_daily_loss_usd: Option<f64>,
    max_open: Option<usize>,
    heartbeat_ms: Option<u32>,
    initial_cash: Option<f64>,
    journal: Option<String>,
    record: Option<String>,
}

const STARTER_TOML: &str = r#"# tinyxyz-run declarative strategy configuration
# Run with: tinyxyz-run paper --config tiny.toml
# Or live:  tinyxyz-run live  --config tiny.toml

preset = "favorite-15m"
assets = ["btc", "eth"]

stake_usd = "2.00"
min_price_cents = "58.0"
max_price_cents = "70.0"
stop_bid_cents = "42.0"
edge_gate = false

max_daily_loss_usd = 4.00
max_open = 2
initial_cash = 20.00

journal = "logs/session.jsonl"
record = "logs/ticks.jsonl"
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Preset {
    Favorite15m,
    Underdog2m,
    Dopewilly2m,
}

struct Cli {
    cmd: Command,
    preset: Preset,
    assets: Vec<AssetId>,
    stake_micro: u64,
    min_price_ppm: u32,
    max_price_ppm: u32,
    stop_bid_ppm: u32,
    no_edge_gate: bool,
    max_daily_loss_usd: f64,
    max_open_positions: usize,
    heartbeat_ms: Option<u32>,
    initial_cash_usd: f64,
    duration_secs: Option<u64>,
    journal_path: Option<PathBuf>,
    record_path: Option<PathBuf>,
    input_path: Option<PathBuf>,
    max_grid: Vec<u32>,
    stop_grid: Vec<u32>,
}

fn print_help() {
    println!(
        "tinyxyz-run — Out-of-the-box lock-free Tiny execution CLI\n\
         \nSUBCOMMANDS:\n\
         \x20 init    Generate a commented starter `tiny.toml` config file\n\
         \x20 doctor  Preflight check: .env, Tiny connectivity/RTT, balance, and Pyth entitlements\n\
         \x20 paper   Run live market feeds with PaperVenue (no real orders)\n\
         \x20 live    Run live trading with TinyLiveVenue (requires TINY_* env vars)\n\
         \x20 replay  Deterministically replay recorded JSONL ticks\n\
         \x20 sweep   Sweep max-price x stop-bid grid over recorded JSONL ticks\n\
         \x20 stats   Print win-rate, avg entry, PnL & max drawdown from a JSONL journal\n\
         \nFLAGS:\n\
         \x20 --config <tiny.toml>                 Load defaults from a TOML config (CLI flags override)\n\
         \x20 --preset <favorite-15m|underdog-2m|dopewilly-2m>  Strategy preset (default: favorite-15m)\n\
         \x20 --assets <csv>                       Assets to trade (default: btc; Tiny lists btc,eth,sol,hype,mon,zec)\n\
         \x20 --stake-usd <usd>                    Stake per entry (default: 2.00)\n\
         \x20 --min-price-cents <c>                Min entry ask (default: 58.0)\n\
         \x20 --max-price-cents <c>                Max entry ask (default: 70.0)\n\
         \x20 --stop-bid-cents <c>                 Active stop-loss bid floor (default: 42.0)\n\
         \x20 --edge-gate                          Enable Black-Scholes edge gate\n\
         \x20 --max-daily-loss-usd <usd>           Wallet-wide daily drawdown halt (default: 4.00)\n\
         \x20 --max-open <n>                       Max concurrent open positions (default: 2)\n\
         \x20 --heartbeat-ms <ms>                  Server-side dead-man's switch window (ms)\n\
         \x20 --initial-cash <usd>                 Paper/replay starting balance (default: 20.00)\n\
         \x20 --duration-secs <secs>               Optional session duration\n\
         \x20 --journal <path.jsonl>               Append-only JSONL execution journal\n\
         \x20 --record <ticks.jsonl>               Record live ticks for offline replay/sweep\n\
         \x20 --input <ticks.jsonl>                Input file for replay/sweep\n\
         \x20 --max-grid <csv>                     Sweep max-price cents grid (default: 66,70,74,80)\n\
         \x20 --stop-grid <csv>                    Sweep stop-bid cents grid (default: 38,42,46)"
    );
}

impl Cli {
    fn parse() -> Result<Self, String> {
        let args: Vec<String> = env::args().skip(1).collect();
        if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
            print_help();
            std::process::exit(0);
        }
        let cmd = match args[0].as_str() {
            "init" => Command::Init,
            "doctor" => Command::Doctor,
            "paper" => Command::Paper,
            "live" => Command::Live,
            "replay" => Command::Replay,
            "sweep" => Command::Sweep,
            "stats" => Command::Stats,
            other => return Err(format!("unknown subcommand: {other} (run --help)")),
        };
        let mut cli = Self {
            cmd,
            preset: Preset::Favorite15m,
            assets: vec![AssetId::Btc],
            stake_micro: 2_000_000,
            min_price_ppm: 580_000,
            max_price_ppm: 700_000,
            stop_bid_ppm: 420_000,
            no_edge_gate: true,
            max_daily_loss_usd: 4.0,
            max_open_positions: 2,
            heartbeat_ms: None,
            initial_cash_usd: 20.0,
            duration_secs: None,
            journal_path: None,
            record_path: None,
            input_path: None,
            max_grid: vec![66, 70, 74, 80],
            stop_grid: vec![38, 42, 46],
        };

        // Pre-scan for `--config <path>` so TOML values act as base defaults overridden by CLI flags.
        let mut scan = 1;
        while scan < args.len() {
            if args[scan] == "--config" {
                let p = args.get(scan + 1).ok_or("--config requires a path")?;
                let raw = fs::read_to_string(p).map_err(|e| format!("read {p}: {e}"))?;
                let fc: FileConfig = toml::from_str(&raw).map_err(|e| format!("parse {p}: {e}"))?;
                cli.apply_file_config(fc)?;
                break;
            }
            scan += 1;
        }

        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                "--config" => {
                    i += 1; // already loaded in pre-scan
                }
                "--preset" => {
                    i += 1;
                    let v = args.get(i).ok_or("--preset requires a value")?;
                    cli.preset = match v.as_str() {
                        "favorite-15m" => Preset::Favorite15m,
                        "underdog-2m" => Preset::Underdog2m,
                        "dopewilly-2m" => Preset::Dopewilly2m,
                        other => return Err(format!("unknown preset: {other}")),
                    };
                }
                "--assets" => {
                    i += 1;
                    let v = args.get(i).ok_or("--assets requires csv (e.g. btc,eth)")?;
                    let parsed: Vec<AssetId> = v
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(AssetId::from_tag)
                        .collect();
                    if parsed.is_empty() {
                        return Err("--assets cannot be empty".to_string());
                    }
                    cli.assets = parsed;
                }
                "--stake-usd" => {
                    i += 1;
                    cli.stake_micro = dollars_to_micro(args.get(i).ok_or("--stake-usd value")?)?;
                }
                "--min-price-cents" => {
                    i += 1;
                    cli.min_price_ppm =
                        cents_to_ppm(args.get(i).ok_or("--min-price-cents value")?)?;
                }
                "--max-price-cents" => {
                    i += 1;
                    cli.max_price_ppm =
                        cents_to_ppm(args.get(i).ok_or("--max-price-cents value")?)?;
                }
                "--stop-bid-cents" => {
                    i += 1;
                    cli.stop_bid_ppm = cents_to_ppm(args.get(i).ok_or("--stop-bid-cents value")?)?;
                }
                "--edge-gate" => cli.no_edge_gate = false,
                "--no-edge-gate" => cli.no_edge_gate = true,
                "--max-daily-loss-usd" => {
                    i += 1;
                    cli.max_daily_loss_usd = args
                        .get(i)
                        .ok_or("--max-daily-loss-usd value")?
                        .parse()
                        .map_err(|_| "bad --max-daily-loss-usd")?;
                }
                "--max-open" => {
                    i += 1;
                    cli.max_open_positions = args
                        .get(i)
                        .ok_or("--max-open value")?
                        .parse()
                        .map_err(|_| "bad --max-open")?;
                }
                "--heartbeat-ms" => {
                    i += 1;
                    cli.heartbeat_ms = Some(
                        args.get(i)
                            .ok_or("--heartbeat-ms value")?
                            .parse()
                            .map_err(|_| "bad --heartbeat-ms")?,
                    );
                }
                "--initial-cash" => {
                    i += 1;
                    cli.initial_cash_usd = args
                        .get(i)
                        .ok_or("--initial-cash value")?
                        .parse()
                        .map_err(|_| "bad --initial-cash")?;
                }
                "--duration-secs" => {
                    i += 1;
                    cli.duration_secs = Some(
                        args.get(i)
                            .ok_or("--duration-secs value")?
                            .parse()
                            .map_err(|_| "bad --duration-secs")?,
                    );
                }
                "--journal" => {
                    i += 1;
                    cli.journal_path = Some(PathBuf::from(args.get(i).ok_or("--journal path")?));
                }
                "--record" => {
                    i += 1;
                    cli.record_path = Some(PathBuf::from(args.get(i).ok_or("--record path")?));
                }
                "--input" => {
                    i += 1;
                    cli.input_path = Some(PathBuf::from(args.get(i).ok_or("--input path")?));
                }
                "--max-grid" => {
                    i += 1;
                    let v = args.get(i).ok_or("--max-grid csv")?;
                    let parsed: Result<Vec<u32>, _> =
                        v.split(',').map(|s| s.trim().parse::<u32>()).collect();
                    let list = parsed.map_err(|_| "bad --max-grid (use e.g. 66,70,74,80)")?;
                    if list.is_empty() {
                        return Err("--max-grid cannot be empty".to_string());
                    }
                    cli.max_grid = list;
                }
                "--stop-grid" => {
                    i += 1;
                    let v = args.get(i).ok_or("--stop-grid csv")?;
                    let parsed: Result<Vec<u32>, _> =
                        v.split(',').map(|s| s.trim().parse::<u32>()).collect();
                    let list = parsed.map_err(|_| "bad --stop-grid (use e.g. 38,42,46)")?;
                    if list.is_empty() {
                        return Err("--stop-grid cannot be empty".to_string());
                    }
                    cli.stop_grid = list;
                }
                other => return Err(format!("unknown flag: {other}")),
            }
            i += 1;
        }
        Ok(cli)
    }

    fn apply_file_config(&mut self, fc: FileConfig) -> Result<(), String> {
        if let Some(p) = fc.preset {
            self.preset = match p.as_str() {
                "favorite-15m" => Preset::Favorite15m,
                "underdog-2m" => Preset::Underdog2m,
                "dopewilly-2m" => Preset::Dopewilly2m,
                other => return Err(format!("unknown preset in config: {other}")),
            };
        }
        if let Some(assets) = fc.assets
            && !assets.is_empty()
        {
            self.assets = assets.iter().map(|s| AssetId::from_tag(s)).collect();
        }
        if let Some(s) = fc.stake_usd {
            self.stake_micro = dollars_to_micro(&s)?;
        }
        if let Some(s) = fc.min_price_cents {
            self.min_price_ppm = cents_to_ppm(&s)?;
        }
        if let Some(s) = fc.max_price_cents {
            self.max_price_ppm = cents_to_ppm(&s)?;
        }
        if let Some(s) = fc.stop_bid_cents {
            self.stop_bid_ppm = cents_to_ppm(&s)?;
        }
        if let Some(eg) = fc.edge_gate {
            self.no_edge_gate = !eg;
        }
        if let Some(d) = fc.max_daily_loss_usd {
            self.max_daily_loss_usd = d;
        }
        if let Some(m) = fc.max_open {
            self.max_open_positions = m;
        }
        if let Some(h) = fc.heartbeat_ms {
            self.heartbeat_ms = Some(h);
        }
        if let Some(c) = fc.initial_cash {
            self.initial_cash_usd = c;
        }
        if let Some(j) = fc.journal {
            self.journal_path = Some(PathBuf::from(j));
        }
        if let Some(r) = fc.record {
            self.record_path = Some(PathBuf::from(r));
        }
        Ok(())
    }

    fn build_strategy(&self) -> Box<dyn Strategy> {
        match self.preset {
            Preset::Favorite15m => Box::new(Favorite15m::new(Favorite15mConfig {
                stake_micro: self.stake_micro,
                min_price_ppm: self.min_price_ppm,
                max_price_ppm: self.max_price_ppm,
                no_edge_gate: self.no_edge_gate,
                stop_bid_ppm: self.stop_bid_ppm,
                ..Default::default()
            })),
            Preset::Underdog2m => Box::new(Underdog2m::new(Underdog2mConfig {
                stake_micro: self.stake_micro,
                min_price_ppm: self.min_price_ppm.min(380_000),
                max_price_ppm: self.max_price_ppm.min(450_000),
                ..Default::default()
            })),
            Preset::Dopewilly2m => Box::new(Dopewilly2m::new(Dopewilly2mConfig {
                stake_micro: self.stake_micro,
                ..Default::default()
            })),
        }
    }

    fn build_filters(&self) -> Vec<MarketFilter> {
        self.assets
            .iter()
            .cloned()
            .map(|a| match self.preset {
                Preset::Favorite15m => MarketFilter::crypto_15m(a),
                Preset::Underdog2m | Preset::Dopewilly2m => MarketFilter::crypto_2m(a),
            })
            .collect()
    }

    fn build_risk(&self) -> RiskConfig {
        RiskConfig {
            max_daily_loss_usd: self.max_daily_loss_usd,
            max_open_positions: self.max_open_positions,
            max_order_stake_micro: self.stake_micro.max(5_000_000),
            cancel_cooldown_ms: 5_000,
        }
    }
}

/// Minimal HTTP health server so Render (and cron-job.org keep-alive pings) can see
/// the service as alive. Binds `$PORT`; a no-op locally when `PORT` is unset.
async fn serve_health(port: u16) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = match TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("health server failed to bind :{port}: {e}");
            return;
        }
    };
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let body = "bot running\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });
    }
}

/// Sends a Telegram message via the Bot API. Best-effort: failures are silent so a
/// dropped Telegram request can never crash or stall the bot.
async fn telegram_send(token: String, chat_id: String, text: String) {
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    let client = reqwest::Client::new();
    let _ = client
        .post(&url)
        .timeout(std::time::Duration::from_secs(10))
        .form(&[("chat_id", chat_id.as_str()), ("text", text.as_str())])
        .send()
        .await;
}

/// Periodic Telegram heartbeat so a glance at the chat shows whether the bot is alive.
async fn telegram_heartbeat(token: String, chat_id: String, label: String, minutes: u64) {
    use tokio::time::Duration;
    let mut interval = tokio::time::interval(Duration::from_secs(minutes.saturating_mul(60)));
    interval.tick().await; // consume the immediate first tick
    loop {
        interval.tick().await;
        telegram_send(token.clone(), chat_id.clone(), format!("✅ alive | {label}")).await;
    }
}

/// Wall-clock Unix time in milliseconds.
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Fetches the last `count` settled 2-minute window opens (strikes) for an asset,
/// oldest first. Used to restore the strategy's rolling history after a restart.
async fn fetch_recent_strikes(
    client: &tinyxyz::client::TinyClient,
    asset: &AssetId,
    count: usize,
) -> Vec<(u64, f64)> {
    use tinyxyz::types::CatalogQuery;
    let mut out: Vec<(u64, f64)> = Vec::new();
    let Ok(page) = client
        .list_markets(&CatalogQuery {
            status: Some("MARKET_STATUS_SETTLED".to_string()),
            tag: Some(asset.tag().to_string()),
            page_size: Some(40),
            ..Default::default()
        })
        .await
    else {
        return out;
    };
    let prefix = format!("{}-2m", asset.tag());
    for m in page.markets {
        let Some(slug) = m.slug else { continue };
        if !slug.starts_with(&prefix) {
            continue;
        }
        let Some(close_ms) = m
            .planned_trading_end
            .as_deref()
            .and_then(parse_rfc3339_utc_ms)
        else {
            continue;
        };
        // Match the catalog's window_start derivation (2m window = 120s).
        let start_ms = close_ms.saturating_sub(120_000);
        let Some(strike) = m
            .open_price
            .and_then(|p| p.value)
            .and_then(|v| v.parse::<f64>().ok())
        else {
            continue;
        };
        if strike > 0.0 && strike.is_finite() {
            out.push((start_ms, strike));
        }
    }
    out.sort_by_key(|(s, _)| *s);
    out.dedup_by_key(|(s, _)| *s);
    out.truncate(count);
    out
}

/// Reads the bot's last-seen timestamp (ms) from Supabase's `bot_state` table.
async fn supabase_get_last_seen(url: &str, key: &str) -> Option<u64> {
    let resp = reqwest::Client::new()
        .get(format!("{url}/rest/v1/bot_state?key=eq.last_seen&select=value"))
        .header("apikey", key)
        .header("Authorization", format!("Bearer {key}"))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    let arr: Vec<serde_json::Value> = resp.json().await.ok()?;
    arr.first()?.get("value")?.as_str()?.parse::<u64>().ok()
}

/// Upserts the bot's last-seen timestamp (ms) into Supabase's `bot_state` table.
async fn supabase_put_last_seen(url: &str, key: &str, now_ms: u64) {
    let body = format!(r#"{{"key":"last_seen","value":"{now_ms}"}}"#);
    let _ = reqwest::Client::new()
        .post(format!("{url}/rest/v1/bot_state"))
        .header("apikey", key)
        .header("Authorization", format!("Bearer {key}"))
        .header("Prefer", "resolution=merge-duplicates")
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;
}

/// Tails the execution journal and uploads every new record to Supabase's `trades`
/// table, giving a persistent, queryable ledger for checking and offline backtesting.
async fn supabase_ledger_upload(url: String, key: String, path: std::path::PathBuf) {
    let client = reqwest::Client::new();
    let mut offset: u64 = 0;
    if let Ok(meta) = std::fs::metadata(&path) {
        offset = meta.len(); // skip whatever already exists (starts fresh on Render)
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let len = content.len() as u64;
        if len < offset {
            offset = 0; // file truncated (restart) — re-upload from the start
        }
        if len <= offset {
            continue;
        }
        let tail = &content[offset as usize..];
        for line in tail.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("").to_string();
            let ts_ms = v.get("ts_ms").and_then(|t| t.as_u64()).unwrap_or(0);
            let body = serde_json::json!({ "ts_ms": ts_ms, "kind": kind, "data": v });
            let _ = client
                .post(format!("{url}/rest/v1/trades"))
                .header("apikey", &key)
                .header("Authorization", format!("Bearer {key}"))
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await;
        }
        offset = len;
    }
}

/// Polls Telegram for commands and replies, so you can actively control the bot from
/// the chat. `/run` resumes trading, `/stop` pauses it, and `/status` reports the
/// engine's current state. Only the configured `chat_id` (the owner) is honored.
async fn telegram_poll_commands(
    token: String,
    chat_id: String,
    label: String,
    handle: EngineHandle,
) {
    let client = reqwest::Client::new();
    let mut offset: i64 = 0;
    loop {
        let url = format!("https://api.telegram.org/bot{token}/getUpdates?timeout=25&offset={offset}");
        let Ok(resp) = client
            .get(&url)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
        else {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            continue;
        };
        let Ok(json) = resp.json::<serde_json::Value>().await else {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            continue;
        };
        let Some(updates) = json["result"].as_array() else {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            continue;
        };
        for upd in updates {
            if let Some(id) = upd["update_id"].as_i64() {
                offset = offset.max(id + 1);
            }
            let Some(from_chat) = upd["message"]["chat"]["id"].as_i64() else {
                continue;
            };
            if from_chat.to_string() != chat_id {
                continue;
            }
            let Some(text) = upd["message"]["text"].as_str() else {
                continue;
            };
            let t = text.trim().to_ascii_lowercase();
            let reply = if t.starts_with("/run") {
                match handle.resume().await {
                    Ok(()) => Some(format!("▶️ running | {label}")),
                    Err(e) => Some(format!("⚠️ resume failed | {e}")),
                }
            } else if t.starts_with("/stop") {
                match handle.pause().await {
                    Ok(()) => Some(format!("⏸ paused | {label}")),
                    Err(e) => Some(format!("⚠️ pause failed | {e}")),
                }
            } else if t.starts_with("/status") || t.starts_with("/ping") {
                let st = handle.status();
                let state = if st.paused { "⏸ paused" } else { "▶️ running" };
                Some(format!(
                    "{state} | {label} | {}W-{}L pnl=${:+.2} open={}",
                    st.wins, st.losses, st.realized_pnl_usd, st.open_positions
                ))
            } else if t.starts_with("/start") || t == "hi" || t == "hello" {
                Some(format!(
                    "👋 {label} — /run to start, /stop to pause, /status for state"
                ))
            } else {
                None
            };
            if let Some(r) = reply {
                telegram_send(token.clone(), chat_id.clone(), r).await;
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .try_init();

    let cli = match Cli::parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    match cli.cmd {
        Command::Init => {
            let target = cli.input_path.unwrap_or_else(|| PathBuf::from("tiny.toml"));
            if target.exists() {
                eprintln!("refusing to overwrite existing {}", target.display());
                std::process::exit(1);
            }
            if let Err(e) = fs::write(&target, STARTER_TOML) {
                eprintln!("failed to write {}: {e}", target.display());
                std::process::exit(1);
            }
            println!(
                "Created {} — run `tinyxyz-run paper --config {}` to test!",
                target.display(),
                target.display()
            );
        }
        Command::Doctor => {
            let env_cfg = EnvConfig::load();
            println!("=== tinyxyz-run doctor ===");
            println!(
                "  .env file      : {}",
                if env_cfg.loaded_dotenv() {
                    "loaded (shell vars take priority)"
                } else {
                    "not found in CWD (using shell env only)"
                }
            );
            println!(
                "  read creds     : {}",
                if env_cfg.has_read_creds() {
                    "OK (TINY_ADDRESS, TINY_API_KEY, TINY_SECRET)"
                } else {
                    "missing (paper mode still works)"
                }
            );
            println!(
                "  signing creds  : {}",
                if env_cfg.has_signing_creds() {
                    "OK (TINY_SIGNER_KEY, TINY_WALLET)"
                } else {
                    "missing (required for `live`)"
                }
            );
            println!(
                "  pyth token     : {}",
                if env_cfg.pyth_token().is_some() {
                    "present"
                } else {
                    "not set (Binance fallback active)"
                }
            );
            let client = match env_cfg.build_tiny_client() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("  TinyClient     : ERROR ({e})");
                    std::process::exit(1);
                }
            };
            match client.status().await {
                Ok(s) => println!("  Tiny venue     : OK (mode={})", s.body.mode),
                Err(e) => println!("  Tiny venue     : ERROR ({e})"),
            }
            match client.sync_clock().await {
                Ok(c) => println!(
                    "  Tiny clock     : OK (offset={}ms, rtt={}ms)",
                    c.offset_ms, c.rtt_ms
                ),
                Err(e) => println!("  Tiny clock     : ERROR ({e})"),
            }
            if client.can_read_account() {
                match client.balance(None).await {
                    Ok(b) => {
                        let av =
                            b.figures.available.parse::<u128>().unwrap_or(0) as f64 / 1_000_000.0;
                        let lk = b.figures.locked.parse::<u128>().unwrap_or(0) as f64 / 1_000_000.0;
                        println!(
                            "  Tiny balance   : OK (available=${av:.2}, locked=${lk:.2}, total=${:.2})",
                            av + lk
                        );
                    }
                    Err(e) => println!("  Tiny balance   : ERROR ({e})"),
                }
            }
            let pyth_tok = env_cfg.pyth_token();
            for asset in &cli.assets {
                let status = probe_pyth_entitlement(asset, pyth_tok.as_deref()).await;
                println!("  Pyth {:<9} : {status}", asset.tag().to_ascii_uppercase());
            }
        }
        Command::Stats => {
            let Some(path) = cli.journal_path.or(cli.input_path) else {
                eprintln!("stats requires --journal <path.jsonl>");
                std::process::exit(1);
            };
            match summarize_jsonl_file(&path) {
                Ok(s) => {
                    println!(
                        "Journal summary ({}):\n\
                         \x20 fills={} wins={} losses={} stops={} win_rate={:.1}%\n\
                         \x20 avg_entry={:.1}c avg_win=${:.2} avg_loss=${:.2} profit_factor={:.2} expectancy=${:+.2}/trade\n\
                         \x20 realized_pnl=${:+.2} max_drawdown=${:.2}",
                        path.display(),
                        s.fills,
                        s.wins,
                        s.losses,
                        s.stops,
                        s.win_rate_pct,
                        s.avg_entry_cents,
                        s.avg_win_usd,
                        s.avg_loss_usd,
                        s.profit_factor,
                        s.expectancy_usd,
                        s.realized_pnl_usd,
                        s.max_drawdown_usd
                    );
                }
                Err(e) => {
                    eprintln!("stats failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Command::Replay => {
            let Some(path) = &cli.input_path else {
                eprintln!("replay requires --input <ticks.jsonl>");
                std::process::exit(1);
            };
            let ticks = match load_recorded_ticks(path) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let mut strat = cli.build_strategy();
            let rep = run_replay(
                strat.name().to_string(),
                &ticks,
                strat.as_mut(),
                cli.build_risk(),
                cli.initial_cash_usd,
            )
            .await;
            println!(
                "[replay] {} | ticks={} fills={} stats={}W-{}L (stops={}) win_rate={:.1}% avg_entry={:.1}c pnl=${:+.2} cash=${:.2}",
                rep.label,
                rep.ticks_processed,
                rep.summary.fills,
                rep.summary.wins,
                rep.summary.losses,
                rep.summary.stops,
                rep.summary.win_rate_pct,
                rep.summary.avg_entry_cents,
                rep.summary.realized_pnl_usd,
                rep.final_cash_usd
            );
        }
        Command::Sweep => {
            let Some(path) = &cli.input_path else {
                eprintln!("sweep requires --input <ticks.jsonl>");
                std::process::exit(1);
            };
            let ticks = match load_recorded_ticks(path) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let base = Favorite15mConfig {
                stake_micro: cli.stake_micro,
                min_price_ppm: cli.min_price_ppm,
                no_edge_gate: cli.no_edge_gate,
                ..Default::default()
            };
            let reports = sweep_favorite_15m(
                &ticks,
                base,
                &cli.max_grid,
                &cli.stop_grid,
                cli.build_risk(),
                cli.initial_cash_usd,
            )
            .await;
            println!("Sweep results ({} ticks):", ticks.len());
            for r in reports {
                println!(
                    "  {:24} | fills={:2} {}W-{}L (stops={}) wr={:5.1}% avg={:4.1}c pf={:4.2} exp=${:+5.2} pnl=${:+6.2} dd=${:.2}",
                    r.label,
                    r.summary.fills,
                    r.summary.wins,
                    r.summary.losses,
                    r.summary.stops,
                    r.summary.win_rate_pct,
                    r.summary.avg_entry_cents,
                    r.summary.profit_factor,
                    r.summary.expectancy_usd,
                    r.summary.realized_pnl_usd,
                    r.summary.max_drawdown_usd
                );
            }
        }
        Command::Paper | Command::Live => {
            // Bind $PORT (set by Render) so keep-alive pings keep the free web service awake.
            if let Ok(p) = std::env::var("PORT") {
                if let Ok(port) = p.parse::<u16>() {
                    tokio::spawn(serve_health(port));
                }
            }
            let env_cfg = EnvConfig::load();
            let client = match env_cfg.build_tiny_client() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("TinyClient init failed: {e}");
                    std::process::exit(1);
                }
            };
            let pyth_token = env_cfg.pyth_token();
            let mut strategy = cli.build_strategy();
            let hb_ms = cli
                .heartbeat_ms
                .or_else(|| strategy.uses_resting_orders().then_some(15_000));
            let asset_list: Vec<&str> = cli.assets.iter().map(AssetId::tag).collect();
            let band_desc = if cli.preset == Preset::Dopewilly2m {
                "conf>=56% cost<=53c edge>=2c".to_string()
            } else {
                format!(
                    "band={}c-{}c stop={}c",
                    ppm_to_cents(cli.min_price_ppm),
                    ppm_to_cents(cli.max_price_ppm),
                    ppm_to_cents(cli.stop_bid_ppm)
                )
            };
            println!(
                "=== tinyxyz-run {} ===\n\
                 \x20 preset={} assets={} {} stake=${}\n\
                 \x20 max_daily_loss=-${:.2} max_open={} heartbeat={}",
                if cli.cmd == Command::Live {
                    "LIVE"
                } else {
                    "PAPER"
                },
                strategy.name(),
                asset_list.join(","),
                band_desc,
                micro_to_dollars(u128::from(cli.stake_micro)),
                cli.max_daily_loss_usd,
                cli.max_open_positions,
                hb_ms
                    .map(|m| format!("{m}ms"))
                    .unwrap_or_else(|| "off (IOC)".into()),
            );
            // Telegram controller (optional): `/run` resumes trading, `/stop` pauses it.
            // When configured, the engine starts paused and waits for `/run`.
            let tg = match (
                std::env::var("TELEGRAM_BOT_TOKEN").ok(),
                std::env::var("TELEGRAM_CHAT_ID").ok(),
            ) {
                (Some(token), Some(chat)) => Some((token, chat)),
                _ => None,
            };
            let tg_label = format!(
                "{} {} {}",
                if cli.cmd == Command::Live {
                    "live"
                } else {
                    "paper"
                },
                strategy.name(),
                asset_list.join(",")
            );
            // Backfill: after a brief restart (<15 min offline), restore the last 15
            // window opens so the strategy resumes immediately instead of re-warming.
            let supabase_url = std::env::var("SUPABASE_URL").ok();
            let supabase_key = std::env::var("SUPABASE_KEY").ok();
            let offline_ms = match (&supabase_url, &supabase_key) {
                (Some(u), Some(k)) => supabase_get_last_seen(u, k)
                    .await
                    .map(|last| unix_now_ms().saturating_sub(last)),
                _ => None,
            };
            match offline_ms {
                Some(offline) if offline < 900_000 => {
                    for asset in &cli.assets {
                        let recent = fetch_recent_strikes(&client, asset, 15).await;
                        if recent.len() >= 15 {
                            strategy.seed(asset, &recent);
                            println!(
                                "backfill: restored {} windows for {} after {:.0}s offline",
                                recent.len(),
                                asset.tag(),
                                offline as f64 / 1000.0
                            );
                        }
                    }
                }
                Some(offline) => println!(
                    "backfill: skipped (offline {:.0}s >= 15 min); warming up fresh",
                    offline as f64 / 1000.0
                ),
                None => println!("backfill: Supabase not configured; warming up fresh (learn first)"),
            }
            // Persist last-seen + upload the journal ledger to Supabase.
            if let (Some(u), Some(k)) = (supabase_url.clone(), supabase_key.clone()) {
                let u2 = u.clone();
                let k2 = k.clone();
                tokio::spawn(async move {
                    let mut iv = tokio::time::interval(std::time::Duration::from_secs(300));
                    iv.tick().await; // skip the immediate tick
                    loop {
                        iv.tick().await;
                        supabase_put_last_seen(&u2, &k2, unix_now_ms()).await;
                    }
                });
                let journal = cli
                    .journal_path
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("logs/session.jsonl"));
                tokio::spawn(supabase_ledger_upload(u, k, journal));
            }
            let venue: Box<dyn ExecutionVenue> = if cli.cmd == Command::Live {
                match TinyLiveVenue::connect(
                    std::sync::Arc::clone(&client),
                    hb_ms,
                    strategy.uses_resting_orders(),
                )
                .await
                {
                    Ok(v) => Box::new(v),
                    Err(e) => {
                        eprintln!("TinyLiveVenue init failed: {e}");
                        std::process::exit(1);
                    }
                }
            } else {
                Box::new(PaperVenue::new(cli.initial_cash_usd))
            };

            let mut feeds: HashMap<AssetId, Box<dyn MarketSignalFeed>> = HashMap::new();
            for asset in &cli.assets {
                feeds.insert(
                    asset.clone(),
                    Box::new(CompositeSpotFeed::spawn_with_token(
                        asset.clone(),
                        pyth_token.clone(),
                    )),
                );
            }

            let start_paused = tg.is_some();
            let cfg = EngineConfig {
                filters: cli.build_filters(),
                risk: cli.build_risk(),
                duration_secs: cli.duration_secs,
                journal_path: cli.journal_path,
                record_ticks_path: cli.record_path,
                start_paused,
                ..Default::default()
            };

            let engine = Engine::new(cfg, client, feeds, strategy, venue);
            let handle = engine.control_handle();

            // Spawn the Telegram controller once the engine (and its handle) exist.
            if let Some((token, chat)) = &tg {
                let startup = if start_paused {
                    format!("⏸ standby | {tg_label} — send /run to start")
                } else {
                    format!("🚀 started | {tg_label}")
                };
                tokio::spawn(telegram_send(token.clone(), chat.clone(), startup));
                let minutes = std::env::var("TELEGRAM_HEARTBEAT_MIN")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(30);
                tokio::spawn(telegram_poll_commands(
                    token.clone(),
                    chat.clone(),
                    tg_label.clone(),
                    handle,
                ));
                tokio::spawn(telegram_heartbeat(
                    token.clone(),
                    chat.clone(),
                    tg_label,
                    minutes,
                ));
            }

            match engine.run().await {
                Ok(st) => {
                    println!(
                        "[tinyxyz-run] finished | mode={} strategy={} stats={}W-{}L stops={} pnl=${:+.2}",
                        st.mode, st.strategy, st.wins, st.losses, st.stops, st.realized_pnl_usd
                    );
                    if let Some((t, c)) = &tg {
                        telegram_send(
                            t.clone(),
                            c.clone(),
                            format!(
                                "⛔ stopped | {}W-{}L pnl ${:+.2}",
                                st.wins, st.losses, st.realized_pnl_usd
                            ),
                        )
                        .await;
                    }
                }
                Err(e) => {
                    eprintln!("engine error: {e}");
                    if let Some((t, c)) = &tg {
                        telegram_send(t.clone(), c.clone(), format!("⛔ error | {e}")).await;
                    }
                    std::process::exit(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_toml_parses_cleanly() {
        let fc: FileConfig = toml::from_str(STARTER_TOML).expect("valid starter toml");
        assert_eq!(fc.preset.as_deref(), Some("favorite-15m"));
        assert_eq!(
            fc.assets.as_deref(),
            Some(&["btc".into(), "eth".into()][..])
        );
        assert_eq!(fc.max_open, Some(2));
    }
}
