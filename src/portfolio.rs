use chrono::NaiveDate;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::batch::{execute_job, BatchPricingJob};
use crate::error::{PricingError, Result};
use crate::instrument::BondSpec;
use crate::market::{CurvePoint, YieldCurve};
use crate::pricing::{price_from_curve, Compounding, KeyRateDuration, PricingOutput};

/// Weighted holding position inside an institutional fixed-income portfolio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioPosition {
    pub job: BatchPricingJob,
    /// Number of bond units held (positive = long, negative = short hedge).
    pub units: f64,
}

/// Aggregated portfolio valuation and risk profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioRiskSummary {
    pub settlement_date: NaiveDate,
    pub num_positions: usize,
    pub total_clean_market_value: f64,
    pub total_dirty_market_value: f64,
    pub total_accrued_interest: f64,
    pub portfolio_modified_duration: f64,
    pub portfolio_convexity: f64,
    /// Total dollar value of a 1bp yield increase (`sum(units * dv01_position)`).
    pub total_dv01: f64,
    pub weighted_avg_ytm: f64,
    pub weighted_avg_z_spread_bps: Option<f64>,
    pub key_rate_durations: Vec<KeyRateDuration>,
    pub position_outputs: Vec<PricingOutput>,
}

/// Yield-curve scenario definition (tenor-dependent rate shifts in basis points).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveScenario {
    pub name: String,
    /// `(tenor_years, shift_bps)` sorted knots linearly interpolated across the curve.
    pub tenor_shifts_bps: Vec<(f64, f64)>,
}

/// Scenario stress result comparing full repricing PnL vs 2nd-order Taylor duration/convexity attribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioStressResult {
    pub scenario_name: String,
    pub base_dirty_value: f64,
    pub stressed_dirty_value: f64,
    pub actual_pnl: f64,
    pub actual_pnl_pct: f64,
    pub first_order_dv01_pnl: Option<f64>,
    pub second_order_convexity_pnl: Option<f64>,
    pub taylor_attribution_residual: Option<f64>,
}

/// DV01-neutral hedging recommendation using a liquid benchmark instrument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeRecommendation {
    pub portfolio_dv01: f64,
    pub hedge_instrument_id: String,
    pub hedge_unit_dv01: f64,
    /// Signed units of hedge bond to trade (negative = short to hedge long duration).
    pub hedge_units_required: f64,
    pub hedge_dirty_notional: f64,
    /// Post-hedge residual DV01 (mathematically 0.0).
    pub post_hedge_net_dv01: f64,
}

/// 3-Factor (Level, Slope, Curvature) Quasi-Monte-Carlo VaR configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FactorVarConfig {
    /// Horizon daily/10-day volatility in bps for parallel Level shifts (default 25 bps = 10-day 1-sigma).
    pub sigma_level_bps: f64,
    pub sigma_slope_bps: f64,
    pub sigma_curvature_bps: f64,
    pub num_paths: usize,
}

impl Default for FactorVarConfig {
    fn default() -> Self {
        Self {
            sigma_level_bps: 25.0,
            sigma_slope_bps: 12.0,
            sigma_curvature_bps: 8.0,
            num_paths: 1_000,
        }
    }
}

/// Deterministic Halton QMC Portfolio Value-at-Risk and Expected Shortfall (CVaR) report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VarRiskReport {
    pub num_paths: usize,
    pub base_dirty_value: f64,
    pub var_95: f64,
    pub var_99: f64,
    pub cvar_99: f64,
    pub max_simulated_loss: f64,
    pub mean_simulated_pnl: f64,
}

/// Aggregates position-level valuations into exact portfolio market values, DV01, duration,
/// convexity, and bucketed Key Rate Durations.
pub fn analyze_portfolio(
    positions: &[PortfolioPosition],
    curve: Option<&YieldCurve>,
) -> Result<PortfolioRiskSummary> {
    if positions.is_empty() {
        return Err(PricingError::InvalidInstrument(
            "portfolio must contain at least one position".into(),
        ));
    }

    let outputs: Result<Vec<PricingOutput>> = positions
        .par_iter()
        .map(|pos| execute_job(&pos.job, curve))
        .collect();
    let outputs = outputs?;

    let mut total_clean = 0.0;
    let mut total_dirty = 0.0;
    let mut total_acc = 0.0;
    let mut total_dv01 = 0.0;
    let mut weighted_dur = 0.0;
    let mut weighted_conv = 0.0;
    let mut weighted_ytm = 0.0;
    let mut weighted_z = 0.0;
    let mut z_weight = 0.0;

    let krd_len = outputs.first().map_or(0, |o| o.key_rate_durations.len());
    let mut krd_weighted = vec![0.0; krd_len];

    for (pos, out) in positions.iter().zip(outputs.iter()) {
        let u = pos.units;
        let mv_dirty = u * out.dirty_price;
        total_clean += u * out.clean_price;
        total_dirty += mv_dirty;
        total_acc += u * out.accrued_interest;
        total_dv01 += u * out.dv01_position;
        weighted_dur += mv_dirty * out.modified_duration;
        weighted_conv += mv_dirty * out.convexity;
        weighted_ytm += mv_dirty * out.ytm;
        if let Some(z) = out.z_spread_bps {
            weighted_z += mv_dirty * z;
            z_weight += mv_dirty;
        }
        for (i, k) in out.key_rate_durations.iter().enumerate() {
            if i < krd_weighted.len() {
                krd_weighted[i] += mv_dirty * k.duration;
            }
        }
    }

    let denom = if total_dirty.abs() > 1e-12 {
        total_dirty
    } else {
        1.0
    };
    let key_rate_durations = if krd_len > 0 {
        outputs[0]
            .key_rate_durations
            .iter()
            .enumerate()
            .map(|(i, k)| KeyRateDuration {
                tenor_years: k.tenor_years,
                duration: krd_weighted[i] / denom,
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(PortfolioRiskSummary {
        settlement_date: positions[0].job.settlement_date,
        num_positions: positions.len(),
        total_clean_market_value: total_clean,
        total_dirty_market_value: total_dirty,
        total_accrued_interest: total_acc,
        portfolio_modified_duration: weighted_dur / denom,
        portfolio_convexity: weighted_conv / denom,
        total_dv01,
        weighted_avg_ytm: weighted_ytm / denom,
        weighted_avg_z_spread_bps: if z_weight.abs() > 1e-12 {
            Some(weighted_z / z_weight)
        } else {
            None
        },
        key_rate_durations,
        position_outputs: outputs,
    })
}

/// Standard institutional curve stress scenarios (parallel, steepener, flattener, butterfly).
pub fn standard_stress_scenarios() -> Vec<CurveScenario> {
    vec![
        CurveScenario {
            name: "Parallel +100 bps".into(),
            tenor_shifts_bps: vec![(0.25, 100.0), (30.0, 100.0)],
        },
        CurveScenario {
            name: "Parallel -100 bps".into(),
            tenor_shifts_bps: vec![(0.25, -100.0), (30.0, -100.0)],
        },
        CurveScenario {
            name: "Bear Steepener (2s10s +75bp)".into(),
            tenor_shifts_bps: vec![(0.25, 10.0), (2.0, 25.0), (10.0, 100.0), (30.0, 115.0)],
        },
        CurveScenario {
            name: "Bull Flattener (Long Rally -80bp)".into(),
            tenor_shifts_bps: vec![(0.25, -10.0), (2.0, -25.0), (10.0, -85.0), (30.0, -95.0)],
        },
        CurveScenario {
            name: "Butterfly Twist (Belly +60bp)".into(),
            tenor_shifts_bps: vec![(0.25, -20.0), (2.0, 20.0), (5.0, 60.0), (10.0, 15.0), (30.0, -25.0)],
        },
    ]
}

/// Applies a `CurveScenario` to a `YieldCurve` by linearly interpolating tenor shifts in bps.
pub fn apply_scenario(curve: &YieldCurve, scenario: &CurveScenario) -> Result<YieldCurve> {
    if scenario.tenor_shifts_bps.is_empty() {
        return Ok(curve.clone());
    }
    let mut knots = scenario.tenor_shifts_bps.clone();
    knots.sort_by(|a, b| a.0.total_cmp(&b.0));

    let shift_at = |t: f64| -> f64 {
        if t <= knots[0].0 {
            return knots[0].1 / 10_000.0;
        }
        let last = knots[knots.len() - 1];
        if t >= last.0 {
            return last.1 / 10_000.0;
        }
        let idx = knots.partition_point(|k| k.0 < t);
        let k0 = knots[idx - 1];
        let k1 = knots[idx];
        let w = (t - k0.0) / (k1.0 - k0.0);
        (k0.1 + w * (k1.1 - k0.1)) / 10_000.0
    };

    let shifted_points: Vec<CurvePoint> = curve
        .points
        .iter()
        .map(|p| CurvePoint {
            tenor_years: p.tenor_years,
            zero_rate: p.zero_rate + shift_at(p.tenor_years),
        })
        .collect();

    YieldCurve::new(curve.as_of, shifted_points, curve.interpolation)
}

/// Runs deterministic stress scenarios holding each bond's Z-spread constant over the stressed curve.
pub fn run_stress_tests(
    positions: &[PortfolioPosition],
    base_curve: &YieldCurve,
    scenarios: &[CurveScenario],
) -> Result<Vec<ScenarioStressResult>> {
    let base_summary = analyze_portfolio(positions, Some(base_curve))?;
    let base_val = base_summary.total_dirty_market_value;

    // Precompute true effective curve duration & convexity via +/- 1bp parallel curve shifts
    // (correctly captures floating-rate coupon resets as well as fixed-cashflow discounting).
    let eps_y = 1e-4;
    let c_up = base_curve.bumped_tent(None, 0.0, 0.0, eps_y);
    let c_dn = base_curve.bumped_tent(None, 0.0, 0.0, -eps_y);
    let mut pv_up_1bp = 0.0;
    let mut pv_dn_1bp = 0.0;
    for (pos, base_out) in positions.iter().zip(base_summary.position_outputs.iter()) {
        let z = base_out.z_spread_bps.unwrap_or(0.0) / 10_000.0;
        let out_up = price_from_curve(&pos.job.bond, pos.job.settlement_date, &c_up, z, pos.job.compounding)?;
        let out_dn = price_from_curve(&pos.job.bond, pos.job.settlement_date, &c_dn, z, pos.job.compounding)?;
        pv_up_1bp += pos.units * out_up.dirty_price;
        pv_dn_1bp += pos.units * out_dn.dirty_price;
    }
    let eff_curve_dur = (pv_dn_1bp - pv_up_1bp) / (2.0 * eps_y * base_val);
    let eff_curve_conv = (pv_dn_1bp + pv_up_1bp - 2.0 * base_val) / (base_val * eps_y * eps_y);

    let mut results = Vec::with_capacity(scenarios.len());
    for scen in scenarios {
        let shocked_curve = apply_scenario(base_curve, scen)?;
        let mut stressed_val = 0.0;
        for (pos, base_out) in positions.iter().zip(base_summary.position_outputs.iter()) {
            let z = base_out.z_spread_bps.unwrap_or(0.0) / 10_000.0;
            let shocked_out = price_from_curve(
                &pos.job.bond,
                pos.job.settlement_date,
                &shocked_curve,
                z,
                pos.job.compounding,
            )?;
            stressed_val += pos.units * shocked_out.dirty_price;
        }
        let actual_pnl = stressed_val - base_val;

        // If scenario is uniform parallel shift, compute exact 1st & 2nd order Taylor attribution
        let is_parallel = scen
            .tenor_shifts_bps
            .windows(2)
            .all(|w| (w[0].1 - w[1].1).abs() < 1e-9);
        let (first_order, second_order, residual) = if is_parallel && !scen.tenor_shifts_bps.is_empty() {
            let dy = scen.tenor_shifts_bps[0].1 / 10_000.0;
            let d1 = -eff_curve_dur * base_val * dy;
            let d2 = 0.5 * eff_curve_conv * base_val * dy * dy;
            (Some(d1), Some(d2), Some((actual_pnl - (d1 + d2)).abs()))
        } else {
            (None, None, None)
        };

        results.push(ScenarioStressResult {
            scenario_name: scen.name.clone(),
            base_dirty_value: base_val,
            stressed_dirty_value: stressed_val,
            actual_pnl,
            actual_pnl_pct: (actual_pnl / base_val.abs().max(1.0)) * 100.0,
            first_order_dv01_pnl: first_order,
            second_order_convexity_pnl: second_order,
            taylor_attribution_residual: residual,
        });
    }
    Ok(results)
}

/// Computes the exact DV01-neutral hedge ratio using a benchmark hedging bond.
pub fn compute_dv01_hedge(
    summary: &PortfolioRiskSummary,
    hedge_bond: &BondSpec,
    hedge_yield: f64,
    curve: Option<&YieldCurve>,
) -> Result<HedgeRecommendation> {
    let hedge_out = crate::pricing::price_from_yield(
        hedge_bond,
        summary.settlement_date,
        hedge_yield,
        Compounding::Periodic,
        curve,
    )?;
    if hedge_out.dv01_position.abs() < 1e-12 {
        return Err(PricingError::InvalidInstrument(
            "hedge bond DV01 is zero".into(),
        ));
    }
    let hedge_units = -summary.total_dv01 / hedge_out.dv01_position;
    let net_dv01 = summary.total_dv01 + hedge_units * hedge_out.dv01_position;
    Ok(HedgeRecommendation {
        portfolio_dv01: summary.total_dv01,
        hedge_instrument_id: hedge_bond.id.clone(),
        hedge_unit_dv01: hedge_out.dv01_position,
        hedge_units_required: hedge_units,
        hedge_dirty_notional: hedge_units * hedge_out.dirty_price,
        post_hedge_net_dv01: net_dv01,
    })
}

/// Computes deterministic 3-factor (Level, Slope, Curvature) Quasi-Monte-Carlo VaR and CVaR
/// using Halton low-discrepancy sequences (bases 2, 3, 5) and full discount-curve repricing.
pub fn compute_qmc_factor_var(
    positions: &[PortfolioPosition],
    base_curve: &YieldCurve,
    config: FactorVarConfig,
) -> Result<VarRiskReport> {
    if config.num_paths < 50 {
        return Err(PricingError::InvalidMarketData(
            "num_paths must be >= 50 for VaR estimation".into(),
        ));
    }
    let summary = analyze_portfolio(positions, Some(base_curve))?;
    let base_val = summary.total_dirty_market_value;

    let mut precomputed = Vec::with_capacity(positions.len());
    for (pos, out) in positions.iter().zip(summary.position_outputs.iter()) {
        let sched = crate::schedule::generate_schedule(
            &pos.job.bond,
            pos.job.settlement_date,
            Some(base_curve),
        )?;
        let nodes = crate::schedule::to_discount_nodes(
            &pos.job.bond,
            &sched,
            pos.job.settlement_date,
            None,
            None,
        )?;
        let z = out.z_spread_bps.unwrap_or(0.0) / 10_000.0;
        precomputed.push((nodes, z, pos.units));
    }

    let mut losses: Vec<f64> = (1..=config.num_paths)
        .into_par_iter()
        .map(|idx| {
            let z_lvl = inv_norm_cdf(halton(idx, 2));
            let z_slp = inv_norm_cdf(halton(idx, 3));
            let z_crv = inv_norm_cdf(halton(idx, 5));

            let s_lvl = (config.sigma_level_bps / 10_000.0) * z_lvl;
            let s_slp = (config.sigma_slope_bps / 10_000.0) * z_slp;
            let s_crv = (config.sigma_curvature_bps / 10_000.0) * z_crv;

            let mut path_pv = 0.0;
            for (nodes, z_spread, units) in &precomputed {
                let mut bond_pv = 0.0;
                for n in nodes {
                    let t = n.time_years;
                    let slope_load = ((t - 3.5) / 3.0).tanh();
                    let curv_load = 2.0 * (-((t - 5.0) * (t - 5.0)) / 12.0).exp() - 0.6;
                    let shift = s_lvl + s_slp * slope_load + s_crv * curv_load;
                    let df = base_curve.discount_factor(t) * (-(z_spread + shift) * t).exp();
                    bond_pv += n.amount * df;
                }
                path_pv += units * bond_pv;
            }
            base_val - path_pv
        })
        .collect();

    let mean_pnl = -losses.iter().sum::<f64>() / (losses.len() as f64);
    losses.sort_by(|a, b| a.total_cmp(b));

    let idx95 = ((0.95 * (losses.len() - 1) as f64).ceil() as usize).min(losses.len() - 1);
    let idx99 = ((0.99 * (losses.len() - 1) as f64).ceil() as usize).min(losses.len() - 1);
    let tail_slice = &losses[idx99..];
    let cvar_99 = tail_slice.iter().sum::<f64>() / (tail_slice.len().max(1) as f64);

    Ok(VarRiskReport {
        num_paths: config.num_paths,
        base_dirty_value: base_val,
        var_95: losses[idx95].max(0.0),
        var_99: losses[idx99].max(0.0),
        cvar_99: cvar_99.max(losses[idx99].max(0.0)),
        max_simulated_loss: *losses.last().unwrap_or(&0.0),
        mean_simulated_pnl: mean_pnl,
    })
}

#[inline]
fn halton(mut index: usize, base: usize) -> f64 {
    let mut f = 1.0f64;
    let mut r = 0.0f64;
    let b = base as f64;
    while index > 0 {
        f /= b;
        r += f * ((index % base) as f64);
        index /= base;
    }
    r.clamp(1e-12, 1.0 - 1e-12)
}

/// Acklam rational approximation for standard normal inverse CDF (error < 1.15e-9).
#[inline]
fn inv_norm_cdf(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969683028665376e+01,
        2.209460984245205e+02,
        -2.759285104469687e+02,
        1.383577518672690e+02,
        -3.066479806614716e+01,
        2.506628277459239e+00,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e+01,
        1.615858368580409e+02,
        -1.556989798598866e+02,
        6.680131188771972e+01,
        -1.328068155288572e+01,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e+00,
        -2.549732539343734e+00,
        4.374664141464968e+00,
        2.938163982698783e+00,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e+00,
        3.754408661907416e+00,
    ];

    let p_low = 0.02425;
    let p_high = 1.0 - p_low;
    if p < p_low {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= p_high {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}
