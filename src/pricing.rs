use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::{PricingError, Result};
use crate::instrument::{BondSpec, EmbeddedOptionType};
use crate::market::YieldCurve;
use crate::schedule::{generate_schedule, to_discount_nodes, BondSchedule, DiscountNode};

/// Compounding convention used for YTM / YTC / YTP calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Compounding {
    #[default]
    Periodic,
    Continuous,
}

/// Complete pricing and analytical risk metrics for a single bond.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PricingOutput {
    pub bond_id: String,
    pub settlement_date: NaiveDate,
    pub clean_price: f64,
    pub dirty_price: f64,
    pub accrued_interest: f64,
    /// Exact 128-bit Decimal clean price (`dirty_decimal - accrued_decimal`).
    pub clean_price_decimal: Decimal,
    /// Exact 128-bit Decimal dirty price.
    pub dirty_price_decimal: Decimal,
    /// Exact 128-bit Decimal accrued interest.
    pub accrued_interest_decimal: Decimal,
    /// Clean price as percentage of initial face value (e.g. 101.25).
    pub clean_price_pct: f64,
    pub ytm: f64,
    pub ytw: f64,
    pub ytc: Option<f64>,
    pub ytp: Option<f64>,
    pub macaulay_duration: f64,
    pub modified_duration: f64,
    pub dv01_per_100: f64,
    pub dv01_position: f64,
    pub convexity: f64,
    /// Principal-weighted average life (WAL) in years.
    pub weighted_average_life: f64,
    pub z_spread_bps: Option<f64>,
    pub g_spread_bps: Option<f64>,
    pub key_rate_durations: Vec<KeyRateDuration>,
    pub solver_iterations: u32,
    pub is_ex_dividend: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct KeyRateDuration {
    pub tenor_years: f64,
    pub duration: f64,
}

/// Neumaier compensated summation for minimizing floating-point cancellation across many cashflows.
#[inline]
fn neumaier_add(sum: &mut f64, comp: &mut f64, val: f64) {
    let t = *sum + val;
    if sum.abs() >= val.abs() {
        *comp += (*sum - t) + val;
    } else {
        *comp += (val - t) + *sum;
    }
    *sum = t;
}

/// Prices a bond using separate OIS discount curve and forward index projection curve (dual-curve framework).
pub fn price_from_dual_curves(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    discount_curve: &YieldCurve,
    forward_curve: &YieldCurve,
    z_spread: f64,
    compounding: Compounding,
) -> Result<PricingOutput> {
    let schedule = generate_schedule(bond, settlement_date, Some(forward_curve))?;
    let nodes = to_discount_nodes(bond, &schedule, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining after settlement_date".into(),
        ));
    }
    let mut pv_sum = 0.0;
    let mut pv_comp = 0.0;
    for n in &nodes {
        let df = discount_curve.discount_factor(n.time_years) * (-z_spread * n.time_years).exp();
        neumaier_add(&mut pv_sum, &mut pv_comp, n.amount * df);
    }
    let dirty_price = pv_sum + pv_comp;
    let freq = bond.frequency.periods_per_year();
    let (ytm, iters) = solve_yield(&nodes, dirty_price, compounding, freq)?;
    let (_, d1, d2, weighted_t) = evaluate_price_and_derivatives(&nodes, ytm, compounding, freq);

    assemble_output(
        bond,
        &schedule,
        &nodes,
        settlement_date,
        dirty_price,
        ytm,
        d1,
        d2,
        weighted_t,
        compounding,
        Some(discount_curve),
        iters,
    )
}

/// Computes the Par-Par Asset Swap Spread (ASW) in basis points over an OIS discount curve
/// for a bond observed at `market_clean_price`.
pub fn compute_par_asset_swap_spread_bps(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    market_clean_price: f64,
    ois_curve: &YieldCurve,
) -> Result<f64> {
    let sched = generate_schedule(bond, settlement_date, Some(ois_curve))?;
    let nodes = to_discount_nodes(bond, &sched, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining for ASW calculation".into(),
        ));
    }
    let acc_f64 = sched.accrued_interest.to_f64().unwrap_or(0.0);
    let market_dirty = market_clean_price + acc_f64;
    let face_f64 = bond.face_value.to_f64().unwrap_or(1000.0);

    let mut pv_bond_ois = 0.0;
    let mut annuity = 0.0;
    let mut prev_t = 0.0;
    for n in &nodes {
        let df = ois_curve.discount_factor(n.time_years);
        pv_bond_ois += n.amount * df;
        let dt = (n.time_years - prev_t).max(0.0);
        annuity += dt * face_f64 * df;
        prev_t = n.time_years;
    }
    if annuity <= 1e-12 {
        return Err(PricingError::NumericOverflow {
            context: "zero swap annuity in ASW spread",
        });
    }
    Ok(((pv_bond_ois - market_dirty) / annuity) * 10_000.0)
}

/// Yield compounding basis for deterministic conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum YieldBasis {
    AnnualEffective,
    NominalPeriodic(u32),
    Continuous,
}

/// Converts a yield rate deterministically between `AnnualEffective`, `NominalPeriodic(m)`, and `Continuous`.
pub fn convert_yield_basis(rate: f64, from: YieldBasis, to: YieldBasis) -> Result<f64> {
    if !rate.is_finite() {
        return Err(PricingError::InvalidMarketData("yield rate must be finite".into()));
    }
    let eff_annual = match from {
        YieldBasis::AnnualEffective => rate,
        YieldBasis::NominalPeriodic(m) => {
            if m == 0 {
                return Err(PricingError::InvalidInstrument("compounding frequency cannot be 0".into()));
            }
            let mf = m as f64;
            (1.0 + rate / mf).powf(mf) - 1.0
        }
        YieldBasis::Continuous => rate.exp() - 1.0,
    };
    if eff_annual <= -1.0 {
        return Err(PricingError::InvalidMarketData("effective annual yield <= -100%".into()));
    }
    let out = match to {
        YieldBasis::AnnualEffective => eff_annual,
        YieldBasis::NominalPeriodic(m) => {
            if m == 0 {
                return Err(PricingError::InvalidInstrument("compounding frequency cannot be 0".into()));
            }
            let mf = m as f64;
            mf * ((1.0 + eff_annual).powf(1.0 / mf) - 1.0)
        }
        YieldBasis::Continuous => (1.0 + eff_annual).ln(),
    };
    Ok(out)
}

/// Evaluates `P(y)`, `dP/dy`, and `d^2P/dy^2` analytically in a single pass over stack-allocated nodes.
#[inline]
pub fn evaluate_price_and_derivatives(
    nodes: &[DiscountNode],
    yield_rate: f64,
    compounding: Compounding,
    freq_per_year: u32,
) -> (f64, f64, f64, f64) {
    let mut pv_sum = 0.0;
    let mut pv_comp = 0.0;
    let mut d1_sum = 0.0;
    let mut d1_comp = 0.0;
    let mut d2_sum = 0.0;
    let mut d2_comp = 0.0;
    let mut w_t_sum = 0.0;
    let mut w_t_comp = 0.0;

    match compounding {
        Compounding::Continuous => {
            for n in nodes {
                let t = n.time_years;
                let df = (-yield_rate * t).exp();
                let pv = n.amount * df;
                neumaier_add(&mut pv_sum, &mut pv_comp, pv);
                neumaier_add(&mut w_t_sum, &mut w_t_comp, t * pv);
                neumaier_add(&mut d1_sum, &mut d1_comp, -t * pv);
                neumaier_add(&mut d2_sum, &mut d2_comp, t * t * pv);
            }
        }
        Compounding::Periodic => {
            let m = freq_per_year as f64;
            let base = 1.0 + yield_rate / m;
            let inv_base = 1.0 / base;
            let inv_base2 = inv_base * inv_base;
            for n in nodes {
                let t = n.time_years;
                let k = m * t;
                let df = base.powf(-k);
                let pv = n.amount * df;
                neumaier_add(&mut pv_sum, &mut pv_comp, pv);
                neumaier_add(&mut w_t_sum, &mut w_t_comp, t * pv);
                // d(DF)/dy = -t * DF / (1 + y/m)
                let d1 = -t * pv * inv_base;
                // d^2(DF)/dy^2 = t * (t + 1/m) * DF / (1 + y/m)^2
                let d2 = t * (t + 1.0 / m) * pv * inv_base2;
                neumaier_add(&mut d1_sum, &mut d1_comp, d1);
                neumaier_add(&mut d2_sum, &mut d2_comp, d2);
            }
        }
    }

    (
        pv_sum + pv_comp,
        d1_sum + d1_comp,
        d2_sum + d2_comp,
        w_t_sum + w_t_comp,
    )
}

/// Solves for yield given a target `dirty_price` using Halley's method (cubic convergence)
/// with Brent's method fallback if outside the local attraction basin.
pub fn solve_yield(
    nodes: &[DiscountNode],
    target_dirty_price: f64,
    compounding: Compounding,
    freq_per_year: u32,
) -> Result<(f64, u32)> {
    if nodes.is_empty() {
        return Err(PricingError::InvalidInstrument(
            "cannot solve yield with zero future cashflows".into(),
        ));
    }
    if target_dirty_price <= 0.0 || !target_dirty_price.is_finite() {
        return Err(PricingError::InvalidMarketData(format!(
            "target dirty price must be positive and finite (got {target_dirty_price})"
        )));
    }

    let min_y = match compounding {
        Compounding::Periodic => -(freq_per_year as f64) * 0.98,
        Compounding::Continuous => -0.98,
    };
    let max_y = 5.0; // 500% yield upper bound
    let tol = 1e-13 * target_dirty_price.max(1.0);

    // Heuristic initial guess near par yield
    let mut y = 0.06f64.clamp(min_y + 1e-4, max_y - 1e-4);

    // Phase 1: Halley's third-order method (typically converges in 3-5 iterations)
    for iter in 1..=32 {
        let (p, dp, d2p, _) = evaluate_price_and_derivatives(nodes, y, compounding, freq_per_year);
        let f = p - target_dirty_price;
        if f.abs() <= tol {
            return Ok((y, iter));
        }
        if dp.abs() < 1e-15 {
            break;
        }
        let denom = 2.0 * dp * dp - f * d2p;
        let step = if denom.abs() > 1e-18 {
            (2.0 * f * dp) / denom
        } else {
            f / dp
        };
        let next_y = y - step;
        if !next_y.is_finite() || next_y <= min_y || next_y >= max_y {
            break;
        }
        if (next_y - y).abs() <= 1e-14 {
            let (p_check, _, _, _) =
                evaluate_price_and_derivatives(nodes, next_y, compounding, freq_per_year);
            if (p_check - target_dirty_price).abs() <= tol * 10.0 {
                return Ok((next_y, iter));
            }
        }
        y = next_y;
    }

    // Phase 2: Safeguarded Brent's method across [min_y + eps, max_y]
    brent_solve(
        |rate| {
            let (p, _, _, _) =
                evaluate_price_and_derivatives(nodes, rate, compounding, freq_per_year);
            p - target_dirty_price
        },
        min_y + 1e-6,
        max_y,
        tol,
        "yield",
    )
}

/// Solves for Z-spread (continuously compounded additive spread over the zero curve) from dirty price.
pub fn solve_z_spread(
    nodes: &[DiscountNode],
    curve: &YieldCurve,
    target_dirty_price: f64,
) -> Result<(f64, u32)> {
    if nodes.is_empty() || target_dirty_price <= 0.0 {
        return Err(PricingError::InvalidMarketData(
            "invalid nodes or target price for Z-spread".into(),
        ));
    }
    let tol = 1e-12 * target_dirty_price.max(1.0);
    brent_solve(
        |z| {
            let mut sum = 0.0;
            let mut comp = 0.0;
            for n in nodes {
                let df = curve.discount_factor(n.time_years) * (-z * n.time_years).exp();
                neumaier_add(&mut sum, &mut comp, n.amount * df);
            }
            (sum + comp) - target_dirty_price
        },
        -0.50,
        2.00,
        tol,
        "z_spread",
    )
}

/// Prices a bond from an explicit yield `ytm` and returns complete risk analytics.
pub fn price_from_yield(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    ytm: f64,
    compounding: Compounding,
    benchmark_curve: Option<&YieldCurve>,
) -> Result<PricingOutput> {
    let schedule = generate_schedule(bond, settlement_date, benchmark_curve)?;
    let nodes = to_discount_nodes(bond, &schedule, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining after settlement_date".into(),
        ));
    }
    let freq = bond.frequency.periods_per_year();
    let (dirty_price, d1, d2, weighted_t) =
        evaluate_price_and_derivatives(&nodes, ytm, compounding, freq);

    assemble_output(
        bond,
        &schedule,
        &nodes,
        settlement_date,
        dirty_price,
        ytm,
        d1,
        d2,
        weighted_t,
        compounding,
        benchmark_curve,
        1,
    )
}

/// Computes implied YTM, YTC, YTP, YTW, and full risk metrics from an observed market `clean_price`.
pub fn analytics_from_clean_price(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    clean_price: f64,
    compounding: Compounding,
    benchmark_curve: Option<&YieldCurve>,
) -> Result<PricingOutput> {
    let schedule = generate_schedule(bond, settlement_date, benchmark_curve)?;
    let nodes = to_discount_nodes(bond, &schedule, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining after settlement_date".into(),
        ));
    }
    let acc_f64 = schedule
        .accrued_interest
        .to_f64()
        .ok_or(PricingError::NumericOverflow {
            context: "accrued Decimal->f64",
        })?;
    let dirty_price = clean_price + acc_f64;
    let freq = bond.frequency.periods_per_year();
    let (ytm, iters) = solve_yield(&nodes, dirty_price, compounding, freq)?;
    let (_, d1, d2, weighted_t) = evaluate_price_and_derivatives(&nodes, ytm, compounding, freq);

    assemble_output(
        bond,
        &schedule,
        &nodes,
        settlement_date,
        dirty_price,
        ytm,
        d1,
        d2,
        weighted_t,
        compounding,
        benchmark_curve,
        iters,
    )
}

/// Prices a bond off a zero curve plus an optional Z-spread (in decimal, e.g., 0.01 = 100 bps).
pub fn price_from_curve(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    curve: &YieldCurve,
    z_spread: f64,
    compounding: Compounding,
) -> Result<PricingOutput> {
    let schedule = generate_schedule(bond, settlement_date, Some(curve))?;
    let nodes = to_discount_nodes(bond, &schedule, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining after settlement_date".into(),
        ));
    }
    let mut pv_sum = 0.0;
    let mut pv_comp = 0.0;
    for n in &nodes {
        let df = curve.discount_factor(n.time_years) * (-z_spread * n.time_years).exp();
        neumaier_add(&mut pv_sum, &mut pv_comp, n.amount * df);
    }
    let dirty_price = pv_sum + pv_comp;
    let freq = bond.frequency.periods_per_year();
    let (ytm, iters) = solve_yield(&nodes, dirty_price, compounding, freq)?;
    let (_, d1, d2, weighted_t) = evaluate_price_and_derivatives(&nodes, ytm, compounding, freq);

    assemble_output(
        bond,
        &schedule,
        &nodes,
        settlement_date,
        dirty_price,
        ytm,
        d1,
        d2,
        weighted_t,
        compounding,
        Some(curve),
        iters,
    )
}

#[allow(clippy::too_many_arguments)]
fn assemble_output(
    bond: &BondSpec,
    schedule: &BondSchedule,
    nodes: &[DiscountNode],
    settlement_date: NaiveDate,
    dirty_price: f64,
    ytm: f64,
    d1: f64,
    d2: f64,
    weighted_t: f64,
    compounding: Compounding,
    benchmark_curve: Option<&YieldCurve>,
    solver_iterations: u32,
) -> Result<PricingOutput> {
    let face_f64 = bond.face_value.to_f64().ok_or(PricingError::NumericOverflow {
        context: "face_value Decimal->f64",
    })?;
    let accrued_decimal = schedule.accrued_interest;
    let accrued_f64 = accrued_decimal.to_f64().ok_or(PricingError::NumericOverflow {
        context: "accrued Decimal->f64",
    })?;
    let clean_price = dirty_price - accrued_f64;

    // Exact Decimal reconciliation: dirty_decimal = clean_decimal + accrued_decimal identically
    let dirty_decimal = Decimal::from_f64_retain(dirty_price)
        .map(|d| d.round_dp(10))
        .ok_or(PricingError::NumericOverflow {
            context: "dirty_price f64->Decimal",
        })?;
    let accrued_rounded = accrued_decimal.round_dp(10);
    let clean_decimal = dirty_decimal - accrued_rounded;

    let clean_price_pct = (clean_price / face_f64) * 100.0;
    let macaulay_duration = if dirty_price > 0.0 {
        weighted_t / dirty_price
    } else {
        0.0
    };
    let modified_duration = if dirty_price > 0.0 {
        -d1 / dirty_price
    } else {
        0.0
    };
    let convexity = if dirty_price > 0.0 {
        d2 / dirty_price
    } else {
        0.0
    };
    let dv01_position = modified_duration * dirty_price * 1e-4;
    let dv01_per_100 = dv01_position * (100.0 / face_f64);

    // Weighted Average Life (WAL) across future principal cashflows
    let mut wal_num = 0.0;
    let mut wal_den = 0.0;
    for cf in &schedule.cashflows {
        if cf.payment_date > settlement_date && cf.principal_amount > Decimal::ZERO {
            if let Ok(t) = crate::daycount::year_fraction_f64(
                bond.day_count,
                settlement_date,
                cf.payment_date,
                crate::daycount::DayCountContext {
                    ref_start: Some(cf.ref_start),
                    ref_end: Some(cf.ref_end),
                    frequency: bond.frequency,
                    termination_date: Some(bond.maturity_date),
                },
            ) {
                let p = cf.principal_amount.to_f64().unwrap_or(0.0);
                wal_num += t * p;
                wal_den += p;
            }
        }
    }
    let weighted_average_life = if wal_den > 0.0 { wal_num / wal_den } else { 0.0 };

    // Optionality: YTC, YTP, YTW
    let freq = bond.frequency.periods_per_year();
    let mut ytc: Option<f64> = None;
    let mut ytp: Option<f64> = None;
    let mut ytw = ytm;

    for opt in &bond.embedded_options {
        if opt.exercise_date <= settlement_date {
            continue;
        }
        let opt_nodes = to_discount_nodes(
            bond,
            schedule,
            settlement_date,
            Some(opt.exercise_date),
            Some(opt.price_pct_of_par),
        )?;
        if opt_nodes.is_empty() {
            continue;
        }
        if let Ok((opt_y, _)) = solve_yield(&opt_nodes, dirty_price, compounding, freq) {
            match opt.option_type {
                EmbeddedOptionType::Call => {
                    ytc = Some(ytc.map_or(opt_y, |cur| cur.min(opt_y)));
                    ytw = ytw.min(opt_y);
                }
                EmbeddedOptionType::Put => {
                    ytp = Some(ytp.map_or(opt_y, |cur| cur.max(opt_y)));
                }
            }
        }
    }

    // Benchmark curve analytics: Z-spread, G-spread, and Key Rate Durations
    let (z_spread_bps, g_spread_bps, key_rate_durations) = if let Some(curve) = benchmark_curve {
        let z_bps = solve_z_spread(nodes, curve, dirty_price)
            .ok()
            .map(|(z, _)| z * 10_000.0);
        let mat_t = nodes.last().map_or(0.0, |n| n.time_years);
        let g_bps = if mat_t > 0.0 {
            Some((ytm - curve.zero_rate(mat_t)) * 10_000.0)
        } else {
            None
        };
        let krd = compute_key_rate_durations(nodes, curve, dirty_price);
        (z_bps, g_bps, krd)
    } else {
        (None, None, Vec::new())
    };

    Ok(PricingOutput {
        bond_id: bond.id.clone(),
        settlement_date,
        clean_price,
        dirty_price,
        accrued_interest: accrued_f64,
        clean_price_decimal: clean_decimal,
        dirty_price_decimal: dirty_decimal,
        accrued_interest_decimal: accrued_rounded,
        clean_price_pct,
        ytm,
        ytw,
        ytc,
        ytp,
        macaulay_duration,
        modified_duration,
        dv01_per_100,
        dv01_position,
        convexity,
        weighted_average_life,
        z_spread_bps,
        g_spread_bps,
        key_rate_durations,
        solver_iterations,
        is_ex_dividend: schedule.is_ex_dividend,
    })
}

fn compute_key_rate_durations(
    nodes: &[DiscountNode],
    curve: &YieldCurve,
    base_dirty: f64,
) -> Vec<KeyRateDuration> {
    if base_dirty <= 0.0 {
        return Vec::new();
    }
    const KRD_TENORS: [f64; 6] = [0.25, 1.0, 2.0, 5.0, 10.0, 30.0];
    let bump = 1e-4; // +1 bp
    let z_base = solve_z_spread(nodes, curve, base_dirty)
        .map(|(z, _)| z)
        .unwrap_or(0.0);

    let mut out = Vec::with_capacity(KRD_TENORS.len());
    for (idx, &center) in KRD_TENORS.iter().enumerate() {
        let left = if idx == 0 {
            f64::NEG_INFINITY
        } else {
            KRD_TENORS[idx - 1]
        };
        let right = if idx + 1 == KRD_TENORS.len() {
            f64::INFINITY
        } else {
            KRD_TENORS[idx + 1]
        };
        let bumped_up = curve.bumped_tent(Some(center), left, right, bump);
        let bumped_dn = curve.bumped_tent(Some(center), left, right, -bump);

        let pv_up: f64 = nodes
            .iter()
            .map(|n| n.amount * bumped_up.discount_factor(n.time_years) * (-z_base * n.time_years).exp())
            .sum();
        let pv_dn: f64 = nodes
            .iter()
            .map(|n| n.amount * bumped_dn.discount_factor(n.time_years) * (-z_base * n.time_years).exp())
            .sum();

        let krd = (pv_dn - pv_up) / (2.0 * bump * base_dirty);
        out.push(KeyRateDuration {
            tenor_years: center,
            duration: krd,
        });
    }
    out
}

/// Safeguarded Brent-Dekker root finder for guaranteed convergence on continuous brackets.
fn brent_solve<F>(
    f: F,
    mut a: f64,
    mut b: f64,
    tol: f64,
    target: &'static str,
) -> Result<(f64, u32)>
where
    F: Fn(f64) -> f64,
{
    let mut fa = f(a);
    let mut fb = f(b);
    if fa.abs() <= tol {
        return Ok((a, 0));
    }
    if fb.abs() <= tol {
        return Ok((b, 0));
    }
    if fa * fb > 0.0 {
        return Err(PricingError::ConvergenceFailure {
            target,
            iterations: 0,
            residual: format!("root not bracketed on [{a}, {b}]: fa={fa:.4}, fb={fb:.4}"),
        });
    }

    let mut c = a;
    let mut fc = fa;
    let mut d = b - a;
    let mut e = d;

    for iter in 1..=120 {
        if (fb > 0.0 && fc > 0.0) || (fb < 0.0 && fc < 0.0) {
            c = a;
            fc = fa;
            d = b - a;
            e = d;
        }
        if fc.abs() < fb.abs() {
            a = b;
            b = c;
            c = a;
            fa = fb;
            fb = fc;
            fc = fa;
        }
        let tol1 = 2.0 * f64::EPSILON * b.abs() + 0.5 * 1e-13;
        let xm = 0.5 * (c - b);
        if xm.abs() <= tol1 || fb.abs() <= tol {
            return Ok((b, iter));
        }

        if e.abs() >= tol1 && fa.abs() > fb.abs() {
            let s = fb / fa;
            let (mut p, mut q) = if (a - c).abs() < 1e-15 {
                (2.0 * xm * s, 1.0 - s)
            } else {
                let q1 = fa / fc;
                let r1 = fb / fc;
                (
                    s * (2.0 * xm * q1 * (q1 - r1) - (b - a) * (r1 - 1.0)),
                    (q1 - 1.0) * (r1 - 1.0) * (s - 1.0),
                )
            };
            if p > 0.0 {
                q = -q;
            }
            p = p.abs();
            let min1 = 3.0 * xm * q - (tol1 * q).abs();
            let min2 = (e * q).abs();
            if 2.0 * p < min1.min(min2) {
                e = d;
                d = p / q;
            } else {
                d = xm;
                e = d;
            }
        } else {
            d = xm;
            e = d;
        }
        a = b;
        fa = fb;
        if d.abs() > tol1 {
            b += d;
        } else {
            b += if xm >= 0.0 { tol1 } else { -tol1 };
        }
        fb = f(b);
    }

    Err(PricingError::ConvergenceFailure {
        target,
        iterations: 120,
        residual: format!("{fb:.6e}"),
    })
}
