use chrono::NaiveDate;
use proptest::prelude::*;
use rust_decimal::Decimal;

use yubi_bond_engine::batch::{price_batch_parallel, price_batch_sequential, BatchPricingJob, QuoteInput};
use yubi_bond_engine::calendar::{BusinessDayConvention, Calendar};
use yubi_bond_engine::daycount::{
    year_fraction_f64, DayCountContext, DayCountConvention, Frequency,
};
use yubi_bond_engine::elasticity::{clear_dutch_auction, DemandBid, DemandModel};
use yubi_bond_engine::instrument::{
    AmortizationSpec, BondSpec, CouponSpec, EmbeddedOptionType, OptionExercise, StubRule,
};
use yubi_bond_engine::market::{CurveInterpolation, CurvePoint, MarketSnapshot, YieldCurve};
use yubi_bond_engine::pricing::{analytics_from_clean_price, price_from_yield, Compounding};
use yubi_bond_engine::schedule::generate_schedule;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn make_test_bond(
    id: &str,
    face: i64,
    coupon_bps: i64,
    years: i32,
    freq: Frequency,
    dc: DayCountConvention,
    stub: StubRule,
    amort: AmortizationSpec,
) -> BondSpec {
    let issue = d(2025, 3, 15);
    let mat = d(2025 + years, 3, 15);
    BondSpec {
        id: id.into(),
        face_value: Decimal::from(face),
        issue_date: issue,
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: mat,
        coupon: if coupon_bps == 0 {
            CouponSpec::Zero
        } else {
            CouponSpec::Fixed {
                rate: Decimal::new(coupon_bps, 4),
            }
        },
        frequency: freq,
        day_count: dc,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::Unadjusted,
        preserve_eom: true,
        stub_rule: stub,
        redemption_pct: Decimal::from(100),
        amortization: amort,
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    }
}

#[test]
fn test_zero_coupon_closed_form_analytical_parity() {
    let settle = d(2026, 6, 15);
    let mat = d(2031, 6, 15);
    let zcb = BondSpec {
        id: "ZCB-ANALYTICAL".into(),
        face_value: Decimal::from(1000),
        issue_date: settle,
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: mat,
        coupon: CouponSpec::Zero,
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::Act365Fixed,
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

    let y = 0.0825;
    let out = price_from_yield(&zcb, settle, y, Compounding::Periodic, None).unwrap();
    let t = (mat - settle).num_days() as f64 / 365.0;
    let expected = 1000.0 * (1.0 + y / 2.0).powf(-2.0 * t);

    assert!((out.dirty_price - expected).abs() < 1e-11);
    assert!((out.clean_price - expected).abs() < 1e-11);
    assert_eq!(out.accrued_interest, 0.0);
    // Macaulay duration of a zero-coupon bond equals exact maturity T
    assert!((out.macaulay_duration - t).abs() < 1e-11);
}

#[test]
fn test_callable_premium_bond_ytc_less_than_ytm() {
    let settle = d(2026, 6, 15);
    let mut bond = make_test_bond(
        "CALL-PREM",
        1000,
        900, // 9% coupon
        6,
        Frequency::SemiAnnual,
        DayCountConvention::ActActICMA,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );
    bond.embedded_options = vec![
        OptionExercise {
            exercise_date: d(2028, 3, 15),
            price_pct_of_par: Decimal::from(101),
            option_type: EmbeddedOptionType::Call,
        },
        OptionExercise {
            exercise_date: d(2029, 3, 15),
            price_pct_of_par: Decimal::from(100),
            option_type: EmbeddedOptionType::Call,
        },
    ];

    // Priced at steep premium 1120 -> issuer will call early -> YTC < YTM and YTW == YTC
    let out = analytics_from_clean_price(&bond, settle, 1120.0, Compounding::Periodic, None).unwrap();
    let ytc = out.ytc.expect("YTC must be populated");
    assert!(ytc < out.ytm, "expected YTC ({ytc}) < YTM ({})", out.ytm);
    assert!((out.ytw - ytc).abs() < 1e-12);
}

#[test]
fn test_extreme_yields_negative_and_distressed_convergence() {
    let settle = d(2026, 6, 15);
    let bond = make_test_bond(
        "EXTREME",
        1000,
        500,
        5,
        Frequency::SemiAnnual,
        DayCountConvention::Act365Fixed,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );

    for &y in &[-0.025, 0.0, 0.05, 0.35, 1.50] {
        let priced = price_from_yield(&bond, settle, y, Compounding::Periodic, None).unwrap();
        let inv = analytics_from_clean_price(&bond, settle, priced.clean_price, Compounding::Periodic, None)
            .unwrap();
        assert!(
            (inv.ytm - y).abs() < 1e-10,
            "failed round-trip at y={y}: got {}",
            inv.ytm
        );
    }
}

#[test]
fn test_duration_elasticity_identity_all_demand_models() {
    let settle = d(2026, 6, 15);
    let bond = make_test_bond(
        "ELAST-ID",
        1000,
        750,
        7,
        Frequency::SemiAnnual,
        DayCountConvention::Act365Fixed,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );
    let out = price_from_yield(&bond, settle, 0.072, Compounding::Periodic, None).unwrap();

    let models = vec![
        DemandModel::Isoelastic {
            anchor_clean_price_pct: 100.0,
            anchor_quantity: 100_000_000.0,
            price_elasticity: -12.5,
        },
        DemandModel::YieldExponential {
            anchor_yield: 0.07,
            anchor_quantity: 100_000_000.0,
            yield_semi_elasticity: 120.0,
        },
        DemandModel::LogisticYield {
            q_max: 250_000_000.0,
            midpoint_yield: 0.075,
            steepness: 180.0,
        },
    ];

    for m in models {
        let e = m
            .analyze_bond_at_yield(&bond, settle, 0.072, Compounding::Periodic, None)
            .unwrap();
        assert!(e.price_elasticity < 0.0);
        assert!(e.yield_semi_elasticity > 0.0);
        assert!(e.duration_elasticity_identity_residual < 1e-10);
        // Check clearing solver consistency
        let cleared = m
            .solve_clearing_yield_for_supply(&bond, settle, e.predicted_quantity, Compounding::Periodic, None)
            .unwrap();
        assert!((cleared.ytm - out.ytm).abs() < 1e-7);
    }
}

#[test]
fn test_dutch_auction_pro_rata_and_oversubscription_invariants() {
    let settle = d(2026, 6, 15);
    let bond = make_test_bond(
        "AUCTION",
        1000,
        725,
        5,
        Frequency::SemiAnnual,
        DayCountConvention::Act365Fixed,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );
    let bids = vec![
        DemandBid {
            bidder_id: "B1".into(),
            limit_clean_price_pct: 101.0,
            quantity: 40.0,
        },
        DemandBid {
            bidder_id: "B2".into(),
            limit_clean_price_pct: 100.0,
            quantity: 60.0,
        },
        DemandBid {
            bidder_id: "B3".into(),
            limit_clean_price_pct: 100.0,
            quantity: 60.0,
        },
        DemandBid {
            bidder_id: "B4".into(),
            limit_clean_price_pct: 98.5,
            quantity: 100.0,
        },
    ];
    let res = clear_dutch_auction(&bond, settle, 100.0, bids, Compounding::Periodic, None).unwrap();
    assert!((res.clearing_clean_price_pct - 100.0).abs() < 1e-12);
    assert!((res.total_allocated - 100.0).abs() < 1e-10);
    // B1 gets 40.0, B2 and B3 split remaining 60.0 equally (30.0 each), B4 gets 0.0
    let b2 = res.allocations.iter().find(|a| a.bidder_id == "B2").unwrap();
    let b3 = res.allocations.iter().find(|a| a.bidder_id == "B3").unwrap();
    let b4 = res.allocations.iter().find(|a| a.bidder_id == "B4").unwrap();
    assert!((b2.allocated_quantity - 30.0).abs() < 1e-10);
    assert!((b3.allocated_quantity - 30.0).abs() < 1e-10);
    assert_eq!(b4.allocated_quantity, 0.0);
}

#[test]
fn test_adversarial_validation_rejects_bad_inputs() {
    let settle = d(2026, 6, 15);
    let mut bad_bond = make_test_bond(
        "BAD",
        0,
        700,
        5,
        Frequency::SemiAnnual,
        DayCountConvention::Act365Fixed,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );
    assert!(bad_bond.validate().is_err());

    bad_bond.face_value = Decimal::from(1000);
    bad_bond.maturity_date = d(2020, 1, 1);
    assert!(bad_bond.validate().is_err());

    // Stale market snapshot check
    let curve = YieldCurve::new(
        settle,
        vec![CurvePoint {
            tenor_years: 1.0,
            zero_rate: 0.07,
        }],
        CurveInterpolation::LogLinearDiscount,
    )
    .unwrap();
    let stale = MarketSnapshot {
        settlement_date: settle,
        benchmark_curve: curve,
        quote_age_seconds: 601,
        max_quote_age_seconds: 300,
    };
    assert!(stale.validate().is_err());
}

#[test]
fn test_sequential_vs_parallel_batch_determinism() {
    let settle = d(2026, 6, 15);
    let mut jobs = Vec::new();
    for i in 0..200 {
        let freq = match i % 4 {
            0 => Frequency::Annual,
            1 => Frequency::SemiAnnual,
            2 => Frequency::Quarterly,
            _ => Frequency::Monthly,
        };
        let dc = match i % 5 {
            0 => DayCountConvention::Act360,
            1 => DayCountConvention::Act365Fixed,
            2 => DayCountConvention::ActActISDA,
            3 => DayCountConvention::ActActICMA,
            _ => DayCountConvention::Thirty360US,
        };
        let bond = make_test_bond(
            &format!("DET-{i}"),
            1000 + (i as i64) * 10,
            400 + (i as i64) * 5,
            2 + (i % 10) as i32,
            freq,
            dc,
            StubRule::BackwardShortFirst,
            AmortizationSpec::EqualPrincipal {
                num_redemptions: 1 + (i % 4),
            },
        );
        jobs.push(BatchPricingJob {
            bond,
            settlement_date: settle,
            quote: QuoteInput::Yield(0.03 + (i as f64) * 0.0004),
            compounding: Compounding::Periodic,
        });
    }

    let seq = price_batch_sequential(&jobs, None).unwrap();
    let par = price_batch_parallel(&jobs, None).unwrap();
    assert_eq!(seq.outputs.len(), par.outputs.len());
    for (a, b) in seq.outputs.iter().zip(par.outputs.iter()) {
        assert_eq!(a.clean_price_decimal, b.clean_price_decimal);
        assert_eq!(a.dirty_price_decimal, b.dirty_price_decimal);
        assert_eq!(a.accrued_interest_decimal, b.accrued_interest_decimal);
        assert!((a.ytm - b.ytm).abs() < 1e-15);
    }
}

#[test]
fn test_key_rate_duration_partition_of_unity() {
    let settle = d(2026, 6, 15);
    let curve = YieldCurve::new(
        settle,
        vec![
            CurvePoint { tenor_years: 0.25, zero_rate: 0.061 },
            CurvePoint { tenor_years: 1.0, zero_rate: 0.064 },
            CurvePoint { tenor_years: 2.0, zero_rate: 0.067 },
            CurvePoint { tenor_years: 5.0, zero_rate: 0.071 },
            CurvePoint { tenor_years: 10.0, zero_rate: 0.074 },
            CurvePoint { tenor_years: 30.0, zero_rate: 0.076 },
        ],
        CurveInterpolation::LogLinearDiscount,
    )
    .unwrap();
    let bond = make_test_bond(
        "KRD-SUM",
        1000,
        720,
        10,
        Frequency::SemiAnnual,
        DayCountConvention::Act365Fixed,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );
    let out = price_from_yield(&bond, settle, 0.073, Compounding::Periodic, Some(&curve)).unwrap();
    let krd_sum: f64 = out.key_rate_durations.iter().map(|k| k.duration).sum();
    let c_up = curve.bumped_tent(None, 0.0, 0.0, 1e-4);
    let c_dn = curve.bumped_tent(None, 0.0, 0.0, -1e-4);
    let z = out.z_spread_bps.unwrap() / 10_000.0;
    let p_up = yubi_bond_engine::pricing::price_from_curve(&bond, settle, &c_up, z, Compounding::Periodic).unwrap();
    let p_dn = yubi_bond_engine::pricing::price_from_curve(&bond, settle, &c_dn, z, Compounding::Periodic).unwrap();
    let eff_dur = (p_dn.dirty_price - p_up.dirty_price) / (2.0 * 1e-4 * out.dirty_price);
    assert!((krd_sum - eff_dur).abs() < 1e-3, "krd_sum={krd_sum}, eff_dur={eff_dur}");
}

#[test]
fn test_floating_rate_floor_and_cap_clamping() {
    let settle = d(2026, 6, 15);
    let mut frn = make_test_bond(
        "FRN-CLAMP",
        1000,
        0,
        3,
        Frequency::Quarterly,
        DayCountConvention::Act360,
        StubRule::BackwardShortFirst,
        AmortizationSpec::Bullet,
    );
    // index 2% + spread 1% = 3%, clamped by floor 5%
    frn.coupon = CouponSpec::Floating {
        spread: Decimal::new(100, 4),
        floor: Some(Decimal::new(500, 4)),
        cap: Some(Decimal::new(900, 4)),
        index_rate: Decimal::new(200, 4),
    };
    let sched_floor = generate_schedule(&frn, settle, None).unwrap();
    let expected_min_rate = Decimal::new(500, 4);
    assert_eq!(frn.coupon_rate_at(settle, None), expected_min_rate);
    assert!(sched_floor.cashflows[0].coupon_amount > Decimal::ZERO);

    // index 11% + spread 1% = 12%, clamped by cap 9%
    frn.coupon = CouponSpec::Floating {
        spread: Decimal::new(100, 4),
        floor: Some(Decimal::new(500, 4)),
        cap: Some(Decimal::new(900, 4)),
        index_rate: Decimal::new(1100, 4),
    };
    assert_eq!(frn.coupon_rate_at(settle, None), Decimal::new(900, 4));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_pricing_invariants_hold_for_random_bonds(
        face in 100i64..=100_000i64,
        coupon_bps in 0i64..=1500i64,
        years in 1i32..=20i32,
        ytm_bps in -100i64..=2500i64,
        settle_offset_days in 1i64..=300i64,
        freq_idx in 0usize..4usize,
        dc_idx in 0usize..7usize,
        amort_n in 1usize..=4usize,
    ) {
        let freq = [
            Frequency::Annual,
            Frequency::SemiAnnual,
            Frequency::Quarterly,
            Frequency::Monthly,
        ][freq_idx];
        let dc = [
            DayCountConvention::Act360,
            DayCountConvention::Act365Fixed,
            DayCountConvention::ActActISDA,
            DayCountConvention::ActActICMA,
            DayCountConvention::Thirty360US,
            DayCountConvention::ThirtyE360,
            DayCountConvention::ThirtyE360ISDA,
        ][dc_idx];

        let bond = make_test_bond(
            "PROP-BOND",
            face,
            coupon_bps,
            years,
            freq,
            dc,
            StubRule::BackwardShortFirst,
            AmortizationSpec::EqualPrincipal { num_redemptions: amort_n },
        );
        let settle = bond.issue_date + chrono::Duration::days(settle_offset_days);
        let ytm = (ytm_bps as f64) / 10_000.0;

        let sched = generate_schedule(&bond, settle, None).unwrap();
        // Invariant A: Principal conservation
        prop_assert_eq!(sched.total_principal_scheduled, bond.face_value);

        let out = price_from_yield(&bond, settle, ytm, Compounding::Periodic, None).unwrap();
        // Invariant B: Exact Decimal Clean + Accrued == Dirty
        prop_assert_eq!(
            out.dirty_price_decimal,
            out.clean_price_decimal + out.accrued_interest_decimal
        );

        // Invariant C: Monotonicity & Positive Convexity
        prop_assert!(out.modified_duration > 0.0);
        prop_assert!(out.convexity > 0.0);
        let out_up = price_from_yield(&bond, settle, ytm + 0.001, Compounding::Periodic, None).unwrap();
        prop_assert!(out_up.dirty_price < out.dirty_price);

        // Invariant D: Price -> YTM -> Price Round-Trip Inversion
        let inv = analytics_from_clean_price(&bond, settle, out.clean_price, Compounding::Periodic, None).unwrap();
        prop_assert!((inv.ytm - ytm).abs() < 1e-8);
    }

    #[test]
    fn prop_daycount_additivity_exact_conventions(
        d1_offset in 0i64..=1000i64,
        span1 in 1i64..=730i64,
        span2 in 1i64..=730i64,
        dc_idx in 0usize..3usize,
    ) {
        let dc = [
            DayCountConvention::Act360,
            DayCountConvention::Act365Fixed,
            DayCountConvention::ActActISDA,
        ][dc_idx];
        let base = d(2023, 1, 1);
        let d1 = base + chrono::Duration::days(d1_offset);
        let d2 = d1 + chrono::Duration::days(span1);
        let d3 = d2 + chrono::Duration::days(span2);
        let ctx = DayCountContext::default();

        let f12 = year_fraction_f64(dc, d1, d2, ctx).unwrap();
        let f23 = year_fraction_f64(dc, d2, d3, ctx).unwrap();
        let f13 = year_fraction_f64(dc, d1, d3, ctx).unwrap();
        prop_assert!((f12 + f23 - f13).abs() < 1e-12);
    }
}
