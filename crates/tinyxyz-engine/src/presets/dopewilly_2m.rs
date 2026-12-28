//! Faithful port of the 0xdopewilly `tinyxyz` 2-minute snap-back strategy.
//!
//! The signal is `model.ts`: a logistic regression over the last 15 two-minute
//! window returns. It predicts `P(window ends UP)` from six features and bets the
//! confident side (>= 56%) when the share costs <= 53c and still offers >= 2c of
//! post-fee edge. Coefficients are carried over verbatim from `model.json`.

use std::collections::{HashMap, VecDeque};

use tinyxyz::fees::taker_fee;
use tinyxyz::units::{Kind, Outcome};

use crate::strategy::{MarketView, Strategy};
use crate::types::{AssetId, OrderIntent};
use crate::vol::snap_down;

/// Learned logistic-regression coefficients from 0xdopewilly's `model.json`.
const COEF: [f64; 6] = [
    -0.029944961328384163,
    -0.08778688611444777,
    -0.04225444013413595,
    -0.050373347090647544,
    -0.02573504667672461,
    0.00470606032704029,
];

/// Bet rules carried over verbatim from `live.ts` `LIMITS`.
const MIN_CONFIDENCE: f64 = 0.56;
const MAX_COST: f64 = 0.53;
const MIN_EDGE: f64 = 0.02;
/// 16 consecutive opens -> 15 returns (matches `model.ts::samples`).
const LOOKBACK_OPENS: usize = 16;
/// Exact 2-minute window spacing in milliseconds.
const WINDOW_MS: u64 = 120_000;

#[derive(Debug, Clone)]
pub struct Dopewilly2mConfig {
    pub stake_micro: u64,
    pub min_confidence: f64,
    pub max_cost: f64,
    pub min_edge: f64,
}

impl Default for Dopewilly2mConfig {
    fn default() -> Self {
        Self {
            stake_micro: 1_200_000, // $1.20
            min_confidence: MIN_CONFIDENCE,
            max_cost: MAX_COST,
            min_edge: MIN_EDGE,
        }
    }
}

#[inline]
fn clip(x: f64, c: f64) -> f64 {
    x.clamp(-c, c)
}

/// `model.ts::features` — six features from 16 consecutive opens (oldest first).
fn features(opens: &[f64], scale: f64) -> [f64; 6] {
    let r: Vec<f64> = opens.windows(2).map(|w| (w[1] / w[0] - 1.0) * 100.0).collect();
    let sum_sq: f64 = r[..14].iter().map(|x| x * x).sum();
    let vol = (sum_sq / 14.0).sqrt() + 1e-4;
    let z: Vec<f64> = r.iter().map(|x| clip(x / vol, 4.0)).collect();
    let last5: f64 = z[10..].iter().sum();
    let all: f64 = z.iter().sum();
    [
        1.0,
        z[14],
        z[13],
        last5 / 2.2,
        all / 3.9,
        clip(r[14] / 0.1 / scale, 3.0),
    ]
}

/// `model.ts::chance` — logistic probability that the window ends UP.
fn chance(coef: &[f64; 6], f: &[f64; 6]) -> f64 {
    let dot: f64 = f.iter().zip(coef.iter()).map(|(a, b)| a * b).sum();
    1.0 / (1.0 + (-dot).exp())
}

/// Per-asset rolling history of the most recent window opens.
#[derive(Debug, Clone, Default)]
struct AssetHistory {
    /// `(window_start_ms, strike)` oldest first, capped at `LOOKBACK_OPENS`.
    opens: VecDeque<(u64, f64)>,
    /// `window_start_ms` of the last window we placed a bet on.
    bet_on: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Dopewilly2m {
    cfg: Dopewilly2mConfig,
    history: HashMap<AssetId, AssetHistory>,
}

impl Dopewilly2m {
    pub fn new(cfg: Dopewilly2mConfig) -> Self {
        Self {
            cfg,
            history: HashMap::new(),
        }
    }

    /// Per-coin move scale. `BTC`/`ETH` are carried over verbatim from 0xdopewilly's
    /// `COINS` table. The other coins are empirical relative 2-minute-volatility
    /// estimates (Binance 1m klines), anchored to the ported `ETH` value, so a given
    /// percentage move is normalized to the coin's typical 2-minute volatility.
    fn scale_for(asset: &AssetId) -> f64 {
        match asset {
            AssetId::Btc => 1.0,
            AssetId::Eth => 1.04,
            AssetId::Sol => 1.05,
            AssetId::Hype => 1.28,
            AssetId::Mon => 2.35,
            AssetId::Zec => 1.74,
            _ => 1.0,
        }
    }
}

impl Strategy for Dopewilly2m {
    fn name(&self) -> &str {
        "dopewilly-2m"
    }

    fn seed(&mut self, asset: &AssetId, opens: &[(u64, f64)]) {
        let hist = self.history.entry(asset.clone()).or_default();
        for &(start, strike) in opens {
            if strike > 0.0 && strike.is_finite() {
                hist.opens.push_back((start, strike));
            }
        }
        while hist.opens.len() > LOOKBACK_OPENS {
            hist.opens.pop_front();
        }
    }

    fn on_tick(&mut self, view: &MarketView<'_>) -> Vec<OrderIntent> {
        // Only act on the in-progress window with a known strike.
        if view.now_ms < view.window.window_start_ms || view.now_ms >= view.window.close_ms {
            return Vec::new();
        }
        let Some(strike) = view.window.strike else {
            return Vec::new();
        };
        if !(strike > 0.0 && strike.is_finite()) {
            return Vec::new();
        }

        let stake_micro = self.cfg.stake_micro;
        let min_confidence = self.cfg.min_confidence;
        let max_cost = self.cfg.max_cost;
        let min_edge = self.cfg.min_edge;

        let asset = view.window.asset.clone();
        let hist = self.history.entry(asset.clone()).or_default();

        // Record this window's open exactly once.
        if hist.opens.back().map(|(s, _)| *s) != Some(view.window.window_start_ms) {
            hist.opens.push_back((view.window.window_start_ms, strike));
            while hist.opens.len() > LOOKBACK_OPENS {
                hist.opens.pop_front();
            }
        }

        // Need a full 16-open window, and this window must be the newest we track.
        if hist.opens.len() < LOOKBACK_OPENS {
            return Vec::new();
        }
        if hist.opens.back().map(|(s, _)| *s) != Some(view.window.window_start_ms) {
            return Vec::new();
        }
        // Require 16 consecutive 2m windows, matching `model.ts::samples`.
        let consecutive = hist
            .opens
            .iter()
            .zip(hist.opens.iter().skip(1))
            .all(|(a, b)| b.0 - a.0 == WINDOW_MS);
        if !consecutive {
            return Vec::new();
        }
        // One bet per window.
        if hist.bet_on == Some(view.window.window_start_ms) {
            return Vec::new();
        }

        let opens: Vec<f64> = hist.opens.iter().map(|(_, s)| *s).collect();
        let scale = Self::scale_for(&asset);
        let feat = features(&opens, scale);
        let p_up = chance(&COEF, &feat);
        let q = p_up.max(1.0 - p_up);
        let outcome = if p_up > 0.5 { Outcome::Yes } else { Outcome::No };

        let Some(ask_ppm) = view.book.best_ask_for(outcome) else {
            return Vec::new();
        };
        let cost_usd = f64::from(ask_ppm) / 1_000_000.0;
        let Ok(fee) = taker_fee(view.window.fee_terms, 1_000_000, ask_ppm) else {
            return Vec::new();
        };
        let fee_usd = fee as f64 / 1_000_000.0;

        if q < min_confidence {
            return Vec::new();
        }
        if cost_usd > max_cost {
            return Vec::new();
        }
        if q - cost_usd - fee_usd < min_edge {
            return Vec::new();
        }

        // Offer up to min(max_cost, q - fee - edge), never below the current ask.
        let cap_usd = max_cost.min(q - fee_usd - min_edge);
        let most_usd = cost_usd.max(cap_usd);
        let most_ppm = (most_usd * 1_000_000.0).round() as u32;
        let limit_price_ppm = snap_down(most_ppm, view.window.tick_size).max(ask_ppm);

        hist.bet_on = Some(view.window.window_start_ms);
        vec![OrderIntent::Enter {
            market_id: view.window.market_id.clone(),
            outcome,
            limit_price_ppm,
            stake_micro,
            kind: Kind::Ioc,
            reason: format!(
                "pUp={:.3} q={:.3} cost={:.1}c edge={:+.1}c",
                p_up,
                q,
                cost_usd * 100.0,
                (q - cost_usd - fee_usd) * 100.0
            ),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AssetId, BookTop, MarketWindow, SignalTick};
    use tinyxyz::fees::FeeTerms;

    #[test]
    fn chance_is_a_valid_probability() {
        let f = [1.0, 0.5, -0.5, 0.3, 0.1, -0.2];
        let p = chance(&COEF, &f);
        assert!(p.is_finite());
        assert!((0.0..=1.0).contains(&p));
    }

    #[test]
    fn features_are_finite_on_flat_opens() {
        let opens: Vec<f64> = (0..16).map(|i| 100.0 + i as f64 * 0.01).collect();
        let f = features(&opens, 1.0);
        assert!(f.iter().all(|x| x.is_finite()));
        assert_eq!(f[0], 1.0);
    }

    #[test]
    fn big_drop_triggers_up_bet() {
        let mut strat = Dopewilly2m::new(Dopewilly2mConfig {
            stake_micro: 1_200_000,
            ..Default::default()
        });

        // 16 consecutive opens: flat then a sharp drop -> model predicts UP (snap-back).
        let mut opens: Vec<f64> = vec![100.0; 13];
        opens.extend([98.0, 95.0, 92.0]);

        let mut intents: Vec<OrderIntent> = Vec::new();
        for i in 0..16 {
            let start = i as u64 * WINDOW_MS;
            let window = MarketWindow {
                market_id: format!("m{i}"),
                slug: format!("btc-2m-{i}"),
                asset: AssetId::Btc,
                window_start_ms: start,
                close_ms: start + WINDOW_MS,
                strike: Some(opens[i]),
                tick_size: 1_000,
                fee_terms: FeeTerms {
                    fee_rate_bps: 250,
                    fee_exponent: 1,
                },
            };
            let signal = SignalTick {
                spot: opens[i],
                spot_ts_ms: start,
                pyth_price: None,
                binance_mid: None,
                binance_drift_bps: None,
            };
            let book = BookTop {
                best_yes_bid: Some(490_000),
                best_yes_ask: Some(500_000),
            };
            let view = MarketView {
                now_ms: start + 1_000,
                window: &window,
                book,
                signal: &signal,
                sigma_per_sqrt_sec: 0.0001,
                position: None,
                has_traded: false,
            };
            intents = strat.on_tick(&view);
        }

        assert_eq!(intents.len(), 1);
        match &intents[0] {
            OrderIntent::Enter {
                outcome,
                limit_price_ppm,
                ..
            } => {
                assert_eq!(*outcome, Outcome::Yes);
                assert!(*limit_price_ppm >= 500_000);
            }
            other => panic!("unexpected intent: {other:?}"),
        }
    }
}
