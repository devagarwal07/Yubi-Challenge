use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::calendar::{add_months_eom, days_in_month, is_leap_year};
use crate::error::{PricingError, Result};

/// Coupon payment frequency per year.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Frequency {
    Annual = 1,
    #[default]
    SemiAnnual = 2,
    Quarterly = 4,
    Monthly = 12,
}

impl Frequency {
    #[inline]
    pub const fn periods_per_year(self) -> u32 {
        self as u32
    }

    #[inline]
    pub const fn months_per_period(self) -> i32 {
        12 / (self as i32)
    }
}

/// Institutional Day-Count Conventions (ISDA 2006 / ICMA Rule 251 / FIMMDA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum DayCountConvention {
    /// Actual/360 (Money market, FRNs)
    Act360,
    /// Actual/365 Fixed (Indian G-Sec / corporate bonds, UK Gilts accrued)
    Act365Fixed,
    /// Actual/Actual ISDA (calendar-year split between 365 and 366)
    ActActISDA,
    /// Actual/Actual ICMA (period-aware using ref_start, ref_end, frequency)
    #[default]
    ActActICMA,
    /// 30/360 US Bond Basis (ISDA 2006 Section 4.16(f))
    Thirty360US,
    /// 30E/360 Eurobond Basis (ISDA 2006 Section 4.16(g))
    ThirtyE360,
    /// 30E/360 ISDA (ISDA 2006 Section 4.16(h))
    ThirtyE360ISDA,
}

/// Exact rational representation `numerator / denominator` for zero-drift day-count fractions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExactFraction {
    pub numerator: i64,
    pub denominator: i64,
}

impl ExactFraction {
    #[inline]
    pub fn to_decimal(self) -> Result<Decimal> {
        if self.denominator == 0 {
            return Err(PricingError::NumericOverflow {
                context: "day-count fraction zero denominator",
            });
        }
        let num = Decimal::from(self.numerator);
        let den = Decimal::from(self.denominator);
        num.checked_div(den).ok_or(PricingError::NumericOverflow {
            context: "day-count decimal division",
        })
    }

    #[inline]
    pub fn to_f64(self) -> f64 {
        (self.numerator as f64) / (self.denominator as f64)
    }
}

/// Context needed for period-dependent day-count conventions (`ActActICMA`, `ThirtyE360ISDA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayCountContext {
    pub ref_start: Option<NaiveDate>,
    pub ref_end: Option<NaiveDate>,
    pub frequency: Frequency,
    pub termination_date: Option<NaiveDate>,
}

impl Default for DayCountContext {
    fn default() -> Self {
        Self {
            ref_start: None,
            ref_end: None,
            frequency: Frequency::SemiAnnual,
            termination_date: None,
        }
    }
}

/// Computes the exact day-count fraction as `Decimal` between `start` and `end`.
/// Returns negative values if `end < start`? No: rejects `end < start` unless explicitly ordered.
/// For standard accrual `[start, end]`, requires `end >= start`.
pub fn year_fraction_decimal(
    convention: DayCountConvention,
    start: NaiveDate,
    end: NaiveDate,
    ctx: DayCountContext,
) -> Result<Decimal> {
    if end < start {
        return Err(PricingError::InvalidDates(format!(
            "day-count end date ({end}) precedes start date ({start})"
        )));
    }
    if start == end {
        return Ok(Decimal::ZERO);
    }

    match convention {
        DayCountConvention::Act360 => {
            let days = (end - start).num_days();
            ExactFraction {
                numerator: days,
                denominator: 360,
            }
            .to_decimal()
        }
        DayCountConvention::Act365Fixed => {
            let days = (end - start).num_days();
            ExactFraction {
                numerator: days,
                denominator: 365,
            }
            .to_decimal()
        }
        DayCountConvention::ActActISDA => act_act_isda_decimal(start, end),
        DayCountConvention::ActActICMA => act_act_icma_decimal(start, end, ctx),
        DayCountConvention::Thirty360US => {
            let days = thirty_360_us_days(start, end);
            ExactFraction {
                numerator: days,
                denominator: 360,
            }
            .to_decimal()
        }
        DayCountConvention::ThirtyE360 => {
            let days = thirty_e_360_days(start, end);
            ExactFraction {
                numerator: days,
                denominator: 360,
            }
            .to_decimal()
        }
        DayCountConvention::ThirtyE360ISDA => {
            let days = thirty_e_360_isda_days(start, end, ctx.termination_date);
            ExactFraction {
                numerator: days,
                denominator: 360,
            }
            .to_decimal()
        }
    }
}

/// Computes the day-count fraction as `f64` for discounting kernels.
#[inline]
pub fn year_fraction_f64(
    convention: DayCountConvention,
    start: NaiveDate,
    end: NaiveDate,
    ctx: DayCountContext,
) -> Result<f64> {
    if end < start {
        return Err(PricingError::InvalidDates(format!(
            "day-count end date ({end}) precedes start date ({start})"
        )));
    }
    if start == end {
        return Ok(0.0);
    }

    let val = match convention {
        DayCountConvention::Act360 => (end - start).num_days() as f64 / 360.0,
        DayCountConvention::Act365Fixed => (end - start).num_days() as f64 / 365.0,
        DayCountConvention::ActActISDA => act_act_isda_f64(start, end),
        DayCountConvention::ActActICMA => act_act_icma_f64(start, end, ctx)?,
        DayCountConvention::Thirty360US => thirty_360_us_days(start, end) as f64 / 360.0,
        DayCountConvention::ThirtyE360 => thirty_e_360_days(start, end) as f64 / 360.0,
        DayCountConvention::ThirtyE360ISDA => {
            thirty_e_360_isda_days(start, end, ctx.termination_date) as f64 / 360.0
        }
    };
    Ok(val)
}

fn act_act_isda_decimal(start: NaiveDate, end: NaiveDate) -> Result<Decimal> {
    let y1 = start.year();
    let y2 = end.year();
    if y1 == y2 {
        let den = if is_leap_year(y1) { 366 } else { 365 };
        return ExactFraction {
            numerator: (end - start).num_days(),
            denominator: den,
        }
        .to_decimal();
    }

    let mut total = Decimal::ZERO;
    let first_year_end = NaiveDate::from_ymd_opt(y1 + 1, 1, 1).unwrap();
    let d1 = (first_year_end - start).num_days();
    let den1 = if is_leap_year(y1) { 366 } else { 365 };
    total += ExactFraction {
        numerator: d1,
        denominator: den1,
    }
    .to_decimal()?;

    let full_years = (y2 - y1 - 1) as i64;
    if full_years > 0 {
        total += Decimal::from(full_years);
    }

    let last_year_start = NaiveDate::from_ymd_opt(y2, 1, 1).unwrap();
    let d2 = (end - last_year_start).num_days();
    let den2 = if is_leap_year(y2) { 366 } else { 365 };
    total += ExactFraction {
        numerator: d2,
        denominator: den2,
    }
    .to_decimal()?;

    Ok(total)
}

fn act_act_isda_f64(start: NaiveDate, end: NaiveDate) -> f64 {
    let y1 = start.year();
    let y2 = end.year();
    if y1 == y2 {
        let den = if is_leap_year(y1) { 366.0 } else { 365.0 };
        return (end - start).num_days() as f64 / den;
    }

    let first_year_end = NaiveDate::from_ymd_opt(y1 + 1, 1, 1).unwrap();
    let d1 = (first_year_end - start).num_days() as f64;
    let den1 = if is_leap_year(y1) { 366.0 } else { 365.0 };

    let full_years = (y2 - y1 - 1) as f64;

    let last_year_start = NaiveDate::from_ymd_opt(y2, 1, 1).unwrap();
    let d2 = (end - last_year_start).num_days() as f64;
    let den2 = if is_leap_year(y2) { 366.0 } else { 365.0 };

    d1 / den1 + full_years + d2 / den2
}

/// ICMA Rule 251: splits across notional reference sub-periods when `[start, end]` exceeds
/// `[ref_start, ref_end]` (long stubs or multi-period spans).
fn act_act_icma_decimal(start: NaiveDate, end: NaiveDate, ctx: DayCountContext) -> Result<Decimal> {
    let f = ctx.frequency.periods_per_year() as i64;
    let months = ctx.frequency.months_per_period();

    let (ref_start, ref_end) = match (ctx.ref_start, ctx.ref_end) {
        (Some(rs), Some(re)) if re > rs => (rs, re),
        _ => {
            let re = add_months_eom(start, months, false)?;
            (start, re)
        }
    };

    // Fast path: [start, end] fits within [ref_start, ref_end]
    if start >= ref_start && end <= ref_end {
        let num = (end - start).num_days();
        let den = f * (ref_end - ref_start).num_days();
        return ExactFraction {
            numerator: num,
            denominator: den,
        }
        .to_decimal();
    }

    // General ICMA notional-period walk (handles long stubs and multi-period spans)
    let mut cur_start = ref_start;
    let mut cur_end = ref_end;
    while cur_start > start {
        cur_end = cur_start;
        cur_start = add_months_eom(cur_start, -months, true)?;
    }

    let mut total = Decimal::ZERO;
    let mut guard = 0;
    while cur_start < end {
        let overlap_start = start.max(cur_start);
        let overlap_end = end.min(cur_end);
        if overlap_end > overlap_start {
            let num = (overlap_end - overlap_start).num_days();
            let den = f * (cur_end - cur_start).num_days();
            total += ExactFraction {
                numerator: num,
                denominator: den,
            }
            .to_decimal()?;
        }
        cur_start = cur_end;
        cur_end = add_months_eom(cur_end, months, true)?;
        guard += 1;
        if guard > 2_000 {
            return Err(PricingError::InvalidDates(
                "Act/Act ICMA period iteration exceeded 2,000 periods".into(),
            ));
        }
    }
    Ok(total)
}

fn act_act_icma_f64(start: NaiveDate, end: NaiveDate, ctx: DayCountContext) -> Result<f64> {
    let f = ctx.frequency.periods_per_year() as f64;
    let months = ctx.frequency.months_per_period();

    let (ref_start, ref_end) = match (ctx.ref_start, ctx.ref_end) {
        (Some(rs), Some(re)) if re > rs => (rs, re),
        _ => {
            let re = add_months_eom(start, months, false)?;
            (start, re)
        }
    };

    if start >= ref_start && end <= ref_end {
        let num = (end - start).num_days() as f64;
        let den = f * (ref_end - ref_start).num_days() as f64;
        return Ok(num / den);
    }

    let mut cur_start = ref_start;
    let mut cur_end = ref_end;
    while cur_start > start {
        cur_end = cur_start;
        cur_start = add_months_eom(cur_start, -months, true)?;
    }

    let mut total = 0.0;
    let mut guard = 0;
    while cur_start < end {
        let overlap_start = start.max(cur_start);
        let overlap_end = end.min(cur_end);
        if overlap_end > overlap_start {
            let num = (overlap_end - overlap_start).num_days() as f64;
            let den = f * (cur_end - cur_start).num_days() as f64;
            total += num / den;
        }
        cur_start = cur_end;
        cur_end = add_months_eom(cur_end, months, true)?;
        guard += 1;
        if guard > 2_000 {
            return Err(PricingError::InvalidDates(
                "Act/Act ICMA period iteration exceeded 2,000 periods".into(),
            ));
        }
    }
    Ok(total)
}

#[inline]
fn is_last_day_of_feb(d: NaiveDate) -> bool {
    d.month() == 2 && d.day() == days_in_month(d.year(), 2)
}

#[inline]
fn thirty_360_us_days(start: NaiveDate, end: NaiveDate) -> i64 {
    let mut d1 = start.day() as i64;
    let mut d2 = end.day() as i64;

    if is_last_day_of_feb(start) && is_last_day_of_feb(end) {
        d2 = 30;
    }
    if is_last_day_of_feb(start) {
        d1 = 30;
    }
    if d2 == 31 && d1 >= 30 {
        d2 = 30;
    }
    if d1 == 31 {
        d1 = 30;
    }

    360 * (end.year() as i64 - start.year() as i64)
        + 30 * (end.month() as i64 - start.month() as i64)
        + (d2 - d1)
}

#[inline]
fn thirty_e_360_days(start: NaiveDate, end: NaiveDate) -> i64 {
    let d1 = if start.day() == 31 { 30 } else { start.day() as i64 };
    let d2 = if end.day() == 31 { 30 } else { end.day() as i64 };

    360 * (end.year() as i64 - start.year() as i64)
        + 30 * (end.month() as i64 - start.month() as i64)
        + (d2 - d1)
}

#[inline]
fn thirty_e_360_isda_days(
    start: NaiveDate,
    end: NaiveDate,
    termination_date: Option<NaiveDate>,
) -> i64 {
    let d1 = if start.day() == 31 || is_last_day_of_feb(start) {
        30
    } else {
        start.day() as i64
    };
    let end_is_term = termination_date.map_or(false, |t| t == end);
    let d2 = if end.day() == 31 || (is_last_day_of_feb(end) && !end_is_term) {
        30
    } else {
        end.day() as i64
    };

    360 * (end.year() as i64 - start.year() as i64)
        + 30 * (end.month() as i64 - start.month() as i64)
        + (d2 - d1)
}
