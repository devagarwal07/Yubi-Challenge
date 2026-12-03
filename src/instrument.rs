use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::calendar::{BusinessDayConvention, Calendar};
use crate::daycount::{DayCountConvention, Frequency};
use crate::error::{PricingError, Result};

/// Coupon structure for fixed, zero-coupon, step-up/step-down, and floating-rate bonds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CouponSpec {
    /// Zero-coupon instrument (discount bond / T-bill / ZCB).
    Zero,
    /// Fixed annual coupon rate as decimal (e.g., 0.075 for 7.50%).
    Fixed { rate: Decimal },
    /// Step-up or step-down schedule: `(effective_from_date, new_annual_rate)`.
    StepSchedule {
        initial_rate: Decimal,
        steps: Vec<CouponStep>,
    },
    /// Floating-rate note: reference index rate + quoted spread (in decimal, e.g., 0.015 = 150 bps).
    Floating {
        spread: Decimal,
        floor: Option<Decimal>,
        cap: Option<Decimal>,
        /// Fallback/current index rate if no forward curve is supplied.
        index_rate: Decimal,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouponStep {
    pub effective_date: NaiveDate,
    pub rate: Decimal,
}

/// Stub generation rule for irregular coupon periods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum StubRule {
    /// Generate dates backward from maturity; any stub at the front is short.
    #[default]
    BackwardShortFirst,
    /// Generate dates backward from maturity; merge short front stub into a long first period.
    BackwardLongFirst,
    /// Generate dates forward from issue/dated date; any stub at the back is short.
    ForwardShortLast,
    /// Generate dates forward from issue/dated date; merge short back stub into a long last period.
    ForwardLongLast,
}

/// Principal amortization rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AmortizationSpec {
    /// 100% bullet redemption at maturity.
    #[default]
    Bullet,
    /// Equal principal repayment across the final `num_redemptions` coupon dates (or all dates).
    EqualPrincipal { num_redemptions: usize },
    /// Explicit scheduled principal repayment fractions summing to 1.0 (100% of face).
    Custom { schedule: Vec<AmortizationStep> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmortizationStep {
    pub date: NaiveDate,
    /// Fraction of *initial* face value repaid on this date (e.g., 0.25 = 25%).
    pub principal_fraction: Decimal,
}

/// Embedded call or put option exercise point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionExercise {
    pub exercise_date: NaiveDate,
    /// Redemption price as percentage of remaining principal (e.g., 102.0 = 102% of par).
    pub price_pct_of_par: Decimal,
    pub option_type: EmbeddedOptionType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EmbeddedOptionType {
    Call,
    Put,
}

/// Complete, deterministic bond term-sheet specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BondSpec {
    pub id: String,
    pub face_value: Decimal,
    pub issue_date: NaiveDate,
    /// Optional dated date (when interest starts accruing if different from issue_date).
    #[serde(default)]
    pub dated_date: Option<NaiveDate>,
    #[serde(default)]
    pub first_coupon_date: Option<NaiveDate>,
    #[serde(default)]
    pub penultimate_coupon_date: Option<NaiveDate>,
    pub maturity_date: NaiveDate,
    pub coupon: CouponSpec,
    pub frequency: Frequency,
    pub day_count: DayCountConvention,
    #[serde(default)]
    pub calendar: Calendar,
    #[serde(default)]
    pub accrual_bdc: BusinessDayConvention,
    #[serde(default)]
    pub payment_bdc: BusinessDayConvention,
    #[serde(default = "default_true")]
    pub preserve_eom: bool,
    #[serde(default)]
    pub stub_rule: StubRule,
    /// Redemption price at maturity as percentage of remaining principal (default 100.0).
    #[serde(default = "default_hundred")]
    pub redemption_pct: Decimal,
    #[serde(default)]
    pub amortization: AmortizationSpec,
    /// Ex-dividend cutoff in business days prior to coupon payment date (0 = cum-dividend always).
    #[serde(default)]
    pub ex_dividend_days: i32,
    #[serde(default)]
    pub embedded_options: Vec<OptionExercise>,
    /// Optional CPI inflation index ratio (e.g. 1.12 = 12% cumulative CPI uplift for TIPS / IIBs).
    #[serde(default)]
    pub inflation_index_ratio: Option<Decimal>,
    /// Whether redemption principal has a 100% deflation floor (`max(index_ratio, 1.0)`).
    #[serde(default = "default_true")]
    pub deflation_floor_at_maturity: bool,
}

fn default_true() -> bool {
    true
}

fn default_hundred() -> Decimal {
    Decimal::from(100)
}

impl BondSpec {
    /// Returns the effective accrual start date (`dated_date` if provided, else `issue_date`).
    #[inline]
    pub fn accrual_start_date(&self) -> NaiveDate {
        self.dated_date.unwrap_or(self.issue_date)
    }

    /// Validates all structural invariants of the term sheet before pricing.
    pub fn validate(&self) -> Result<()> {
        if self.face_value <= Decimal::ZERO {
            return Err(PricingError::InvalidInstrument(format!(
                "bond {} face_value must be positive (got {})",
                self.id, self.face_value
            )));
        }
        if self.redemption_pct <= Decimal::ZERO {
            return Err(PricingError::InvalidInstrument(format!(
                "bond {} redemption_pct must be positive (got {})",
                self.id, self.redemption_pct
            )));
        }
        let start = self.accrual_start_date();
        if self.maturity_date <= start {
            return Err(PricingError::InvalidDates(format!(
                "bond {} maturity_date ({}) must be after start date ({})",
                self.id, self.maturity_date, start
            )));
        }
        if let Some(fc) = self.first_coupon_date {
            if fc <= start || fc > self.maturity_date {
                return Err(PricingError::InvalidDates(format!(
                    "bond {} first_coupon_date ({fc}) must lie in ({start}, {}]",
                    self.id, self.maturity_date
                )));
            }
        }
        if let Some(pc) = self.penultimate_coupon_date {
            if pc <= start || pc >= self.maturity_date {
                return Err(PricingError::InvalidDates(format!(
                    "bond {} penultimate_coupon_date ({pc}) must lie in ({start}, {})",
                    self.id, self.maturity_date
                )));
            }
        }
        if let CouponSpec::Fixed { rate } = self.coupon {
            if rate < Decimal::ZERO {
                return Err(PricingError::InvalidInstrument(format!(
                    "bond {} fixed coupon rate cannot be negative (got {rate})",
                    self.id
                )));
            }
        }
        if let CouponSpec::Floating {
            floor: Some(fl),
            cap: Some(cp),
            ..
        } = self.coupon
        {
            if fl > cp {
                return Err(PricingError::InvalidInstrument(format!(
                    "bond {} floor ({fl}) exceeds cap ({cp})",
                    self.id
                )));
            }
        }
        if let AmortizationSpec::Custom { schedule } = &self.amortization {
            let sum: Decimal = schedule.iter().map(|s| s.principal_fraction).sum();
            let diff = (sum - Decimal::ONE).abs();
            if diff > Decimal::new(1, 9) {
                return Err(PricingError::InvalidInstrument(format!(
                    "bond {} custom amortization fractions must sum to 1.0 (got {sum})",
                    self.id
                )));
            }
            for s in schedule {
                if s.principal_fraction < Decimal::ZERO {
                    return Err(PricingError::InvalidInstrument(format!(
                        "bond {} amortization fraction cannot be negative",
                        self.id
                    )));
                }
            }
        }
        if let AmortizationSpec::EqualPrincipal { num_redemptions } = self.amortization {
            if num_redemptions == 0 {
                return Err(PricingError::InvalidInstrument(format!(
                    "bond {} EqualPrincipal num_redemptions must be >= 1",
                    self.id
                )));
            }
        }
        for opt in &self.embedded_options {
            if opt.exercise_date <= start || opt.exercise_date > self.maturity_date {
                return Err(PricingError::InvalidDates(format!(
                    "bond {} option exercise_date ({}) out of life range",
                    self.id, opt.exercise_date
                )));
            }
            if opt.price_pct_of_par <= Decimal::ZERO {
                return Err(PricingError::InvalidInstrument(format!(
                    "bond {} option strike price must be positive",
                    self.id
                )));
            }
        }
        Ok(())
    }

    /// Resolves the contractual annual coupon rate active at `period_start`.
    pub fn coupon_rate_at(&self, period_start: NaiveDate, forward_index: Option<Decimal>) -> Decimal {
        match &self.coupon {
            CouponSpec::Zero => Decimal::ZERO,
            CouponSpec::Fixed { rate } => *rate,
            CouponSpec::StepSchedule {
                initial_rate,
                steps,
            } => {
                let mut active = *initial_rate;
                let mut latest_date = NaiveDate::MIN;
                for s in steps {
                    if s.effective_date <= period_start && s.effective_date >= latest_date {
                        active = s.rate;
                        latest_date = s.effective_date;
                    }
                }
                active.max(Decimal::ZERO)
            }
            CouponSpec::Floating {
                spread,
                floor,
                cap,
                index_rate,
            } => {
                let idx = forward_index.unwrap_or(*index_rate);
                let mut raw = idx + *spread;
                if let Some(fl) = floor {
                    raw = raw.max(*fl);
                }
                if let Some(cp) = cap {
                    raw = raw.min(*cp);
                }
                raw.max(Decimal::ZERO)
            }
        }
    }
}
