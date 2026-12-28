# Changelog

All notable changes to `tinyxyz-rs` will be documented in this file.

## [Unreleased]

### Added
- **`tinyxyz-run`:** Telegram `/run` and `/stop` commands (owner-only via `TELEGRAM_CHAT_ID`). With Telegram configured, the engine starts paused and waits for `/run`; `/stop` pauses it and `/status` reports live state (running/paused, W-L, PnL, open positions).
- **`tinyxyz-engine`:** `EngineConfig::start_paused` to launch an engine in a standby (paused) state until an explicit `Resume` command.
- **`tinyxyz-engine`:** First-class `AssetId::Sol`, `AssetId::Hype`, and `AssetId::Mon` variants with verified Pyth feed IDs and Binance symbols, plus per-coin `scale_for` volatility normalizers for the `dopewilly-2m` preset (Tiny's current 2m crypto lineup: `btc`, `eth`, `sol`, `hype`, `mon`, `zec`).

## [0.1.0] - 2026-12-27

### Added
- **`tinyxyz`:** Lock-free async Rust SDK for Tiny's 4 API hosts (`trade`, `account`, `feed`, `catalog`), exact integer units/fees, monotonic `AtomicU64` salts, EIP-712 signing, HMAC auth, `MarketStreamHandle`, and `UserStreamHandle` with `ArcSwap` state snapshots.
- **`tinyxyz-engine`:** Pluggable `Strategy`, `MarketSignalFeed`, and `ExecutionVenue` traits; `Engine` + fluent `EngineBuilder`; lock-free `EngineHandle` (`Pause`, `Resume`, `CancelAll`, `Shutdown`); disconnect-proof Pyth SSE + Binance WS feeds; 24-market WS cap registry; `PaperVenue` & `TinyLiveVenue` with server-side `heartbeat` dead-man's switch; structured `tracing`; JSONL journal with profit factor & expectancy analytics; tick recorder; deterministic replay & parameter grid sweeper; `Favorite15m` and `Underdog2m` presets.
- **`tinyxyz-run`:** Zero-code multi-asset CLI (`init`, `doctor`, `paper`, `live`, `replay`, `sweep`, `stats`) with zero-`unsafe` auto-`.env` loading and declarative `--config tiny.toml` support.
- **`tinyxyz-mcp`:** Lock-free stdio MCP server (12 read tools + 4 gated write tools).
- **`tinyxyz-smoke`:** Live read-only smoke suite against Tiny production hosts.
