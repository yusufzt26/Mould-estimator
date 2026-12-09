// RFQ costing without the browser UI: reads customer 3D files (STEP / IGES / Parasolid) with the estimator's own code
// (public/index.html, run headless in Chromium) and prints the same cost break-up and quoted price the app would show.
// Used by Claude for "RFQ mail -> draft quotation". Nothing is saved to the estimator and no AI is called.
//
//   node tools/rfq-cost.mjs <3D files...> [--cls B] [--cat base] [--km 0] [--transport 0] [--name "L66 FH"] [--out result.json]
//
// Rates: the live Masters of https://mould-estimator.netlify.app when ESTIMATOR_EMAIL and ESTIMATOR_PASSWORD are set
// Plate / round grade from the RFQ mail: --plateMat P20 --roundMat EN31 (matched to the rate master by name).
// (any login, View only is enough), or a saved copy with --master rates.json, otherwise the built-in DEFAULT rates
// (the result then says so). Needs Playwright with Chromium (preinstalled in Claude cloud sessions).
import { createServer } from "node:http";
import { readFile, writeFile } from "node:fs/promises";
import { join, extname, basename, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
const PUB = join(dirname(fileURLToPath(import.meta.url)), "..", "public");
const SITE = process.env.ESTIMATOR_URL || "https://mould-estimator.netlify.app";

const args = process.argv.slice(2), files = [], opt = { cls: "C", cat: "base", km: 0, transport: 0 };
for (let i = 0; i < args.length; i++) { const a = args[i]; if (a.startsWith("--")) opt[a.slice(2)] = args[++i]; else files.push(a); }
if (!files.length) { console.error("Give at least one .stp/.step/.igs/.iges/.x_t/.x_b file."); process.exit(2); }

async function liveMaster() {
  const email = process.env.ESTIMATOR_EMAIL, password = process.env.ESTIMATOR_PASSWORD;
  if (!email || !password) return null;
  const post = async (p, body, token) => { const r = await fetch(SITE + "/api/" + p, { method: "POST", headers: Object.assign({ "content-type": "application/json" }, token ? { authorization: "Bearer " + token } : {}), body: JSON.stringify(body) }); const j = await r.json().catch(() => ({})); if (!r.ok) throw new Error(p + ": " + (j.error || r.status)); return j; };
  const { token } = await post("login", { email, password });
  const s = await post("sync", { col: "masters", known: {} }, token);
  const d = (s.changed || []).find((x) => x.id === "rates");
  return d ? d.data : null;
}

let master = null, rates = "default";
if (opt.master) { master = JSON.parse(await readFile(opt.master, "utf8")); rates = "file " + basename(opt.master); }
else { try { master = await liveMaster(); if (master) rates = "live"; } catch (e) { console.error("Live rates not read (" + e.message + "), using default rates."); } }

const TYPES = { ".html": "text/html", ".js": "text/javascript", ".wasm": "application/wasm" };
const html = (await readFile(join(PUB, "index.html"), "utf8"))
  .replace('<script src="shim.js"></script>', "") // no sign-in, no shared data: local mode
  .replace("window.__app={toast,S,render};", "window.__app={toast,S,render,importCad,quoteJob,breakup,fixMaster,defaultMaster,psize};");
if (!/importCad,quoteJob/.test(html)) throw new Error("index.html changed: could not expose the costing functions.");
const srv = createServer(async (req, res) => {
  const p = decodeURIComponent(new URL(req.url, "http://x").pathname);
  if (p === "/" || p === "/index.html") { res.writeHead(200, { "content-type": "text/html" }); return res.end(html); }
  try { const b = await readFile(join(PUB, p.replace(/^\/+/, "").replace(/\.\./g, ""))); res.writeHead(200, { "content-type": TYPES[extname(p)] || "application/octet-stream" }); res.end(b); }
  catch { res.writeHead(404); res.end(); }
}).listen(0);
const port = srv.address().port;

const browser = await chromium.launch();
try {
  const page = await browser.newPage();
  page.on("pageerror", (e) => console.error("page:", e.message));
  await page.goto(`http://127.0.0.1:${port}/`, { waitUntil: "load", timeout: 120000 });
  await page.waitForFunction(() => window.__app && window.__app.importCad, null, { timeout: 60000 });
  const handle = await page.evaluateHandle(() => { const i = document.createElement("input"); i.type = "file"; i.multiple = true; i.id = "rfqfiles"; document.body.appendChild(i); return i; });
  await handle.asElement().setInputFiles(files);
  const out = await page.evaluate(async ({ master, opt }) => {
    const A = window.__app;
    if (master) A.S.master = A.fixMaster(Object.assign(A.defaultMaster(), master));
    const job = { id: "rfq" + Date.now(), no: "", customer: opt.customer || "", part: opt.name || "", cat: opt.cat, sales: { cls: opt.cls }, extras: { km: Number(opt.km) || 0, transport: Number(opt.transport) || 0 }, parts: [] };
    A.S.jobs.set(job.id, job);
    await A.importCad(job, Array.from(document.getElementById("rfqfiles").files));
    const c = A.S.cad[job.id] || {};
    if (c.err) return { error: c.err };
    const warn = [];
    const setMat = (cat, want) => { if (!want) return; const n = String(want).toLowerCase().replace(/[^a-z0-9]/g, "");
      const m = (A.S.master.materials || []).find((x) => x.name.toLowerCase().replace(/[^a-z0-9]/g, "").includes(n));
      if (!m) { warn.push(`No grade like "${want}" in the rate master; ${cat === "pl" ? "plates" : "round parts"} left as read.`); return; }
      for (const p of job.parts) if (p.cat === cat) p.mat = m.name; };
    setMat("pl", opt.plateMat); setMat("rd", opt.roundMat);
    const q = A.quoteJob(job, A.S.master), b = q.b, M = A.S.master;
    const line = (x) => ({ item: x.label, qty: x.q ? Math.round(x.q.v * 100) / 100 : undefined, unit: x.u, rate: x.r ? Math.round(x.r.v * 100) / 100 : undefined, amount: Math.round(x.v), note: x.note || undefined });
    const keep = (a) => a.filter((x) => Math.round(x.v)).map(line);
    const matName = (id) => ((M.materials || []).find((m) => m.id === id || m.name === id) || {}).name || id;
    return {
      file: job.model && job.model.file, bodies: job.model && job.model.bodies, size: job.size, counts: job.model && job.model.counts,
      holes: (job.parts || []).reduce((s, p) => s + (Number(p.holes) || 0) * (Number(p.qty) || 0), 0),
      parts: (job.parts || []).map((p) => ({ cat: p.cat, name: p.name, size: A.psize(p), qty: p.qty, mat: matName(p.mat) })),
      plates: b.mat.map((x) => ({ name: x.p.name, finish: A.psize(x.p), raw: `${Math.round(x.RL.v)} × ${Math.round(x.RW.v)} × ${Math.round(x.RH.v)}`, qty: x.p.qty, mat: matName(x.p.mat), kg: Math.round(x.wt.v * 10) / 10, rate: x.rate.v, amount: Math.round(x.tot.v) })),
      A_material: Math.round(b.A), B_other: keep(b.other), B: Math.round(b.B), C_design: keep(b.design), C: Math.round(b.C), D_process: keep(b.process), D: Math.round(b.D), E_others: keep(b.others), E: Math.round(b.E),
      totalCost: Math.round(b.total), cls: q.cls, profitPct: q.pct, profit: Math.round(q.profit), roundAdj: Math.round(q.roundAdj), price: q.net, gstPct: q.gstPct, gst: Math.round(q.gst), withGst: Math.round(q.total),
      warnings: warn,
      rateSample: { P20: ((M.materials || []).find((m) => /p20|2311/i.test(m.name)) || {}).rate, EN31: ((M.materials || []).find((m) => /en ?31/i.test(m.name)) || {}).rate, vmcHr: (M.hr || {}).cnc, progHr: (M.hr || {}).prog, ratesUpdated: M.updatedAt || null },
    };
  }, { master, opt });
  out.rates = rates; out.class = opt.cls; out.category = opt.cat;
  if (opt.out) await writeFile(opt.out, JSON.stringify(out, null, 2));
  console.log(JSON.stringify(out, null, 2));
  if (out.error) process.exitCode = 1;
} finally { await browser.close(); srv.close(); }
