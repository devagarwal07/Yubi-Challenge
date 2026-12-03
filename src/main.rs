use clap::{Parser, Subcommand};
use serde::Deserialize;
use std::fs;
use std::io::{self, BufReader};
use std::path::PathBuf;
use std::process;

use yubi_bond_engine::batch::{execute_job, price_batch_parallel, BatchPricingJob};
use yubi_bond_engine::evaluate::{default_evaluation_input, run_end_to_end_evaluation};
use yubi_bond_engine::ingest::{price_csv_stream, price_ndjson_stream};
use yubi_bond_engine::market::YieldCurve;
use yubi_bond_engine::server::run_http_server;

#[derive(Parser, Debug)]
#[command(
    name = "yubi-bond-engine",
    version,
    about = "Deterministic, high-throughput bond pricing, risk analytics, and demand-elasticity engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run full end-to-end evaluation: sample portfolio pricing, Dutch auction elasticity, invariant proof, and latency benchmarks.
    Evaluate {
        /// Optional path to custom EvaluationInput JSON file.
        #[arg(long)]
        input: Option<PathBuf>,
        /// Optional path to write full JSON evaluation report.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Number of bonds to synthesize for the throughput/latency stress benchmark.
        #[arg(long, default_value_t = 10_000)]
        num_bonds: usize,
    },
    /// Export the canonical default EvaluationInput JSON (useful as a schema template).
    DumpSample {
        #[arg(long, default_value = "sample_input.json")]
        output: PathBuf,
    },
    /// Price a single BatchPricingJob JSON file.
    Price {
        #[arg(long)]
        input: PathBuf,
    },
    /// Price a JSON batch of BatchPricingJob items using parallel execution.
    Batch {
        #[arg(long)]
        input: PathBuf,
    },
    /// Stream-price an out-of-sample CSV portfolio file and output CSV analytics.
    Csv {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Stream-price an NDJSON (JSONL) portfolio file.
    Ndjson {
        #[arg(long)]
        input: PathBuf,
    },
    /// Start the HTTP/JSON microservice.
    Serve {
        #[arg(long, default_value = "0.0.0.0:8080")]
        addr: String,
    },
}

#[derive(Deserialize)]
struct SingleJobWrapper {
    job: BatchPricingJob,
    #[serde(default)]
    benchmark_curve: Option<YieldCurve>,
}

#[derive(Deserialize)]
struct BatchJobWrapper {
    jobs: Vec<BatchPricingJob>,
    #[serde(default)]
    benchmark_curve: Option<YieldCurve>,
}

fn main() {
    let cli = Cli::parse();
    let exit_code = match cli.command.unwrap_or(Commands::Evaluate {
        input: None,
        output: None,
        num_bonds: 10_000,
    }) {
        Commands::Evaluate {
            input,
            output,
            num_bonds,
        } => match run_end_to_end_evaluation(input.as_deref(), num_bonds) {
            Ok(report) => {
                println!("=== YUBI HIGH-PRECISION BOND PRICING ENGINE: END-TO-END EVALUATION ===");
                println!("Settlement Date : {}", report.settlement_date);
                println!(
                    "Instruments     : {} evaluated ({} invariants checked)",
                    report.sample_instruments_priced.len(),
                    report.invariants.len()
                );
                println!();
                println!("--- Instrument Valuation & Risk Analytics ---");
                for p in &report.sample_instruments_priced {
                    println!(
                        "  {:<24} | Clean={:>10.4} ({:>7.4}%) | Dirty={:>10.4} | Acc={:>7.4} | YTM={:>6.3}% | YTW={:>6.3}% | ModDur={:>5.3} | DV01/100={:>6.4} | Conv={:>6.2} | Z={:>6}bps",
                        p.bond_id,
                        p.clean_price,
                        p.clean_price_pct,
                        p.dirty_price,
                        p.accrued_interest,
                        p.ytm * 100.0,
                        p.ytw * 100.0,
                        p.modified_duration,
                        p.dv01_per_100,
                        p.convexity,
                        p.z_spread_bps
                            .map(|z| format!("{z:.1}"))
                            .unwrap_or_else(|| "N/A".into())
                    );
                }
                println!();
                if let Some(ref oas) = report.callable_oas {
                    println!("--- Binomial Lattice OAS & Embedded Optionality ---");
                    println!(
                        "  Bond={} | OAS={:.2}bps | Z-Spread={:.2}bps | OptionFree={:.4} | OptionVal={:.4} | EffDur={:.3} | EffConv={:.2} | CalibErr={:.2e}",
                        oas.bond_id,
                        oas.oas_bps,
                        oas.z_spread_bps,
                        oas.option_free_dirty_price,
                        oas.embedded_option_value,
                        oas.effective_duration,
                        oas.effective_convexity,
                        oas.max_calibration_error
                    );
                }
                println!();
                println!("--- Reduced-Form Credit Risk & Nelson-Siegel Curve Fit ---");
                let cr = &report.credit_risk_analysis;
                println!(
                    "  Bond={} | RiskFree={:.2} | Risky={:.2} | CVA={:.2} | CS01={:.2} | JTD={:.2} | PD={:.2}% | CurveFitRMSE={:.3e}bps",
                    cr.bond_id,
                    cr.risk_free_dirty_price,
                    cr.credit_risky_dirty_price,
                    cr.credit_loss_adjustment,
                    cr.cs01_position,
                    cr.jump_to_default_loss,
                    cr.cumulative_pd_to_maturity * 100.0,
                    report.curve_calibration_rmse_bps
                );
                println!();
                println!("--- Portfolio Risk, 3-Factor QMC VaR/CVaR & DV01 Hedge ---");
                let ps = &report.portfolio_summary;
                let hr = &report.hedge_recommendation;
                let vr = &report.factor_var_report;
                println!(
                    "  Positions={} | DirtyMV={:.2} | ModDur={:.3} | Conv={:.2} | TotalDV01={:.2} | HedgeUnits({})= {:.2} (NetDV01={:.2e})",
                    ps.num_positions,
                    ps.total_dirty_market_value,
                    ps.portfolio_modified_duration,
                    ps.portfolio_convexity,
                    ps.total_dv01,
                    hr.hedge_instrument_id,
                    hr.hedge_units_required,
                    hr.post_hedge_net_dv01
                );
                println!(
                    "  Halton QMC ({} paths) | VaR95={:.2} | VaR99={:.2} | CVaR99={:.2} | MaxLoss={:.2}",
                    vr.num_paths, vr.var_95, vr.var_99, vr.cvar_99, vr.max_simulated_loss
                );
                for sc in &report.stress_scenarios {
                    println!(
                        "    Scenario {:<32} | PnL={:>10.2} ({:>+6.2}%) | TaylorResidual={}",
                        sc.scenario_name,
                        sc.actual_pnl,
                        sc.actual_pnl_pct,
                        sc.taylor_attribution_residual
                            .map(|r| format!("{r:.4}"))
                            .unwrap_or_else(|| "N/A".into())
                    );
                }
                println!();
                println!("--- Price Elasticity of Demand, OLS Calibration & Block Execution ---");
                let a = &report.auction_clearing;
                let e = &report.elasticity_curve_metrics;
                let blk = &report.block_execution;
                println!(
                    "  Bond={} | Supply={:.0} | TotalDemand={:.0} | BidToCover={:.2}x | ClearingPx={:.4}% | ClearingYTM={:.4}% | Tail={:.2}bps",
                    a.bond_id,
                    a.target_supply,
                    a.total_demand,
                    a.bid_to_cover,
                    a.clearing_clean_price_pct,
                    a.clearing_ytm * 100.0,
                    a.yield_tail_bps
                );
                println!(
                    "  Point eps_P={:.4} | Semi-Elast eta_y={:.2} | IdentityRes={:.3e} | OLS R^2={:.4} | Block VWAP={:.4}% (Slippage={:.2}bps)",
                    e.price_elasticity,
                    e.yield_semi_elasticity,
                    e.duration_elasticity_identity_residual,
                    report.elasticity_ols.r_squared,
                    blk.vwap_price_pct,
                    blk.slippage_bps
                );
                println!();
                println!("--- Mathematical & Financial Invariant Verification ---");
                for inv in &report.invariants {
                    let tag = if inv.passed { "PASS" } else { "FAIL" };
                    println!(
                        "  [{tag}] {:<62} | max_res={:.3e} | {}",
                        inv.name, inv.max_observed_residual, inv.detail
                    );
                }
                println!();
                println!("--- Throughput & Latency Benchmarks ({} Bonds) ---", report.benchmark.num_bonds);
                let b = &report.benchmark;
                println!(
                    "  Naive Heap Baseline      : {:>8.2} ms",
                    b.naive_baseline_ms
                );
                println!(
                    "  Sequential Full Pipeline : {:>8.2} ms ({:>10.0} bonds/sec)",
                    b.sequential_ms, b.sequential_throughput_per_sec
                );
                println!(
                    "  Parallel Rayon Pipeline  : {:>8.2} ms ({:>10.0} bonds/sec | {:.2}x vs seq, {:.2}x vs naive)",
                    b.parallel_ms, b.parallel_throughput_per_sec, b.speedup_factor, b.speedup_vs_naive_baseline
                );
                println!(
                    "  CachedBook Live Tick     : {:>10.0} bonds/sec",
                    report.cached_book_throughput_per_sec
                );
                println!(
                    "  Hot-Path Kernel (Zero-Alloc): {:>10.0} bonds/sec",
                    b.kernel_throughput_per_sec
                );
                println!(
                    "  Per-Bond Kernel Latency  : p50={} ns | p95={} ns | p99={} ns | p99.9={} ns",
                    b.p50_ns, b.p95_ns, b.p99_ns, b.p99_9_ns
                );
                println!(
                    "  Seq-vs-Par Bit Determinism: {}",
                    if b.deterministic_parity_verified {
                        "VERIFIED"
                    } else {
                        "MISMATCH"
                    }
                );

                if let Some(out_path) = output {
                    match serde_json::to_string_pretty(&report) {
                        Ok(json) => {
                            if let Err(e) = fs::write(&out_path, json) {
                                eprintln!("Failed to write report to {out_path:?}: {e}");
                                return;
                            }
                            println!("\nFull JSON report written to {}", out_path.display());
                        }
                        Err(e) => eprintln!("Serialization error: {e}"),
                    }
                }

                if report.all_invariants_passed && report.benchmark.deterministic_parity_verified {
                    0
                } else {
                    1
                }
            }
            Err(e) => {
                eprintln!("Evaluation failed: {e}");
                1
            }
        },
        Commands::DumpSample { output } => match default_evaluation_input() {
            Ok(sample) => {
                let json = serde_json::to_string_pretty(&sample).unwrap();
                if let Err(e) = fs::write(&output, json) {
                    eprintln!("Failed writing {}: {e}", output.display());
                    1
                } else {
                    println!("Wrote canonical evaluation sample to {}", output.display());
                    0
                }
            }
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        },
        Commands::Price { input } => match fs::read_to_string(&input) {
            Ok(raw) => match serde_json::from_str::<SingleJobWrapper>(&raw) {
                Ok(mut req) => {
                    if let Some(ref mut c) = req.benchmark_curve {
                        c.recompute_slopes();
                    }
                    match execute_job(&req.job, req.benchmark_curve.as_ref()) {
                        Ok(out) => {
                            println!("{}", serde_json::to_string_pretty(&out).unwrap());
                            0
                        }
                        Err(e) => {
                            eprintln!("Pricing error: {e}");
                            1
                        }
                    }
                }
                Err(e) => {
                    eprintln!("JSON parse error: {e}");
                    1
                }
            },
            Err(e) => {
                eprintln!("IO error: {e}");
                1
            }
        },
        Commands::Batch { input } => match fs::read_to_string(&input) {
            Ok(raw) => match serde_json::from_str::<BatchJobWrapper>(&raw) {
                Ok(mut req) => {
                    if let Some(ref mut c) = req.benchmark_curve {
                        c.recompute_slopes();
                    }
                    match price_batch_parallel(&req.jobs, req.benchmark_curve.as_ref()) {
                        Ok(out) => {
                            println!("{}", serde_json::to_string_pretty(&out).unwrap());
                            0
                        }
                        Err(e) => {
                            eprintln!("Batch pricing error: {e}");
                            1
                        }
                    }
                }
                Err(e) => {
                    eprintln!("JSON parse error: {e}");
                    1
                }
            },
            Err(e) => {
                eprintln!("IO error: {e}");
                1
            }
        },
        Commands::Csv { input, output } => match fs::File::open(&input) {
            Ok(f) => {
                let reader = BufReader::new(f);
                let res = match output {
                    Some(out_p) => match fs::File::create(&out_p) {
                        Ok(out_f) => price_csv_stream(reader, out_f, None),
                        Err(e) => {
                            eprintln!("Failed creating output CSV {out_p:?}: {e}");
                            process::exit(1);
                        }
                    },
                    None => price_csv_stream(reader, io::stdout(), None),
                };
                match res {
                    Ok(_) => 0,
                    Err(e) => {
                        eprintln!("CSV pricing error: {e}");
                        1
                    }
                }
            }
            Err(e) => {
                eprintln!("IO error: {e}");
                1
            }
        },
        Commands::Ndjson { input } => match fs::File::open(&input) {
            Ok(f) => match price_ndjson_stream(BufReader::new(f), io::stdout(), None) {
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("NDJSON pricing error: {e}");
                    1
                }
            },
            Err(e) => {
                eprintln!("IO error: {e}");
                1
            }
        },
        Commands::Serve { addr } => match run_http_server(&addr) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Server error: {e}");
                1
            }
        },
    };
    process::exit(exit_code);
}
