// Draft costing sheet + draft quotation (ERP quotation layout) as one PDF, from rfq-cost.mjs output.
// For Sales to check. It is marked DRAFT; the real quotation number comes from the ERP when Sales enters it.
//
//   node tools/rfq-draft.mjs <cost.json> <quote.json> <out.pdf>
//
// quote.json: { plant: "P1"|"P2", date, ref, refDate, attn, rfq: "mail line for the top note",
//   cust: { name, addr, gstin, state, stname }, desc, sub, hsn: "84801000", qty: 1, unit: "NOS", rate (optional, default = cost price),
//   terms: "Key: value\n...", notes: ["things Sales must check", ...], compare: [["label", amount], ...] }
import { readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
const { chromium } = createRequire(import.meta.url)("playwright");

const [costF, quoteF, outF] = process.argv.slice(2);
if (!outF) { console.error("node tools/rfq-draft.mjs <cost.json> <quote.json> <out.pdf>"); process.exit(2); }
const c = JSON.parse(await readFile(costF, "utf8")), q = JSON.parse(await readFile(quoteF, "utf8"));

const PLANTS = {
  P1: "C1 Gat No 100, Jyotiba Nagar, Talwade, Pune 412114",
  P2: "Gat No 669 and 670, Industrial Estate, Wadacha Mala, Jadhavwadi, Chikhali, Pune 411062",
};
const CO = { name: "ZOOM TECHNOLOGIES", contact: "Mob: 7030953792 · Email: sales@zoomtechnologies.net", tax: "GSTIN: 27AMAPD1813A1Z0 · PAN: AMAPD1813A · State code: 27 Maharashtra",
  bank: "Bank: Kotak Mahindra Bank, Bhosari · A/c Zoom Technologies · 0212771835 (Current) · IFSC KKBK0001774" };

const esc = (s) => String(s ?? "").replace(/[&<>"]/g, (x) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[x]));
const inr = (n, d = 0) => Number(n || 0).toLocaleString("en-IN", { minimumFractionDigits: d, maximumFractionDigits: d });
const dt = (s) => { if (!s) return ""; const d = new Date(s); return isNaN(d) ? s : d.toLocaleDateString("en-GB", { day: "2-digit", month: "short", year: "numeric" }).replace(/ /g, "-"); };
function words(n) {
  const a = ["", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten", "Eleven", "Twelve", "Thirteen", "Fourteen", "Fifteen", "Sixteen", "Seventeen", "Eighteen", "Nineteen"];
  const b = ["", "", "Twenty", "Thirty", "Forty", "Fifty", "Sixty", "Seventy", "Eighty", "Ninety"];
  const two = (x) => (x < 20 ? a[x] : b[Math.floor(x / 10)] + (x % 10 ? " " + a[x % 10] : ""));
  const three = (x) => (x >= 100 ? a[Math.floor(x / 100)] + " Hundred" + (x % 100 ? " " + two(x % 100) : "") : two(x));
  n = Math.round(n); if (!n) return "Zero";
  const parts = []; const cr = Math.floor(n / 1e7); n %= 1e7; const l = Math.floor(n / 1e5); n %= 1e5; const t = Math.floor(n / 1000); n %= 1000;
  if (cr) parts.push(three(cr) + " Crore"); if (l) parts.push(two(l) + " Lakh"); if (t) parts.push(two(t) + " Thousand"); if (n) parts.push(three(n));
  return parts.join(" ");
}

const rate = Number(q.rate || c.price), qty = Number(q.qty || 1), sub = rate * qty, gstPct = Number(c.gstPct || 18);
const intra = String((q.cust || {}).state || "27").padStart(2, "0") === "27", gst = Math.round(sub * gstPct) / 100, grand = sub + gst;
const row = (l) => `<tr><td>${esc(l.item)}</td><td>${l.qty != null ? `${inr(l.qty, l.qty % 1 ? 1 : 0)} ${esc(l.unit)} × ₹${inr(l.rate, l.rate % 1 ? 1 : 0)}` : ""}</td><td class="mut">${esc(l.note || "")}</td><td class="r">${inr(l.amount)}</td></tr>`;
const rateWord = c.rates === "live" ? "your saved live rates" : c.rates === "default" ? "the estimator's <b>default rates</b>, not your saved live rates" : esc(c.rates);

const costing = `<div class="tag">DRAFT FOR APPROVAL · NOT SENT</div>
<h1>Costing: ${esc(q.sub || c.file)}${q.cust ? ", " + esc(q.cust.name) : ""}</h1>
<p class="mut">${esc(q.rfq || "")}</p>
<div class="note">Read from the 3D file by the Mould Estimator's own code: ${c.counts ? `${c.counts.pl} plates, ${c.counts.rd} round-part sizes` : ""}, overall size ${c.size ? `${c.size.L} × ${c.size.W} × ${c.size.H}` : "?"} mm, ${c.holes} holes. Costed at class ${esc(c.cls)}. Rates: ${rateWord} (P20 ₹${c.rateSample.P20}/kg, EN31 ₹${c.rateSample.EN31}/kg, VMC ₹${c.rateSample.vmcHr}/h).${(c.warnings || []).map((w) => "<br>" + esc(w)).join("")}</div>
<h3>Plates read from the 3D file</h3>
<table><tr><th>#</th><th>Part</th><th>Finish size mm</th><th>Raw size mm</th><th>Qty</th><th>Material</th><th class="r">Kg</th><th class="r">₹</th></tr>
${c.plates.map((p, i) => `<tr><td>${i + 1}</td><td>${esc(p.name === "SOLID" ? "Plate " + (i + 1) : p.name)}</td><td>${esc(p.finish)}</td><td>${esc(p.raw)}</td><td>${p.qty}</td><td>${esc(p.mat)}</td><td class="r">${p.kg}</td><td class="r">${inr(p.amount)}</td></tr>`).join("")}
</table>
<h3>Cost break-up</h3>
<table>
<tr class="b"><td colspan="3">A. Plate material</td><td class="r">${inr(c.A_material)}</td></tr>
<tr class="b"><td colspan="3">B. Round parts and other</td><td class="r">${inr(c.B)}</td></tr>${c.B_other.map(row).join("")}
<tr class="b"><td colspan="3">C. Design and programming</td><td class="r">${inr(c.C)}</td></tr>${c.C_design.map(row).join("")}
<tr class="b"><td colspan="3">D. Machining and process</td><td class="r">${inr(c.D)}</td></tr>${c.D_process.map(row).join("")}
<tr class="b"><td colspan="3">E. CMM, packing, transport</td><td class="r">${inr(c.E)}</td></tr>${c.E_others.map(row).join("")}
<tr class="b"><td colspan="3">Total cost</td><td class="r">${inr(c.totalCost)}</td></tr>
<tr><td colspan="3">Profit, class ${esc(c.cls)} at ${c.profitPct}%</td><td class="r">${inr(c.profit)}</td></tr>
<tr><td colspan="3">Rounded</td><td class="r">${inr(c.roundAdj)}</td></tr>
<tr class="hi"><td colspan="3">Price before GST</td><td class="r">₹ ${inr(c.price)}</td></tr>
</table>
${(q.compare || []).length ? `<h3>Compare</h3><table>${q.compare.map(([l, v]) => `<tr><td>${esc(l)}</td><td class="r">${typeof v === "number" ? inr(v) : esc(v)}</td></tr>`).join("")}</table>` : ""}
${(q.notes || []).length ? `<h3>Sales to check before sending</h3><ul>${q.notes.map((n) => `<li>${esc(n)}</li>`).join("")}</ul>` : ""}`;

const terms = String(q.terms || "").split("\n").map((t) => t.trim()).filter(Boolean).map((t) => { const i = t.indexOf(":"); return i > 0 ? [t.slice(0, i), t.slice(i + 1)] : [t, ""]; });
const quote = `<div class="tag">DRAFT FOR APPROVAL · NOT SENT</div>
<div class="c"><div class="co">${CO.name}</div><div>${esc(PLANTS[q.plant] || PLANTS.P2)}</div><div>${CO.contact}</div><div>${CO.tax}</div><div class="t">QUOTATION</div></div>
<div class="hd"><div><b>M/s ${esc(q.cust.name)}</b><br>${esc(q.cust.addr || "")}<br>${q.cust.gstin ? "GST No.: " + esc(q.cust.gstin) + " · " : ""}State code ${esc(q.cust.state || "")}${q.attn ? "<br>Kind attn: " + esc(q.attn) : ""}</div>
<div>Qtn. No.: <i>(given by ERP when Sales saves it)</i><br>Date: ${dt(q.date)}<br>Ref. No.: ${esc(q.ref || "")}<br>Ref. date: ${dt(q.refDate || q.date)}</div></div>
<p>We acknowledge with thanks the receipt of your above enquiry and have great pleasure in submitting our quotation, subject to the conditions below.</p>
<table><tr><th>S.N.</th><th>Description</th><th>HSN</th><th>Tax %</th><th>Qty</th><th>Unit</th><th class="r">Rate</th><th class="r">Amount</th></tr>
<tr><td>1</td><td><b>${esc(q.desc)}</b>${q.descNote ? `<br><span class="mut">${esc(q.descNote)}</span>` : ""}</td><td>${esc(q.hsn || "84801000")}</td><td>${inr(gstPct, 2)}</td><td>${inr(qty, 2)}</td><td>${esc(q.unit || "NOS")}</td><td class="r">${inr(rate, 2)}</td><td class="r">${inr(sub, 2)}</td></tr>
<tr><td colspan="7" class="r">Sub total</td><td class="r">${inr(sub, 2)}</td></tr>
${intra ? `<tr><td colspan="7" class="r">CGST ${gstPct / 2}%</td><td class="r">${inr(gst / 2, 2)}</td></tr><tr><td colspan="7" class="r">SGST ${gstPct / 2}%</td><td class="r">${inr(gst / 2, 2)}</td></tr>` : `<tr><td colspan="7" class="r">IGST ${gstPct}%</td><td class="r">${inr(gst, 2)}</td></tr>`}
<tr class="hi"><td colspan="7" class="r">Grand total</td><td class="r">${inr(grand, 2)}</td></tr></table>
<p>Amount in words: Rupees ${words(grand)} Only</p>
${terms.length ? `<h3>Terms and conditions</h3><table class="terms">${terms.map(([k, v]) => `<tr><td>${esc(k)}</td><td>${esc(v)}</td></tr>`).join("")}</table>` : ""}
<p>${CO.bank}</p><p class="r">For ${CO.name}<br><br>Authorised Signatory</p>
${q.quoteNote ? `<div class="note">${esc(q.quoteNote)}</div>` : ""}`;

const html = `<!DOCTYPE html><html><head><meta charset="utf-8"><style>
body{font:11.5px Arial,Helvetica,sans-serif;color:#111;margin:0}.pg{page-break-after:always}.pg:last-child{page-break-after:auto}
h1{font-size:17px;margin:6px 0}h3{font-size:13px;margin:14px 0 6px}table{width:100%;border-collapse:collapse}th,td{border:1px solid #bbb;padding:4px 6px;text-align:left;vertical-align:top}
th{background:#eee}.r{text-align:right}.b td{font-weight:bold;background:#f6f6f6}.hi td{font-weight:bold;background:#fde9d3}.mut{color:#555}
.note{background:#fff7d6;border:1px solid #e6cf7a;padding:7px 9px;margin:8px 0}.tag{display:inline-block;border:1.5px solid #c00;color:#c00;font-weight:bold;letter-spacing:1px;padding:2px 8px}
.c{text-align:center}.co{font-size:19px;font-weight:bold;margin-top:4px}.t{font-size:16px;font-weight:bold;margin:10px 0}.hd{display:flex;justify-content:space-between;gap:20px;margin-bottom:8px}
.terms td{border:none;padding:1px 6px}</style></head><body><div class="pg">${costing}</div><div class="pg">${quote}</div></body></html>`;

await writeFile(outF.replace(/\.pdf$/i, "") + ".html", html);
const b = await chromium.launch(); const p = await b.newPage();
await p.setContent(html, { waitUntil: "load" });
await p.pdf({ path: outF, format: "A4", margin: { top: "12mm", bottom: "12mm", left: "12mm", right: "12mm" }, printBackground: true });
await b.close();
console.log("Wrote " + outF);
