use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::thread;

use yubi_bond_engine::batch::{BatchPricingJob, QuoteInput};
use yubi_bond_engine::calendar::{BusinessDayConvention, Calendar};
use yubi_bond_engine::credit::{price_credit_risky_bond, HazardNode, SurvivalCurve};
use yubi_bond_engine::daycount::{DayCountConvention, Frequency};
use yubi_bond_engine::instrument::{AmortizationSpec, BondSpec, CouponSpec, StubRule};
use yubi_bond_engine::market::{
    calibrate_nelson_siegel, CurveInterpolation, CurvePoint, NelsonSiegelParams,
    NelsonSiegelSvenssonParams, YieldCurve,
};
use yubi_bond_engine::portfolio::{compute_qmc_factor_var, FactorVarConfig, PortfolioPosition};
use yubi_bond_engine::pricing::{price_from_yield, Compounding};
use yubi_bond_engine::server::route_http_request;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn std_bond(id: &str, years: i32, amort: AmortizationSpec) -> BondSpec {
    BondSpec {
        id: id.into(),
        face_value: Decimal::from(1000),
        issue_date: d(2026, 6, 15),
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2026 + years, 6, 15),
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(750, 4),
        },
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::Act365Fixed,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::Unadjusted,
        preserve_eom: false,
        stub_rule: StubRule::BackwardShortFirst,
        redemption_pct: Decimal::from(100),
        amortization: amort,
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    }
}

#[test]
fn test_nelson_siegel_golden_section_recovery_and_arbitrage_checks() {
    let settle = d(2026, 6, 15);
    let planted = NelsonSiegelParams {
        beta0: 0.075,
        beta1: -0.015,
        beta2: 0.012,
        tau: 2.75,
    };
    let tenors = [0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 15.0, 20.0, 30.0];
    let obs: Vec<CurvePoint> = tenors
        .iter()
        .map(|&t| CurvePoint {
            tenor_years: t,
            zero_rate: planted.zero_rate(t),
        })
        .collect();

    let fit = calibrate_nelson_siegel(settle, &obs).unwrap();
    assert!(fit.rmse_bps < 1e-3, "rmse_bps={}", fit.rmse_bps);
    assert!((fit.params.beta0 - planted.beta0).abs() < 1e-4);
    fit.curve.validate_no_arbitrage(30.0).unwrap();

    // NSS 6-parameter double-humped curve validation
    let nss = YieldCurve::from_nelson_siegel_svensson(
        settle,
        NelsonSiegelSvenssonParams {
            beta0: 0.076,
            beta1: -0.014,
            beta2: 0.011,
            beta3: -0.008,
            tau1: 1.5,
            tau2: 8.0,
        },
    )
    .unwrap();
    nss.validate_no_arbitrage(30.0).unwrap();

    // Negative DF monotonicity (arbitrage violation) must be rejected
    let arb_curve = YieldCurve::new(
        settle,
        vec![
            CurvePoint { tenor_years: 1.0, zero_rate: 0.08 },
            CurvePoint { tenor_years: 2.0, zero_rate: 0.01 }, // DF(2Y) > DF(1Y) -> arbitrage!
        ],
        CurveInterpolation::LinearZeroRate,
    )
    .unwrap();
    assert!(arb_curve.validate_no_arbitrage(5.0).is_err());
}

#[test]
fn test_credit_survival_curve_and_risky_bond_invariants() {
    let settle = d(2026, 6, 15);
    let rf = YieldCurve::from_nelson_siegel(
        settle,
        NelsonSiegelParams {
            beta0: 0.07,
            beta1: -0.01,
            beta2: 0.005,
            tau: 2.0,
        },
    )
    .unwrap();
    let bond = std_bond("CREDIT-5Y", 5, AmortizationSpec::Bullet);

    // Zero hazard intensity => risky price equals risk-free price identically
    let zero_surv = SurvivalCurve::from_hazard_nodes(
        settle,
        vec![HazardNode { tenor_years: 5.0, hazard_rate: 0.0 }],
        0.40,
    )
    .unwrap();
    let out_zero = price_credit_risky_bond(&bond, settle, &rf, &zero_surv).unwrap();
    assert!((out_zero.credit_risky_dirty_price - out_zero.risk_free_dirty_price).abs() < 1e-10);
    assert!((out_zero.survival_to_maturity - 1.0).abs() < 1e-12);

    // Positive credit spreads => Risky < RiskFree, CS01 > 0, and higher recovery => higher price
    let surv_low_rec =
        SurvivalCurve::from_credit_spreads_bps(settle, &[(1.0, 150.0), (5.0, 220.0)], 0.25).unwrap();
    let surv_high_rec =
        SurvivalCurve::from_credit_spreads_bps(settle, &[(1.0, 150.0), (5.0, 220.0)], 0.60).unwrap();

    assert!(surv_low_rec.survival_prob(5.0) < surv_low_rec.survival_prob(1.0));
    let out_low = price_credit_risky_bond(&bond, settle, &rf, &surv_low_rec).unwrap();
    let out_high = price_credit_risky_bond(&bond, settle, &rf, &surv_high_rec).unwrap();

    assert!(out_low.credit_risky_dirty_price < out_low.risk_free_dirty_price);
    assert!(out_low.credit_loss_adjustment > 0.0);
    assert!(out_low.cs01_position > 0.0);
    assert!(out_high.credit_risky_dirty_price > out_low.credit_risky_dirty_price);
}

#[test]
fn test_qmc_factor_var_coherence_determinism_and_homogeneity() {
    let settle = d(2026, 6, 15);
    let curve = YieldCurve::from_nelson_siegel(
        settle,
        NelsonSiegelParams {
            beta0: 0.072,
            beta1: -0.01,
            beta2: 0.008,
            tau: 2.0,
        },
    )
    .unwrap();

    let b1 = std_bond("VAR-5Y", 5, AmortizationSpec::Bullet);
    let b2 = std_bond("VAR-10Y", 10, AmortizationSpec::EqualPrincipal { num_redemptions: 4 });
    let pos1 = vec![
        PortfolioPosition {
            job: BatchPricingJob {
                bond: b1.clone(),
                settlement_date: settle,
                quote: QuoteInput::Yield(0.072),
                compounding: Compounding::Periodic,
            },
            units: 100.0,
        },
        PortfolioPosition {
            job: BatchPricingJob {
                bond: b2.clone(),
                settlement_date: settle,
                quote: QuoteInput::Yield(0.076),
                compounding: Compounding::Periodic,
            },
            units: 100.0,
        },
    ];
    let pos2: Vec<PortfolioPosition> = pos1
        .iter()
        .map(|p| PortfolioPosition {
            job: p.job.clone(),
            units: p.units * 2.0,
        })
        .collect();

    let cfg = FactorVarConfig {
        num_paths: 400,
        ..Default::default()
    };
    let r1 = compute_qmc_factor_var(&pos1, &curve, cfg).unwrap();
    let r1_repeat = compute_qmc_factor_var(&pos1, &curve, cfg).unwrap();
    let r2 = compute_qmc_factor_var(&pos2, &curve, cfg).unwrap();

    // Coherence & monotonicity
    assert!(r1.cvar_99 >= r1.var_99 && r1.var_99 >= r1.var_95 && r1.var_95 > 0.0);
    // Bit-exact Halton determinism
    assert_eq!(r1.var_99, r1_repeat.var_99);
    assert_eq!(r1.cvar_99, r1_repeat.cvar_99);
    // Positive homogeneity: scaling portfolio by 2x doubles VaR & CVaR
    assert!((r2.var_99 - 2.0 * r1.var_99).abs() < 1e-8);
    assert!((r2.cvar_99 - 2.0 * r1.cvar_99).abs() < 1e-8);
}

#[test]
fn test_inflation_linked_deflation_floor_and_wal_invariant() {
    let settle = d(2026, 6, 15);
    let bullet = std_bond("WAL-BULLET", 6, AmortizationSpec::Bullet);
    let amort = std_bond("WAL-AMORT", 6, AmortizationSpec::EqualPrincipal { num_redemptions: 6 });

    let out_bullet = price_from_yield(&bullet, settle, 0.075, Compounding::Periodic, None).unwrap();
    let out_amort = price_from_yield(&amort, settle, 0.075, Compounding::Periodic, None).unwrap();
    assert!((out_bullet.weighted_average_life - 6.0).abs() < 0.05);
    assert!(out_amort.weighted_average_life < out_bullet.weighted_average_life);

    // Inflation-linked bond with +20% CPI uplift vs -15% deflation with 100% floor
    let mut iib_up = bullet.clone();
    iib_up.inflation_index_ratio = Some(Decimal::new(120, 2));
    let out_up = price_from_yield(&iib_up, settle, 0.075, Compounding::Periodic, None).unwrap();
    assert!((out_up.dirty_price - 1.20 * out_bullet.dirty_price).abs() < 1e-8);

    let mut iib_defl = bullet.clone();
    iib_defl.inflation_index_ratio = Some(Decimal::new(85, 2));
    iib_defl.deflation_floor_at_maturity = true;
    let out_defl_floored = price_from_yield(&iib_defl, settle, 0.075, Compounding::Periodic, None).unwrap();
    iib_defl.deflation_floor_at_maturity = false;
    let out_defl_unfloored = price_from_yield(&iib_defl, settle, 0.075, Compounding::Periodic, None).unwrap();
    assert!(out_defl_floored.dirty_price > out_defl_unfloored.dirty_price);
}

#[test]
fn test_concurrent_multi_thread_http_router_determinism() {
    let payload_price = serde_json::json!({
        "job": {
            "bond": std_bond("HTTP-MT", 5, AmortizationSpec::Bullet),
            "settlement_date": "2026-06-15",
            "quote": { "Yield": 0.075 },
            "compounding": "Periodic"
        }
    })
    .to_string();

    let payload_credit = serde_json::json!({
        "bond": std_bond("HTTP-CRED", 5, AmortizationSpec::Bullet),
        "settlement_date": "2026-06-15",
        "risk_free_curve": {
            "as_of": "2026-06-15",
            "points": [
                { "tenor_years": 1.0, "zero_rate": 0.065 },
                { "tenor_years": 5.0, "zero_rate": 0.072 }
            ],
            "interpolation": "LogLinearDiscount"
        },
        "spread_knots_bps": [[1.0, 120.0], [5.0, 180.0]],
        "recovery_rate": 0.40
    })
    .to_string();

    let handles: Vec<_> = (0..8)
        .map(|tid| {
            let p_price = payload_price.clone();
            let p_cred = payload_credit.clone();
            thread::spawn(move || {
                let (s1, _, b1) = route_http_request("POST", "/v1/price", &p_price);
                let (s2, _, b2) = route_http_request("POST", "/v1/credit", &p_cred);
                let (s3, _, _) = route_http_request("GET", "/health", "");
                assert_eq!(s1, 200, "thread {tid} price failed: {b1}");
                assert_eq!(s2, 200, "thread {tid} credit failed: {b2}");
                assert_eq!(s3, 200);
                (b1, b2)
            })
        })
        .collect();

    let results: Vec<(String, String)> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for pair in &results[1..] {
        assert_eq!(pair.0, results[0].0);
        assert_eq!(pair.1, results[0].1);
    }
}
