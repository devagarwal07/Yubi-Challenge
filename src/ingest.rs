use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::io::{BufRead, Write};
use std::str::FromStr;

use crate::batch::{price_batch_parallel, BatchPricingJob, QuoteInput};
use crate::calendar::{BusinessDayConvention, Calendar};
use crate::daycount::{DayCountConvention, Frequency};
use crate::error::{PricingError, Result};
use crate::instrument::{AmortizationSpec, BondSpec, CouponSpec, StubRule};
use crate::market::YieldCurve;
use crate::pricing::{Compounding, PricingOutput};

/// Parses a CSV stream of out-of-sample bond records, runs parallel deterministic valuation,
/// and writes structured CSV analytics outputs.
///
/// Expected header/columns (10 fields):
/// `id,face_value,issue_date,maturity_date,coupon_rate,frequency,day_count,settlement_date,quote_mode,quote_value`
pub fn price_csv_stream<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    curve: Option<&YieldCurve>,
) -> Result<Vec<PricingOutput>> {
    let mut jobs = Vec::new();
    for (line_idx, line_res) in reader.lines().enumerate() {
        let raw = line_res.map_err(|e| PricingError::Serialization(e.to_string()))?;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line_idx == 0 && line.to_ascii_lowercase().starts_with("id,") {
            continue;
        }
        jobs.push(parse_csv_job_line(line, line_idx + 1)?);
    }

    let res = price_batch_parallel(&jobs, curve)?;
    writeln!(
        writer,
        "id,settlement_date,clean_price,dirty_price,accrued_interest,ytm,modified_duration,dv01_per_100,convexity,wal"
    )
    .map_err(|e| PricingError::Serialization(e.to_string()))?;

    for o in &res.outputs {
        writeln!(
            writer,
            "{},{},{:.8},{:.8},{:.8},{:.8},{:.8},{:.8},{:.8},{:.6}",
            o.bond_id,
            o.settlement_date,
            o.clean_price,
            o.dirty_price,
            o.accrued_interest,
            o.ytm,
            o.modified_duration,
            o.dv01_per_100,
            o.convexity,
            o.weighted_average_life
        )
        .map_err(|e| PricingError::Serialization(e.to_string()))?;
    }
    Ok(res.outputs)
}

/// Parses a newline-delimited JSON (`NDJSON`) stream of `BatchPricingJob` items and returns outputs.
pub fn price_ndjson_stream<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    curve: Option<&YieldCurve>,
) -> Result<Vec<PricingOutput>> {
    let mut jobs = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let raw = line_res.map_err(|e| PricingError::Serialization(e.to_string()))?;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let job: BatchPricingJob = serde_json::from_str(line).map_err(|e| {
            PricingError::Serialization(format!("NDJSON parse error on line {}: {e}", idx + 1))
        })?;
        jobs.push(job);
    }
    let res = price_batch_parallel(&jobs, curve)?;
    for o in &res.outputs {
        let json = serde_json::to_string(o).map_err(|e| PricingError::Serialization(e.to_string()))?;
        writeln!(writer, "{json}").map_err(|e| PricingError::Serialization(e.to_string()))?;
    }
    Ok(res.outputs)
}

fn parse_csv_job_line(line: &str, line_no: usize) -> Result<BatchPricingJob> {
    let cols: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
    if cols.len() != 10 {
        return Err(PricingError::Serialization(format!(
            "CSV line {line_no} expected 10 columns, got {}",
            cols.len()
        )));
    }
    let face_value = Decimal::from_str(cols[1]).map_err(|e| {
        PricingError::InvalidInstrument(format!("CSV line {line_no} bad face_value: {e}"))
    })?;
    let issue_date = NaiveDate::parse_from_str(cols[2], "%Y-%m-%d").map_err(|e| {
        PricingError::InvalidDates(format!("CSV line {line_no} bad issue_date: {e}"))
    })?;
    let maturity_date = NaiveDate::parse_from_str(cols[3], "%Y-%m-%d").map_err(|e| {
        PricingError::InvalidDates(format!("CSV line {line_no} bad maturity_date: {e}"))
    })?;
    let cpn_rate = Decimal::from_str(cols[4]).map_err(|e| {
        PricingError::InvalidInstrument(format!("CSV line {line_no} bad coupon_rate: {e}"))
    })?;
    let frequency = match cols[5].to_ascii_lowercase().as_str() {
        "annual" | "1" => Frequency::Annual,
        "semiannual" | "semi-annual" | "2" => Frequency::SemiAnnual,
        "quarterly" | "4" => Frequency::Quarterly,
        "monthly" | "12" => Frequency::Monthly,
        other => {
            return Err(PricingError::InvalidInstrument(format!(
                "CSV line {line_no} unknown frequency '{other}'"
            )))
        }
    };
    let day_count = match cols[6].to_ascii_lowercase().as_str() {
        "act360" | "act/360" => DayCountConvention::Act360,
        "act365fixed" | "act/365" | "act/365f" => DayCountConvention::Act365Fixed,
        "actactisda" | "act/act_isda" => DayCountConvention::ActActISDA,
        "actacticma" | "act/act" | "act/act_icma" => DayCountConvention::ActActICMA,
        "thirty360us" | "30/360" => DayCountConvention::Thirty360US,
        "thirtye360" | "30e/360" => DayCountConvention::ThirtyE360,
        "thirtye360isda" | "30e/360_isda" => DayCountConvention::ThirtyE360ISDA,
        other => {
            return Err(PricingError::InvalidInstrument(format!(
                "CSV line {line_no} unknown day_count '{other}'"
            )))
        }
    };
    let settlement_date = NaiveDate::parse_from_str(cols[7], "%Y-%m-%d").map_err(|e| {
        PricingError::InvalidDates(format!("CSV line {line_no} bad settlement_date: {e}"))
    })?;
    let quote_val: f64 = cols[9].parse().map_err(|e| {
        PricingError::InvalidMarketData(format!("CSV line {line_no} bad quote_value: {e}"))
    })?;
    let quote = match cols[8].to_ascii_lowercase().as_str() {
        "yield" | "ytm" => QuoteInput::Yield(quote_val),
        "clean" | "cleanprice" | "clean_price" => QuoteInput::CleanPrice(quote_val),
        "zspread" | "z_spread" => QuoteInput::ZSpread(quote_val),
        other => {
            return Err(PricingError::InvalidMarketData(format!(
                "CSV line {line_no} unknown quote_mode '{other}'"
            )))
        }
    };

    let coupon = if cpn_rate == Decimal::ZERO {
        CouponSpec::Zero
    } else {
        CouponSpec::Fixed { rate: cpn_rate }
    };

    let bond = BondSpec {
        id: cols[0].to_string(),
        face_value,
        issue_date,
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date,
        coupon,
        frequency,
        day_count,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::ModifiedFollowing,
        preserve_eom: true,
        stub_rule: StubRule::BackwardShortFirst,
        redemption_pct: Decimal::from(100),
        amortization: AmortizationSpec::Bullet,
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    };

    Ok(BatchPricingJob {
        bond,
        settlement_date,
        quote,
        compounding: Compounding::Periodic,
    })
}
