use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::error::{PricingError, Result};

/// Interpolation method for zero-coupon / spot yield curves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CurveInterpolation {
    /// Log-linear interpolation on discount factors `ln DF(t)` (equivalent to piecewise-constant forward rates).
    #[default]
    LogLinearDiscount,
    /// Linear interpolation on continuously-compounded zero rates `r(t)`.
    LinearZeroRate,
    /// Fritsch-Carlson monotone cubic Hermite (PCHIP) on zero rates `r(t)`.
    MonotoneCubicHermite,
}

/// Parametric Nelson-Siegel yield curve parameters (continuously compounded zero rates).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NelsonSiegelParams {
    pub beta0: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub tau: f64,
}

impl NelsonSiegelParams {
    #[inline]
    pub fn zero_rate(&self, t: f64) -> f64 {
        if t <= 1e-12 {
            return self.beta0 + self.beta1;
        }
        let x = t / self.tau.max(1e-6);
        let factor1 = (1.0 - (-x).exp()) / x;
        let factor2 = factor1 - (-x).exp();
        self.beta0 + self.beta1 * factor1 + self.beta2 * factor2
    }

    #[inline]
    pub fn discount_factor(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 1.0;
        }
        (-self.zero_rate(t) * t).exp()
    }
}

/// Extended 6-parameter Nelson-Siegel-Svensson (NSS) sovereign/central-bank curve model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NelsonSiegelSvenssonParams {
    pub beta0: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub beta3: f64,
    pub tau1: f64,
    pub tau2: f64,
}

impl NelsonSiegelSvenssonParams {
    #[inline]
    pub fn zero_rate(&self, t: f64) -> f64 {
        if t <= 1e-12 {
            return self.beta0 + self.beta1;
        }
        let x1 = t / self.tau1.max(1e-6);
        let x2 = t / self.tau2.max(1e-6);
        let f1 = (1.0 - (-x1).exp()) / x1;
        let f2 = f1 - (-x1).exp();
        let f3 = (1.0 - (-x2).exp()) / x2 - (-x2).exp();
        self.beta0 + self.beta1 * f1 + self.beta2 * f2 + self.beta3 * f3
    }

    #[inline]
    pub fn discount_factor(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 1.0;
        }
        (-self.zero_rate(t) * t).exp()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveCalibrationResult {
    pub params: NelsonSiegelParams,
    pub curve: YieldCurve,
    pub rmse_bps: f64,
    pub max_abs_error_bps: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CurvePoint {
    pub tenor_years: f64,
    pub zero_rate: f64,
}

/// Deterministic term structure of interest rates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct YieldCurve {
    pub as_of: NaiveDate,
    pub points: Vec<CurvePoint>,
    #[serde(default)]
    pub interpolation: CurveInterpolation,
    #[serde(default)]
    pub nelson_siegel: Option<NelsonSiegelParams>,
    #[serde(default)]
    pub nelson_siegel_svensson: Option<NelsonSiegelSvenssonParams>,
    /// Precomputed PCHIP slopes for `MonotoneCubicHermite`.
    #[serde(skip)]
    pchip_slopes: Vec<f64>,
}

impl YieldCurve {
    /// Constructs a validated, sorted `YieldCurve` from `(tenor_years, zero_rate)` nodes.
    pub fn new(
        as_of: NaiveDate,
        mut points: Vec<CurvePoint>,
        interpolation: CurveInterpolation,
    ) -> Result<Self> {
        if points.is_empty() {
            return Err(PricingError::InvalidMarketData(
                "yield curve must contain at least one tenor point".into(),
            ));
        }
        for p in &points {
            if !p.tenor_years.is_finite() || p.tenor_years <= 0.0 {
                return Err(PricingError::InvalidMarketData(format!(
                    "curve tenor must be finite and > 0 (got {})",
                    p.tenor_years
                )));
            }
            if !p.zero_rate.is_finite() || p.zero_rate <= -0.99 || p.zero_rate >= 5.0 {
                return Err(PricingError::InvalidMarketData(format!(
                    "curve zero_rate out of bounds (got {})",
                    p.zero_rate
                )));
            }
        }
        points.sort_by(|a, b| a.tenor_years.total_cmp(&b.tenor_years));
        for w in points.windows(2) {
            if (w[1].tenor_years - w[0].tenor_years).abs() < 1e-12 {
                return Err(PricingError::InvalidMarketData(format!(
                    "duplicate curve tenor at {}",
                    w[0].tenor_years
                )));
            }
        }
        let mut curve = Self {
            as_of,
            points,
            interpolation,
            nelson_siegel: None,
            nelson_siegel_svensson: None,
            pchip_slopes: Vec::new(),
        };
        curve.recompute_slopes();
        Ok(curve)
    }

    /// Constructs a smooth parametric Nelson-Siegel yield curve.
    pub fn from_nelson_siegel(as_of: NaiveDate, params: NelsonSiegelParams) -> Result<Self> {
        if !params.tau.is_finite() || params.tau <= 0.0 {
            return Err(PricingError::InvalidMarketData(
                "Nelson-Siegel tau must be positive".into(),
            ));
        }
        let tenors = [0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 15.0, 20.0, 30.0];
        let points = tenors
            .iter()
            .map(|&t| CurvePoint {
                tenor_years: t,
                zero_rate: params.zero_rate(t),
            })
            .collect();
        Ok(Self {
            as_of,
            points,
            interpolation: CurveInterpolation::MonotoneCubicHermite,
            nelson_siegel: Some(params),
            nelson_siegel_svensson: None,
            pchip_slopes: Vec::new(),
        })
    }

    /// Constructs a 6-parameter Nelson-Siegel-Svensson yield curve.
    pub fn from_nelson_siegel_svensson(
        as_of: NaiveDate,
        params: NelsonSiegelSvenssonParams,
    ) -> Result<Self> {
        if !params.tau1.is_finite() || params.tau1 <= 0.0 || !params.tau2.is_finite() || params.tau2 <= 0.0 {
            return Err(PricingError::InvalidMarketData(
                "Nelson-Siegel-Svensson tau1 and tau2 must be positive".into(),
            ));
        }
        let tenors = [0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 15.0, 20.0, 30.0];
        let points = tenors
            .iter()
            .map(|&t| CurvePoint {
                tenor_years: t,
                zero_rate: params.zero_rate(t),
            })
            .collect();
        Ok(Self {
            as_of,
            points,
            interpolation: CurveInterpolation::MonotoneCubicHermite,
            nelson_siegel: None,
            nelson_siegel_svensson: Some(params),
            pchip_slopes: Vec::new(),
        })
    }

    /// Validates static no-arbitrage conditions on `[0.25, max_tenor]` (monotonic positive DFs and non-negative forwards).
    pub fn validate_no_arbitrage(&self, max_tenor_years: f64) -> Result<()> {
        let mut prev_df = 1.0f64;
        let steps = ((max_tenor_years / 0.25).ceil() as usize).max(4);
        for k in 1..=steps {
            let t = (k as f64) * 0.25;
            let df = self.discount_factor(t);
            if !df.is_finite() || df <= 0.0 || df > prev_df + 1e-12 {
                return Err(PricingError::InvalidMarketData(format!(
                    "arbitrage violation at t={t}: DF({t})={df} vs prev={prev_df}"
                )));
            }
            prev_df = df;
        }
        Ok(())
    }

    /// Bootstraps a continuously-compounded zero curve from par swap/bond yields `(tenor_years, par_rate)`
    /// assuming regular periodic payments at `freq_per_year`.
    pub fn bootstrap_from_par(
        as_of: NaiveDate,
        mut par_quotes: Vec<(f64, f64)>,
        freq_per_year: u32,
        interpolation: CurveInterpolation,
    ) -> Result<Self> {
        if par_quotes.is_empty() || freq_per_year == 0 {
            return Err(PricingError::InvalidMarketData(
                "invalid par quotes or frequency for curve bootstrap".into(),
            ));
        }
        par_quotes.sort_by(|a, b| a.0.total_cmp(&b.0));

        let dt = 1.0 / (freq_per_year as f64);
        let mut bootstrapped: Vec<CurvePoint> = Vec::with_capacity(par_quotes.len());

        for &(tenor, par_rate) in &par_quotes {
            if tenor <= 0.0 || !par_rate.is_finite() {
                return Err(PricingError::InvalidMarketData(
                    "par quote tenor must be positive and rate finite".into(),
                ));
            }
            let c = par_rate * dt;
            let n_steps = (tenor / dt).round().max(1.0) as usize;
            let mut pv_coupons = 0.0;
            for step in 1..n_steps {
                let t = (step as f64) * dt;
                let df = if bootstrapped.is_empty() {
                    (-par_rate * t).exp()
                } else {
                    eval_points_df(&bootstrapped, &[], interpolation, t)
                };
                pv_coupons += c * df;
            }
            let denom = 1.0 + c;
            let df_final = (1.0 - pv_coupons) / denom;
            if df_final <= 0.0 || !df_final.is_finite() {
                return Err(PricingError::InvalidMarketData(format!(
                    "non-positive discount factor ({df_final}) bootstrapped at tenor {tenor}"
                )));
            }
            let zero_rate = -df_final.ln() / tenor;
            bootstrapped.push(CurvePoint {
                tenor_years: tenor,
                zero_rate,
            });
        }

        Self::new(as_of, bootstrapped, interpolation)
    }

    /// Recomputes Fritsch-Carlson PCHIP derivatives if needed (e.g., after deserialization).
    pub fn recompute_slopes(&mut self) {
        let n = self.points.len();
        if n < 2 {
            self.pchip_slopes.clear();
            return;
        }
        let mut d = vec![0.0; n - 1];
        let mut h = vec![0.0; n - 1];
        for i in 0..(n - 1) {
            h[i] = self.points[i + 1].tenor_years - self.points[i].tenor_years;
            d[i] = (self.points[i + 1].zero_rate - self.points[i].zero_rate) / h[i];
        }
        let mut slopes = vec![0.0; n];
        slopes[0] = d[0];
        slopes[n - 1] = d[n - 2];
        for i in 1..(n - 1) {
            if d[i - 1] * d[i] > 0.0 {
                let w1 = 2.0 * h[i] + h[i - 1];
                let w2 = h[i] + 2.0 * h[i - 1];
                slopes[i] = (w1 + w2) / (w1 / d[i - 1] + w2 / d[i]);
            } else {
                slopes[i] = 0.0;
            }
        }
        self.pchip_slopes = slopes;
    }

    /// Continuously-compounded zero rate `r(t)` at maturity `t` (in years).
    #[inline]
    pub fn zero_rate(&self, t: f64) -> f64 {
        if let Some(ns) = self.nelson_siegel {
            return ns.zero_rate(t);
        }
        if let Some(nss) = self.nelson_siegel_svensson {
            return nss.zero_rate(t);
        }
        if t <= 0.0 {
            return self.points[0].zero_rate;
        }
        match self.interpolation {
            CurveInterpolation::LogLinearDiscount => {
                let df = self.discount_factor(t);
                -df.ln() / t
            }
            CurveInterpolation::LinearZeroRate => eval_linear_zero(&self.points, t),
            CurveInterpolation::MonotoneCubicHermite => {
                if self.pchip_slopes.len() == self.points.len() {
                    eval_pchip_zero(&self.points, &self.pchip_slopes, t)
                } else {
                    eval_linear_zero(&self.points, t)
                }
            }
        }
    }

    /// Discount factor `DF(t) = exp(-r(t) * t)` (with optional `z_spread` in continuous decimal).
    #[inline]
    pub fn discount_factor(&self, t: f64) -> f64 {
        if t <= 0.0 {
            return 1.0;
        }
        if let Some(ns) = self.nelson_siegel {
            return ns.discount_factor(t);
        }
        if let Some(nss) = self.nelson_siegel_svensson {
            return nss.discount_factor(t);
        }
        match self.interpolation {
            CurveInterpolation::LogLinearDiscount => eval_log_linear_df(&self.points, t),
            CurveInterpolation::LinearZeroRate | CurveInterpolation::MonotoneCubicHermite => {
                (-self.zero_rate(t) * t).exp()
            }
        }
    }

    /// Instantaneous / period forward rate between `t1` and `t2`.
    #[inline]
    pub fn forward_rate(&self, t1: f64, t2: f64) -> Result<f64> {
        if t2 <= t1 {
            return Err(PricingError::InvalidMarketData(
                "forward rate end tenor must exceed start tenor".into(),
            ));
        }
        let df1 = self.discount_factor(t1);
        let df2 = self.discount_factor(t2);
        Ok((df1 / df2).ln() / (t2 - t1))
    }

    /// Applies a parallel or key-rate triangular tent bump (in decimal, e.g., 0.0001 = 1 bp)
    /// and returns a new deterministic bumped `YieldCurve`.
    pub fn bumped_tent(&self, center_tenor: Option<f64>, left_tenor: f64, right_tenor: f64, bump: f64) -> Self {
        let new_points = self
            .points
            .iter()
            .map(|p| {
                let weight = match center_tenor {
                    None => 1.0, // Parallel shift
                    Some(c) => {
                        if (p.tenor_years - c).abs() < 1e-12 {
                            1.0
                        } else if left_tenor.is_infinite() && p.tenor_years < c {
                            // Shortest KRD bucket stays flat 1.0 below first key rate (partition of unity)
                            1.0
                        } else if right_tenor.is_infinite() && p.tenor_years > c {
                            // Longest KRD bucket stays flat 1.0 above last key rate (partition of unity)
                            1.0
                        } else if p.tenor_years <= left_tenor || p.tenor_years >= right_tenor {
                            0.0
                        } else if p.tenor_years < c {
                            (p.tenor_years - left_tenor) / (c - left_tenor)
                        } else {
                            (right_tenor - p.tenor_years) / (right_tenor - c)
                        }
                    }
                };
                CurvePoint {
                    tenor_years: p.tenor_years,
                    zero_rate: p.zero_rate + bump * weight,
                }
            })
            .collect();

        let mut cloned = Self {
            as_of: self.as_of,
            points: new_points,
            interpolation: self.interpolation,
            nelson_siegel: self.nelson_siegel.map(|ns| {
                if center_tenor.is_none() {
                    NelsonSiegelParams {
                        beta0: ns.beta0 + bump,
                        ..ns
                    }
                } else {
                    ns
                }
            }),
            nelson_siegel_svensson: self.nelson_siegel_svensson.map(|nss| {
                if center_tenor.is_none() {
                    NelsonSiegelSvenssonParams {
                        beta0: nss.beta0 + bump,
                        ..nss
                    }
                } else {
                    nss
                }
            }),
            pchip_slopes: Vec::new(),
        };
        if center_tenor.is_some() {
            cloned.nelson_siegel = None;
            cloned.nelson_siegel_svensson = None;
        }
        cloned.recompute_slopes();
        cloned
    }
}

/// Calibrates a Nelson-Siegel curve deterministically from observed `(tenor_years, zero_rate)` points
/// by profiling exact 3x3 OLS for `(beta0, beta1, beta2)` and running Golden-Section Search on `tau`.
pub fn calibrate_nelson_siegel(
    as_of: NaiveDate,
    observed: &[CurvePoint],
) -> Result<CurveCalibrationResult> {
    if observed.len() < 4 {
        return Err(PricingError::InvalidMarketData(
            "at least 4 tenor observations required to calibrate Nelson-Siegel".into(),
        ));
    }

    let fit_for_tau = |tau: f64| -> Option<(NelsonSiegelParams, f64, f64)> {
        let mut ata = [[0.0f64; 3]; 3];
        let mut atb = [0.0f64; 3];
        for p in observed {
            let x = p.tenor_years / tau;
            let f1 = (1.0 - (-x).exp()) / x;
            let f2 = f1 - (-x).exp();
            let row = [1.0, f1, f2];
            for i in 0..3 {
                atb[i] += row[i] * p.zero_rate;
                for j in 0..3 {
                    ata[i][j] += row[i] * row[j];
                }
            }
        }
        // Tiny Tikhonov ridge for numerical stability on collinear short grids
        for i in 0..3 {
            ata[i][i] += 1e-12;
        }
        let beta = solve_3x3(ata, atb)?;
        let params = NelsonSiegelParams {
            beta0: beta[0],
            beta1: beta[1],
            beta2: beta[2],
            tau,
        };
        let mut sse = 0.0;
        let mut max_err = 0.0f64;
        for p in observed {
            let err = (params.zero_rate(p.tenor_years) - p.zero_rate).abs();
            sse += err * err;
            max_err = max_err.max(err);
        }
        let rmse = (sse / observed.len() as f64).sqrt();
        Some((params, rmse, max_err))
    };

    // Coarse scan + Golden-Section refinement on [0.25, 10.0]
    let mut best_tau = 2.0f64;
    let mut best_rmse = f64::INFINITY;
    for i in 0..=40 {
        let tau = 0.25 + (i as f64) * 0.25;
        if let Some((_, rmse, _)) = fit_for_tau(tau) {
            if rmse < best_rmse {
                best_rmse = rmse;
                best_tau = tau;
            }
        }
    }

    let mut a = (best_tau - 0.5).max(0.15);
    let mut b = (best_tau + 0.5).min(12.0);
    let phi = 0.5 * (5.0f64.sqrt() - 1.0);
    let mut c = b - phi * (b - a);
    let mut d = a + phi * (b - a);
    let mut fc = fit_for_tau(c).map_or(f64::INFINITY, |x| x.1);
    let mut fd = fit_for_tau(d).map_or(f64::INFINITY, |x| x.1);

    for _ in 0..50 {
        if fc < fd {
            b = d;
            d = c;
            fd = fc;
            c = b - phi * (b - a);
            fc = fit_for_tau(c).map_or(f64::INFINITY, |x| x.1);
        } else {
            a = c;
            c = d;
            fc = fd;
            d = a + phi * (b - a);
            fd = fit_for_tau(d).map_or(f64::INFINITY, |x| x.1);
        }
    }

    let tau_opt = 0.5 * (a + b);
    let (params, rmse, max_err) = fit_for_tau(tau_opt).ok_or_else(|| {
        PricingError::InvalidMarketData("singular normal matrix during Nelson-Siegel fit".into())
    })?;
    let curve = YieldCurve::from_nelson_siegel(as_of, params)?;
    Ok(CurveCalibrationResult {
        params,
        curve,
        rmse_bps: rmse * 10_000.0,
        max_abs_error_bps: max_err * 10_000.0,
    })
}

fn solve_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    for col in 0..3 {
        let mut pivot = col;
        for row in (col + 1)..3 {
            if a[row][col].abs() > a[pivot][col].abs() {
                pivot = row;
            }
        }
        if a[pivot][col].abs() < 1e-18 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        let div = a[col][col];
        for j in col..3 {
            a[col][j] /= div;
        }
        b[col] /= div;
        for row in 0..3 {
            if row != col {
                let factor = a[row][col];
                for j in col..3 {
                    a[row][j] -= factor * a[col][j];
                }
                b[row] -= factor * b[col];
            }
        }
    }
    Some(b)
}

#[inline]
fn eval_points_df(
    points: &[CurvePoint],
    slopes: &[f64],
    interp: CurveInterpolation,
    t: f64,
) -> f64 {
    match interp {
        CurveInterpolation::LogLinearDiscount => eval_log_linear_df(points, t),
        CurveInterpolation::LinearZeroRate => (-eval_linear_zero(points, t) * t).exp(),
        CurveInterpolation::MonotoneCubicHermite => {
            if slopes.len() == points.len() {
                (-eval_pchip_zero(points, slopes, t) * t).exp()
            } else {
                (-eval_linear_zero(points, t) * t).exp()
            }
        }
    }
}

#[inline]
fn eval_log_linear_df(points: &[CurvePoint], t: f64) -> f64 {
    if t <= points[0].tenor_years {
        return (-points[0].zero_rate * t).exp();
    }
    let last = points[points.len() - 1];
    if t >= last.tenor_years {
        return (-last.zero_rate * t).exp();
    }
    let idx = points.partition_point(|p| p.tenor_years < t);
    let p0 = points[idx - 1];
    let p1 = points[idx];
    let ln_df0 = -p0.zero_rate * p0.tenor_years;
    let ln_df1 = -p1.zero_rate * p1.tenor_years;
    let w = (t - p0.tenor_years) / (p1.tenor_years - p0.tenor_years);
    (ln_df0 + w * (ln_df1 - ln_df0)).exp()
}

#[inline]
fn eval_linear_zero(points: &[CurvePoint], t: f64) -> f64 {
    if t <= points[0].tenor_years {
        return points[0].zero_rate;
    }
    let last = points[points.len() - 1];
    if t >= last.tenor_years {
        return last.zero_rate;
    }
    let idx = points.partition_point(|p| p.tenor_years < t);
    let p0 = points[idx - 1];
    let p1 = points[idx];
    let w = (t - p0.tenor_years) / (p1.tenor_years - p0.tenor_years);
    p0.zero_rate + w * (p1.zero_rate - p0.zero_rate)
}

#[inline]
fn eval_pchip_zero(points: &[CurvePoint], slopes: &[f64], t: f64) -> f64 {
    if t <= points[0].tenor_years {
        return points[0].zero_rate;
    }
    let last = points[points.len() - 1];
    if t >= last.tenor_years {
        return last.zero_rate;
    }
    let idx = points.partition_point(|p| p.tenor_years < t);
    let i = idx - 1;
    let h = points[i + 1].tenor_years - points[i].tenor_years;
    let s = (t - points[i].tenor_years) / h;
    let s2 = s * s;
    let s3 = s2 * s;
    let h00 = 2.0 * s3 - 3.0 * s2 + 1.0;
    let h10 = s3 - 2.0 * s2 + s;
    let h01 = -2.0 * s3 + 3.0 * s2;
    let h11 = s3 - s2;
    h00 * points[i].zero_rate
        + h10 * h * slopes[i]
        + h01 * points[i + 1].zero_rate
        + h11 * h * slopes[i + 1]
}

/// Market snapshot with deterministic stale-quote validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketSnapshot {
    pub settlement_date: NaiveDate,
    pub benchmark_curve: YieldCurve,
    #[serde(default)]
    pub quote_age_seconds: u64,
    #[serde(default = "default_max_age")]
    pub max_quote_age_seconds: u64,
}

fn default_max_age() -> u64 {
    300
}

impl MarketSnapshot {
    pub fn validate(&self) -> Result<()> {
        if self.quote_age_seconds > self.max_quote_age_seconds {
            return Err(PricingError::InvalidMarketData(format!(
                "stale market snapshot: quote age {}s exceeds threshold {}s",
                self.quote_age_seconds, self.max_quote_age_seconds
            )));
        }
        Ok(())
    }
}
