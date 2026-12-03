/// Self-contained zero-dependency HTML5 + SVG Fixed-Income & Demand Elasticity Workbench UI.
pub const WORKBENCH_HTML: &str = r####"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>Yubi Fixed-Income & Demand Elasticity Workbench</title>
<style>
  :root {
    --bg: #0b1020; --panel: #131a2e; --border: #253052; --text: #e6ecff;
    --muted: #93a3c8; --accent: #38bdf8; --good: #22c55e; --warn: #f59e0b;
  }
  * { box-sizing: border-box; font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; }
  body { margin: 0; background: var(--bg); color: var(--text); padding: 20px; }
  header { display: flex; justify-content: space-between; align-items: center; border-bottom: 1px solid var(--border); padding-bottom: 14px; margin-bottom: 20px; }
  h1 { font-size: 1.25rem; margin: 0; }
  .badge { background: rgba(56,189,248,.15); color: var(--accent); padding: 4px 10px; border-radius: 999px; font-size: 0.78rem; border: 1px solid rgba(56,189,248,.35); }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(360px, 1fr)); gap: 18px; }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 16px; }
  .card h2 { font-size: 1rem; margin: 0 0 12px 0; color: var(--accent); }
  .form-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; }
  label { display: block; font-size: 0.75rem; color: var(--muted); margin-bottom: 4px; }
  input, select { width: 100%; background: #0c1222; color: var(--text); border: 1px solid var(--border); border-radius: 6px; padding: 7px 9px; font-size: 0.85rem; }
  button { margin-top: 12px; background: var(--accent); color: #05111e; border: 0; border-radius: 6px; padding: 8px 14px; font-weight: 600; cursor: pointer; font-size: 0.85rem; }
  button:hover { opacity: 0.9; }
  .metrics { display: grid; grid-template-columns: repeat(3, 1fr); gap: 8px; margin-top: 12px; }
  .metric { background: #0c1222; border: 1px solid var(--border); border-radius: 6px; padding: 8px; }
  .metric .k { font-size: 0.7rem; color: var(--muted); }
  .metric .v { font-size: 0.98rem; font-weight: 600; margin-top: 2px; font-variant-numeric: tabular-nums; }
  svg { width: 100%; height: 190px; background: #0c1222; border: 1px solid var(--border); border-radius: 6px; margin-top: 10px; }
  table { width: 100%; border-collapse: collapse; margin-top: 10px; font-size: 0.78rem; }
  th, td { text-align: left; padding: 6px 8px; border-bottom: 1px solid var(--border); font-variant-numeric: tabular-nums; }
  th { color: var(--muted); font-weight: 600; }
  .pass { color: var(--good); font-weight: 600; }
</style>
</head>
<body>
<header>
  <div>
    <h1>Yubi Fixed-Income Pricing, OAS &amp; Demand Elasticity Workbench</h1>
    <div style="font-size:0.8rem;color:var(--muted);margin-top:3px;">128-bit Decimal Schedules • Halley/Brent Root-Finder • KWF Binomial OAS • Dutch Auction Clearing</div>
  </div>
  <span class="badge" id="statusBadge">Connecting...</span>
</header>

<div class="grid">
  <div class="card">
    <h2>1. Live Bond Pricer &amp; Convexity Curve</h2>
    <div class="form-grid">
      <div><label>Face Value</label><input id="face" type="number" value="1000" /></div>
      <div><label>Annual Coupon (%)</label><input id="coupon" type="number" step="0.05" value="7.18" /></div>
      <div><label>Maturity Date</label><input id="maturity" type="date" value="2033-08-14" /></div>
      <div><label>Yield to Maturity (%)</label><input id="ytm" type="number" step="0.05" value="7.12" /></div>
      <div><label>Day-Count Convention</label>
        <select id="daycount">
          <option value="Act365Fixed" selected>Act/365 Fixed (India G-Sec)</option>
          <option value="ActActICMA">Act/Act ICMA</option>
          <option value="Thirty360US">30/360 US</option>
          <option value="Act360">Act/360</option>
          <option value="ActActISDA">Act/Act ISDA</option>
        </select>
      </div>
      <div><label>Frequency</label>
        <select id="freq">
          <option value="SemiAnnual" selected>Semi-Annual</option>
          <option value="Annual">Annual</option>
          <option value="Quarterly">Quarterly</option>
          <option value="Monthly">Monthly</option>
        </select>
      </div>
    </div>
    <button onclick="runLivePrice()">Price Bond, Schedule &amp; Convexity</button>
    <div class="metrics" id="priceMetrics"></div>
    <svg id="pvCurve" viewBox="0 0 420 180"></svg>
    <table id="schedTable"><thead><tr><th>Pay Date</th><th>Notional</th><th>Coupon</th><th>Principal</th></tr></thead><tbody></tbody></table>
  </div>

  <div class="card">
    <h2>2. Primary Auction Clearing &amp; Demand Elasticity</h2>
    <div class="form-grid">
      <div><label>Target Issue Supply (INR/USD)</label><input id="supply" type="number" value="500000000" /></div>
      <div><label>Yield Semi-Elasticity (eta_y)</label><input id="etaY" type="number" value="145" /></div>
    </div>
    <button onclick="runAuctionClear()">Clear Dutch Auction &amp; Plot Demand</button>
    <div class="metrics" id="auctionMetrics"></div>
    <svg id="demandCurve" viewBox="0 0 420 180"></svg>
    <table id="allocTable"><thead><tr><th>Bidder</th><th>Limit Px %</th><th>Requested</th><th>Allocated</th></tr></thead><tbody></tbody></table>
  </div>

  <div class="card" style="grid-column: 1 / -1;">
    <h2>3. Portfolio Stress Testing, OAS &amp; Invariant Audit</h2>
    <button onclick="loadBenchmarkSample()">Refresh Evaluation Portfolio, OAS &amp; Stress Scenarios</button>
    <div id="stressContainer"></div>
  </div>
</div>

<script>
const SETTLE = "2026-06-15";

function buildBondSpec() {
  const rate = (parseFloat(document.getElementById("coupon").value) / 100).toFixed(6);
  return {
    id: "LIVE-WORKBENCH-BOND",
    face_value: String(document.getElementById("face").value),
    issue_date: "2023-08-14",
    maturity_date: document.getElementById("maturity").value,
    coupon: { Fixed: { rate } },
    frequency: document.getElementById("freq").value,
    day_count: document.getElementById("daycount").value,
    calendar: "WeekendOnly",
    accrual_bdc: "Unadjusted",
    payment_bdc: "ModifiedFollowing",
    preserve_eom: true,
    stub_rule: "BackwardShortFirst",
    redemption_pct: "100",
    amortization: "Bullet",
    ex_dividend_days: 0,
    embedded_options: []
  };
}

function renderMetrics(elId, pairs) {
  document.getElementById(elId).innerHTML = pairs.map(([k, v]) =>
    `<div class="metric"><div class="k">${k}</div><div class="v">${v}</div></div>`
  ).join("");
}

function drawPolyline(svgId, pts, xLabel, yLabel) {
  const svg = document.getElementById(svgId);
  const xs = pts.map(p => p[0]), ys = pts.map(p => p[1]);
  const minX = Math.min(...xs), maxX = Math.max(...xs);
  const minY = Math.min(...ys), maxY = Math.max(...ys);
  const pad = 28, W = 420, H = 180;
  const sx = x => pad + ((x - minX) / (maxX - minX || 1)) * (W - 2 * pad);
  const sy = y => H - pad - ((y - minY) / (maxY - minY || 1)) * (H - 2 * pad);
  const poly = pts.map(p => `${sx(p[0]).toFixed(1)},${sy(p[1]).toFixed(1)}`).join(" ");
  svg.innerHTML = `
    <line x1="${pad}" y1="${H-pad}" x2="${W-pad}" y2="${H-pad}" stroke="#253052"/>
    <line x1="${pad}" y1="${pad}" x2="${pad}" y2="${H-pad}" stroke="#253052"/>
    <polyline fill="none" stroke="#38bdf8" stroke-width="2.4" points="${poly}" />
    <text x="${W/2}" y="${H-6}" fill="#93a3c8" font-size="10" text-anchor="middle">${xLabel} (${minX.toFixed(2)} .. ${maxX.toFixed(2)})</text>
    <text x="6" y="14" fill="#93a3c8" font-size="10">${yLabel} (${minY.toFixed(1)} .. ${maxY.toFixed(1)})</text>
  `;
}

async function runLivePrice() {
  const bond = buildBondSpec();
  const y = parseFloat(document.getElementById("ytm").value) / 100;
  const res = await fetch("/v1/price", {
    method: "POST", headers: {"Content-Type":"application/json"},
    body: JSON.stringify({ job: { bond, settlement_date: SETTLE, quote: { Yield: y }, compounding: "Periodic" } })
  });
  const out = await res.json();
  renderMetrics("priceMetrics", [
    ["Clean Price", out.clean_price.toFixed(4)],
    ["Dirty Price", out.dirty_price.toFixed(4)],
    ["Accrued Int.", out.accrued_interest.toFixed(4)],
    ["Mod Duration", out.modified_duration.toFixed(4)],
    ["DV01 / 100", out.dv01_per_100.toFixed(4)],
    ["Convexity", out.convexity.toFixed(2)],
  ]);

  const jobs = [];
  for (let i = -6; i <= 6; i++) {
    const yy = Math.max(0.005, y + i * 0.005);
    jobs.push({ bond, settlement_date: SETTLE, quote: { Yield: yy }, compounding: "Periodic" });
  }
  const bRes = await fetch("/v1/batch", {
    method: "POST", headers: {"Content-Type":"application/json"},
    body: JSON.stringify({ jobs })
  });
  const bOut = await bRes.json();
  const pts = bOut.outputs.map(o => [o.ytm * 100, o.clean_price]);
  drawPolyline("pvCurve", pts, "YTM %", "Clean Price");

  const sRes = await fetch("/v1/schedule", {
    method: "POST", headers: {"Content-Type":"application/json"},
    body: JSON.stringify({ bond, settlement_date: SETTLE })
  });
  const sched = await sRes.json();
  document.querySelector("#schedTable tbody").innerHTML = sched.cashflows.slice(0, 6).map(cf =>
    `<tr><td>${cf.payment_date}</td><td>${parseFloat(cf.remaining_notional_before).toFixed(0)}</td><td>${parseFloat(cf.coupon_amount).toFixed(2)}</td><td>${parseFloat(cf.principal_amount).toFixed(2)}</td></tr>`
  ).join("");
}

async function runAuctionClear() {
  const bond = buildBondSpec();
  const supply = parseFloat(document.getElementById("supply").value);
  const bids = [
    { bidder_id: "INST-MF-ALPHA", limit_clean_price_pct: 100.85, quantity: 120000000 },
    { bidder_id: "INST-INS-BETA", limit_clean_price_pct: 100.40, quantity: 180000000 },
    { bidder_id: "BANK-TREASURY-GAMMA", limit_clean_price_pct: 99.95, quantity: 250000000 },
    { bidder_id: "PENSION-DELTA", limit_clean_price_pct: 99.95, quantity: 150000000 },
    { bidder_id: "HF-CREDIT-EPSILON", limit_clean_price_pct: 99.20, quantity: 300000000 }
  ];
  const res = await fetch("/v1/elasticity/clear", {
    method: "POST", headers: {"Content-Type":"application/json"},
    body: JSON.stringify({ bond, settlement_date: SETTLE, target_supply: supply, bids })
  });
  const a = await res.json();
  renderMetrics("auctionMetrics", [
    ["Clearing Px %", a.clearing_clean_price_pct.toFixed(4) + "%"],
    ["Clearing YTM", (a.clearing_ytm * 100).toFixed(3) + "%"],
    ["Bid-to-Cover", a.bid_to_cover.toFixed(2) + "x"],
    ["Yield Tail", a.yield_tail_bps.toFixed(2) + " bps"],
    ["Arc Elasticity", a.arc_price_elasticity.toFixed(2)],
    ["Total Alloc", (a.total_allocated / 1e6).toFixed(1) + "M"],
  ]);
  document.querySelector("#allocTable tbody").innerHTML = a.allocations.map(x =>
    `<tr><td>${x.bidder_id}</td><td>${x.limit_clean_price_pct.toFixed(2)}</td><td>${(x.requested_quantity/1e6).toFixed(1)}M</td><td>${(x.allocated_quantity/1e6).toFixed(1)}M</td></tr>`
  ).join("");
  const levels = [99.2, 99.6, 99.95, 100.4, 100.85];
  const dPts = levels.map(p => [p, bids.filter(b => b.limit_clean_price_pct >= p).reduce((s,b)=>s+b.quantity,0)/1e6]);
  drawPolyline("demandCurve", dPts, "Clean Price %", "Cum. Demand (M)");
}

async function loadBenchmarkSample() {
  const h = await fetch("/health");
  const hj = await h.json();
  document.getElementById("statusBadge").textContent = `${hj.engine} v${hj.version} (ONLINE)`;
  const r = await fetch("/v1/sample");
  const data = await r.json();
  const invRows = data.invariants.map(i =>
    `<tr><td class="pass">${i.passed ? "PASS" : "FAIL"}</td><td>${i.name}</td><td>${i.max_observed_residual.toExponential(3)}</td><td>${i.detail}</td></tr>`
  ).join("");
  const stressRows = (data.stress_scenarios || []).map(s =>
    `<tr><td>${s.scenario_name}</td><td>${s.actual_pnl.toFixed(2)}</td><td>${s.actual_pnl_pct.toFixed(3)}%</td><td>${s.taylor_attribution_residual !== null ? s.taylor_attribution_residual.toFixed(4) : "N/A (Non-Parallel)"}</td></tr>`
  ).join("");
  const oas = data.callable_oas;
  const cr = data.credit_risk_analysis;
  const vr = data.factor_var_report;
  const oasHtml = oas ? `<div class="metrics" style="margin-bottom:10px;">
    <div class="metric"><div class="k">Callable OAS</div><div class="v">${oas.oas_bps.toFixed(2)} bps</div></div>
    <div class="metric"><div class="k">Embedded Option Val</div><div class="v">${oas.embedded_option_value.toFixed(4)}</div></div>
    <div class="metric"><div class="k">Effective Duration</div><div class="v">${oas.effective_duration.toFixed(4)}</div></div>
    <div class="metric"><div class="k">Credit CVA / CS01</div><div class="v">${cr ? cr.credit_loss_adjustment.toFixed(2) + " / " + cr.cs01_position.toFixed(2) : "N/A"}</div></div>
    <div class="metric"><div class="k">QMC 99% VaR / CVaR</div><div class="v">${vr ? vr.var_99.toFixed(0) + " / " + vr.cvar_99.toFixed(0) : "N/A"}</div></div>
    <div class="metric"><div class="k">NS Curve Fit RMSE</div><div class="v">${data.curve_calibration_rmse_bps.toExponential(2)} bps</div></div>
  </div>` : "";
  document.getElementById("stressContainer").innerHTML = oasHtml +
    `<table><thead><tr><th>Stress Scenario</th><th>Actual PnL</th><th>PnL %</th><th>Taylor Residual</th></tr></thead><tbody>${stressRows}</tbody></table>` +
    `<table><thead><tr><th>Status</th><th>System Invariant</th><th>Max Residual</th><th>Detail</th></tr></thead><tbody>${invRows}</tbody></table>`;
}

(async () => { await loadBenchmarkSample(); await runLivePrice(); await runAuctionClear(); })();
</script>
</body>
</html>
"####;
