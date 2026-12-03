use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::BTreeSet;

use yubi_bond_engine::batch::{BatchPricingJob, CachedPricingBook, FastTickQuote, QuoteInput};
use yubi_bond_engine::calendar::{BusinessDayConvention, Calendar};
use yubi_bond_engine::daycount::{DayCountConvention, Frequency};
use yubi_bond_engine::elasticity::{
    calibrate_isoelastic_ols, optimize_issuer_proceeds, simulate_block_execution, DemandBid,
    DemandModel,
};
use yubi_bond_engine::instrument::{
    AmortizationSpec, BondSpec, CouponSpec, EmbeddedOptionType, OptionExercise, StubRule,
};
use yubi_bond_engine::market::{NelsonSiegelParams, YieldCurve};
use yubi_bond_engine::oas::{compute_oas_analytics, price_on_lattice_at_oas, LatticeConfig};
use yubi_bond_engine::portfolio::{
    analyze_portfolio, compute_dv01_hedge, run_stress_tests, standard_stress_scenarios,
    PortfolioPosition,
};
use yubi_bond_engine::pricing::{price_from_yield, Compounding};
use yubi_bond_engine::server::route_http_request;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn sample_curve(settle: NaiveDate) -> YieldCurve {
    YieldCurve::from_nelson_siegel(
        settle,
        NelsonSiegelParams {
            beta0: 0.072,
            beta1: -0.010,
            beta2: 0.008,
            tau: 2.0,
        },
    )
    .unwrap()
}

fn callable_bond() -> BondSpec {
    BondSpec {
        id: "OAS-CALL-2031".into(),
        face_value: Decimal::from(1000),
        issue_date: d(2024, 6, 15),
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2031, 6, 15),
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(825, 4), // 8.25%
        },
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::Act365Fixed,
        calendar: Calendar::IndiaFIMMDA {
            extra_holidays: BTreeSet::new(),
        },
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::ModifiedFollowing,
        preserve_eom: true,
        stub_rule: StubRule::BackwardShortFirst,
        redemption_pct: Decimal::from(100),
        amortization: AmortizationSpec::Bullet,
        ex_dividend_days: 0,
        embedded_options: vec![
            OptionExercise {
                exercise_date: d(2028, 6, 15),
                price_pct_of_par: Decimal::from(101),
                option_type: EmbeddedOptionType::Call,
            },
            OptionExercise {
                exercise_date: d(2029, 6, 15),
                price_pct_of_par: Decimal::from(100),
                option_type: EmbeddedOptionType::Call,
            },
        ],
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    }
}

#[test]
fn test_oas_lattice_monotonicity_in_volatility_and_option_bound() {
    let settle = d(2026, 6, 15);
    let curve = sample_curve(settle);
    let bond = callable_bond();

    let p_straight = price_on_lattice_at_oas(
        &bond,
        settle,
        &curve,
        0.005,
        LatticeConfig {
            rate_volatility: 0.15,
            steps_per_year: 12,
        },
        false,
    )
    .unwrap();

    let p_call_low_vol = price_on_lattice_at_oas(
        &bond,
        settle,
        &curve,
        0.005,
        LatticeConfig {
            rate_volatility: 0.05,
            steps_per_year: 12,
        },
        true,
    )
    .unwrap();

    let p_call_high_vol = price_on_lattice_at_oas(
        &bond,
        settle,
        &curve,
        0.005,
        LatticeConfig {
            rate_volatility: 0.25,
            steps_per_year: 12,
        },
        true,
    )
    .unwrap();

    // Fundamental option-pricing invariants:
    // 1. Callable bond price <= option-free bond price
    assert!(p_call_low_vol <= p_straight + 1e-9);
    assert!(p_call_high_vol <= p_straight + 1e-9);
    // 2. Higher rate volatility increases call option value -> lowers callable bond price
    assert!(p_call_high_vol <= p_call_low_vol + 1e-6);

    // 3. OAS analytics round-trip calibration & negative convexity on rich callable bond
    let oas = compute_oas_analytics(&bond, settle, 1045.0, &curve, LatticeConfig::default()).unwrap();
    assert!(oas.max_calibration_error < 1e-10);
    assert!(oas.option_free_dirty_price >= oas.market_dirty_price - 1e-6);
    assert!(oas.oas_bps < oas.z_spread_bps);
}

#[test]
fn test_portfolio_stress_and_dv01_hedge_invariants() {
    let settle = d(2026, 6, 15);
    let curve = sample_curve(settle);
    let b1 = callable_bond();
    let mut b2 = callable_bond();
    b2.id = "BULLET-2034".into();
    b2.maturity_date = d(2034, 6, 15);
    b2.embedded_options.clear();

    let positions = vec![
        PortfolioPosition {
            job: BatchPricingJob {
                bond: b1,
                settlement_date: settle,
                quote: QuoteInput::Yield(0.075),
                compounding: Compounding::Periodic,
            },
            units: 500.0,
        },
        PortfolioPosition {
            job: BatchPricingJob {
                bond: b2.clone(),
                settlement_date: settle,
                quote: QuoteInput::Yield(0.078),
                compounding: Compounding::Periodic,
            },
            units: 800.0,
        },
    ];

    let summary = analyze_portfolio(&positions, Some(&curve)).unwrap();
    let scenarios = standard_stress_scenarios();
    let stress = run_stress_tests(&positions, &curve, &scenarios).unwrap();
    assert_eq!(stress.len(), scenarios.len());
    // Parallel +100bp produces negative PnL, Parallel -100bp produces positive PnL
    assert!(stress[0].actual_pnl < 0.0);
    assert!(stress[1].actual_pnl > 0.0);

    let hedge = compute_dv01_hedge(&summary, &b2, 0.078, Some(&curve)).unwrap();
    assert!(hedge.post_hedge_net_dv01.abs() < 1e-10);
}

#[test]
fn test_ols_elasticity_calibration_and_block_execution() {
    let settle = d(2026, 6, 15);
    let bond = BondSpec {
        id: "OLS-BOND".into(),
        face_value: Decimal::from(1000),
        issue_date: d(2024, 1, 15),
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2030, 1, 15),
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(750, 4),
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
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    };

    // Plant exact isoelastic demand Q(P) = 1000 * (P / 100)^(-12) across 5 levels
    let planted_eps = -12.0f64;
    let prices: [f64; 5] = [98.0, 99.0, 100.0, 101.0, 102.0];
    let mut cum_prev = 0.0;
    let mut bids = Vec::new();
    // Construct marginal bid quantities from highest price down so cumulative Q(p) = 1000*(p/100)^(-12)
    for (i, &p) in prices.iter().rev().enumerate() {
        let q_cum = 1000.0 * (p / 100.0).powf(planted_eps);
        let marginal = q_cum - cum_prev;
        cum_prev = q_cum;
        bids.push(DemandBid {
            bidder_id: format!("B{i}"),
            limit_clean_price_pct: p,
            quantity: marginal,
        });
    }

    let cal = calibrate_isoelastic_ols(&bids).unwrap();
    assert!((cal.r_squared - 1.0).abs() < 1e-10);
    if let DemandModel::Isoelastic { price_elasticity, .. } = cal.fitted_model {
        assert!((price_elasticity - planted_eps).abs() < 1e-9);
    } else {
        panic!("expected Isoelastic model");
    }

    let blk = simulate_block_execution(bids, 600.0).unwrap();
    assert!(blk.vwap_price_pct <= blk.best_price_pct);
    assert!(blk.slippage_bps >= 0.0);

    let opt = optimize_issuer_proceeds(
        &bond,
        settle,
        &cal.fitted_model,
        700.0,
        1200.0,
        Compounding::Periodic,
        None,
    )
    .unwrap();
    assert!(opt.max_proceeds > 0.0);
    assert!(opt.optimal_quantity >= 699.9 && opt.optimal_quantity <= 1200.1);
}

#[test]
fn test_cached_book_tick_repricing_and_http_routes() {
    let settle = d(2026, 6, 15);
    let mut b = callable_bond();
    b.embedded_options.clear();
    let jobs = vec![BatchPricingJob {
        bond: b.clone(),
        settlement_date: settle,
        quote: QuoteInput::Yield(0.075),
        compounding: Compounding::Periodic,
    }];
    let book = CachedPricingBook::compile(&jobs, None).unwrap();
    let mut buf: Vec<FastTickQuote> = Vec::new();
    book.reprice_yield_shock(0.0025, &mut buf);
    let ref_out = price_from_yield(&b, settle, 0.0775, Compounding::Periodic, None).unwrap();
    assert!((buf[0].dirty_price - ref_out.dirty_price).abs() < 1e-11);
    assert!((buf[0].clean_price - ref_out.clean_price).abs() < 1e-11);

    // HTTP Router verification without OS socket flakiness
    let (st_ui, ct_ui, body_ui) = route_http_request("GET", "/", "");
    assert_eq!(st_ui, 200);
    assert!(ct_ui.contains("text/html"));
    assert!(body_ui.contains("Yubi Fixed-Income"));

    let (st_h, _, body_h) = route_http_request("GET", "/health", "");
    assert_eq!(st_h, 200);
    assert!(body_h.contains("\"status\":\"ok\""));

    let (st_s, _, body_s) = route_http_request("GET", "/v1/sample", "");
    assert_eq!(st_s, 200);
    assert!(body_s.contains("\"all_invariants_passed\":true"));
}
