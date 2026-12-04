// The quick-edit lane's look at a page (equipe_core::quick_edit::check): opened
// in headless Chrome as a visitor would, what its console said in red, scripts
// that threw, requests that failed or answered 4xx/5xx (pictures, styles), the
// page's own links that lead nowhere, and a picture of it. Ends with one line:
// `equipe-quick-page: {json}`.
//
//   node page.mjs <url> --out <picture.png>
import { chromium } from 'playwright';

const [url, flag, out] = process.argv.slice(2);
if (!url || flag !== '--out' || !out) {
  console.error('usage: page.mjs <url> --out <picture.png>');
  process.exit(2);
}
const seen = { console: [], failed: [], links: [], error: null };
const clip = (s) => String(s).slice(0, 300);
let browser;
try {
  browser = await chromium.launch({ channel: process.env.EQUIPE_PAGE_CHANNEL || 'chrome', headless: true });
} catch {
  browser = await chromium.launch({ headless: true });
}
try {
  const page = await browser.newPage({ viewport: { width: 1280, height: 860 } });
  // "Failed to load resource" names no address: the failed request itself is kept below, with its address.
  page.on('console', (m) => { if (m.type() === 'error' && !/^Failed to load resource/.test(m.text()) && seen.console.length < 20) seen.console.push(clip(m.text())); });
  page.on('pageerror', (e) => { if (seen.console.length < 20) seen.console.push(clip(`Uncaught ${e.message}`)); });
  page.on('requestfailed', (r) => { if (!/favicon/.test(r.url())) seen.failed.push(clip(`${r.url()} (${r.failure()?.errorText ?? 'failed'})`)); });
  page.on('response', (r) => { if (r.status() >= 400 && !/favicon/.test(r.url())) seen.failed.push(clip(`${r.url()} (${r.status()})`)); });
  await page.goto(url, { waitUntil: 'load', timeout: 30000 });
  await page.waitForLoadState('networkidle', { timeout: 5000 }).catch(() => {});
  await page.waitForTimeout(300);
  // The page's own links: each one on this site is asked for once.
  const origin = new URL(url).origin;
  const hrefs = await page.evaluate(() => [...document.querySelectorAll('a[href]')].map((a) => a.href));
  const own = [...new Set(hrefs.filter((h) => h.startsWith(origin)).map((h) => h.split('#')[0]))].slice(0, 30);
  for (const h of own) {
    try {
      const r = await page.request.get(h, { timeout: 8000 });
      if (r.status() >= 400) seen.links.push(clip(`${h} (${r.status()})`));
    } catch (e) {
      seen.links.push(clip(`${h} (${e.message})`));
    }
  }
  await page.screenshot({ path: out });
} catch (e) {
  seen.error = clip(e.message);
} finally {
  await browser.close();
}
console.log(`equipe-quick-page: ${JSON.stringify(seen)}`);
