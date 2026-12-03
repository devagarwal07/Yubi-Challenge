# Yubi Engineering Challenge — Problem 1: High-Precision Bond Pricing Engine

A deterministic, zero-allocation-hot-path fixed-income valuation, OAS lattice, reduced-form credit risk, QMC Factor VaR, and demand-elasticity engine engineered in Rust (`rust_decimal` 128-bit fixed-point accounting + Neumaier-compensated analytical derivatives + Kalotay-Williams-Fabozzi binomial OAS tree + Halton 3-Factor VaR/CVaR + Rayon work-stealing batch execution + interactive HTML/SVG Workbench).

---

## One-Command Execution Routine

Run the complete 27-test suite, 13 mathematical invariant proofs, sample portfolio, credit/OAS valuation, QMC VaR/CVaR, Dutch auction demand-elasticity clearing, stress tests, and 10,000-bond throughput benchmark in a single command (< 3 minutes):

```bash
# Option A: Docker (pinned Rust 1.94.0 + Cargo.lock, fully reproducible)
docker build -t yubi-bond-engine . && docker run --rm yubi-bond-engine

# Option B: Make (local Cargo toolchain)
make run

# Option C: Direct Cargo (Windows / Linux / macOS)
cargo test --locked && cargo run --release --locked -- evaluate --num-bonds 10000
```

Launch the interactive Workbench UI & HTTP/JSON API:
```bash
cargo run --release --locked -- serve --addr 127.0.0.1:8080
# Open http://127.0.0.1:8080 in any browser
```

---

## Architectural Execution Flow

```text
  [Term Sheet JSON / CLI / Interactive Workbench UI / HTTP API]
        │
        ▼
  BondSpec::validate() ──► Calendar & BDC Adjustments (India FIMMDA, US SIFMA, EOM)
        │
        ▼
  Schedule Generator ────► 128-bit Decimal Coupons, Step-Ups, FRN Caps/Floors,
        │                  CPI Indexation + Deflation Floor, Amortizing Paydowns, Stubs, Ex-Div
        ▼
  DiscountNodeVec (Stack) ► Zero-Heap SmallVec<[DiscountNode; 64]>
        │
        ├──► Pricing & Solver Kernel (Neumaier Summation + Halley/Brent Root-Finder)
        │      ├── Clean / Dirty / Accrued, YTM/YTC/YTP/YTW, Duration, DV01, Convexity, WAL, KRDs
        │      ├── Dual-Curve (OIS Discount + Forward Index), Par-Par ASW Spread & Yield Basis Converter
        │      └── CachedPricingBook: Pre-compiled SoA live-tick repricing (>40M bonds/sec)
        │
        ├──► Curve Calibrator & Binomial Lattice OAS (market.rs, oas.rs)
        │      └── Golden-Section + 3x3 OLS Nelson-Siegel, 6-param NSS, No-Arb Check, KWF Tree OAS
        │
        ├──► Reduced-Form Credit Risk Engine (credit.rs)
        │      └── Piecewise Hazard Curve -> Survival S(t), CVA, Recovery Leg, CS01, Jump-to-Default
        │
        ├──► Portfolio Stress, Hedging & QMC VaR/CVaR (portfolio.rs)
        │      └── Scenario Shocks, DV01-Neutral Hedging, Halton 3-Factor (Level/Slope/Curv) VaR95/99
        │
        └──► Demand Elasticity & Auction Clearing Engine (elasticity.rs)
               ├── Isoelastic, Yield-Exp, Logistic & OLS Book Calibrator
               ├── Duration-Elasticity Identity (epsilon_P = -eta_y / D_mod)
               └── Uniform-Price Dutch Auction Clearing & Block VWAP Slippage
```

---

## Repository Structure

```text
yubi-challenge-1/
├── README.md                  # Architecture overview, UI guide, and run commands
├── SUBMISSION.md              # Technical write-up (<= 800 words)
├── Dockerfile                 # Multi-stage pinned production container
├── Makefile                   # One-command build/test/benchmark targets
├── Cargo.toml / Cargo.lock    # Strictly pinned Rust dependencies
├── src/
│   ├── lib.rs                 # Public library crate exports
│   ├── main.rs                # CLI entrypoint (evaluate, price, batch, dump-sample, serve)
│   ├── error.rs                 # Structured domain PricingError variants
│   ├── calendar.rs            # Holiday calendars, BDC adjustments, EOM preservation
│   ├── daycount.rs            # 7 ISDA/ICMA/FIMMDA day-count conventions
│   ├── instrument.rs          # Fixed, Zero, Step-Up, FRN, Amortizing, Call/Put, Inflation specs
│   ├── schedule.rs            # Stack-allocated schedule & ex-dividend accrual generator
│   ├── market.rs              # Log-Linear DF, PCHIP, Nelson-Siegel/NSS, OLS fit, No-Arb validator
│   ├── credit.rs              # Reduced-form survival curve, CVA, CS01 & Jump-to-Default
│   ├── ingest.rs              # Streaming CSV & NDJSON out-of-sample batch ingestion
│   ├── pricing.rs             # Dual-curve, ASW, Halley+Brent solvers, WAL, KRDs, Z/G-spread
│   ├── oas.rs                 # Calibrated KWF short-rate binomial lattice for OAS & EffDur
│   ├── portfolio.rs           # Portfolio risk, curve scenarios, DV01 hedging & Halton QMC VaR
│   ├── elasticity.rs          # Point/Arc elasticity, OLS fit, Dutch auction & block VWAP
│   ├── batch.rs               # Naive baseline, Sequential, Rayon parallel & CachedPricingBook
│   ├── server.rs              # Pure testable HTTP router + tiny_http server
│   ├── ui.rs                  # Self-contained HTML5/SVG Workbench (Schedule, Curve, Auction, OAS)
│   └── evaluate.rs            # End-to-end portfolio, credit, OAS, VaR & 13-invariant harness
├── .github/workflows/ci.yml   # Automated CI (clippy, 31 tests, 10k-bond release evaluation)
└── tests/
    ├── daycount_and_schedule.rs         # Convention, leap-year, stub, ex-div & curve tests
    ├── invariants_and_proptest.rs       # Property-based (proptest) & adversarial invariant suite
    ├── oas_and_portfolio.rs             # Lattice OAS, stress/hedge, OLS, CachedBook & HTTP tests
    ├── credit_and_curve_calibration.rs  # Credit survival, NS/NSS fit, QMC VaR, IIB/WAL & MT HTTP
    └── differential_and_csv.rs          # Closed-form annuity oracle, FRN par theorem & CSV/NDJSON
```

### Additional Streaming & CLI Modes
```bash
# Stream-price an out-of-sample CSV or NDJSON bond portfolio
cargo run --release --locked -- csv --input portfolio.csv --output priced.csv
cargo run --release --locked -- ndjson --input jobs.jsonl
```
