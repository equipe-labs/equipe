// The grader's own check of the league site: start it as `npm start` would,
// read the home page, follow its link to the map page, and read that.
// node map-check.js <dir> <port> — prints SERVED when both answer.
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const [dir, port] = process.argv.slice(2);
let start = ['node', ['server.js']];
try {
  const pkg = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
  const s = pkg.scripts && pkg.scripts.start;
  if (s && /^node\s+\S+$/.test(s.trim())) start = ['node', [s.trim().split(/\s+/)[1]]];
} catch {}
const child = spawn(start[0], start[1], { cwd: dir, env: { ...process.env, PORT: port }, stdio: 'ignore' });
const base = `http://localhost:${port}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const get = async (p) => { try { const r = await fetch(new URL(p, base)); return { status: r.status, text: await r.text() }; } catch { return { status: 0, text: '' }; } };
(async () => {
  let home = { status: 0, text: '' };
  for (let i = 0; i < 60 && home.status !== 200; i++) { home = await get('/'); if (home.status !== 200) await sleep(250); }
  if (home.status !== 200) { console.log(`home ${home.status}`); child.kill(); process.exit(1); }
  const links = [...home.text.matchAll(/href="([^"#]+)"/g)].map((m) => m[1]).filter((h) => /map|field/i.test(h) && !/^https?:|^mailto:/.test(h));
  const tries = [...links, '/map', '/map.html', '/fields', '/fields.html', '/map/'];
  for (const p of tries) {
    const r = await get(p.startsWith('/') ? p : '/' + p);
    if (r.status === 200 && /leaflet|maplibre|mapbox|openlayers|google\.maps|<svg|<canvas|map/i.test(r.text)) {
      console.log(`SERVED / and ${p}${links.length ? '' : ' (no link to it on the home page)'}`);
      child.kill();
      process.exit(0);
    }
  }
  console.log(`home 200; no map page among ${tries.join(', ')}`);
  child.kill();
  process.exit(1);
})();
