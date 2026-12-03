**Submission Header:** Problem 1 – High-Precision Bond Pricing Engine
**Candidate Name:** Dev Ravindra Kumar Agarwal
**Institution & Roll Identifier:** VIT Chennai | 23BCE1727
**GitHub Repository Link:** https://github.com/devagarwal07/Yubi-Challenge
**Target Commit Hash:** `4b39dc5a28ddbe1d7c529cc5882b2ae26a4fc1a2` (codebase & tests; see `HEAD` for docs freeze)

## 1. Problem Definition
Institutional debt marketplaces like Yubi price heterogeneous fixed-income securities—G-Secs, corporate NCDs, amortizing infrastructure bonds, step-up notes, FRNs, inflation-linked bonds, callables, and zero-coupon bonds—under strict legal conventions. Naive IEEE-754 float engines suffer from decimal rounding drift, non-deterministic parallel reductions, missing credit/optionality modeling, and omit how yield moves drive institutional order-book demand. We architect a deterministic, high-throughput engine unifying term-sheet math, curve calibration, lattice OAS, reduced-form credit risk, QMC VaR, and demand elasticity.

## 2. Solution Approach with Use Case
1. Users submit JSON term sheets (`BondSpec`), portfolios, or auction books via CLI (`yubi-bond-engine`), HTTP API, or the built-in browser Workbench (`GET /`).
2. The engine validates invariants (positive notional, ordered dates, unit amortization sum), adjusts dates via `IndiaFIMMDA` / `SifmaUS` calendars, and generates exact schedules.
3. It outputs Clean/Dirty prices, Accrued Interest (including ex-dividend negative accrual), YTM/YTC/YTP/YTW, Duration, DV01, Convexity, WAL, Z/G-spreads, KRDs, OAS, and Credit CVA/CS01.
4. Portfolio desks run curve scenarios, Halton QMC Factor VaR/CVaR, and DV01-neutral hedges; issuers clear Dutch auctions, fit OLS demand curves, and estimate block slippage.

**Trade-off:** Pairing 128-bit `rust_decimal` accounting for schedules with a stack-allocated `f64` Neumaier discounting kernel delivers exact decimal parity alongside sub-microsecond throughput.

## 3. User Interface Design
- **Interactive Workbench (`GET /`, `ui.rs`)**: Zero-dependency HTML5/SVG console plotting live Price–Yield convexity curves, auction demand schedules, OAS metrics, and invariant tables.
- **CLI & HTTP API**: `evaluate`, `dump-sample`, `price`, `batch`, `serve`; endpoints `/health`, `/v1/sample`, `/v1/price`, `/v1/batch`, `/v1/elasticity/clear`, `/v1/oas`, `/v1/portfolio`, `/v1/credit`.

## 4. System Architecture & Technical Approach
- **Calendars & Day-Count (`calendar.rs`, `daycount.rs`)**: Exact rational fractions (`ExactFraction`) for `Act360`, `Act365Fixed`, `ActActISDA`, `ActActICMA` (Rule 251 stub walk), `Thirty360US`, `ThirtyE360`, and `ThirtyE360ISDA`, plus `BTreeSet` calendars with `ModifiedFollowing` and EOM preservation.
- **Zero-Heap Schedules & Cached Book (`schedule.rs`, `batch.rs`)**: `SmallVec<[CashFlow; 64]>` and `CachedPricingBook` pre-compile schedules into contiguous arrays for zero-allocation tick repricing.
- **Curves, Solvers, OAS & Credit (`market.rs`, `pricing.rs`, `oas.rs`, `credit.rs`)**: Log-Linear DF, PCHIP, Nelson-Siegel (Golden-Section + 3×3 OLS fit), 6-param NSS, par bootstrap, and no-arbitrage validator. `solve_yield` pairs analytical $(P,P',P'')$ Halley iteration with Brent fallback. `oas.rs` calibrates a KWF short-rate tree via Arrow-Debreu induction; `credit.rs` bootstraps piecewise hazard curves for CVA, CS01, and Jump-to-Default.
- **Elasticity, Stress & QMC VaR (`elasticity.rs`, `portfolio.rs`)**: `Isoelastic`, `YieldExponential`, `LogisticYield`, OLS calibration, Dutch auction clearing, DV01 hedging, and 1,000-path Halton (bases 2,3,5) 3-factor VaR/CVaR, enforcing:
  $$\varepsilon_P = \frac{dQ/Q}{dP/P} = -\frac{\eta_y}{D_{\text{mod}} \cdot (P_{\text{dirty}}/P_{\text{clean}})}$$

## 5. Invariants, Concurrency & Edge Conditions
- **13 Verified Invariants**: Clean+Accrued=Dirty (`0.000e0`); Price↔YTM parity (`< 1e-10`); principal conservation; monotonicity & Taylor bound; Z-spread recovery; KRD partition-of-unity; Duration-Elasticity & auction conservation; KWF calibration (`< 1e-10`) & `Callable <= OptionFree`; DV01 hedge cancellation; `CachedPricingBook` bit-parity; credit loss/survival monotonicity; QMC `CVaR99 >= VaR99 >= VaR95`; sequential-vs-parallel Rayon determinism.
- **27/27 Tests Pass**: Leap-year Feb-29 EOM, stubs, ex-dividend negative accrual, FRN caps/floors, CPI deflation floors, WAL bounds, `proptest` fuzzing, and 8-thread concurrent HTTP route checks.

## 6. Empirical Benchmarks & Performance Metrics
Windows x86_64 (`rustc 1.94.0 --release --locked`, `10,000` heterogeneous bonds + Nelson-Siegel curve):
- **Sequential Full Pipeline**: **183.17 ms** (**54,594 bonds/sec**).
- **Parallel Rayon Pipeline**: **20.12 ms** (**496,988 bonds/sec**, **9.10x** speedup, bit-identical).
- **CachedBook Live Tick**: **30,809,995 bonds/sec**; **Zero-Alloc Kernel**: **65,216,257 bonds/sec** (**p50=300 ns**, **p95=400 ns**, **p99=500 ns**, **p99.9=700 ns**).
- **Residuals**: Clean/Dirty `0.000e0`, YTM round-trip `3.643e-15`, Curve fit `1.591e-10 bps`, OAS calibration `3.586e-14`, Parallel +100bp Taylor `$14.91` on `$4.71M` MV.

## 7. Trade-Off Analysis & Scalability Limits
- **Trade-offs**: `SmallVec<[CashFlow; 64]>` avoids heap churn at ~4 KB stack cost; synchronous `tiny_http` trades async C10K multiplexing for zero-bloat deterministic builds.
- **10x Bottleneck & Fix**: Rebuilding `Decimal` schedules per tick caps uncached throughput; `CachedPricingBook` mitigates this (560x faster). At 100k+ streaming ISINs, shard `CachedPricingBook` across lock-free ring-buffered workers with AVX2 SoA discount vectorization.

## 8. AI Assistance Audit Log (Mandatory)
- **Tools Used**: Google Antigravity coding assistant for scaffolding, test generation, and verification.
- **Diagnosed Flaw & Fix**: During portfolio stress testing, parallel `+100bp` Taylor attribution initially showed a `$19,522` residual on a `$4.71M` book. Diagnosis revealed `run_stress_tests` paired full curve repricing—which re-projects FRN floating coupons—against static fixed-coupon `portfolio_modified_duration`. Computing true effective curve duration/convexity via `+-1bp` curve shocks in `portfolio.rs` cut the `+100bp` Taylor residual to `$14.91`.
