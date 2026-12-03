use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::calendar::add_months_eom;
use crate::daycount::{year_fraction_decimal, year_fraction_f64, DayCountContext};
use crate::error::{PricingError, Result};
use crate::instrument::{AmortizationSpec, BondSpec, CouponSpec, StubRule};
use crate::market::YieldCurve;

/// Stack-allocated capacity covering up to 64 semi-annual periods (32-year bond) without heap allocation.
pub type CashFlowVec = SmallVec<[CashFlow; 64]>;

/// A single scheduled cash flow on a bond.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashFlow {
    pub accrual_start: NaiveDate,
    pub accrual_end: NaiveDate,
    pub ref_start: NaiveDate,
    pub ref_end: NaiveDate,
    pub payment_date: NaiveDate,
    pub coupon_amount: Decimal,
    pub principal_amount: Decimal,
    pub remaining_notional_before: Decimal,
    pub is_ex_dividend: bool,
}

impl CashFlow {
    #[inline]
    pub fn total_amount(&self) -> Decimal {
        self.coupon_amount + self.principal_amount
    }
}

/// Compact floating-point cashflow representation for the high-throughput discounting kernel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiscountNode {
    /// Year fraction `t_i` from settlement date to cashflow payment date.
    pub time_years: f64,
    /// Total cashflow amount `C_i` (coupon + principal) in currency units.
    pub amount: f64,
}

pub type DiscountNodeVec = SmallVec<[DiscountNode; 64]>;

/// Full generated schedule + exact Decimal accrued interest for a given settlement date.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BondSchedule {
    pub cashflows: CashFlowVec,
    pub accrued_interest: Decimal,
    pub is_ex_dividend: bool,
    pub total_principal_scheduled: Decimal,
}

/// Generates the full deterministic cashflow schedule and exact accrued interest at `settlement_date`.
pub fn generate_schedule(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    forward_curve: Option<&YieldCurve>,
) -> Result<BondSchedule> {
    bond.validate()?;
    let start_date = bond.accrual_start_date();
    if settlement_date > bond.maturity_date {
        return Err(PricingError::InvalidDates(format!(
            "settlement_date ({settlement_date}) exceeds maturity_date ({})",
            bond.maturity_date
        )));
    }

    // Zero-coupon fast path
    if matches!(bond.coupon, CouponSpec::Zero) {
        let principal_idx = match bond.inflation_index_ratio {
            Some(r) if bond.deflation_floor_at_maturity => r.max(Decimal::ONE),
            Some(r) => r,
            None => Decimal::ONE,
        };
        let redemption = bond.face_value * principal_idx * bond.redemption_pct / Decimal::from(100);
        let pay_date = bond.calendar.adjust(bond.maturity_date, bond.payment_bdc);
        let mut cashflows = CashFlowVec::new();
        cashflows.push(CashFlow {
            accrual_start: start_date,
            accrual_end: bond.maturity_date,
            ref_start: start_date,
            ref_end: bond.maturity_date,
            payment_date: pay_date,
            coupon_amount: Decimal::ZERO,
            principal_amount: redemption,
            remaining_notional_before: bond.face_value * principal_idx,
            is_ex_dividend: false,
        });
        return Ok(BondSchedule {
            cashflows,
            accrued_interest: Decimal::ZERO,
            is_ex_dividend: false,
            total_principal_scheduled: bond.face_value * principal_idx,
        });
    }

    let unadj_dates = build_unadjusted_dates(bond)?;
    if unadj_dates.len() < 2 {
        return Err(PricingError::InvalidDates(
            "generated schedule has fewer than 2 boundary dates".into(),
        ));
    }

    let n_periods = unadj_dates.len() - 1;
    let months = bond.frequency.months_per_period();
    let principal_repayments = compute_principal_repayments(bond, &unadj_dates)?;

    let mut cashflows = CashFlowVec::with_capacity(n_periods);
    let mut remaining = bond.face_value;
    let mut total_principal_scheduled = Decimal::ZERO;
    let mut accrued_interest = Decimal::ZERO;
    let mut ex_div_flag = false;

    for i in 0..n_periods {
        let u_start = unadj_dates[i];
        let u_end = unadj_dates[i + 1];

        let acc_start = if i == 0 {
            u_start
        } else {
            bond.calendar.adjust(u_start, bond.accrual_bdc)
        };
        let acc_end = bond.calendar.adjust(u_end, bond.accrual_bdc);
        let pay_date = bond.calendar.adjust(u_end, bond.payment_bdc);

        // Reference notional period for Act/Act ICMA
        let (ref_start, ref_end) = if i == 0 && bond.first_coupon_date.is_some() {
            let rs = add_months_eom(u_end, -months, bond.preserve_eom)?;
            (rs, u_end)
        } else if i == n_periods - 1 && bond.penultimate_coupon_date.is_some() {
            let re = add_months_eom(u_start, months, bond.preserve_eom)?;
            (u_start, re)
        } else if i == 0 {
            let rs = add_months_eom(u_end, -months, bond.preserve_eom)?;
            (rs, u_end)
        } else if i == n_periods - 1 {
            let re = add_months_eom(u_start, months, bond.preserve_eom)?;
            (u_start, re)
        } else {
            (acc_start, acc_end)
        };

        let ctx = DayCountContext {
            ref_start: Some(ref_start),
            ref_end: Some(ref_end),
            frequency: bond.frequency,
            termination_date: Some(bond.maturity_date),
        };

        let fwd_idx = forward_curve.and_then(|curve| {
            let t1 = year_fraction_f64(bond.day_count, settlement_date.min(acc_start), acc_start, ctx).ok()?;
            let t2 = year_fraction_f64(bond.day_count, settlement_date.min(acc_end), acc_end, ctx).ok()?;
            if t2 > t1 && acc_start >= settlement_date {
                // Simply-compounded forward rate over [t1, t2] preserves exact FRN telescoping par identity
                let df1 = curve.discount_factor(t1);
                let df2 = curve.discount_factor(t2);
                let simple_fwd = (df1 / df2 - 1.0) / (t2 - t1);
                Decimal::from_f64_retain(simple_fwd)
            } else {
                None
            }
        });

        let cpn_idx = bond.inflation_index_ratio.unwrap_or(Decimal::ONE);
        let prin_idx = match bond.inflation_index_ratio {
            Some(r) if i == n_periods - 1 && bond.deflation_floor_at_maturity => r.max(Decimal::ONE),
            Some(r) => r,
            None => Decimal::ONE,
        };

        let rate = bond.coupon_rate_at(acc_start, fwd_idx);
        let dcf = year_fraction_decimal(bond.day_count, acc_start, acc_end, ctx)?;
        let coupon_amount = remaining * cpn_idx * rate * dcf;

        let raw_principal = principal_repayments[i];
        let principal_amount = if i == n_periods - 1 {
            raw_principal * prin_idx * bond.redemption_pct / Decimal::from(100)
        } else {
            raw_principal * prin_idx
        };

        // Check ex-dividend cutoff and accrued interest for the active settlement period
        let mut period_ex_div = false;
        if settlement_date >= acc_start && settlement_date < acc_end {
            if bond.ex_dividend_days > 0 {
                let cutoff = bond.calendar.add_business_days(pay_date, -bond.ex_dividend_days)?;
                if settlement_date >= cutoff {
                    period_ex_div = true;
                    ex_div_flag = true;
                    let rem_dcf = year_fraction_decimal(bond.day_count, settlement_date, acc_end, ctx)?;
                    let full_dcf = year_fraction_decimal(bond.day_count, acc_start, acc_end, ctx)?;
                    if full_dcf > Decimal::ZERO {
                        accrued_interest = -(coupon_amount * rem_dcf / full_dcf);
                    }
                }
            }
            if !period_ex_div {
                let acc_dcf = year_fraction_decimal(bond.day_count, acc_start, settlement_date, ctx)?;
                accrued_interest = remaining * cpn_idx * rate * acc_dcf;
            }
        }

        cashflows.push(CashFlow {
            accrual_start: acc_start,
            accrual_end: acc_end,
            ref_start,
            ref_end,
            payment_date: pay_date,
            coupon_amount,
            principal_amount,
            remaining_notional_before: remaining,
            is_ex_dividend: period_ex_div,
        });

        total_principal_scheduled += raw_principal;
        remaining -= raw_principal;
    }

    Ok(BondSchedule {
        cashflows,
        accrued_interest,
        is_ex_dividend: ex_div_flag,
        total_principal_scheduled,
    })
}

/// Converts future cashflows relative to `settlement_date` into compact `DiscountNodeVec`
/// without heap allocation for typical bonds.
pub fn to_discount_nodes(
    bond: &BondSpec,
    schedule: &BondSchedule,
    settlement_date: NaiveDate,
    as_of_cutoff: Option<NaiveDate>,
    override_redemption_pct: Option<Decimal>,
) -> Result<DiscountNodeVec> {
    let mut nodes = DiscountNodeVec::new();
    for cf in &schedule.cashflows {
        if cf.payment_date <= settlement_date {
            continue;
        }
        if cf.is_ex_dividend {
            // Ex-dividend coupon is excluded; only principal (if any) on this date goes to buyer
            if cf.principal_amount > Decimal::ZERO {
                let t = year_fraction_f64(
                    bond.day_count,
                    settlement_date,
                    cf.payment_date,
                    DayCountContext {
                        ref_start: Some(cf.ref_start),
                        ref_end: Some(cf.ref_end),
                        frequency: bond.frequency,
                        termination_date: Some(bond.maturity_date),
                    },
                )?;
                let amt = cf.principal_amount.to_f64().ok_or(PricingError::NumericOverflow {
                    context: "principal Decimal->f64",
                })?;
                nodes.push(DiscountNode {
                    time_years: t,
                    amount: amt,
                });
            }
            continue;
        }

        if let Some(cutoff) = as_of_cutoff {
            if cf.payment_date > cutoff {
                continue;
            }
            if cf.payment_date == cutoff {
                let rem_redemption = cf.remaining_notional_before
                    * override_redemption_pct.unwrap_or(Decimal::from(100))
                    / Decimal::from(100);
                let total = cf.coupon_amount + rem_redemption;
                let t = year_fraction_f64(
                    bond.day_count,
                    settlement_date,
                    cf.payment_date,
                    DayCountContext {
                        ref_start: Some(cf.ref_start),
                        ref_end: Some(cf.ref_end),
                        frequency: bond.frequency,
                        termination_date: Some(cutoff),
                    },
                )?;
                let amt = total.to_f64().ok_or(PricingError::NumericOverflow {
                    context: "cutoff cashflow Decimal->f64",
                })?;
                nodes.push(DiscountNode {
                    time_years: t,
                    amount: amt,
                });
                break;
            }
        }

        let t = year_fraction_f64(
            bond.day_count,
            settlement_date,
            cf.payment_date,
            DayCountContext {
                ref_start: Some(cf.ref_start),
                ref_end: Some(cf.ref_end),
                frequency: bond.frequency,
                termination_date: Some(bond.maturity_date),
            },
        )?;
        let amt = cf
            .total_amount()
            .to_f64()
            .ok_or(PricingError::NumericOverflow {
                context: "cashflow Decimal->f64",
            })?;
        nodes.push(DiscountNode {
            time_years: t,
            amount: amt,
        });
    }

    // Handle embedded option exercise date falling strictly between coupon dates
    if let (Some(cutoff), Some(strike_pct)) = (as_of_cutoff, override_redemption_pct) {
        let already_included = schedule.cashflows.iter().any(|c| c.payment_date == cutoff);
        if !already_included && cutoff > settlement_date {
            if let Some(cf) = schedule
                .cashflows
                .iter()
                .find(|c| c.accrual_start <= cutoff && cutoff < c.accrual_end)
            {
                let ctx = DayCountContext {
                    ref_start: Some(cf.ref_start),
                    ref_end: Some(cf.ref_end),
                    frequency: bond.frequency,
                    termination_date: Some(cutoff),
                };
                let rate = bond.coupon_rate_at(cf.accrual_start, None);
                let stub_acc = cf.remaining_notional_before
                    * rate
                    * year_fraction_decimal(bond.day_count, cf.accrual_start, cutoff, ctx)?;
                let strike_amt = cf.remaining_notional_before * strike_pct / Decimal::from(100);
                let t = year_fraction_f64(bond.day_count, settlement_date, cutoff, ctx)?;
                let amt = (stub_acc + strike_amt)
                    .to_f64()
                    .ok_or(PricingError::NumericOverflow {
                        context: "option exercise Decimal->f64",
                    })?;
                nodes.push(DiscountNode {
                    time_years: t,
                    amount: amt,
                });
            }
        }
    }

    Ok(nodes)
}

fn build_unadjusted_dates(bond: &BondSpec) -> Result<SmallVec<[NaiveDate; 128]>> {
    let start = bond.accrual_start_date();
    let end = bond.maturity_date;
    let months = bond.frequency.months_per_period();
    let mut dates: SmallVec<[NaiveDate; 128]> = SmallVec::new();

    if let (Some(fc), Some(pc)) = (bond.first_coupon_date, bond.penultimate_coupon_date) {
        if fc > pc {
            return Err(PricingError::InvalidDates(
                "first_coupon_date exceeds penultimate_coupon_date".into(),
            ));
        }
        dates.push(start);
        let mut cur = fc;
        while cur <= pc {
            dates.push(cur);
            cur = add_months_eom(cur, months, bond.preserve_eom)?;
        }
        if *dates.last().unwrap() != pc {
            dates.push(pc);
        }
        if pc != end {
            dates.push(end);
        }
        return Ok(dates);
    }

    if let Some(fc) = bond.first_coupon_date {
        dates.push(start);
        let mut cur = fc;
        while cur < end {
            dates.push(cur);
            cur = add_months_eom(cur, months, bond.preserve_eom)?;
        }
        dates.push(end);
        return Ok(dates);
    }

    match bond.stub_rule {
        StubRule::BackwardShortFirst | StubRule::BackwardLongFirst => {
            let mut rev: SmallVec<[NaiveDate; 128]> = SmallVec::new();
            let mut k = 0i32;
            loop {
                let d = add_months_eom(end, -k * months, bond.preserve_eom)?;
                if d <= start {
                    break;
                }
                rev.push(d);
                k += 1;
                if k > 2_000 {
                    return Err(PricingError::InvalidDates(
                        "schedule generation exceeded 2,000 periods".into(),
                    ));
                }
            }
            if matches!(bond.stub_rule, StubRule::BackwardLongFirst) && rev.len() >= 2 {
                // Replace the first interior date so [start, second_interior] forms a long stub
                rev.pop();
            }
            dates.push(start);
            for d in rev.into_iter().rev() {
                if d > *dates.last().unwrap() {
                    dates.push(d);
                }
            }
        }
        StubRule::ForwardShortLast | StubRule::ForwardLongLast => {
            dates.push(start);
            let mut k = 1i32;
            loop {
                let d = add_months_eom(start, k * months, bond.preserve_eom)?;
                if d >= end {
                    break;
                }
                dates.push(d);
                k += 1;
                if k > 2_000 {
                    return Err(PricingError::InvalidDates(
                        "schedule generation exceeded 2,000 periods".into(),
                    ));
                }
            }
            if matches!(bond.stub_rule, StubRule::ForwardLongLast) && dates.len() >= 3 {
                dates.pop();
            }
            if *dates.last().unwrap() != end {
                dates.push(end);
            }
        }
    }

    Ok(dates)
}

fn compute_principal_repayments(
    bond: &BondSpec,
    unadj_dates: &[NaiveDate],
) -> Result<SmallVec<[Decimal; 64]>> {
    let n = unadj_dates.len() - 1;
    let mut repayments = SmallVec::from_elem(Decimal::ZERO, n);

    match &bond.amortization {
        AmortizationSpec::Bullet => {
            repayments[n - 1] = bond.face_value;
        }
        AmortizationSpec::EqualPrincipal { num_redemptions } => {
            let count = (*num_redemptions).min(n);
            let start_idx = n - count;
            let per_period = bond.face_value / Decimal::from(count as u64);
            let mut allocated = Decimal::ZERO;
            for idx in start_idx..(n - 1) {
                repayments[idx] = per_period;
                allocated += per_period;
            }
            // Exact remainder placed on final redemption so sum == face_value identically
            repayments[n - 1] = bond.face_value - allocated;
        }
        AmortizationSpec::Custom { schedule } => {
            let mut allocated = Decimal::ZERO;
            for step in schedule {
                let amt = bond.face_value * step.principal_fraction;
                // Match nearest period end >= step.date (or final period)
                let idx = unadj_dates[1..]
                    .iter()
                    .position(|&d| d >= step.date)
                    .unwrap_or(n - 1);
                repayments[idx] += amt;
                allocated += amt;
            }
            // Reconcile any rounding dust on final period
            let residual = bond.face_value - allocated;
            repayments[n - 1] += residual;
        }
    }

    Ok(repayments)
}
