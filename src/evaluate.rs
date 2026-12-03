use chrono::NaiveDate;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use std::time::Instant;

use crate::batch::{run_latency_benchmark, BatchPricingJob, CachedPricingBook, FastTickQuote, LatencyBenchmarkReport, QuoteInput};
use crate::calendar::{BusinessDayConvention, Calendar};
use crate::credit::{price_credit_risky_bond, CreditRiskOutput, SurvivalCurve};
use crate::daycount::{DayCountConvention, Frequency};
use crate::elasticity::{
    calibrate_isoelastic_ols, clear_dutch_auction, simulate_block_execution, AuctionClearingResult,
    BlockExecutionReport, DemandBid, DemandModel, ElasticityCalibrationResult, ElasticityMetrics,
};
use crate::error::{PricingError, Result};
use crate::instrument::{
    AmortizationSpec, BondSpec, CouponSpec, CouponStep, EmbeddedOptionType, OptionExercise,
    StubRule,
};
use crate::market::{calibrate_nelson_siegel, CurveInterpolation, NelsonSiegelParams, YieldCurve};
use crate::oas::{compute_oas_analytics, LatticeConfig, OasAnalytics};
use crate::portfolio::{
    analyze_portfolio, compute_dv01_hedge, compute_qmc_factor_var, run_stress_tests,
    standard_stress_scenarios, FactorVarConfig, HedgeRecommendation, PortfolioPosition,
    PortfolioRiskSummary, ScenarioStressResult, VarRiskReport,
};
use crate::pricing::{
    analytics_from_clean_price, price_from_curve, price_from_yield, Compounding, PricingOutput,
};
use crate::schedule::generate_schedule;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvariantCheckResult {
    pub name: String,
    pub passed: bool,
    pub max_observed_residual: f64,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationInput {
    pub settlement_date: NaiveDate,
    pub benchmark_curve: YieldCurve,
    pub jobs: Vec<BatchPricingJob>,
    #[serde(default)]
    pub auction_bids: Vec<DemandBid>,
    #[serde(default)]
    pub auction_target_supply: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationReport {
    pub settlement_date: NaiveDate,
    pub sample_instruments_priced: Vec<PricingOutput>,
    pub callable_oas: Option<OasAnalytics>,
    pub credit_risk_analysis: CreditRiskOutput,
    pub portfolio_summary: PortfolioRiskSummary,
    pub stress_scenarios: Vec<ScenarioStressResult>,
    pub factor_var_report: VarRiskReport,
    pub hedge_recommendation: HedgeRecommendation,
    pub curve_calibration_rmse_bps: f64,
    pub auction_clearing: AuctionClearingResult,
    pub elasticity_curve_metrics: ElasticityMetrics,
    pub elasticity_ols: ElasticityCalibrationResult,
    pub block_execution: BlockExecutionReport,
    pub cached_book_throughput_per_sec: f64,
    pub invariants: Vec<InvariantCheckResult>,
    pub benchmark: LatencyBenchmarkReport,
    pub all_invariants_passed: bool,
}

/// Builds a diverse canonical evaluation dataset covering Indian & global fixed-income conventions.
pub fn default_evaluation_input() -> Result<EvaluationInput> {
    let settle = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
    let curve = YieldCurve::from_nelson_siegel(
        settle,
        NelsonSiegelParams {
            beta0: 0.0725,
            beta1: -0.0110,
            beta2: 0.0085,
            tau: 2.2,
        },
    )?;

    let bonds = vec![
        // 1. Indian Sovereign / Corporate Benchmark (Act/365F, FIMMDA calendar, ex-dividend 7BD)
        BondSpec {
            id: "IN-GSEC-7.18-2033".into(),
            face_value: Decimal::from(1000),
            issue_date: NaiveDate::from_ymd_opt(2023, 8, 14).unwrap(),
            dated_date: None,
            first_coupon_date: None,
            penultimate_coupon_date: None,
            maturity_date: NaiveDate::from_ymd_opt(2033, 8, 14).unwrap(),
            coupon: CouponSpec::Fixed {
                rate: Decimal::new(718, 4),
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
            ex_dividend_days: 7,
            embedded_options: Vec::new(),
            inflation_index_ratio: None,
            deflation_floor_at_maturity: true,
        },
        // 2. US Corporate Bond (30/360 US, callable step-down strike, short first stub)
        BondSpec {
            id: "US-CORP-5.875-2031-CALL".into(),
            face_value: Decimal::from(1000),
            issue_date: NaiveDate::from_ymd_opt(2024, 3, 10).unwrap(),
            dated_date: None,
            first_coupon_date: Some(NaiveDate::from_ymd_opt(2024, 6, 30).unwrap()),
            penultimate_coupon_date: None,
            maturity_date: NaiveDate::from_ymd_opt(2031, 6, 30).unwrap(),
            coupon: CouponSpec::Fixed {
                rate: Decimal::new(5875, 5),
            },
            frequency: Frequency::SemiAnnual,
            day_count: DayCountConvention::Thirty360US,
            calendar: Calendar::SifmaUS {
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
                    exercise_date: NaiveDate::from_ymd_opt(2028, 6, 30).unwrap(),
                    price_pct_of_par: Decimal::from(102),
                    option_type: EmbeddedOptionType::Call,
                },
                OptionExercise {
                    exercise_date: NaiveDate::from_ymd_opt(2029, 6, 30).unwrap(),
                    price_pct_of_par: Decimal::from(101),
                    option_type: EmbeddedOptionType::Call,
                },
            ],
            inflation_index_ratio: None,
            deflation_floor_at_maturity: true,
        },
        // 3. Amortizing Infrastructure NCD (Step-Up coupon + EqualPrincipal amortization)
        BondSpec {
            id: "YUBI-INFRA-AMORT-2030".into(),
            face_value: Decimal::from(100_000),
            issue_date: NaiveDate::from_ymd_opt(2025, 1, 15).unwrap(),
            dated_date: None,
            first_coupon_date: None,
            penultimate_coupon_date: None,
            maturity_date: NaiveDate::from_ymd_opt(2030, 1, 15).unwrap(),
            coupon: CouponSpec::StepSchedule {
                initial_rate: Decimal::new(850, 4),
                steps: vec![
                    CouponStep {
                        effective_date: NaiveDate::from_ymd_opt(2027, 1, 15).unwrap(),
                        rate: Decimal::new(910, 4),
                    },
                    CouponStep {
                        effective_date: NaiveDate::from_ymd_opt(2029, 1, 15).unwrap(),
                        rate: Decimal::new(950, 4),
                    },
                ],
            },
            frequency: Frequency::Quarterly,
            day_count: DayCountConvention::ActActICMA,
            calendar: Calendar::IndiaFIMMDA {
                extra_holidays: BTreeSet::new(),
            },
            accrual_bdc: BusinessDayConvention::Unadjusted,
            payment_bdc: BusinessDayConvention::ModifiedFollowing,
            preserve_eom: true,
            stub_rule: StubRule::BackwardShortFirst,
            redemption_pct: Decimal::from(100),
            amortization: AmortizationSpec::EqualPrincipal { num_redemptions: 8 },
            ex_dividend_days: 0,
            embedded_options: Vec::new(),
            inflation_index_ratio: None,
            deflation_floor_at_maturity: true,
        },
        // 4. Floating Rate Note (Act/360 with floor 5.0% and cap 10.5%)
        BondSpec {
            id: "IN-FRN-MIBOR+175-2029".into(),
            face_value: Decimal::from(1000),
            issue_date: NaiveDate::from_ymd_opt(2025, 5, 1).unwrap(),
            dated_date: None,
            first_coupon_date: None,
            penultimate_coupon_date: None,
            maturity_date: NaiveDate::from_ymd_opt(2029, 5, 1).unwrap(),
            coupon: CouponSpec::Floating {
                spread: Decimal::new(175, 4),
                floor: Some(Decimal::new(500, 4)),
                cap: Some(Decimal::new(1050, 4)),
                index_rate: Decimal::new(665, 4),
            },
            frequency: Frequency::Quarterly,
            day_count: DayCountConvention::Act360,
            calendar: Calendar::WeekendOnly,
            accrual_bdc: BusinessDayConvention::ModifiedFollowing,
            payment_bdc: BusinessDayConvention::ModifiedFollowing,
            preserve_eom: false,
            stub_rule: StubRule::BackwardShortFirst,
            redemption_pct: Decimal::from(100),
            amortization: AmortizationSpec::Bullet,
            ex_dividend_days: 0,
            embedded_options: Vec::new(),
            inflation_index_ratio: None,
            deflation_floor_at_maturity: true,
        },
        // 5. Zero-Coupon Deep Discount Bond (Act/Act ISDA)
        BondSpec {
            id: "ZCB-CORP-2032".into(),
            face_value: Decimal::from(1000),
            issue_date: NaiveDate::from_ymd_opt(2022, 2, 28).unwrap(),
            dated_date: None,
            first_coupon_date: None,
            penultimate_coupon_date: None,
            maturity_date: NaiveDate::from_ymd_opt(2032, 2, 29).unwrap(),
            coupon: CouponSpec::Zero,
            frequency: Frequency::Annual,
            day_count: DayCountConvention::ActActISDA,
            calendar: Calendar::WeekendOnly,
            accrual_bdc: BusinessDayConvention::Unadjusted,
            payment_bdc: BusinessDayConvention::Following,
            preserve_eom: true,
            stub_rule: StubRule::BackwardShortFirst,
            redemption_pct: Decimal::from(100),
            amortization: AmortizationSpec::Bullet,
            ex_dividend_days: 0,
            embedded_options: Vec::new(),
            inflation_index_ratio: None,
            deflation_floor_at_maturity: true,
        },
    ];

    let jobs = vec![
        BatchPricingJob {
            bond: bonds[0].clone(),
            settlement_date: settle,
            quote: QuoteInput::Yield(0.0712),
            compounding: Compounding::Periodic,
        },
        BatchPricingJob {
            bond: bonds[1].clone(),
            settlement_date: settle,
            quote: QuoteInput::CleanPrice(985.50),
            compounding: Compounding::Periodic,
        },
        BatchPricingJob {
            bond: bonds[2].clone(),
            settlement_date: settle,
            quote: QuoteInput::ZSpread(0.0210),
            compounding: Compounding::Periodic,
        },
        BatchPricingJob {
            bond: bonds[3].clone(),
            settlement_date: settle,
            quote: QuoteInput::Yield(0.0840),
            compounding: Compounding::Periodic,
        },
        BatchPricingJob {
            bond: bonds[4].clone(),
            settlement_date: settle,
            quote: QuoteInput::Yield(0.0795),
            compounding: Compounding::Periodic,
        },
    ];

    let auction_bids = vec![
        DemandBid {
            bidder_id: "INST-MF-ALPHA".into(),
            limit_clean_price_pct: 100.85,
            quantity: 120_000_000.0,
        },
        DemandBid {
            bidder_id: "INST-INS-BETA".into(),
            limit_clean_price_pct: 100.40,
            quantity: 180_000_000.0,
        },
        DemandBid {
            bidder_id: "BANK-TREASURY-GAMMA".into(),
            limit_clean_price_pct: 99.95,
            quantity: 250_000_000.0,
        },
        DemandBid {
            bidder_id: "PENSION-DELTA".into(),
            limit_clean_price_pct: 99.95,
            quantity: 150_000_000.0,
        },
        DemandBid {
            bidder_id: "HF-CREDIT-EPSILON".into(),
            limit_clean_price_pct: 99.20,
            quantity: 300_000_000.0,
        },
    ];

    Ok(EvaluationInput {
        settlement_date: settle,
        benchmark_curve: curve,
        jobs,
        auction_bids,
        auction_target_supply: Some(500_000_000.0),
    })
}

/// Runs the complete evaluation suite: pricing, elasticity clearing, invariant verification, and benchmark.
pub fn run_end_to_end_evaluation(
    input_path: Option<&Path>,
    benchmark_size: usize,
) -> Result<EvaluationReport> {
    let input = match input_path {
        Some(p) => {
            let raw = fs::read_to_string(p)
                .map_err(|e| PricingError::Serialization(format!("failed reading {p:?}: {e}")))?;
            let mut parsed: EvaluationInput = serde_json::from_str(&raw)
                .map_err(|e| PricingError::Serialization(format!("invalid input JSON: {e}")))?;
            parsed.benchmark_curve.recompute_slopes();
            parsed
        }
        None => default_evaluation_input()?,
    };

    // 1. Price all portfolio evaluation jobs
    let mut sample_outputs = Vec::with_capacity(input.jobs.len());
    for job in &input.jobs {
        let out = crate::batch::execute_job(job, Some(&input.benchmark_curve))?;
        sample_outputs.push(out);
    }

    // 2. Callable OAS Lattice valuation on the callable corporate bond
    let callable_oas = if let Some((call_job, call_out)) = input
        .jobs
        .iter()
        .zip(sample_outputs.iter())
        .find(|(j, _)| !j.bond.embedded_options.is_empty())
    {
        Some(compute_oas_analytics(
            &call_job.bond,
            call_job.settlement_date,
            call_out.clean_price,
            &input.benchmark_curve,
            LatticeConfig::default(),
        )?)
    } else {
        None
    };

    // 3. Portfolio Risk Aggregation, Stress Scenarios, and DV01-Neutral Hedge
    let positions: Vec<PortfolioPosition> = input
        .jobs
        .iter()
        .enumerate()
        .map(|(idx, job)| PortfolioPosition {
            job: job.clone(),
            units: if idx == 2 { 10.0 } else { 1_000.0 },
        })
        .collect();
    let portfolio_summary = analyze_portfolio(&positions, Some(&input.benchmark_curve))?;
    let scenarios = standard_stress_scenarios();
    let stress_scenarios = run_stress_tests(&positions, &input.benchmark_curve, &scenarios)?;
    let factor_var_report =
        compute_qmc_factor_var(&positions, &input.benchmark_curve, FactorVarConfig::default())?;
    let hedge_recommendation = compute_dv01_hedge(
        &portfolio_summary,
        &input.jobs[0].bond,
        sample_outputs[0].ytm,
        Some(&input.benchmark_curve),
    )?;

    // 3b. Reduced-Form Credit Survival Curve & Default-Risky Valuation + Curve Calibration
    let survival_curve = SurvivalCurve::from_credit_spreads_bps(
        input.settlement_date,
        &[(1.0, 120.0), (3.0, 165.0), (5.0, 210.0), (10.0, 245.0)],
        0.40,
    )?;
    let credit_risk_analysis = price_credit_risky_bond(
        &input.jobs[2].bond,
        input.settlement_date,
        &input.benchmark_curve,
        &survival_curve,
    )?;
    let nss_fit = calibrate_nelson_siegel(input.settlement_date, &input.benchmark_curve.points)?;
    input.benchmark_curve.validate_no_arbitrage(30.0)?;
    nss_fit.curve.validate_no_arbitrage(30.0)?;
    let curve_calibration_rmse_bps = nss_fit.rmse_bps;

    // 4. Dutch auction clearing + OLS elasticity calibration + block execution slippage
    let primary_bond = &input.jobs[0].bond;
    let target_supply = input.auction_target_supply.unwrap_or(500_000_000.0);
    let bids = if input.auction_bids.is_empty() {
        default_evaluation_input()?.auction_bids
    } else {
        input.auction_bids.clone()
    };
    let elasticity_ols = calibrate_isoelastic_ols(&bids)?;
    let block_execution = simulate_block_execution(bids.clone(), 450_000_000.0)?;
    let auction_clearing = clear_dutch_auction(
        primary_bond,
        input.settlement_date,
        target_supply,
        bids,
        Compounding::Periodic,
        Some(&input.benchmark_curve),
    )?;

    let elasticity_model = DemandModel::YieldExponential {
        anchor_yield: auction_clearing.clearing_ytm,
        anchor_quantity: target_supply,
        yield_semi_elasticity: 145.0, // 14.5% demand change per 10 bps
    };
    let elasticity_curve_metrics = elasticity_model.analyze_bond_at_yield(
        primary_bond,
        input.settlement_date,
        auction_clearing.clearing_ytm,
        Compounding::Periodic,
        Some(&input.benchmark_curve),
    )?;

    // 5. High-throughput scaling benchmark & Pre-compiled CachedPricingBook
    let mut bench_jobs = Vec::with_capacity(benchmark_size);
    for idx in 0..benchmark_size {
        let mut job = input.jobs[idx % input.jobs.len()].clone();
        job.bond.id = format!("{}-B{idx:05}", job.bond.id);
        let shift = ((idx % 100) as f64 - 50.0) * 1e-4;
        job.quote = QuoteInput::Yield((0.072 + shift).max(0.005));
        bench_jobs.push(job);
    }
    let benchmark = run_latency_benchmark(&bench_jobs, Some(&input.benchmark_curve))?;

    let cached_book = CachedPricingBook::compile(&bench_jobs, Some(&input.benchmark_curve))?;
    let mut tick_buf: Vec<FastTickQuote> = Vec::with_capacity(bench_jobs.len());
    let tick_reps = 20usize;
    let t_cache = Instant::now();
    for r in 0..tick_reps {
        let shock = ((r as f64) - 10.0) * 1e-4;
        cached_book.reprice_yield_shock(shock, &mut tick_buf);
    }
    let cache_elapsed = t_cache.elapsed().as_secs_f64();
    let cached_book_throughput_per_sec =
        ((bench_jobs.len() * tick_reps) as f64) / cache_elapsed.max(1e-9);

    // 6. Empirical invariant audit across portfolio, OAS, hedge, elasticity, and cached book
    let mut invariants = verify_portfolio_invariants(
        &input,
        &sample_outputs,
        &auction_clearing,
        &elasticity_curve_metrics,
    )?;

    if let Some(ref oas) = callable_oas {
        invariants.push(InvariantCheckResult {
            name: "KWF Binomial Lattice Calibration & Option Value Bound".into(),
            passed: oas.max_calibration_error < 1e-10
                && oas.option_free_dirty_price + 1e-6 >= oas.market_dirty_price,
            max_observed_residual: oas.max_calibration_error,
            detail: format!(
                "OAS={:.2}bps, OptionVal={:.4}, EffDur={:.3}",
                oas.oas_bps, oas.embedded_option_value, oas.effective_duration
            ),
        });
    }

    invariants.push(InvariantCheckResult {
        name: "DV01-Neutral Benchmark Hedge Cancellation".into(),
        passed: hedge_recommendation.post_hedge_net_dv01.abs() < 1e-9,
        max_observed_residual: hedge_recommendation.post_hedge_net_dv01.abs(),
        detail: format!(
            "PortfolioDV01={:.2}, HedgeUnits={:.2}",
            hedge_recommendation.portfolio_dv01, hedge_recommendation.hedge_units_required
        ),
    });

    // CachedPricingBook zero-shock parity vs full reference pipeline
    cached_book.reprice_yield_shock(0.0, &mut tick_buf);
    let sample_ref = crate::batch::price_batch_parallel(&bench_jobs[..bench_jobs.len().min(200)], Some(&input.benchmark_curve))?;
    let mut max_cache_diff = 0.0f64;
    for (a, b) in sample_ref.outputs.iter().zip(tick_buf.iter()) {
        max_cache_diff = max_cache_diff.max((a.dirty_price - b.dirty_price).abs());
    }
    invariants.push(InvariantCheckResult {
        name: "CachedPricingBook Streaming Tick Bit-Parity".into(),
        passed: max_cache_diff < 1e-10,
        max_observed_residual: max_cache_diff,
        detail: "Pre-compiled SoA book matches full Decimal+Halley pipeline".into(),
    });

    invariants.push(InvariantCheckResult {
        name: "Reduced-Form Credit Risk & Survival Monotonicity".into(),
        passed: credit_risk_analysis.credit_loss_adjustment > 0.0
            && credit_risk_analysis.credit_risky_dirty_price < credit_risk_analysis.risk_free_dirty_price
            && credit_risk_analysis.cs01_position > 0.0,
        max_observed_residual: curve_calibration_rmse_bps,
        detail: format!(
            "PD={:.2}%, CS01={:.2}, CurveFitRMSE={:.3e}bps",
            credit_risk_analysis.cumulative_pd_to_maturity * 100.0,
            credit_risk_analysis.cs01_position,
            curve_calibration_rmse_bps
        ),
    });

    invariants.push(InvariantCheckResult {
        name: "QMC 3-Factor VaR & CVaR Sub-Additivity/Coherence".into(),
        passed: factor_var_report.cvar_99 >= factor_var_report.var_99
            && factor_var_report.var_99 >= factor_var_report.var_95
            && factor_var_report.var_95 > 0.0,
        max_observed_residual: 0.0,
        detail: format!(
            "VaR95={:.0}, VaR99={:.0}, CVaR99={:.0}",
            factor_var_report.var_95, factor_var_report.var_99, factor_var_report.cvar_99
        ),
    });

    let all_invariants_passed = invariants.iter().all(|c| c.passed);

    Ok(EvaluationReport {
        settlement_date: input.settlement_date,
        sample_instruments_priced: sample_outputs,
        callable_oas,
        credit_risk_analysis,
        portfolio_summary,
        stress_scenarios,
        factor_var_report,
        hedge_recommendation,
        curve_calibration_rmse_bps,
        auction_clearing,
        elasticity_curve_metrics,
        elasticity_ols,
        block_execution,
        cached_book_throughput_per_sec,
        invariants,
        benchmark,
        all_invariants_passed,
    })
}

fn verify_portfolio_invariants(
    input: &EvaluationInput,
    outputs: &[PricingOutput],
    auction: &AuctionClearingResult,
    elasticity: &ElasticityMetrics,
) -> Result<Vec<InvariantCheckResult>> {
    let mut checks = Vec::new();

    // Invariant 1: Exact Clean + Accrued = Dirty reconciliation
    let mut max_reconcile_err = Decimal::ZERO;
    for out in outputs {
        let err = (out.dirty_price_decimal - (out.clean_price_decimal + out.accrued_interest_decimal)).abs();
        if err > max_reconcile_err {
            max_reconcile_err = err;
        }
    }
    checks.push(InvariantCheckResult {
        name: "Exact Clean + Accrued == Dirty Reconciliation".into(),
        passed: max_reconcile_err == Decimal::ZERO,
        max_observed_residual: max_reconcile_err.to_f64().unwrap_or(0.0),
        detail: "128-bit Decimal parity across all evaluated instruments".into(),
    });

    // Invariant 2: Price -> YTM -> Price Round-Trip Inversion Parity
    let mut max_roundtrip_err = 0.0f64;
    for (job, out) in input.jobs.iter().zip(outputs.iter()) {
        let repriced = price_from_yield(
            &job.bond,
            job.settlement_date,
            out.ytm,
            job.compounding,
            Some(&input.benchmark_curve),
        )?;
        let err = (repriced.clean_price - out.clean_price).abs() / out.clean_price.max(1.0);
        max_roundtrip_err = max_roundtrip_err.max(err);
    }
    checks.push(InvariantCheckResult {
        name: "Price <-> YTM Round-Trip Inversion Parity".into(),
        passed: max_roundtrip_err < 1e-10,
        max_observed_residual: max_roundtrip_err,
        detail: "Relative error across Halley/Brent root-finding round trips (< 1e-10)".into(),
    });

    // Invariant 3: Principal Conservation on Amortizing & Bullet Schedules
    let mut max_principal_err = 0.0f64;
    for job in &input.jobs {
        let sched = generate_schedule(&job.bond, job.settlement_date, Some(&input.benchmark_curve))?;
        let diff = (sched.total_principal_scheduled - job.bond.face_value)
            .abs()
            .to_f64()
            .unwrap_or(1.0);
        max_principal_err = max_principal_err.max(diff);
    }
    checks.push(InvariantCheckResult {
        name: "Cashflow Principal Conservation".into(),
        passed: max_principal_err < 1e-9,
        max_observed_residual: max_principal_err,
        detail: "Sum of scheduled principal repayments equals initial face value".into(),
    });

    // Invariant 4: Monotonicity (dP/dy < 0) & Positive Convexity (d^2P/dy^2 > 0)
    let mut mono_ok = true;
    let mut max_taylor_err = 0.0f64;
    let dy = 0.0005; // +5 bps
    for (job, out) in input.jobs.iter().zip(outputs.iter()) {
        if out.modified_duration <= 0.0 || out.convexity <= 0.0 {
            mono_ok = false;
        }
        let p_up = price_from_yield(
            &job.bond,
            job.settlement_date,
            out.ytm + dy,
            job.compounding,
            Some(&input.benchmark_curve),
        )?;
        if p_up.dirty_price >= out.dirty_price {
            mono_ok = false;
        }
        let approx_dp =
            -out.dirty_price * out.modified_duration * dy + 0.5 * out.dirty_price * out.convexity * dy * dy;
        let actual_dp = p_up.dirty_price - out.dirty_price;
        let rel_err = (actual_dp - approx_dp).abs() / out.dirty_price.max(1.0);
        max_taylor_err = max_taylor_err.max(rel_err);
    }
    checks.push(InvariantCheckResult {
        name: "Price-Yield Monotonicity & 2nd-Order Taylor Bound".into(),
        passed: mono_ok && max_taylor_err < 1e-6,
        max_observed_residual: max_taylor_err,
        detail: "Verified dP/dy < 0, convexity > 0, and O(dy^3) Taylor truncation accuracy".into(),
    });

    // Invariant 5: Z-Spread Curve Consistency
    let mut max_z_err = 0.0f64;
    for (job, out) in input.jobs.iter().zip(outputs.iter()) {
        if let Some(z_bps) = out.z_spread_bps {
            let repriced = price_from_curve(
                &job.bond,
                job.settlement_date,
                &input.benchmark_curve,
                z_bps / 10_000.0,
                job.compounding,
            )?;
            let err = (repriced.dirty_price - out.dirty_price).abs() / out.dirty_price.max(1.0);
            max_z_err = max_z_err.max(err);
        }
    }
    checks.push(InvariantCheckResult {
        name: "Zero-Curve Z-Spread Repricing Parity".into(),
        passed: max_z_err < 1e-9,
        max_observed_residual: max_z_err,
        detail: "Spot-curve + solved Z-spread exactly recovers dirty price".into(),
    });

    // Invariant 6: Duration-Elasticity Identity & Dutch Auction Allocation Conservation
    let alloc_sum: f64 = auction.allocations.iter().map(|a| a.allocated_quantity).sum();
    let expected_alloc = auction.target_supply.min(auction.total_demand);
    let alloc_err = (alloc_sum - expected_alloc).abs();
    let id_err = elasticity.duration_elasticity_identity_residual;
    checks.push(InvariantCheckResult {
        name: "Duration-Elasticity Identity & Auction Allocation Conservation".into(),
        passed: id_err < 1e-10 && alloc_err < 1e-4 && elasticity.price_elasticity < 0.0,
        max_observed_residual: id_err.max(alloc_err),
        detail: format!(
            "epsilon_P={:.4}, eta_y={:.2}, clearing_px={:.4}%",
            elasticity.price_elasticity, elasticity.yield_semi_elasticity, auction.clearing_clean_price_pct
        ),
    });

    // Invariant 7: Par-Bond Exact Identity Check
    let par_bond = BondSpec {
        id: "INV-PAR-CHECK".into(),
        face_value: Decimal::from(1000),
        issue_date: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: NaiveDate::from_ymd_opt(2031, 1, 15).unwrap(),
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(800, 4),
        },
        frequency: Frequency::SemiAnnual,
        day_count: DayCountConvention::ActActICMA,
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
    let par_out = price_from_yield(
        &par_bond,
        NaiveDate::from_ymd_opt(2026, 7, 15).unwrap(),
        0.08,
        Compounding::Periodic,
        None,
    )?;
    let par_err = (par_out.clean_price - 1000.0).abs() + par_out.accrued_interest.abs();
    checks.push(InvariantCheckResult {
        name: "Coupon-Date Par Bond Identity (Coupon == YTM => Price == Face)".into(),
        passed: par_err < 1e-9,
        max_observed_residual: par_err,
        detail: "Verifies exact par pricing and zero accrued interest on coupon reset date".into(),
    });

    // Invariant 8: Key Rate Duration Partition-of-Unity Sum vs Parallel Discount-Curve Duration
    let mut max_krd_err = 0.0f64;
    for (job, out) in input.jobs.iter().zip(outputs.iter()) {
        if !out.key_rate_durations.is_empty() {
            let krd_sum: f64 = out.key_rate_durations.iter().map(|k| k.duration).sum();
            let sched = generate_schedule(&job.bond, job.settlement_date, Some(&input.benchmark_curve))?;
            let nodes = crate::schedule::to_discount_nodes(&job.bond, &sched, job.settlement_date, None, None)?;
            let bump = 1e-4;
            let z = out.z_spread_bps.unwrap_or(0.0) / 10_000.0;
            let c_up = input.benchmark_curve.bumped_tent(None, 0.0, 0.0, bump);
            let c_dn = input.benchmark_curve.bumped_tent(None, 0.0, 0.0, -bump);
            let pv_up: f64 = nodes
                .iter()
                .map(|n| n.amount * c_up.discount_factor(n.time_years) * (-z * n.time_years).exp())
                .sum();
            let pv_dn: f64 = nodes
                .iter()
                .map(|n| n.amount * c_dn.discount_factor(n.time_years) * (-z * n.time_years).exp())
                .sum();
            let eff_dur = (pv_dn - pv_up) / (2.0 * bump * out.dirty_price);
            let diff = (krd_sum - eff_dur).abs();
            max_krd_err = max_krd_err.max(diff);
        }
    }
    checks.push(InvariantCheckResult {
        name: "Key Rate Duration Partition-of-Unity (Sum(KRD) == EffDur)".into(),
        passed: max_krd_err < 1e-3,
        max_observed_residual: max_krd_err,
        detail: "Sum of bucketed KRDs matches parallel discount-curve effective duration".into(),
    });

    // Suppress unused import warning on CurveInterpolation if not referenced directly
    let _ = CurveInterpolation::LogLinearDiscount;

    Ok(checks)
}

/// Helper to run `analytics_from_clean_price` cleanly from CLI or tests.
pub fn run_quick_price_check(bond: &BondSpec, settle: NaiveDate, clean_price: f64) -> Result<PricingOutput> {
    analytics_from_clean_price(bond, settle, clean_price, Compounding::Periodic, None)
}
