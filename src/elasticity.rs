use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::error::{PricingError, Result};
use crate::instrument::BondSpec;
use crate::market::YieldCurve;
use crate::pricing::{analytics_from_clean_price, price_from_yield, Compounding};

/// Parametric or order-book demand model linking bond price/yield to institutional demand quantity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DemandModel {
    /// Constant price elasticity of demand: `Q(P) = anchor_qty * (P / anchor_price)^elasticity`
    /// where `elasticity < 0` (e.g., -2.5).
    Isoelastic {
        anchor_clean_price_pct: f64,
        anchor_quantity: f64,
        price_elasticity: f64,
    },
    /// Yield-exponential institutional demand: `Q(y) = anchor_qty * exp(beta * (y - anchor_yield))`
    /// where `beta > 0` is the yield semi-elasticity `eta_y = (1/Q) dQ/dy`.
    YieldExponential {
        anchor_yield: f64,
        anchor_quantity: f64,
        yield_semi_elasticity: f64,
    },
    /// Logistic / S-curve institutional saturation book in yield space:
    /// `Q(y) = q_max / (1 + exp(-steepness * (y - midpoint_yield)))`.
    LogisticYield {
        q_max: f64,
        midpoint_yield: f64,
        steepness: f64,
    },
}

/// A single institutional limit order in a bond auction / secondary demand ladder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DemandBid {
    pub bidder_id: String,
    /// Maximum clean price (% of par) the bidder is willing to pay.
    pub limit_clean_price_pct: f64,
    pub quantity: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Allocation {
    pub bidder_id: String,
    pub limit_clean_price_pct: f64,
    pub requested_quantity: f64,
    pub allocated_quantity: f64,
}

/// Complete demand-elasticity and market-clearing report for a bond issuance or block execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElasticityMetrics {
    pub clean_price_pct: f64,
    pub ytm: f64,
    pub modified_duration: f64,
    pub predicted_quantity: f64,
    /// Point price elasticity of demand `epsilon_P = (P/Q) * dQ/dP <= 0`.
    pub price_elasticity: f64,
    /// Point yield semi-elasticity `eta_y = (1/Q) * dQ/dy >= 0`.
    pub yield_semi_elasticity: f64,
    /// Identity check residual `|epsilon_P + eta_y / D_mod|` (theoretically 0).
    pub duration_elasticity_identity_residual: f64,
    /// Total proceeds `P * Q / 100` (in currency units if Q is face notional).
    pub expected_proceeds: f64,
    /// Marginal revenue factor `1 + 1 / epsilon_P`.
    pub marginal_revenue_multiplier: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuctionClearingResult {
    pub bond_id: String,
    pub target_supply: f64,
    pub total_demand: f64,
    pub total_allocated: f64,
    pub bid_to_cover: f64,
    pub clearing_clean_price_pct: f64,
    pub clearing_ytm: f64,
    pub clearing_modified_duration: f64,
    /// Arc price elasticity across the clearing price +/- `delta_pct` window.
    pub arc_price_elasticity: f64,
    /// Implied yield impact (bps) relative to the highest bid yield.
    pub yield_tail_bps: f64,
    pub allocations: Vec<Allocation>,
}

impl DemandModel {
    pub fn validate(&self) -> Result<()> {
        match *self {
            DemandModel::Isoelastic {
                anchor_clean_price_pct,
                anchor_quantity,
                price_elasticity,
            } => {
                if anchor_clean_price_pct <= 0.0
                    || anchor_quantity <= 0.0
                    || !price_elasticity.is_finite()
                    || price_elasticity >= 0.0
                {
                    return Err(PricingError::InvalidDemandCurve(
                        "Isoelastic demand requires positive anchor price/qty and negative price_elasticity".into(),
                    ));
                }
            }
            DemandModel::YieldExponential {
                anchor_yield,
                anchor_quantity,
                yield_semi_elasticity,
            } => {
                if !anchor_yield.is_finite()
                    || anchor_quantity <= 0.0
                    || !yield_semi_elasticity.is_finite()
                    || yield_semi_elasticity <= 0.0
                {
                    return Err(PricingError::InvalidDemandCurve(
                        "YieldExponential requires positive anchor_quantity and yield_semi_elasticity".into(),
                    ));
                }
            }
            DemandModel::LogisticYield {
                q_max,
                midpoint_yield,
                steepness,
            } => {
                if q_max <= 0.0 || !midpoint_yield.is_finite() || steepness <= 0.0 {
                    return Err(PricingError::InvalidDemandCurve(
                        "LogisticYield requires positive q_max and steepness".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Evaluates quantity, point price elasticity `epsilon_P`, and yield semi-elasticity `eta_y`
    /// at a given bond pricing point `(clean_price_pct, ytm, modified_duration)`, enforcing the
    /// analytical Duration-Elasticity Identity: `epsilon_P = -eta_y / D_mod`.
    pub fn evaluate_at_bond_state(
        &self,
        clean_price_pct: f64,
        dirty_price_pct: f64,
        ytm: f64,
        modified_duration: f64,
    ) -> Result<ElasticityMetrics> {
        self.validate()?;
        if clean_price_pct <= 0.0 || dirty_price_pct <= 0.0 || modified_duration <= 0.0 {
            return Err(PricingError::InvalidDemandCurve(
                "clean/dirty price and modified duration must be positive".into(),
            ));
        }

        // Convert between clean price percentage elasticity and yield semi-elasticity via
        // dP_clean / dy = dP_dirty / dy = -P_dirty * D_mod
        let price_yield_sensitivity = dirty_price_pct * modified_duration / clean_price_pct;

        let (qty, eps_p, eta_y) = match *self {
            DemandModel::Isoelastic {
                anchor_clean_price_pct,
                anchor_quantity,
                price_elasticity,
            } => {
                let q = anchor_quantity
                    * (clean_price_pct / anchor_clean_price_pct).powf(price_elasticity);
                let eps = price_elasticity;
                let eta = -eps * price_yield_sensitivity;
                (q, eps, eta)
            }
            DemandModel::YieldExponential {
                anchor_yield,
                anchor_quantity,
                yield_semi_elasticity,
            } => {
                let q = anchor_quantity * (yield_semi_elasticity * (ytm - anchor_yield)).exp();
                let eta = yield_semi_elasticity;
                let eps = -eta / price_yield_sensitivity;
                (q, eps, eta)
            }
            DemandModel::LogisticYield {
                q_max,
                midpoint_yield,
                steepness,
            } => {
                let ex = (-steepness * (ytm - midpoint_yield)).exp();
                let sig = 1.0 / (1.0 + ex);
                let q = q_max * sig;
                let eta = steepness * (1.0 - sig);
                let eps = -eta / price_yield_sensitivity;
                (q, eps, eta)
            }
        };

        let residual = (eps_p + eta_y / price_yield_sensitivity).abs();
        let expected_proceeds = (clean_price_pct / 100.0) * qty;
        let marginal_revenue_multiplier = if eps_p.abs() > 1e-12 {
            1.0 + 1.0 / eps_p
        } else {
            f64::NEG_INFINITY
        };

        Ok(ElasticityMetrics {
            clean_price_pct,
            ytm,
            modified_duration,
            predicted_quantity: qty,
            price_elasticity: eps_p,
            yield_semi_elasticity: eta_y,
            duration_elasticity_identity_residual: residual,
            expected_proceeds,
            marginal_revenue_multiplier,
        })
    }

    /// Evaluates demand elasticity directly for a `BondSpec` at a candidate yield `ytm`.
    pub fn analyze_bond_at_yield(
        &self,
        bond: &BondSpec,
        settlement_date: NaiveDate,
        ytm: f64,
        compounding: Compounding,
        curve: Option<&YieldCurve>,
    ) -> Result<ElasticityMetrics> {
        let out = price_from_yield(bond, settlement_date, ytm, compounding, curve)?;
        let face = out.clean_price / (out.clean_price_pct / 100.0);
        let dirty_pct = (out.dirty_price / face) * 100.0;
        self.evaluate_at_bond_state(
            out.clean_price_pct,
            dirty_pct,
            out.ytm,
            out.modified_duration,
        )
    }

    /// Finds the market-clearing clean price & yield where `Q(P) == target_supply`
    /// using safeguarded bisection on yield.
    pub fn solve_clearing_yield_for_supply(
        &self,
        bond: &BondSpec,
        settlement_date: NaiveDate,
        target_supply: f64,
        compounding: Compounding,
        curve: Option<&YieldCurve>,
    ) -> Result<ElasticityMetrics> {
        self.validate()?;
        if target_supply <= 0.0 || !target_supply.is_finite() {
            return Err(PricingError::InvalidDemandCurve(
                "target_supply must be positive".into(),
            ));
        }
        let mut lo = -0.05;
        let mut hi = 0.60;
        let m_lo = self.analyze_bond_at_yield(bond, settlement_date, lo, compounding, curve)?;
        let m_hi = self.analyze_bond_at_yield(bond, settlement_date, hi, compounding, curve)?;

        if m_lo.predicted_quantity >= target_supply {
            return Ok(m_lo);
        }
        if m_hi.predicted_quantity < target_supply {
            return Err(PricingError::InvalidDemandCurve(format!(
                "insufficient demand even at 60% yield (max={:.2}, target={target_supply:.2})",
                m_hi.predicted_quantity
            )));
        }

        for _ in 0..80 {
            let mid = 0.5 * (lo + hi);
            let m_mid =
                self.analyze_bond_at_yield(bond, settlement_date, mid, compounding, curve)?;
            if (m_mid.predicted_quantity - target_supply).abs() <= 1e-9 * target_supply.max(1.0) {
                return Ok(m_mid);
            }
            if m_mid.predicted_quantity < target_supply {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        self.analyze_bond_at_yield(bond, settlement_date, 0.5 * (lo + hi), compounding, curve)
    }
}

/// Computes cumulative order-book demand at `price_pct` (`sum of qty where limit_price >= price_pct`).
#[inline]
pub fn cumulative_demand_at_price(bids: &[DemandBid], price_pct: f64) -> f64 {
    bids.iter()
        .filter(|b| b.limit_clean_price_pct >= price_pct - 1e-12)
        .map(|b| b.quantity)
        .sum()
}

/// Computes exact arc price elasticity of demand between two clean prices `(p1, p2)`.
pub fn arc_price_elasticity(bids: &[DemandBid], p1: f64, p2: f64) -> Result<f64> {
    if p1 <= 0.0 || p2 <= 0.0 || (p1 - p2).abs() < 1e-12 {
        return Err(PricingError::InvalidDemandCurve(
            "distinct positive prices required for arc elasticity".into(),
        ));
    }
    let q1 = cumulative_demand_at_price(bids, p1);
    let q2 = cumulative_demand_at_price(bids, p2);
    let q_avg = 0.5 * (q1 + q2);
    if q_avg <= 0.0 {
        return Ok(0.0);
    }
    let p_avg = 0.5 * (p1 + p2);
    Ok(((q2 - q1) / q_avg) / ((p2 - p1) / p_avg))
}

/// Executes a deterministic uniform-price Dutch auction clearing on a bond order book,
/// mapping the clearing clean price back through the fixed-income pricing kernel to obtain
/// exact clearing YTM, duration, pro-rata marginal allocations, and arc price elasticity.
pub fn clear_dutch_auction(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    target_supply: f64,
    mut bids: Vec<DemandBid>,
    compounding: Compounding,
    curve: Option<&YieldCurve>,
) -> Result<AuctionClearingResult> {
    if target_supply <= 0.0 || !target_supply.is_finite() {
        return Err(PricingError::InvalidDemandCurve(
            "target_supply must be positive".into(),
        ));
    }
    if bids.is_empty() {
        return Err(PricingError::InvalidDemandCurve(
            "order book has zero bids".into(),
        ));
    }
    for b in &bids {
        if b.limit_clean_price_pct <= 0.0 || b.quantity <= 0.0 || !b.quantity.is_finite() {
            return Err(PricingError::InvalidDemandCurve(format!(
                "invalid bid from {}: price={}, qty={}",
                b.bidder_id, b.limit_clean_price_pct, b.quantity
            )));
        }
    }

    // Deterministic sort: highest price first, tie-break by bidder_id lexicographically
    bids.sort_by(|a, b| {
        b.limit_clean_price_pct
            .total_cmp(&a.limit_clean_price_pct)
            .then_with(|| a.bidder_id.cmp(&b.bidder_id))
    });

    let total_demand: f64 = bids.iter().map(|b| b.quantity).sum();
    let mut cum = 0.0;
    let mut clearing_price = bids.last().unwrap().limit_clean_price_pct;
    for b in &bids {
        cum += b.quantity;
        if cum >= target_supply - 1e-12 {
            clearing_price = b.limit_clean_price_pct;
            break;
        }
    }

    // Allocate strictly above clearing_price in full, pro-rata at marginal clearing_price
    let strictly_above_qty: f64 = bids
        .iter()
        .filter(|b| b.limit_clean_price_pct > clearing_price + 1e-12)
        .map(|b| b.quantity)
        .sum();
    let marginal_qty: f64 = bids
        .iter()
        .filter(|b| (b.limit_clean_price_pct - clearing_price).abs() <= 1e-12)
        .map(|b| b.quantity)
        .sum();
    let remaining_for_marginal = (target_supply - strictly_above_qty).max(0.0);
    let pro_rata_ratio = if marginal_qty > 0.0 {
        (remaining_for_marginal / marginal_qty).min(1.0)
    } else {
        0.0
    };

    let mut total_allocated = 0.0;
    let allocations: Vec<Allocation> = bids
        .iter()
        .map(|b| {
            let alloc = if b.limit_clean_price_pct > clearing_price + 1e-12 {
                b.quantity
            } else if (b.limit_clean_price_pct - clearing_price).abs() <= 1e-12 {
                b.quantity * pro_rata_ratio
            } else {
                0.0
            };
            total_allocated += alloc;
            Allocation {
                bidder_id: b.bidder_id.clone(),
                limit_clean_price_pct: b.limit_clean_price_pct,
                requested_quantity: b.quantity,
                allocated_quantity: alloc,
            }
        })
        .collect();

    let face_f64 = rust_decimal::prelude::ToPrimitive::to_f64(&bond.face_value).unwrap_or(100.0);
    let clearing_clean_currency = face_f64 * (clearing_price / 100.0);
    let top_clean_currency = face_f64 * (bids[0].limit_clean_price_pct / 100.0);

    let clearing_pricing =
        analytics_from_clean_price(bond, settlement_date, clearing_clean_currency, compounding, curve)?;
    let top_pricing =
        analytics_from_clean_price(bond, settlement_date, top_clean_currency, compounding, curve)?;

    let yield_tail_bps = (clearing_pricing.ytm - top_pricing.ytm) * 10_000.0;
    let delta = (clearing_price * 0.01).max(0.25);
    let arc_eps = arc_price_elasticity(&bids, (clearing_price - delta).max(1e-3), clearing_price + delta)?;

    Ok(AuctionClearingResult {
        bond_id: bond.id.clone(),
        target_supply,
        total_demand,
        total_allocated,
        bid_to_cover: total_demand / target_supply,
        clearing_clean_price_pct: clearing_price,
        clearing_ytm: clearing_pricing.ytm,
        clearing_modified_duration: clearing_pricing.modified_duration,
        arc_price_elasticity: arc_eps,
        yield_tail_bps,
        allocations,
    })
}

/// Fitted OLS calibration result from empirical order-book cumulative demand levels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElasticityCalibrationResult {
    pub fitted_model: DemandModel,
    pub r_squared: f64,
    pub log_rmse: f64,
    pub num_price_levels: usize,
}

/// Block execution slippage report when walking a secondary bond demand book.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockExecutionReport {
    pub requested_size: f64,
    pub executed_size: f64,
    pub best_price_pct: f64,
    pub vwap_price_pct: f64,
    pub marginal_price_pct: f64,
    pub slippage_bps: f64,
    pub realized_arc_elasticity: f64,
}

/// Issuer proceeds-optimization output across an admissible issuance range `[min_supply, max_supply]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptimalIssuanceResult {
    pub optimal_clean_price_pct: f64,
    pub optimal_ytm: f64,
    pub optimal_quantity: f64,
    pub max_proceeds: f64,
    pub price_elasticity_at_optimum: f64,
}

/// Fits an `Isoelastic` demand model `ln(Q) = a + epsilon * ln(P)` via deterministic OLS
/// across the distinct cumulative demand levels of an order book.
pub fn calibrate_isoelastic_ols(bids: &[DemandBid]) -> Result<ElasticityCalibrationResult> {
    if bids.len() < 2 {
        return Err(PricingError::InvalidDemandCurve(
            "at least 2 bids required to calibrate demand elasticity".into(),
        ));
    }
    let mut prices: Vec<f64> = bids.iter().map(|b| b.limit_clean_price_pct).collect();
    prices.sort_by(|a, b| a.total_cmp(b));
    prices.dedup_by(|a, b| (*a - *b).abs() < 1e-9);

    if prices.len() < 2 {
        return Err(PricingError::InvalidDemandCurve(
            "at least 2 distinct price levels required for OLS elasticity fit".into(),
        ));
    }

    let mut xs = Vec::with_capacity(prices.len());
    let mut ys = Vec::with_capacity(prices.len());
    for &p in &prices {
        let q = cumulative_demand_at_price(bids, p);
        if p > 0.0 && q > 0.0 {
            xs.push(p.ln());
            ys.push(q.ln());
        }
    }
    let n = xs.len() as f64;
    if xs.len() < 2 {
        return Err(PricingError::InvalidDemandCurve(
            "insufficient positive (price, demand) pairs for OLS calibration".into(),
        ));
    }

    let mean_x = xs.iter().sum::<f64>() / n;
    let mean_y = ys.iter().sum::<f64>() / n;
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    let mut syy = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mean_x;
        let dy = y - mean_y;
        sxx += dx * dx;
        sxy += dx * dy;
        syy += dy * dy;
    }
    if sxx <= 1e-15 {
        return Err(PricingError::InvalidDemandCurve(
            "zero price variance in order book".into(),
        ));
    }

    let slope = (sxy / sxx).min(-1e-6); // Enforce downward-sloping demand
    let intercept = mean_y - slope * mean_x;
    let mut sse = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let pred = intercept + slope * x;
        let err = y - pred;
        sse += err * err;
    }
    let r_squared = if syy > 1e-15 {
        (1.0 - sse / syy).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let anchor_p = mean_x.exp();
    let anchor_q = (intercept + slope * mean_x).exp();

    Ok(ElasticityCalibrationResult {
        fitted_model: DemandModel::Isoelastic {
            anchor_clean_price_pct: anchor_p,
            anchor_quantity: anchor_q,
            price_elasticity: slope,
        },
        r_squared,
        log_rmse: (sse / n).sqrt(),
        num_price_levels: xs.len(),
    })
}

/// Simulates sweeping a secondary bond order book for a block execution of `order_size`
/// (selling into bids sorted from highest price down), reporting VWAP and price impact.
pub fn simulate_block_execution(
    mut bids: Vec<DemandBid>,
    order_size: f64,
) -> Result<BlockExecutionReport> {
    if order_size <= 0.0 || bids.is_empty() {
        return Err(PricingError::InvalidDemandCurve(
            "order_size must be positive and order book non-empty".into(),
        ));
    }
    bids.sort_by(|a, b| {
        b.limit_clean_price_pct
            .total_cmp(&a.limit_clean_price_pct)
            .then_with(|| a.bidder_id.cmp(&b.bidder_id))
    });

    let best_px = bids[0].limit_clean_price_pct;
    let mut remaining = order_size;
    let mut executed = 0.0;
    let mut notional_sum = 0.0;
    let mut marginal_px = best_px;

    for b in &bids {
        if remaining <= 1e-12 {
            break;
        }
        let take = remaining.min(b.quantity);
        executed += take;
        notional_sum += take * b.limit_clean_price_pct;
        marginal_px = b.limit_clean_price_pct;
        remaining -= take;
    }

    let vwap = if executed > 0.0 {
        notional_sum / executed
    } else {
        best_px
    };
    let slippage_bps = ((best_px - vwap) / best_px) * 10_000.0;
    let arc_eps = if (best_px - marginal_px).abs() > 1e-9 {
        arc_price_elasticity(&bids, marginal_px, best_px)?
    } else {
        0.0
    };

    Ok(BlockExecutionReport {
        requested_size: order_size,
        executed_size: executed,
        best_price_pct: best_px,
        vwap_price_pct: vwap,
        marginal_price_pct: marginal_px,
        slippage_bps,
        realized_arc_elasticity: arc_eps,
    })
}

/// Finds the issuer proceeds-maximizing clearing yield/price within supply bounds `[min_supply, max_supply]`.
pub fn optimize_issuer_proceeds(
    bond: &BondSpec,
    settlement_date: NaiveDate,
    model: &DemandModel,
    min_supply: f64,
    max_supply: f64,
    compounding: Compounding,
    curve: Option<&YieldCurve>,
) -> Result<OptimalIssuanceResult> {
    if min_supply <= 0.0 || max_supply < min_supply {
        return Err(PricingError::InvalidDemandCurve(
            "invalid [min_supply, max_supply] bounds".into(),
        ));
    }
    let m_min = model.solve_clearing_yield_for_supply(bond, settlement_date, min_supply, compounding, curve)?;
    let m_max = model.solve_clearing_yield_for_supply(bond, settlement_date, max_supply, compounding, curve)?;

    let y_lo = m_min.ytm.min(m_max.ytm);
    let y_hi = m_min.ytm.max(m_max.ytm);
    let grid = 80usize;
    let mut best: Option<ElasticityMetrics> = None;

    for i in 0..=grid {
        let w = (i as f64) / (grid as f64);
        let y = y_lo + w * (y_hi - y_lo);
        let m = model.analyze_bond_at_yield(bond, settlement_date, y, compounding, curve)?;
        if m.predicted_quantity + 1e-6 >= min_supply && m.predicted_quantity - 1e-6 <= max_supply {
            if best
                .as_ref()
                .map_or(true, |cur| m.expected_proceeds > cur.expected_proceeds)
            {
                best = Some(m);
            }
        }
    }

    let opt = best.unwrap_or(m_max);
    Ok(OptimalIssuanceResult {
        optimal_clean_price_pct: opt.clean_price_pct,
        optimal_ytm: opt.ytm,
        optimal_quantity: opt.predicted_quantity,
        max_proceeds: opt.expected_proceeds,
        price_elasticity_at_optimum: opt.price_elasticity,
    })
}
