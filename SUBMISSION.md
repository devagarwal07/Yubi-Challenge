**Submission Header:** Problem 1 – High-Precision Bond Pricing Engine
**Candidate Name:** Dev Ravindra Kumar Agarwal
**Institution & Roll Identifier:** VIT Chennai | 23BCE1727
**GitHub Repository Link:** https://github.com/devagarwal07/Yubi-Challenge
**Target Commit Hash:** `99e83257c476f150be8271179272f7eaf11299b1` (codebase & tests; see `HEAD` for docs freeze)

## 1. Problem Definition
Institutional debt marketplaces like Yubi price heterogeneous fixed-income securities—G-Secs, corporate NCDs, amortizing infrastructure bonds, step-up notes, FRNs, inflation-linked bonds, callables, and zero-coupon bonds—under strict legal conventions. Naive IEEE-754 float engines suffer from decimal rounding drift, non-deterministic parallel reductions, missing dual-curve/credit/optionality modeling, and omit how yield moves drive institutional order-book demand. We architect a deterministic, high-throughput engine unifying term-sheet math, curve calibration, lattice OAS, reduced-form credit risk, QMC VaR, and demand elasticity.

## 2. Solution Approach with Use Case
1. Users submit JSON term sheets (`BondSpec`), portfolios, or out-of-sample CSV/NDJSON streams via CLI (`evaluate`, `csv`, `ndjson`, `price`, `batch`, `serve`), HTTP API, or the browser Workbench (`GET /`).
2. The engine validates invariants (positive notional, ordered dates, unit amortization sum), adjusts dates via `IndiaFIMMDA` / `SifmaUS` calendars, and generates exact schedules.
3. It outputs Clean/Dirty prices, Accrued Interest (including ex-dividend negative accrual), YTM/YTC/YTP/YTW, Duration, DV01, Convexity, WAL, Z/G/ASW spreads, KRDs, OAS, and Credit CVA/CS01.
4. Portfolio desks run curve scenarios, Halton QMC Factor VaR/CVaR, and DV01-neutral hedges; issuers clear Dutch auctions, fit OLS demand curves, and measure block slippage.

**Trade-off:** Pairing 128-bit `rust_decimal` accounting for schedules with a stack-allocated `f64` Neumaier discounting kernel delivers exact decimal parity alongside sub-microsecond throughput.

## 3. User Interface Design
- **Interactive Workbench (`GET /`, `ui.rs`)**: Zero-dependency HTML5/SVG console plotting live Price–Yield convexity curves, cashflow schedules, auction demand curves, OAS/credit/QMC VaR cards, and invariant tables.
- **CLI & HTTP API**: `/health`, `/v1/sample`, `/v1/price`, `/v1/batch`, `/v1/schedule`, `/v1/elasticity/clear`, `/v1/oas`, `/v1/portfolio`, `/v1/credit`.

## 4. System Architecture & Technical Approach
- **Calendars & Day-Count (`calendar.rs`, `daycount.rs`)**: Exact rational fractions (`ExactFraction`) for `Act360`, `Act365Fixed`, `ActActISDA`, `ActActICMA` (Rule 251 stub walk), `Thirty360US`, `ThirtyE360`, and `ThirtyE360ISDA`, plus `BTreeSet` calendars with `ModifiedFollowing` and EOM preservation.
- **Zero-Heap Schedules & Cached Book (`schedule.rs`, `batch.rs`, `ingest.rs`)**: `SmallVec<[CashFlow; 64]>`, streaming CSV/NDJSON ingestion, and `CachedPricingBook` pre-compiling schedules for zero-allocation tick repricing.
- **Dual-Curve, Solvers, OAS & Credit (`market.rs`, `pricing.rs`, `oas.rs`, `credit.rs`)**: Log-Linear DF, PCHIP, Nelson-Siegel (Golden-Section + 3×3 OLS), 6-param NSS, par bootstrap, no-arbitrage validator, dual-curve OIS/MIBOR FRN telescoping, and Par-Par ASW spread. `solve_yield` pairs analytical $(P,P',P'')$ Halley iteration with Brent fallback; `oas.rs` calibrates a KWF tree via Arrow-Debreu induction; `credit.rs` bootstraps hazard curves for CVA, CS01, and JTD.
- **Elasticity, Stress & QMC VaR (`elasticity.rs`, `portfolio.rs`)**: `Isoelastic`, `YieldExponential`, `LogisticYield`, OLS calibration, Dutch auction clearing, DV01 hedging, and 1,000-path Halton (2,3,5) 3-factor VaR/CVaR, enforcing:
  $$\varepsilon_P = \frac{dQ/Q}{dP/P} = -\frac{\eta_y}{D_{\text{mod}} \cdot (P_{\text{dirty}}/P_{\text{clean}})}$$

## 5. Invariants, Concurrency & Edge Conditions
- **13 Verified Invariants & Differential Oracles**: Clean+Accrued=Dirty (`0.000e0`); Price↔YTM parity (`< 1e-10`); closed-form annuity oracle; FRN zero-spread telescoping par theorem; principal conservation; monotonicity & Taylor bound; Z-spread/ASW recovery; KRD partition-of-unity; Duration-Elasticity & auction conservation; KWF calibration (`< 1e-10`); DV01 hedge cancellation; `CachedPricingBook` bit-parity; credit/QMC VaR coherence; sequential-vs-parallel Rayon determinism.
- **31/31 Tests Pass (+ GitHub CI)**: Leap-year EOM, stubs, ex-dividend negative accrual, FRN caps/floors, CPI deflation floors, WAL, CSV/NDJSON streams, `proptest` fuzzing, and 8-thread concurrent HTTP tests.

## 6. Empirical Benchmarks & Performance Metrics
Windows x86_64 (`rustc 1.94.0 --release --locked`, `10,000` heterogeneous bonds + Nelson-Siegel curve):
- **Naive Heap Baseline**: **216.88 ms** | **Sequential Optimized**: **166.91 ms** (**59,912 bonds/sec**).
- **Parallel Rayon Pipeline**: **36.43 ms** (**274,487 bonds/sec**, **4.58x** vs seq, **5.95x** vs naive, bit-identical).
- **CachedBook Live Tick**: **40,823,825 bonds/sec**; **Zero-Alloc Kernel**: **56,076,758 bonds/sec** (**p50=300 ns**, **p95=400 ns**, **p99=500 ns**, **p99.9=600 ns**).
- **Residuals**: Clean/Dirty `0.000e0`, YTM `3.643e-15`, Curve fit `1.591e-10 bps`, OAS `3.586e-14`, Parallel +100bp Taylor `$105.95` on `$4.72M` MV.

## 7. Trade-Off Analysis & Scalability Limits
- **Trade-offs**: `SmallVec<[CashFlow; 64]>` avoids heap churn at ~4 KB stack cost; synchronous `tiny_http` trades async C10K multiplexing for zero-bloat deterministic builds.
- **10x Bottleneck & Fix**: Rebuilding `Decimal` schedules per tick caps uncached throughput; `CachedPricingBook` mitigates this (680x faster). At 100k+ streaming ISINs, shard `CachedPricingBook` across lock-free ring-buffered workers with AVX2 SoA discount vectorization.

## 8. AI Assistance Audit Log (Mandatory)
- **Tools Used**: Google Antigravity coding assistant for scaffolding, test generation, and verification.
- **Diagnosed Flaw & Fix**: During portfolio stress testing, parallel `+100bp` Taylor attribution initially showed a `$19,522` residual on a `$4.71M` book. Diagnosis revealed `run_stress_tests` paired full curve repricing—which re-projects FRN floating coupons—against static fixed-coupon `portfolio_modified_duration`. Computing true effective curve duration/convexity via `+-1bp` curve shocks in `portfolio.rs` cut the `+100bp` Taylor residual to `$105.95` (`0.002%` of MV).
