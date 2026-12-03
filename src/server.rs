use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Response, Server};

use crate::batch::{execute_job, price_batch_parallel, BatchPricingJob};
use crate::credit::{price_credit_risky_bond, SurvivalCurve};
use crate::elasticity::{clear_dutch_auction, DemandBid};
use crate::error::Result;
use crate::evaluate::run_end_to_end_evaluation;
use crate::instrument::BondSpec;
use crate::market::YieldCurve;
use crate::oas::{compute_oas_analytics, LatticeConfig};
use crate::portfolio::{
    analyze_portfolio, compute_dv01_hedge, compute_qmc_factor_var, run_stress_tests,
    standard_stress_scenarios, FactorVarConfig, PortfolioPosition,
};
use crate::pricing::Compounding;
use crate::schedule::generate_schedule;
use crate::ui::WORKBENCH_HTML;

#[derive(Debug, Deserialize)]
struct PriceApiRequest {
    job: BatchPricingJob,
    #[serde(default)]
    benchmark_curve: Option<YieldCurve>,
}

#[derive(Debug, Deserialize)]
struct BatchApiRequest {
    jobs: Vec<BatchPricingJob>,
    #[serde(default)]
    benchmark_curve: Option<YieldCurve>,
}

#[derive(Debug, Deserialize)]
struct AuctionApiRequest {
    bond: BondSpec,
    settlement_date: NaiveDate,
    target_supply: f64,
    bids: Vec<DemandBid>,
    #[serde(default)]
    compounding: Compounding,
    #[serde(default)]
    benchmark_curve: Option<YieldCurve>,
}

#[derive(Debug, Deserialize)]
struct OasApiRequest {
    bond: BondSpec,
    settlement_date: NaiveDate,
    clean_price: f64,
    benchmark_curve: YieldCurve,
    #[serde(default)]
    config: LatticeConfig,
}

#[derive(Debug, Deserialize)]
struct PortfolioApiRequest {
    positions: Vec<PortfolioPosition>,
    benchmark_curve: YieldCurve,
    #[serde(default)]
    hedge_bond: Option<BondSpec>,
    #[serde(default)]
    hedge_yield: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct CreditApiRequest {
    bond: BondSpec,
    settlement_date: NaiveDate,
    risk_free_curve: YieldCurve,
    spread_knots_bps: Vec<(f64, f64)>,
    #[serde(default = "default_recovery")]
    recovery_rate: f64,
}

#[derive(Debug, Deserialize)]
struct ScheduleApiRequest {
    bond: BondSpec,
    settlement_date: NaiveDate,
    #[serde(default)]
    forward_curve: Option<YieldCurve>,
}

fn default_recovery() -> f64 {
    0.40
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    engine: &'static str,
    version: &'static str,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

/// Pure, testable HTTP router handling UI and JSON API endpoints deterministically.
pub fn route_http_request(method: &str, url: &str, body: &str) -> (u16, &'static str, String) {
    match (method, url) {
        ("GET", "/") | ("GET", "/index.html") => (200, "text/html; charset=utf-8", WORKBENCH_HTML.to_string()),
        ("GET", "/health") => (
            200,
            "application/json",
            serde_json::to_string(&HealthResponse {
                status: "ok",
                engine: "yubi-bond-engine",
                version: env!("CARGO_PKG_VERSION"),
            })
            .unwrap(),
        ),
        ("GET", "/v1/sample") => match run_end_to_end_evaluation(None, 500) {
            Ok(report) => (200, "application/json", serde_json::to_string(&report).unwrap()),
            Err(e) => (
                500,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/price") => match serde_json::from_str::<PriceApiRequest>(body) {
            Ok(mut req) => {
                if let Some(ref mut c) = req.benchmark_curve {
                    c.recompute_slopes();
                }
                match execute_job(&req.job, req.benchmark_curve.as_ref()) {
                    Ok(out) => (200, "application/json", serde_json::to_string(&out).unwrap()),
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/batch") => match serde_json::from_str::<BatchApiRequest>(body) {
            Ok(mut req) => {
                if let Some(ref mut c) = req.benchmark_curve {
                    c.recompute_slopes();
                }
                match price_batch_parallel(&req.jobs, req.benchmark_curve.as_ref()) {
                    Ok(out) => (200, "application/json", serde_json::to_string(&out).unwrap()),
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/elasticity/clear") => match serde_json::from_str::<AuctionApiRequest>(body) {
            Ok(mut req) => {
                if let Some(ref mut c) = req.benchmark_curve {
                    c.recompute_slopes();
                }
                match clear_dutch_auction(
                    &req.bond,
                    req.settlement_date,
                    req.target_supply,
                    req.bids,
                    req.compounding,
                    req.benchmark_curve.as_ref(),
                ) {
                    Ok(out) => (200, "application/json", serde_json::to_string(&out).unwrap()),
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/oas") => match serde_json::from_str::<OasApiRequest>(body) {
            Ok(mut req) => {
                req.benchmark_curve.recompute_slopes();
                match compute_oas_analytics(
                    &req.bond,
                    req.settlement_date,
                    req.clean_price,
                    &req.benchmark_curve,
                    req.config,
                ) {
                    Ok(out) => (200, "application/json", serde_json::to_string(&out).unwrap()),
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/portfolio") => match serde_json::from_str::<PortfolioApiRequest>(body) {
            Ok(mut req) => {
                req.benchmark_curve.recompute_slopes();
                match analyze_portfolio(&req.positions, Some(&req.benchmark_curve)) {
                    Ok(summary) => {
                        let scenarios = standard_stress_scenarios();
                        let stress = run_stress_tests(&req.positions, &req.benchmark_curve, &scenarios).ok();
                        let qmc_var = compute_qmc_factor_var(
                            &req.positions,
                            &req.benchmark_curve,
                            FactorVarConfig::default(),
                        )
                        .ok();
                        let hedge = match (req.hedge_bond.as_ref(), req.hedge_yield) {
                            (Some(hb), Some(hy)) => {
                                compute_dv01_hedge(&summary, hb, hy, Some(&req.benchmark_curve)).ok()
                            }
                            _ => None,
                        };
                        let resp = serde_json::json!({
                            "summary": summary,
                            "stress_scenarios": stress,
                            "factor_var": qmc_var,
                            "hedge_recommendation": hedge,
                        });
                        (200, "application/json", resp.to_string())
                    }
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/credit") => match serde_json::from_str::<CreditApiRequest>(body) {
            Ok(mut req) => {
                req.risk_free_curve.recompute_slopes();
                match SurvivalCurve::from_credit_spreads_bps(
                    req.settlement_date,
                    &req.spread_knots_bps,
                    req.recovery_rate,
                )
                .and_then(|surv| {
                    price_credit_risky_bond(
                        &req.bond,
                        req.settlement_date,
                        &req.risk_free_curve,
                        &surv,
                    )
                }) {
                    Ok(out) => (200, "application/json", serde_json::to_string(&out).unwrap()),
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        ("POST", "/v1/schedule") => match serde_json::from_str::<ScheduleApiRequest>(body) {
            Ok(mut req) => {
                if let Some(ref mut c) = req.forward_curve {
                    c.recompute_slopes();
                }
                match generate_schedule(&req.bond, req.settlement_date, req.forward_curve.as_ref()) {
                    Ok(sched) => (200, "application/json", serde_json::to_string(&sched).unwrap()),
                    Err(e) => (
                        422,
                        "application/json",
                        serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
                    ),
                }
            }
            Err(e) => (
                400,
                "application/json",
                serde_json::to_string(&ErrorResponse { error: e.to_string() }).unwrap(),
            ),
        },
        _ => (
            404,
            "application/json",
            serde_json::to_string(&ErrorResponse {
                error: format!("unknown route: {method} {url}"),
            })
            .unwrap(),
        ),
    }
}

/// Starts the deterministic synchronous HTTP/JSON microservice + Workbench UI.
pub fn run_http_server(bind_addr: &str) -> Result<()> {
    let server = Server::http(bind_addr).map_err(|e| {
        crate::error::PricingError::Serialization(format!("failed to bind {bind_addr}: {e}"))
    })?;
    println!("yubi-bond-engine Workbench & HTTP API listening on http://{bind_addr}");
    println!("UI: GET / | API: GET /health, /v1/sample | POST /v1/price, /v1/batch, /v1/elasticity/clear, /v1/oas, /v1/portfolio");

    for mut request in server.incoming_requests() {
        let url = request.url().to_string();
        let method = match request.method() {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            _ => "OTHER",
        };
        let mut content = String::new();
        let _ = request.as_reader().read_to_string(&mut content);
        let (status, content_type, resp_body) = route_http_request(method, &url, &content);
        let header = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()).unwrap();
        let response = Response::from_string(resp_body)
            .with_status_code(status)
            .with_header(header);
        let _ = request.respond(response);
    }
    Ok(())
}
