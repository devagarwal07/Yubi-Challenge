use chrono::{Datelike, Duration, NaiveDate, Weekday};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use crate::error::{PricingError, Result};

/// Business day adjustment conventions used in fixed-income schedules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum BusinessDayConvention {
    Unadjusted,
    Following,
    #[default]
    ModifiedFollowing,
    Preceding,
    ModifiedPreceding,
}

/// Deterministic holiday calendars.
///
/// All calendars use sorted structures (`BTreeSet`) and pure date arithmetic
/// so results are strictly deterministic across platforms and runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Calendar {
    /// Saturdays and Sundays only.
    #[default]
    WeekendOnly,
    /// Indian fixed-income (FIMMDA / NSE) baseline fixed holidays + optional explicit holiday overrides.
    IndiaFIMMDA {
        #[serde(default)]
        extra_holidays: BTreeSet<NaiveDate>,
    },
    /// US SIFMA bond market baseline holidays + optional explicit holiday overrides.
    SifmaUS {
        #[serde(default)]
        extra_holidays: BTreeSet<NaiveDate>,
    },
    /// Explicit holiday set (weekends + sorted holiday dates).
    Custom {
        holidays: BTreeSet<NaiveDate>,
    },
}

impl Calendar {
    /// Returns true if the given date is a weekend (Saturday or Sunday).
    #[inline]
    pub fn is_weekend(date: NaiveDate) -> bool {
        matches!(date.weekday(), Weekday::Sat | Weekday::Sun)
    }

    /// Returns true if the given date is a holiday (excluding weekends unless also listed).
    pub fn is_holiday(&self, date: NaiveDate) -> bool {
        match self {
            Calendar::WeekendOnly => false,
            Calendar::IndiaFIMMDA { extra_holidays } => {
                extra_holidays.contains(&date) || is_india_fixed_holiday(date)
            }
            Calendar::SifmaUS { extra_holidays } => {
                extra_holidays.contains(&date) || is_us_observed_holiday(date)
            }
            Calendar::Custom { holidays } => holidays.contains(&date),
        }
    }

    /// Returns true if `date` is a valid business day under this calendar.
    #[inline]
    pub fn is_business_day(&self, date: NaiveDate) -> bool {
        !Self::is_weekend(date) && !self.is_holiday(date)
    }

    /// Adjusts `date` according to the specified `BusinessDayConvention`.
    pub fn adjust(&self, date: NaiveDate, convention: BusinessDayConvention) -> NaiveDate {
        match convention {
            BusinessDayConvention::Unadjusted => date,
            BusinessDayConvention::Following => self.shift_following(date),
            BusinessDayConvention::ModifiedFollowing => {
                let adj = self.shift_following(date);
                if adj.month() != date.month() {
                    self.shift_preceding(date)
                } else {
                    adj
                }
            }
            BusinessDayConvention::Preceding => self.shift_preceding(date),
            BusinessDayConvention::ModifiedPreceding => {
                let adj = self.shift_preceding(date);
                if adj.month() != date.month() {
                    self.shift_following(date)
                } else {
                    adj
                }
            }
        }
    }

    /// Shifts a date forward or backward by `offset` business days.
    pub fn add_business_days(&self, mut date: NaiveDate, offset: i32) -> Result<NaiveDate> {
        if offset == 0 {
            return Ok(date);
        }
        let step = if offset > 0 { 1 } else { -1 };
        let mut remaining = offset.abs();
        let mut guard = 0i32;
        while remaining > 0 {
            date = date
                .checked_add_signed(Duration::days(step as i64))
                .ok_or_else(|| PricingError::InvalidDates("date overflow in business day shift".into()))?;
            if self.is_business_day(date) {
                remaining -= 1;
            }
            guard += 1;
            if guard > 10_000 {
                return Err(PricingError::InvalidDates(
                    "unable to find business day within 10,000 calendar days".into(),
                ));
            }
        }
        Ok(date)
    }

    fn shift_following(&self, mut date: NaiveDate) -> NaiveDate {
        for _ in 0..366 {
            if self.is_business_day(date) {
                return date;
            }
            if let Some(next) = date.succ_opt() {
                date = next;
            } else {
                break;
            }
        }
        date
    }

    fn shift_preceding(&self, mut date: NaiveDate) -> NaiveDate {
        for _ in 0..366 {
            if self.is_business_day(date) {
                return date;
            }
            if let Some(prev) = date.pred_opt() {
                date = prev;
            } else {
                break;
            }
        }
        date
    }
}

/// Returns true if `year` is a Gregorian leap year.
#[inline]
pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Returns the number of days in `(year, month)`.
#[inline]
pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Returns true if `date` is the last calendar day of its month.
#[inline]
pub fn is_end_of_month(date: NaiveDate) -> bool {
    date.day() == days_in_month(date.year(), date.month())
}

/// Adds `months` (positive or negative) to `anchor`, preserving End-of-Month if `preserve_eom` is true.
pub fn add_months_eom(anchor: NaiveDate, months: i32, preserve_eom: bool) -> Result<NaiveDate> {
    let total_months = (anchor.year() as i64) * 12 + (anchor.month() as i64 - 1) + (months as i64);
    let target_year = total_months.div_euclid(12) as i32;
    let target_month = (total_months.rem_euclid(12) + 1) as u32;
    let max_day = days_in_month(target_year, target_month);
    let target_day = if preserve_eom && is_end_of_month(anchor) {
        max_day
    } else {
        anchor.day().min(max_day)
    };
    NaiveDate::from_ymd_opt(target_year, target_month, target_day).ok_or_else(|| {
        PricingError::InvalidDates(format!(
            "cannot construct date {target_year:04}-{target_month:02}-{target_day:02}"
        ))
    })
}

fn is_india_fixed_holiday(date: NaiveDate) -> bool {
    matches!(
        (date.month(), date.day()),
        (1, 26)  // Republic Day
            | (5, 1) // Maharashtra Day / Labour Day
            | (8, 15) // Independence Day
            | (10, 2) // Gandhi Jayanti
            | (12, 25) // Christmas Day
    )
}

fn is_us_observed_holiday(date: NaiveDate) -> bool {
    let m = date.month();
    let d = date.day();
    let wd = date.weekday();

    // Fixed-date holidays with weekend observance (Sat->Fri, Sun->Mon)
    let fixed_observed = |month: u32, day: u32| -> bool {
        if let Some(actual) = NaiveDate::from_ymd_opt(date.year(), month, day) {
            let obs = match actual.weekday() {
                Weekday::Sat => actual.pred_opt().unwrap_or(actual),
                Weekday::Sun => actual.succ_opt().unwrap_or(actual),
                _ => actual,
            };
            date == obs
        } else {
            false
        }
    };

    if fixed_observed(1, 1) || fixed_observed(6, 19) || fixed_observed(7, 4) || fixed_observed(12, 25)
    {
        return true;
    }
    // Veterans Day (Nov 11)
    if fixed_observed(11, 11) {
        return true;
    }
    // MLK Day: 3rd Monday of Jan
    if m == 1 && wd == Weekday::Mon && (15..=21).contains(&d) {
        return true;
    }
    // Presidents' Day: 3rd Monday of Feb
    if m == 2 && wd == Weekday::Mon && (15..=21).contains(&d) {
        return true;
    }
    // Memorial Day: Last Monday of May
    if m == 5 && wd == Weekday::Mon && d >= 25 {
        return true;
    }
    // Labor Day: 1st Monday of Sep
    if m == 9 && wd == Weekday::Mon && (1..=7).contains(&d) {
        return true;
    }
    // Columbus Day: 2nd Monday of Oct
    if m == 10 && wd == Weekday::Mon && (8..=14).contains(&d) {
        return true;
    }
    // Thanksgiving: 4th Thursday of Nov
    if m == 11 && wd == Weekday::Thu && (22..=28).contains(&d) {
        return true;
    }
    false
}
