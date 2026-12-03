use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::BTreeSet;

use yubi_bond_engine::calendar::{add_months_eom, BusinessDayConvention, Calendar};
use yubi_bond_engine::daycount::{
    year_fraction_decimal, year_fraction_f64, DayCountContext, DayCountConvention, Frequency,
};
use yubi_bond_engine::instrument::{
    AmortizationSpec, AmortizationStep, BondSpec, CouponSpec, CouponStep, StubRule,
};
use yubi_bond_engine::market::{CurveInterpolation, YieldCurve};
use yubi_bond_engine::pricing::{analytics_from_clean_price, price_from_yield, Compounding};
use yubi_bond_engine::schedule::generate_schedule;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

#[test]
fn test_act_act_isda_leap_boundary() {
    // 2024 is leap (366 days), 2025 is non-leap (365 days)
    let start = d(2024, 7, 1);
    let mid = d(2025, 1, 1);
    let end = d(2025, 7, 1);

    let ctx = DayCountContext::default();
    let f1 = year_fraction_f64(DayCountConvention::ActActISDA, start, mid, ctx).unwrap();
    let f2 = year_fraction_f64(DayCountConvention::ActActISDA, mid, end, ctx).unwrap();
    let f_full = year_fraction_f64(DayCountConvention::ActActISDA, start, end, ctx).unwrap();

    assert!((f1 - 184.0 / 366.0).abs() < 1e-12);
    assert!((f2 - 181.0 / 365.0).abs() < 1e-12);
    assert!((f_full - (f1 + f2)).abs() < 1e-12);
}

#[test]
fn test_thirty_360_us_february_eom_and_31st_rules() {
    let ctx = DayCountContext::default();
    // Both Feb EOM in non-leap/leap year: 2024-02-29 to 2025-02-28 -> 360 days -> 1.0
    let f_feb =
        year_fraction_decimal(DayCountConvention::Thirty360US, d(2024, 2, 29), d(2025, 2, 28), ctx)
            .unwrap();
    assert_eq!(f_feb, Decimal::ONE);

    // 2025-01-31 to 2025-03-31 -> D1=30, D2=30 -> 60/360 = 1/6
    let f_31 =
        year_fraction_f64(DayCountConvention::Thirty360US, d(2025, 1, 31), d(2025, 3, 31), ctx)
            .unwrap();
    assert!((f_31 - 60.0 / 360.0).abs() < 1e-12);

    // 30E/360 ISDA: Feb EOM on termination date keeps D2=28 (or 29)
    let ctx_term = DayCountContext {
        termination_date: Some(d(2025, 2, 28)),
        ..Default::default()
    };
    let f_isda_term =
        year_fraction_f64(DayCountConvention::ThirtyE360ISDA, d(2025, 1, 31), d(2025, 2, 28), ctx_term)
            .unwrap();
    // D1=30, D2=28 -> 28/360
    assert!((f_isda_term - 28.0 / 360.0).abs() < 1e-12);
}

#[test]
fn test_act_act_icma_regular_and_long_stub() {
    // Regular semi-annual period 2026-01-15 to 2026-07-15 -> DCF = 0.5 exactly
    let ctx = DayCountContext {
        ref_start: Some(d(2026, 1, 15)),
        ref_end: Some(d(2026, 7, 15)),
        frequency: Frequency::SemiAnnual,
        termination_date: None,
    };
    let reg =
        year_fraction_decimal(DayCountConvention::ActActICMA, d(2026, 1, 15), d(2026, 7, 15), ctx)
            .unwrap();
    assert_eq!(reg, Decimal::new(5, 1));

    // Long stub spanning 9 months ending 2026-07-15 (notional period 2026-01-15..2026-07-15,
    // prior notional 2025-07-15..2026-01-15)
    let long_stub =
        year_fraction_f64(DayCountConvention::ActActICMA, d(2025, 10, 15), d(2026, 7, 15), ctx)
            .unwrap();
    assert!(long_stub > 0.70 && long_stub < 0.80);
}

#[test]
fn test_modified_following_month_boundary_and_eom_preservation() {
    let cal = Calendar::IndiaFIMMDA {
        extra_holidays: BTreeSet::new(),
    };
    // 2026-01-31 is Saturday -> Following would jump to Feb 2; ModifiedFollowing rolls back to Fri Jan 30
    let adj = cal.adjust(d(2026, 1, 31), BusinessDayConvention::ModifiedFollowing);
    assert_eq!(adj, d(2026, 1, 30));

    // Republic Day 2026-01-26 is Monday -> Following moves to Jan 27
    assert_eq!(
        cal.adjust(d(2026, 1, 26), BusinessDayConvention::Following),
        d(2026, 1, 27)
    );

    // EOM preservation across Feb leap & non-leap years
    let feb_2024 = add_months_eom(d(2023, 8, 31), 6, true).unwrap();
    assert_eq!(feb_2024, d(2024, 2, 29));
    let aug_2024 = add_months_eom(feb_2024, 6, true).unwrap();
    assert_eq!(aug_2024, d(2024, 8, 31));
}

#[test]
fn test_ex_dividend_negative_accrued_interest() {
    // Semi-annual coupon: Jan 15 -> Jul 15, ex_dividend_days = 7 business days before Jul 15
    let bond = BondSpec {
        id: "EX-DIV-TEST".into(),
        face_value: Decimal::from(1000),
        issue_date: d(2025, 1, 15),
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2028, 1, 15),
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(8, 2),
        },
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::Act365Fixed,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::Unadjusted,
        preserve_eom: true,
        stub_rule: StubRule::BackwardShortFirst,
        redemption_pct: Decimal::from(100),
        amortization: AmortizationSpec::Bullet,
        ex_dividend_days: 7,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    };

    // Settle on 2026-07-10 (within 7 business days before 2026-07-15) -> negative accrued interest
    let out_ex = price_from_yield(&bond, d(2026, 7, 10), 0.08, Compounding::Periodic, None).unwrap();
    assert!(out_ex.is_ex_dividend);
    assert!(out_ex.accrued_interest < 0.0);
    assert!(out_ex.clean_price > out_ex.dirty_price);

    // Settle on 2026-06-15 (cum-dividend) -> positive accrued interest
    let out_cum = price_from_yield(&bond, d(2026, 6, 15), 0.08, Compounding::Periodic, None).unwrap();
    assert!(!out_cum.is_ex_dividend);
    assert!(out_cum.accrued_interest > 0.0);
    assert!(out_cum.dirty_price > out_cum.clean_price);
}

#[test]
fn test_step_up_amortizing_and_stub_schedules() {
    let bond = BondSpec {
        id: "STEP-AMORT".into(),
        face_value: Decimal::from(10_000),
        issue_date: d(2025, 2, 1),
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2027, 6, 30),
        coupon: CouponSpec::StepSchedule {
            initial_rate: Decimal::new(7, 2),
            steps: vec![CouponStep {
                effective_date: d(2026, 6, 30),
                rate: Decimal::new(9, 2),
            }],
        },
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::ActActICMA,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::ModifiedFollowing,
        preserve_eom: true,
        stub_rule: StubRule::BackwardLongFirst,
        redemption_pct: Decimal::from(100),
        amortization: AmortizationSpec::Custom {
            schedule: vec![
                AmortizationStep {
                    date: d(2026, 12, 31),
                    principal_fraction: Decimal::new(4, 1),
                },
                AmortizationStep {
                    date: d(2027, 6, 30),
                    principal_fraction: Decimal::new(6, 1),
                },
            ],
        },
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    };

    let sched = generate_schedule(&bond, d(2026, 1, 15), None).unwrap();
    // Long first stub merged [2025-02-01, 2025-12-31] -> only 4 total periods to 2027-06-30
    assert_eq!(sched.cashflows.len(), 4);
    assert_eq!(sched.total_principal_scheduled, Decimal::from(10_000));
    // Coupon rate stepped up to 9% on final period
    assert!(sched.cashflows[3].coupon_amount < sched.cashflows[2].coupon_amount);
}

#[test]
fn test_par_curve_bootstrap_and_yield_inversion() {
    let settle = d(2026, 6, 15);
    let par_quotes = vec![(0.5, 0.062), (1.0, 0.065), (2.0, 0.068), (5.0, 0.072), (10.0, 0.075)];
    let curve =
        YieldCurve::bootstrap_from_par(settle, par_quotes, 2, CurveInterpolation::LogLinearDiscount)
            .unwrap();
    assert!(curve.zero_rate(5.0) > 0.065 && curve.zero_rate(5.0) < 0.080);

    // Reprice a par 5Y semi-annual 7.2% bond off the curve -> dirty price ~ face value on coupon date
    let par_bond = BondSpec {
        id: "PAR-BOOTSTRAP-5Y".into(),
        face_value: Decimal::from(1000),
        issue_date: settle,
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2031, 6, 15),
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(72, 3),
        },
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::ActActICMA,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::Unadjusted,
        preserve_eom: false,
        stub_rule: StubRule::BackwardShortFirst,
        redemption_pct: Decimal::from(100),
        amortization: AmortizationSpec::Bullet,
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    };
    let out = analytics_from_clean_price(&par_bond, settle, 1000.0, Compounding::Periodic, Some(&curve))
        .unwrap();
    assert!((out.ytm - 0.072).abs() < 1e-10);
    assert!(out.z_spread_bps.unwrap().abs() < 15.0);
}
