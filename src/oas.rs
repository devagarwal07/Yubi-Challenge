use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};

use crate::error::{PricingError, Result};
use crate::instrument::{BondSpec, EmbeddedOptionType};
use crate::market::YieldCurve;
use crate::pricing::analytics_from_clean_price;
use crate::schedule::generate_schedule;

/// Configuration for the calibrated Kalotay-Williams-Fabozzi (lognormal short-rate) binomial lattice.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatticeConfig {
    /// Annualized short-rate lognormal volatility (e.g., 0.15 for 15%).
    pub rate_volatility: f64,
    /// Lattice time steps per year (default 12 = monthly resolution).
    pub steps_per_year: usize,
}

impl Default for LatticeConfig {
    fn default() -> Self {
        Self {
            rate_volatility: 0.15,
            steps_per_year: 12,
        }
    }
}

/// Option-Adjusted Spread (OAS) and lattice option-value analytics for callable/puttable bonds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OasAnalytics {
    pub bond_id: String,
    pub market_clean_price: f64,
    pub market_dirty_price: f64,
    /// Option-Adjusted Spread in basis points over the calibrated short-rate tree.
    pub oas_bps: f64,
    /// Standard Z-spread in basis points (ignoring optionality) for direct comparison.
    pub z_spread_bps: f64,
    /// Fair value of the bond stripped of embedded options at the same OAS.
    pub option_free_dirty_price: f64,
    /// Embedded option value: `option_free - callable` (>= 0 for pure callable) or `puttable - option_free`.
    pub embedded_option_value: f64,
    /// Effective duration computed across +/-10bp parallel curve shifts holding OAS constant.
    pub effective_duration: f64,
    /// Effective convexity (captures negative convexity on deep in-the-money callables).
    pub effective_convexity: f64,
    pub rate_volatility: f64,
    pub lattice_steps: usize,
    pub max_calibration_error: f64,
}

/// Calibrated recombining lognormal short-rate tree with exact Arrow-Debreu state prices.
struct ShortRateTree {
    steps: usize,
    dt: f64,
    sigma: f64,
    /// Base rate `alpha_k` at each step `k in 0..steps`.
    alphas: Vec<f64>,
    max_calib_err: f64,
}

impl ShortRateTree {
    /// Calibrates the short-rate tree to match `curve.discount_factor(k * dt)` exactly via
    /// forward Arrow-Debreu induction and Newton-Raphson on `ln(alpha_k)`.
    fn calibrate(curve: &YieldCurve, horizon_years: f64, config: LatticeConfig) -> Result<Self> {
        if !config.rate_volatility.is_finite() || config.rate_volatility < 0.0 || config.rate_volatility > 2.0 {
            return Err(PricingError::InvalidMarketData(format!(
                "rate_volatility must lie in [0, 2.0] (got {})",
                config.rate_volatility
            )));
        }
        let steps_per_year = config.steps_per_year.max(2);
        let steps = ((horizon_years * steps_per_year as f64).ceil() as usize).clamp(1, 360);
        let dt = horizon_years / (steps as f64);
        let sigma = config.rate_volatility;
        let sqrt_dt = dt.sqrt();

        let mut alphas = Vec::with_capacity(steps);
        let mut q_curr = vec![1.0f64];
        let mut max_calib_err = 0.0f64;

        for k in 0..steps {
            let t_next = ((k + 1) as f64) * dt;
            let target_df = curve.discount_factor(t_next);
            let fwd_guess = (-((target_df / curve.discount_factor((k as f64) * dt)).ln()) / dt)
                .clamp(1e-4, 1.0);
            let mut log_alpha = fwd_guess.ln();

            for _ in 0..30 {
                let alpha = log_alpha.exp();
                let mut model_df = 0.0;
                let mut deriv = 0.0;
                for (j, &q) in q_curr.iter().enumerate() {
                    let exponent = (2.0 * (j as f64) - (k as f64)) * sigma * sqrt_dt;
                    let r = alpha * exponent.exp();
                    let disc = (-r * dt).exp();
                    let w = q * disc;
                    model_df += w;
                    deriv -= w * r * dt;
                }
                let diff = model_df - target_df;
                if diff.abs() < 1e-13 {
                    break;
                }
                if deriv.abs() < 1e-18 {
                    break;
                }
                let step = (diff / deriv).clamp(-2.0, 2.0);
                log_alpha -= step;
            }

            let alpha = log_alpha.exp();
            alphas.push(alpha);

            // Advance Arrow-Debreu state prices and measure residual
            let mut q_next = vec![0.0f64; k + 2];
            let mut check_df = 0.0;
            for (j, &q) in q_curr.iter().enumerate() {
                let exponent = (2.0 * (j as f64) - (k as f64)) * sigma * sqrt_dt;
                let r = alpha * exponent.exp();
                let disc = (-r * dt).exp();
                check_df += q * disc;
                q_next[j] += 0.5 * q * disc;
                q_next[j + 1] += 0.5 * q * disc;
            }
            max_calib_err = max_calib_err.max((check_df - target_df).abs());
            q_curr = q_next;
        }

        Ok(Self {
            steps,
            dt,
            sigma,
            alphas,
            max_calib_err,
        })
    }

    #[inline]
    fn rate_at(&self, k: usize, j: usize) -> f64 {
        let exponent = (2.0 * (j as f64) - (k as f64)) * self.sigma * self.dt.sqrt();
        self.alphas[k] * exponent.exp()
    }

    /// Evaluates backward induction on the calibrated tree with optional OAS `s` and embedded exercise gates.
    fn price_backward(
        &self,
        step_cashflows: &[f64],
        call_strikes_dirty: &[Option<f64>],
        put_strikes_dirty: &[Option<f64>],
        oas: f64,
        include_options: bool,
    ) -> f64 {
        let n = self.steps;
        let mut values = vec![step_cashflows[n]; n + 1];

        for k in (0..n).rev() {
            let mut next_vals = vec![0.0f64; k + 1];
            for j in 0..=k {
                let r = self.rate_at(k, j);
                let disc = (-(r + oas) * self.dt).exp();
                let cont = 0.5 * (values[j] + values[j + 1]) * disc;
                let mut v = cont + step_cashflows[k];

                if include_options && k > 0 {
                    // At exercise boundary, issuer calls at min(continuation, call_strike) + cashflow at step k
                    if let Some(call_dirty) = call_strikes_dirty[k] {
                        let ex_val = call_dirty + step_cashflows[k];
                        v = v.min(ex_val);
                    }
                    if let Some(put_dirty) = put_strikes_dirty[k] {
                        let ex_val = put_dirty + step_cashflows[k];
                        v = v.max(ex_val);
                    }
                }
                next_vals[j] = v;
            }
            values = next_vals;
        }
        values[0]
    }
}

/// Computes Option-Adjusted Spread (OAS), option-free benchmark price, embedded option value,
/// effective duration, and effective convexity for a bond against a `YieldCurve`.
pub fn compute_oas_analytics(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    clean_price: f64,
    curve: &YieldCurve,
    config: LatticeConfig,
) -> Result<OasAnalytics> {
    let base_out = analytics_from_clean_price(
        bond,
        settlement_date,
        clean_price,
        crate::pricing::Compounding::Periodic,
        Some(curve),
    )?;
    let sched = generate_schedule(bond, settlement_date, Some(curve))?;
    let nodes = crate::schedule::to_discount_nodes(bond, &sched, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining for OAS calculation".into(),
        ));
    }

    let horizon = nodes.last().unwrap().time_years.max(0.05);
    let tree = ShortRateTree::calibrate(curve, horizon, config)?;
    let n = tree.steps;
    let dt = tree.dt;

    let mut step_cashflows = vec![0.0f64; n + 1];
    for node in &nodes {
        let step_idx = ((node.time_years / dt).round() as usize).clamp(1, n);
        step_cashflows[step_idx] += node.amount;
    }

    let mut call_strikes_dirty = vec![None; n + 1];
    let mut put_strikes_dirty = vec![None; n + 1];
    let face_f64 = bond.face_value.to_f64().unwrap_or(1000.0);

    for opt in &bond.embedded_options {
        if opt.exercise_date <= settlement_date {
            continue;
        }
        let t_opt = (opt.exercise_date - settlement_date).num_days() as f64 / 365.0;
        let step_idx = ((t_opt / dt).round() as usize).clamp(1, n);
        let strike_val = face_f64 * opt.price_pct_of_par.to_f64().unwrap_or(100.0) / 100.0;
        match opt.option_type {
            EmbeddedOptionType::Call => {
                call_strikes_dirty[step_idx] = Some(
                    call_strikes_dirty[step_idx].map_or(strike_val, |prev: f64| prev.min(strike_val)),
                );
            }
            EmbeddedOptionType::Put => {
                put_strikes_dirty[step_idx] = Some(
                    put_strikes_dirty[step_idx].map_or(strike_val, |prev: f64| prev.max(strike_val)),
                );
            }
        }
    }

    let target_dirty = base_out.dirty_price;
    let oas = solve_oas_bisection(
        &tree,
        &step_cashflows,
        &call_strikes_dirty,
        &put_strikes_dirty,
        target_dirty,
    )?;

    let option_free_dirty =
        tree.price_backward(&step_cashflows, &call_strikes_dirty, &put_strikes_dirty, oas, false);
    let embedded_option_value = (option_free_dirty - target_dirty).abs();

    // Effective Duration & Effective Convexity via +/- 10bp parallel curve shifts holding OAS fixed
    let dy = 0.0010;
    let curve_up = curve.bumped_tent(None, 0.0, 0.0, dy);
    let curve_dn = curve.bumped_tent(None, 0.0, 0.0, -dy);
    let tree_up = ShortRateTree::calibrate(&curve_up, horizon, config)?;
    let tree_dn = ShortRateTree::calibrate(&curve_dn, horizon, config)?;

    let p_up =
        tree_up.price_backward(&step_cashflows, &call_strikes_dirty, &put_strikes_dirty, oas, true);
    let p_dn =
        tree_dn.price_backward(&step_cashflows, &call_strikes_dirty, &put_strikes_dirty, oas, true);

    let effective_duration = (p_dn - p_up) / (2.0 * dy * target_dirty);
    let effective_convexity = (p_dn + p_up - 2.0 * target_dirty) / (target_dirty * dy * dy);

    Ok(OasAnalytics {
        bond_id: bond.id.clone(),
        market_clean_price: clean_price,
        market_dirty_price: target_dirty,
        oas_bps: oas * 10_000.0,
        z_spread_bps: base_out.z_spread_bps.unwrap_or(0.0),
        option_free_dirty_price: option_free_dirty,
        embedded_option_value,
        effective_duration,
        effective_convexity,
        rate_volatility: config.rate_volatility,
        lattice_steps: n,
        max_calibration_error: tree.max_calib_err,
    })
}

/// Prices a bond directly on the calibrated tree at a given `oas` (useful for monotonicity tests).
pub fn price_on_lattice_at_oas(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    curve: &YieldCurve,
    oas: f64,
    config: LatticeConfig,
    include_options: bool,
) -> Result<f64> {
    let sched = generate_schedule(bond, settlement_date, Some(curve))?;
    let nodes = crate::schedule::to_discount_nodes(bond, &sched, settlement_date, None, None)?;
    let horizon = nodes.last().map_or(1.0, |x| x.time_years.max(0.05));
    let tree = ShortRateTree::calibrate(curve, horizon, config)?;
    let n = tree.steps;
    let dt = tree.dt;

    let mut step_cashflows = vec![0.0f64; n + 1];
    for node in &nodes {
        let idx = ((node.time_years / dt).round() as usize).clamp(1, n);
        step_cashflows[idx] += node.amount;
    }

    let mut call_strikes = vec![None; n + 1];
    let mut put_strikes = vec![None; n + 1];
    let face_f64 = bond.face_value.to_f64().unwrap_or(1000.0);
    for opt in &bond.embedded_options {
        if opt.exercise_date <= settlement_date {
            continue;
        }
        let t_opt = (opt.exercise_date - settlement_date).num_days() as f64 / 365.0;
        let idx = ((t_opt / dt).round() as usize).clamp(1, n);
        let strike_val = face_f64 * opt.price_pct_of_par.to_f64().unwrap_or(100.0) / 100.0;
        match opt.option_type {
            EmbeddedOptionType::Call => {
                call_strikes[idx] = Some(call_strikes[idx].map_or(strike_val, |p: f64| p.min(strike_val)));
            }
            EmbeddedOptionType::Put => {
                put_strikes[idx] = Some(put_strikes[idx].map_or(strike_val, |p: f64| p.max(strike_val)));
            }
        }
    }

    Ok(tree.price_backward(&step_cashflows, &call_strikes, &put_strikes, oas, include_options))
}

fn solve_oas_bisection(
    tree: &ShortRateTree,
    step_cashflows: &[f64],
    calls: &[Option<f64>],
    puts: &[Option<f64>],
    target_dirty: f64,
) -> Result<f64> {
    let mut lo = -0.30;
    let mut hi = 1.00;
    let f_lo = tree.price_backward(step_cashflows, calls, puts, lo, true) - target_dirty;
    let f_hi = tree.price_backward(step_cashflows, calls, puts, hi, true) - target_dirty;
    if f_lo * f_hi > 0.0 {
        return Err(PricingError::ConvergenceFailure {
            target: "oas",
            iterations: 0,
            residual: format!("OAS not bracketed on [-30%, 100%]: f_lo={f_lo:.3}, f_hi={f_hi:.3}"),
        });
    }
    for _ in 0..80 {
        let mid = 0.5 * (lo + hi);
        let f_mid = tree.price_backward(step_cashflows, calls, puts, mid, true) - target_dirty;
        if f_mid.abs() < 1e-10 * target_dirty.max(1.0) {
            return Ok(mid);
        }
        if f_mid > 0.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(0.5 * (lo + hi))
}
