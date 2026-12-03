use thiserror::Error;

/// Canonical error types for deterministic fixed-income pricing and analytics.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PricingError {
    #[error("invalid date configuration: {0}")]
    InvalidDates(String),

    #[error("invalid instrument specification: {0}")]
    InvalidInstrument(String),

    #[error("invalid market data: {0}")]
    InvalidMarketData(String),

    #[error("numeric overflow or precision failure in {context}")]
    NumericOverflow { context: &'static str },

    #[error("root-finding solver failed to converge for {target} after {iterations} iterations (residual={residual})")]
    ConvergenceFailure {
        target: &'static str,
        iterations: u32,
        residual: String,
    },

    #[error("invalid demand schedule: {0}")]
    InvalidDemandCurve(String),

    #[error("io or serialization error: {0}")]
    Serialization(String),
}

pub type Result<T> = std::result::Result<T, PricingError>;
