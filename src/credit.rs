use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};

use crate::daycount::{year_fraction_f64, DayCountContext};
use crate::error::{PricingError, Result};
use crate::instrument::BondSpec;
use crate::market::YieldCurve;
use crate::pricing::price_from_curve;
use crate::pricing::Compounding;
use crate::schedule::{generate_schedule, to_discount_nodes};

/// Piecewise-constant hazard-rate intensity node `(tenor_years, annual_hazard_rate)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HazardNode {
    pub tenor_years: f64,
    pub hazard_rate: f64,
}

/// Reduced-form credit survival curve with piecewise-constant hazard intensity `lambda(t)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurvivalCurve {
    pub as_of: NaiveDate,
    pub recovery_rate: f64,
    pub nodes: Vec<HazardNode>,
}

/// Credit-adjusted bond valuation and default-risk sensitivity report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreditRiskOutput {
    pub bond_id: String,
    pub risk_free_dirty_price: f64,
    pub credit_risky_dirty_price: f64,
    pub credit_risky_clean_price: f64,
    /// Credit Valuation / Expected Loss Adjustment (`risk_free - credit_risky >= 0` when R < 1).
    pub credit_loss_adjustment: f64,
    /// Credit Spread 01: loss per +1bp upward shift in credit spread.
    pub cs01_position: f64,
    /// Instantaneous Jump-to-Default loss: `credit_risky_dirty_price - recovery_rate * face_value`.
    pub jump_to_default_loss: f64,
    pub survival_to_maturity: f64,
    pub cumulative_pd_to_maturity: f64,
    pub implied_credit_spread_bps: f64,
}

impl SurvivalCurve {
    pub fn from_hazard_nodes(
        as_of: NaiveDate,
        mut nodes: Vec<HazardNode>,
        recovery_rate: f64,
    ) -> Result<Self> {
        if !(0.0..1.0).contains(&recovery_rate) {
            return Err(PricingError::InvalidMarketData(format!(
                "recovery_rate must lie in [0.0, 1.0) (got {recovery_rate})"
            )));
        }
        if nodes.is_empty() {
            return Err(PricingError::InvalidMarketData(
                "survival curve requires at least one hazard node".into(),
            ));
        }
        for n in &nodes {
            if !n.tenor_years.is_finite() || n.tenor_years <= 0.0 || !n.hazard_rate.is_finite() || n.hazard_rate < 0.0 {
                return Err(PricingError::InvalidMarketData(format!(
                    "invalid hazard node: tenor={}, lambda={}",
                    n.tenor_years, n.hazard_rate
                )));
            }
        }
        nodes.sort_by(|a, b| a.tenor_years.total_cmp(&b.tenor_years));
        Ok(Self {
            as_of,
            recovery_rate,
            nodes,
        })
    }

    /// Constructs a piecewise-constant hazard curve from market credit spread knots `(tenor_years, spread_bps)`
    /// using the reduced-form credit relation `lambda_k = spread_k / (1 - recovery_rate)`.
    pub fn from_credit_spreads_bps(
        as_of: NaiveDate,
        spread_knots_bps: &[(f64, f64)],
        recovery_rate: f64,
    ) -> Result<Self> {
        if !(0.0..1.0).contains(&recovery_rate) {
            return Err(PricingError::InvalidMarketData(
                "recovery_rate must lie in [0.0, 1.0)".into(),
            ));
        }
        let lgd = 1.0 - recovery_rate;
        let nodes = spread_knots_bps
            .iter()
            .map(|&(t, s_bps)| HazardNode {
                tenor_years: t,
                hazard_rate: (s_bps / 10_000.0).max(0.0) / lgd,
            })
            .collect();
        Self::from_hazard_nodes(as_of, nodes, recovery_rate)
    }

    /// Cumulative integrated hazard `\int_0^t \lambda(u) du`.
    #[inline]
    pub fn integrated_hazard(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 0.0;
        }
        let mut prev_t = 0.0;
        let mut cum = 0.0;
        for n in &self.nodes {
            if t <= n.tenor_years {
                cum += n.hazard_rate * (t - prev_t);
                return cum;
            }
            cum += n.hazard_rate * (n.tenor_years - prev_t);
            prev_t = n.tenor_years;
        }
        let last_lambda = self.nodes.last().unwrap().hazard_rate;
        cum + last_lambda * (t - prev_t)
    }

    /// Survival probability `S(t) = P(tau > t) in (0, 1]`.
    #[inline]
    pub fn survival_prob(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 1.0;
        }
        (-self.integrated_hazard(t)).exp()
    }

    /// Cumulative probability of default `PD(t) = 1 - S(t)`.
    #[inline]
    pub fn cumulative_pd(&self, t: f64) -> f64 {
        1.0 - self.survival_prob(t)
    }

    /// Returns a new curve with credit spreads bumped by `delta_spread_bps`.
    pub fn bumped_spread_bps(&self, delta_spread_bps: f64) -> Self {
        let delta_lambda = (delta_spread_bps / 10_000.0) / (1.0 - self.recovery_rate);
        let nodes = self
            .nodes
            .iter()
            .map(|n| HazardNode {
                tenor_years: n.tenor_years,
                hazard_rate: (n.hazard_rate + delta_lambda).max(0.0),
            })
            .collect();
        Self {
            as_of: self.as_of,
            recovery_rate: self.recovery_rate,
            nodes,
        }
    }
}

fn compute_risky_dirty_price(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    sched: &crate::schedule::BondSchedule,
    nodes: &[crate::schedule::DiscountNode],
    risk_free_curve: &YieldCurve,
    survival_curve: &SurvivalCurve,
) -> Result<f64> {
    let face_f64 = bond.face_value.to_f64().unwrap_or(1000.0);

    let mut pv_promised = 0.0;
    for n in nodes {
        let df = risk_free_curve.discount_factor(n.time_years);
        let s = survival_curve.survival_prob(n.time_years);
        pv_promised += n.amount * df * s;
    }

    let mut pv_recovery = 0.0;
    for cf in &sched.cashflows {
        if cf.payment_date <= settlement_date {
            continue;
        }
        let ctx = DayCountContext {
            ref_start: Some(cf.ref_start),
            ref_end: Some(cf.ref_end),
            frequency: bond.frequency,
            termination_date: Some(bond.maturity_date),
        };
        let t_start = if cf.accrual_start <= settlement_date {
            0.0
        } else {
            year_fraction_f64(bond.day_count, settlement_date, cf.accrual_start, ctx)?
        };
        let t_end = year_fraction_f64(bond.day_count, settlement_date, cf.payment_date, ctx)?;
        if t_end <= t_start {
            continue;
        }
        let rem_notional = cf.remaining_notional_before.to_f64().unwrap_or(face_f64);
        let dt = (t_end - t_start) / 4.0;
        for k in 0..4 {
            let ta = t_start + (k as f64) * dt;
            let tb = ta + dt;
            let t_mid = 0.5 * (ta + tb);
            let d_pd = (survival_curve.survival_prob(ta) - survival_curve.survival_prob(tb)).max(0.0);
            pv_recovery +=
                survival_curve.recovery_rate * rem_notional * risk_free_curve.discount_factor(t_mid) * d_pd;
        }
    }

    Ok(pv_promised + pv_recovery)
}

/// Evaluates credit-adjusted bond valuation, expected recovery, CS01, and Jump-to-Default loss.
pub fn price_credit_risky_bond(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    risk_free_curve: &YieldCurve,
    survival_curve: &SurvivalCurve,
) -> Result<CreditRiskOutput> {
    let rf_out = price_from_curve(bond, settlement_date, risk_free_curve, 0.0, Compounding::Periodic)?;
    let sched = generate_schedule(bond, settlement_date, Some(risk_free_curve))?;
    let nodes = to_discount_nodes(bond, &sched, settlement_date, None, None)?;
    if nodes.is_empty() {
        return Err(PricingError::InvalidDates(
            "no future cashflows remaining for credit valuation".into(),
        ));
    }

    let accrued_f64 = sched.accrued_interest.to_f64().unwrap_or(0.0);
    let face_f64 = bond.face_value.to_f64().unwrap_or(1000.0);
    let maturity_t = nodes.last().unwrap().time_years;

    let risky_dirty = compute_risky_dirty_price(
        bond,
        settlement_date,
        &sched,
        &nodes,
        risk_free_curve,
        survival_curve,
    )?;
    let risky_clean = risky_dirty - accrued_f64;

    let bumped = survival_curve.bumped_spread_bps(1.0);
    let bumped_dirty =
        compute_risky_dirty_price(bond, settlement_date, &sched, &nodes, risk_free_curve, &bumped)?;
    let cs01_position = risky_dirty - bumped_dirty;

    let risky_analytics = crate::pricing::analytics_from_clean_price(
        bond,
        settlement_date,
        risky_clean,
        Compounding::Periodic,
        Some(risk_free_curve),
    )?;

    let survival_mat = survival_curve.survival_prob(maturity_t);
    Ok(CreditRiskOutput {
        bond_id: bond.id.clone(),
        risk_free_dirty_price: rf_out.dirty_price,
        credit_risky_dirty_price: risky_dirty,
        credit_risky_clean_price: risky_clean,
        credit_loss_adjustment: rf_out.dirty_price - risky_dirty,
        cs01_position,
        jump_to_default_loss: risky_dirty - survival_curve.recovery_rate * face_f64,
        survival_to_maturity: survival_mat,
        cumulative_pd_to_maturity: 1.0 - survival_mat,
        implied_credit_spread_bps: risky_analytics.z_spread_bps.unwrap_or(0.0),
    })
}
