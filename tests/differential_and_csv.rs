use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::io::Cursor;

use yubi_bond_engine::calendar::{BusinessDayConvention, Calendar};
use yubi_bond_engine::daycount::{DayCountConvention, Frequency};
use yubi_bond_engine::ingest::{price_csv_stream, price_ndjson_stream};
use yubi_bond_engine::instrument::{AmortizationSpec, BondSpec, CouponSpec, StubRule};
use yubi_bond_engine::market::{NelsonSiegelParams, YieldCurve};
use yubi_bond_engine::pricing::{
    compute_par_asset_swap_spread_bps, convert_yield_basis, price_from_dual_curves,
    price_from_yield, Compounding, YieldBasis,
};
use yubi_bond_engine::server::route_http_request;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

#[test]
fn test_closed_form_annuity_differential_oracle() {
    let settle = d(2026, 1, 15);
    let cases = [
        (1000i64, 0.06, 0.07, 5i32, Frequency::SemiAnnual),
        (1000i64, 0.085, 0.055, 10i32, Frequency::Annual),
        (5000i64, 0.04, 0.09, 3i32, Frequency::Quarterly),
        (2500i64, 0.0725, 0.0725, 7i32, Frequency::Monthly),
    ];

    for (face, c_rate, ytm, years, freq) in cases {
        let bond = BondSpec {
            id: "ORACLE".into(),
            face_value: Decimal::from(face),
            issue_date: settle,
            dated_date: None,
            first_coupon_date: None,
            penultimate_coupon_date: None,
            maturity_date: d(2026 + years, 1, 15),
            coupon: CouponSpec::Fixed {
                rate: Decimal::from_f64_retain(c_rate).unwrap(),
            },
            frequency: freq,
            day_count: DayCountConvention::ActActICMA,
            calendar: Calendar::WeekendOnly,
            accrual_bdc: BusinessDayConvention::Unadjusted,
            payment_bdc: BusinessDayConvention::Unadjusted,
            preserve_eom: false,
            stub_rule: StubRule::BackwardShortFirst,
            redemption_pct: Decimal::from(100),
            amortization: AmortizationSpec::Bullet,
            ex_dividend_days: 0,
            embedded_options: Vec::new(),
            inflation_index_ratio: None,
            deflation_floor_at_maturity: true,
        };

        let out = price_from_yield(&bond, settle, ytm, Compounding::Periodic, None).unwrap();

        // Independent closed-form geometric series formula on coupon date
        let m = freq.periods_per_year() as f64;
        let n = (years as f64) * m;
        let r = ytm / m;
        let c = (face as f64) * c_rate / m;
        let pv_oracle = c * (1.0 - (1.0 + r).powf(-n)) / r + (face as f64) * (1.0 + r).powf(-n);

        assert!(
            (out.clean_price - pv_oracle).abs() < 1e-8,
            "oracle mismatch: engine={}, oracle={pv_oracle}",
            out.clean_price
        );
    }
}

#[test]
fn test_dual_curve_frn_zero_spread_par_theorem_and_asw() {
    let settle = d(2026, 6, 15);
    let ois_curve = YieldCurve::from_nelson_siegel(
        settle,
        NelsonSiegelParams {
            beta0: 0.065,
            beta1: -0.012,
            beta2: 0.008,
            tau: 1.8,
        },
    )
    .unwrap();
    let fwd_curve = YieldCurve::from_nelson_siegel(
        settle,
        NelsonSiegelParams {
            beta0: 0.072,
            beta1: -0.010,
            beta2: 0.009,
            tau: 2.0,
        },
    )
    .unwrap();

    // Unfloored, uncapped zero-spread FRN on reset date
    let frn = BondSpec {
        id: "FRN-PAR-THEOREM".into(),
        face_value: Decimal::from(1000),
        issue_date: settle,
        dated_date: None,
        first_coupon_date: None,
        penultimate_coupon_date: None,
        maturity_date: d(2030, 6, 15),
        coupon: CouponSpec::Floating {
            spread: Decimal::ZERO,
            floor: None,
            cap: None,
            index_rate: Decimal::new(65, 3),
        },
        frequency: Frequency::Quarterly,
        day_count: DayCountConvention::Act365Fixed,
        calendar: Calendar::WeekendOnly,
        accrual_bdc: BusinessDayConvention::Unadjusted,
        payment_bdc: BusinessDayConvention::Unadjusted,
        preserve_eom: false,
        stub_rule: StubRule::BackwardShortFirst,
        redemption_pct: Decimal::from(100),
        amortization: AmortizationSpec::Bullet,
        ex_dividend_days: 0,
        embedded_options: Vec::new(),
        inflation_index_ratio: None,
        deflation_floor_at_maturity: true,
    };

    // Single-curve telescoping theorem: P_dirty == face_value identically
    let single_curve_out =
        price_from_dual_curves(&frn, settle, &ois_curve, &ois_curve, 0.0, Compounding::Periodic)
            .unwrap();
    assert!(
        (single_curve_out.dirty_price - 1000.0).abs() < 1e-8,
        "FRN par theorem failed: got {}",
        single_curve_out.dirty_price
    );

    // Dual-curve: projecting higher MIBOR forwards while discounting on lower OIS prices FRN above par
    let dual_out =
        price_from_dual_curves(&frn, settle, &ois_curve, &fwd_curve, 0.0, Compounding::Periodic)
            .unwrap();
    assert!(dual_out.dirty_price > 1000.0);

    // Par-Par Asset Swap Spread: fixed bond priced at OIS theoretical price has ASW == 0 bps
    let fixed_bond = BondSpec {
        coupon: CouponSpec::Fixed {
            rate: Decimal::new(700, 4),
        },
        ..frn
    };
    let ois_fair =
        price_from_dual_curves(&fixed_bond, settle, &ois_curve, &ois_curve, 0.0, Compounding::Periodic)
            .unwrap();
    let asw_zero =
        compute_par_asset_swap_spread_bps(&fixed_bond, settle, ois_fair.clean_price, &ois_curve)
            .unwrap();
    assert!(asw_zero.abs() < 1e-9, "expected ASW=0bps, got {asw_zero}");

    // Discounted market price gives positive ASW spread
    let asw_cheap =
        compute_par_asset_swap_spread_bps(&fixed_bond, settle, ois_fair.clean_price - 20.0, &ois_curve)
            .unwrap();
    assert!(asw_cheap > 40.0);
}

#[test]
fn test_yield_basis_conversion_roundtrip_parity() {
    let y_semi = 0.0725;
    let y_ann =
        convert_yield_basis(y_semi, YieldBasis::NominalPeriodic(2), YieldBasis::AnnualEffective)
            .unwrap();
    let y_cont = convert_yield_basis(y_ann, YieldBasis::AnnualEffective, YieldBasis::Continuous).unwrap();
    let y_back =
        convert_yield_basis(y_cont, YieldBasis::Continuous, YieldBasis::NominalPeriodic(2)).unwrap();
    assert!((y_back - y_semi).abs() < 1e-13);
    assert!(y_ann > y_semi && y_semi > y_cont);
}

#[test]
fn test_csv_and_ndjson_streaming_ingestion_and_schedule_route() {
    let csv_data = "\
id,face_value,issue_date,maturity_date,coupon_rate,frequency,day_count,settlement_date,quote_mode,quote_value
CSV-GSEC-1,1000,2023-08-14,2033-08-14,0.0718,SemiAnnual,Act365Fixed,2026-06-15,Yield,0.0712
CSV-US-2,1000,2024-01-15,2031-01-15,0.05875,SemiAnnual,Thirty360US,2026-06-15,CleanPrice,985.50
CSV-ZCB-3,1000,2022-02-28,2032-02-29,0,Annual,ActActISDA,2026-06-15,Yield,0.0795
";
    let mut csv_out = Vec::new();
    let outputs = price_csv_stream(Cursor::new(csv_data.as_bytes()), &mut csv_out, None).unwrap();
    assert_eq!(outputs.len(), 3);
    let out_str = String::from_utf8(csv_out).unwrap();
    assert!(out_str.contains("CSV-GSEC-1"));
    assert!(out_str.contains("CSV-US-2"));
    assert!(out_str.contains("CSV-ZCB-3"));

    // NDJSON streaming test
    let ndjson_line = serde_json::json!({
        "bond": {
            "id": "NDJSON-1",
            "face_value": "1000",
            "issue_date": "2024-01-15",
            "maturity_date": "2029-01-15",
            "coupon": { "Fixed": { "rate": "0.075" } },
            "frequency": "SemiAnnual",
            "day_count": "Act365Fixed"
        },
        "settlement_date": "2026-06-15",
        "quote": { "Yield": 0.075 },
        "compounding": "Periodic"
    })
    .to_string();
    let mut nd_out = Vec::new();
    let nd_res = price_ndjson_stream(Cursor::new(ndjson_line.as_bytes()), &mut nd_out, None).unwrap();
    assert_eq!(nd_res.len(), 1);

    // /v1/schedule route check
    let sched_req = serde_json::json!({
        "bond": {
            "id": "SCHED-API",
            "face_value": "1000",
            "issue_date": "2025-01-15",
            "maturity_date": "2027-01-15",
            "coupon": { "Fixed": { "rate": "0.08" } },
            "frequency": "SemiAnnual",
            "day_count": "ActActICMA"
        },
        "settlement_date": "2026-06-15"
    })
    .to_string();
    let (st, _, body) = route_http_request("POST", "/v1/schedule", &sched_req);
    assert_eq!(st, 200, "schedule route failed: {body}");
    assert!(body.contains("cashflows"));
}
