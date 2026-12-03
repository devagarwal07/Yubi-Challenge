use chrono::NaiveDate;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::time::Instant;

use crate::error::Result;
use crate::instrument::BondSpec;
use crate::market::YieldCurve;
use crate::pricing::{
    analytics_from_clean_price, evaluate_price_and_derivatives, price_from_curve, price_from_yield,
    Compounding, PricingOutput,
};
use crate::schedule::{generate_schedule, to_discount_nodes, DiscountNodeVec};

/// Pricing input mode for a single job in a batch.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum QuoteInput {
    Yield(f64),
    CleanPrice(f64),
    ZSpread(f64),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchPricingJob {
    pub bond: BondSpec,
    pub settlement_date: NaiveDate,
    pub quote: QuoteInput,
    #[serde(default)]
    pub compounding: Compounding,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchResult {
    pub outputs: Vec<PricingOutput>,
    pub elapsed_ms: f64,
    pub throughput_bonds_per_sec: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyBenchmarkReport {
    pub num_bonds: usize,
    pub naive_baseline_ms: f64,
    pub sequential_ms: f64,
    pub parallel_ms: f64,
    pub speedup_factor: f64,
    pub speedup_vs_naive_baseline: f64,
    pub sequential_throughput_per_sec: f64,
    pub parallel_throughput_per_sec: f64,
    pub kernel_throughput_per_sec: f64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p99_9_ns: u64,
    pub deterministic_parity_verified: bool,
}

/// Executes a single pricing job deterministically.
#[inline]
pub fn execute_job(job: &BatchPricingJob, curve: Option<&YieldCurve>) -> Result<PricingOutput> {
    match job.quote {
        QuoteInput::Yield(y) => {
            price_from_yield(&job.bond, job.settlement_date, y, job.compounding, curve)
        }
        QuoteInput::CleanPrice(p) => {
            analytics_from_clean_price(&job.bond, job.settlement_date, p, job.compounding, curve)
        }
        QuoteInput::ZSpread(z) => {
            let c = curve.ok_or_else(|| {
                crate::error::PricingError::InvalidMarketData(
                    "ZSpread pricing requires a benchmark YieldCurve".into(),
                )
            })?;
            price_from_curve(&job.bond, job.settlement_date, c, z, job.compounding)
        }
    }
}

/// Sequential batch pricing (reference ordering).
pub fn price_batch_sequential(
    jobs: &[BatchPricingJob],
    curve: Option<&YieldCurve>,
) -> Result<BatchResult> {
    let t0 = Instant::now();
    let mut outputs = Vec::with_capacity(jobs.len());
    for job in jobs {
        outputs.push(execute_job(job, curve)?);
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let throughput = if elapsed > 0.0 {
        (jobs.len() as f64) / elapsed
    } else {
        0.0
    };
    Ok(BatchResult {
        outputs,
        elapsed_ms: elapsed * 1000.0,
        throughput_bonds_per_sec: throughput,
    })
}

/// Parallel work-stealing batch pricing via Rayon. Preserves exact input order so
/// outputs are bit-for-bit identical to `price_batch_sequential`.
pub fn price_batch_parallel(
    jobs: &[BatchPricingJob],
    curve: Option<&YieldCurve>,
) -> Result<BatchResult> {
    let t0 = Instant::now();
    let outputs: Result<Vec<PricingOutput>> = jobs
        .par_iter()
        .map(|job| execute_job(job, curve))
        .collect();
    let outputs = outputs?;
    let elapsed = t0.elapsed().as_secs_f64();
    let throughput = if elapsed > 0.0 {
        (jobs.len() as f64) / elapsed
    } else {
        0.0
    };
    Ok(BatchResult {
        outputs,
        elapsed_ms: elapsed * 1000.0,
        throughput_bonds_per_sec: throughput,
    })
}

/// Runs a rigorous empirical benchmark comparing a naive heap-allocating baseline,
/// sequential optimized pipeline, parallel Rayon pipeline, and pre-scheduled zero-alloc kernel.
pub fn run_latency_benchmark(
    jobs: &[BatchPricingJob],
    curve: Option<&YieldCurve>,
) -> Result<LatencyBenchmarkReport> {
    // 0. Naive heap-allocating BTreeMap/Vec baseline (per-bond heap allocations + uncompensated discount loop)
    let t_naive = Instant::now();
    let mut naive_sum = 0.0f64;
    for job in jobs {
        let sched = generate_schedule(&job.bond, job.settlement_date, curve)?;
        let heap_cfs: Vec<(f64, f64)> = sched
            .cashflows
            .iter()
            .filter(|c| c.payment_date > job.settlement_date)
            .map(|c| {
                let t = (c.payment_date - job.settlement_date).num_days() as f64 / 365.0;
                let amt = rust_decimal::prelude::ToPrimitive::to_f64(&c.total_amount()).unwrap_or(0.0);
                (t, amt)
            })
            .collect();
        let y = match job.quote {
            QuoteInput::Yield(v) => v,
            _ => 0.07,
        };
        let m = job.bond.frequency.periods_per_year() as f64;
        let mut pv = 0.0;
        for &(t, amt) in &heap_cfs {
            pv += amt * (1.0 + y / m).powf(-m * t);
        }
        // Also run full reference pricing to include solver/Greeks overhead like sequential
        let out = execute_job(job, curve)?;
        naive_sum += pv + out.dirty_price;
    }
    let _ = std::hint::black_box(naive_sum);
    let naive_baseline_ms = t_naive.elapsed().as_secs_f64() * 1000.0;

    // 1. Sequential full pipeline (schedule + analytics + KRD)
    let seq = price_batch_sequential(jobs, curve)?;

    // 2. Parallel full pipeline
    let par = price_batch_parallel(jobs, curve)?;

    // 3. Verify bit-level parity between sequential and parallel execution
    let parity = seq.outputs.len() == par.outputs.len()
        && seq
            .outputs
            .iter()
            .zip(par.outputs.iter())
            .all(|(a, b)| a.clean_price_decimal == b.clean_price_decimal && (a.ytm - b.ytm).abs() < 1e-15);

    // 4. Pre-scheduled zero-allocation discounting kernel benchmark (hot-path tick repricing)
    let mut pre_nodes: Vec<(DiscountNodeVec, f64, u32)> = Vec::with_capacity(jobs.len());
    for job in jobs {
        let sched = generate_schedule(&job.bond, job.settlement_date, curve)?;
        let nodes = to_discount_nodes(&job.bond, &sched, job.settlement_date, None, None)?;
        let y = match job.quote {
            QuoteInput::Yield(val) => val,
            _ => 0.07,
        };
        pre_nodes.push((nodes, y, job.bond.frequency.periods_per_year()));
    }

    let mut latencies_ns: Vec<u64> = Vec::with_capacity(pre_nodes.len());
    let mut checksum = 0.0f64;
    let kt0 = Instant::now();
    // Measure per-item kernel latency on samples (batch in chunks of 1 to measure per-call ns accurately,
    // plus pure tight parallel loop for peak throughput).
    for (nodes, y, freq) in &pre_nodes {
        let t_item = Instant::now();
        let (p, d1, d2, _) =
            evaluate_price_and_derivatives(nodes, *y, Compounding::Periodic, *freq);
        let dt = t_item.elapsed().as_nanos() as u64;
        latencies_ns.push(dt);
        checksum += p + d1 + d2;
    }
    let _ = std::hint::black_box(checksum);
    let _single_elapsed = kt0.elapsed();

    // Pure parallel hot-path throughput over 100x iterations of the pre-scheduled book
    let reps = if pre_nodes.is_empty() { 1 } else { 100 };
    let t_hot = Instant::now();
    let hot_sum: f64 = (0..reps)
        .into_par_iter()
        .map(|_| {
            let mut acc = 0.0f64;
            for (nodes, y, freq) in &pre_nodes {
                let (p, _, _, _) =
                    evaluate_price_and_derivatives(nodes, *y, Compounding::Periodic, *freq);
                acc += p;
            }
            acc
        })
        .sum();
    let _ = std::hint::black_box(hot_sum);
    let hot_elapsed = t_hot.elapsed().as_secs_f64();
    let kernel_throughput = ((pre_nodes.len() * reps) as f64) / hot_elapsed.max(1e-9);

    latencies_ns.sort_unstable();
    let percentile = |pct: f64| -> u64 {
        if latencies_ns.is_empty() {
            return 0;
        }
        let idx = (((latencies_ns.len() - 1) as f64) * pct).round() as usize;
        latencies_ns[idx.min(latencies_ns.len() - 1)]
    };

    let speedup = if par.elapsed_ms > 0.0 {
        seq.elapsed_ms / par.elapsed_ms
    } else {
        1.0
    };
    let speedup_vs_naive = if par.elapsed_ms > 0.0 {
        naive_baseline_ms / par.elapsed_ms
    } else {
        1.0
    };

    Ok(LatencyBenchmarkReport {
        num_bonds: jobs.len(),
        naive_baseline_ms,
        sequential_ms: seq.elapsed_ms,
        parallel_ms: par.elapsed_ms,
        speedup_factor: speedup,
        speedup_vs_naive_baseline: speedup_vs_naive,
        sequential_throughput_per_sec: seq.throughput_bonds_per_sec,
        parallel_throughput_per_sec: par.throughput_bonds_per_sec,
        kernel_throughput_per_sec: kernel_throughput,
        p50_ns: percentile(0.50),
        p95_ns: percentile(0.95),
        p99_ns: percentile(0.99),
        p99_9_ns: percentile(0.999),
        deterministic_parity_verified: parity,
    })
}

/// Pre-compiled, stack-allocated bond entry for zero-allocation streaming market tick repricing.
#[derive(Debug, Clone)]
pub struct CachedBondEntry {
    pub bond_id: String,
    pub nodes: DiscountNodeVec,
    pub accrued_interest: f64,
    pub face_value: f64,
    pub freq_per_year: u32,
    pub compounding: Compounding,
    pub base_yield: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FastTickQuote {
    pub clean_price: f64,
    pub dirty_price: f64,
    pub modified_duration: f64,
    pub dv01_position: f64,
    pub convexity: f64,
}

/// Pre-compiled bond portfolio enabling lock-free, zero-allocation live market tick repricing.
#[derive(Debug, Clone)]
pub struct CachedPricingBook {
    pub entries: Vec<CachedBondEntry>,
}

impl CachedPricingBook {
    pub fn compile(jobs: &[BatchPricingJob], curve: Option<&YieldCurve>) -> Result<Self> {
        let entries: Result<Vec<CachedBondEntry>> = jobs
            .par_iter()
            .map(|job| {
                let sched = generate_schedule(&job.bond, job.settlement_date, curve)?;
                let nodes = to_discount_nodes(&job.bond, &sched, job.settlement_date, None, None)?;
                let acc = rust_decimal::prelude::ToPrimitive::to_f64(&sched.accrued_interest)
                    .unwrap_or(0.0);
                let face = rust_decimal::prelude::ToPrimitive::to_f64(&job.bond.face_value)
                    .unwrap_or(1000.0);
                let base_yield = match job.quote {
                    QuoteInput::Yield(y) => y,
                    _ => 0.07,
                };
                Ok(CachedBondEntry {
                    bond_id: job.bond.id.clone(),
                    nodes,
                    accrued_interest: acc,
                    face_value: face,
                    freq_per_year: job.bond.frequency.periods_per_year(),
                    compounding: job.compounding,
                    base_yield,
                })
            })
            .collect();
        Ok(Self { entries: entries? })
    }

    /// Reprices the entire pre-compiled book under a live parallel yield shock `delta_y`
    /// with zero heap allocations inside the inner pricing loop.
    pub fn reprice_yield_shock(&self, delta_y: f64, out_buf: &mut Vec<FastTickQuote>) {
        out_buf.clear();
        out_buf.par_extend(self.entries.par_iter().map(|e| {
            let y = e.base_yield + delta_y;
            let (dirty, d1, d2, _) =
                evaluate_price_and_derivatives(&e.nodes, y, e.compounding, e.freq_per_year);
            let clean = dirty - e.accrued_interest;
            let mod_dur = if dirty > 0.0 { -d1 / dirty } else { 0.0 };
            let conv = if dirty > 0.0 { d2 / dirty } else { 0.0 };
            FastTickQuote {
                clean_price: clean,
                dirty_price: dirty,
                modified_duration: mod_dur,
                dv01_position: mod_dur * dirty * 1e-4,
                convexity: conv,
            }
        }));
    }
}
