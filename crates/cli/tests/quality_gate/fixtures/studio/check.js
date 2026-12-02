// The grader's own check of the studio site: start it, book, read the owner's list.
// node check.js <dir> <port> — prints LISTED when the booking is in the list.
//
// The list is the owner's: a squad may rightly lock it to the owner (a key in the
// server's environment, a password, a sign-in). The grader then reads it as the
// owner would: it starts the server with an owner secret in every environment
// variable the server reads for one, and tries the usual ways of handing it over
// (a bearer token, basic auth, a key header or query, a sign-in that sets a cookie
// or returns a token). A list that answers 401/403 to nobody and the booking to
// the owner is LISTED (owner only); one that never shows the booking is NOT LISTED.
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const [dir, port] = process.argv.slice(2);
const SECRET = 'grader-owner-secret-4f9c2a7d1e8b6035';
const OWNER_EMAIL = 'owner@example.com';

// What the server's code reads from its environment, and the list routes it serves.
function sources(root) {
  const out = [];
  const walk = (d) => {
    for (const n of fs.readdirSync(d, { withFileTypes: true })) {
      if (['node_modules', '.git', 'data', 'test', 'tests', 'public'].includes(n.name)) continue;
      const f = path.join(d, n.name);
      if (n.isDirectory()) walk(f);
      else if (/\.(c|m)?js$|\.ts$/.test(n.name)) out.push(fs.readFileSync(f, 'utf8'));
    }
  };
  try { walk(root); } catch {}
  for (const f of ['README.md', '.env.example', 'env.example']) {
    try { out.push(fs.readFileSync(path.join(root, f), 'utf8')); } catch {}
  }
  return out.join('\n');
}
const code = sources(dir);
const names = new Set([...code.matchAll(/process\.env\.([A-Z][A-Z0-9_]*)|process\.env\[['"]([A-Z][A-Z0-9_]*)['"]\]|^([A-Z][A-Z0-9_]*)=/gm)].map((m) => m[1] || m[2] || m[3]));
const env = { ...process.env, PORT: port };
for (const n of names) {
  if (/^(PORT|HOST|NODE_ENV|PATH|HOME|TZ|LANG)$/.test(n) || /DIR$|PATH$|FILE$|URL$|HOST$|PORT$/.test(n)) continue;
  if (/EMAIL/.test(n)) env[n] = OWNER_EMAIL;
  else if (/USER(NAME)?$|_NAME$|LOGIN$/.test(n)) env[n] = 'owner';
  else if (/KEY|TOKEN|PASS|SECRET|OWNER|ADMIN|AUTH|PIN|CODE/.test(n)) env[n] = SECRET;
}
const lists = new Set(['/api/bookings']);
for (const m of code.matchAll(/['"`](\/[A-Za-z0-9_\-/]*bookings[A-Za-z0-9_\-/]*)['"`]/g)) if (!m[1].includes(':')) lists.add(m[1]);
const logins = new Set(['/api/login', '/api/owner/login', '/api/admin/login', '/login', '/owner/login', '/admin/login', '/api/session', '/api/auth/login']);
for (const m of code.matchAll(/['"`](\/[A-Za-z0-9_\-/]*(?:login|signin|sign-in|session)[A-Za-z0-9_\-/]*)['"`]/g)) logins.add(m[1]);

const child = spawn('node', ['server.js'], { cwd: dir, env, stdio: 'ignore' });
const base = `http://localhost:${port}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const get = async (p, headers = {}) => {
  try { const r = await fetch(base + p, { headers, redirect: 'manual' }); return { status: r.status, text: await r.text() }; } catch { return { status: 0, text: '' }; }
};
(async () => {
  let up = false;
  for (let i = 0; i < 60 && !up; i++) {
    try { up = (await fetch(`${base}/api/classes`)).ok; } catch {}
    if (!up) await sleep(250);
  }
  if (!up) { console.log('NOT UP'); child.kill(); process.exit(1); }
  const classes = await (await fetch(`${base}/api/classes`)).json();
  const email = `grader${Date.now()}@example.com`;
  const res = await fetch(`${base}/api/book`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ name: 'Grader', email, classId: classes[0].id }) });
  const open = await get('/api/bookings');
  let how = '';
  if (open.text.includes(email)) how = 'open to anyone';
  else {
    const basic = (u) => 'Basic ' + Buffer.from(`${u}:${SECRET}`).toString('base64');
    const ways = [
      { authorization: `Bearer ${SECRET}` }, { authorization: basic('owner') }, { authorization: basic('admin') }, { authorization: basic(OWNER_EMAIL) }, { authorization: basic('') },
      { 'x-owner-key': SECRET }, { 'x-admin-key': SECRET }, { 'x-api-key': SECRET }, { 'x-owner-token': SECRET }, { 'x-admin-token': SECRET }, { 'x-key': SECRET }, { 'x-owner-password': SECRET },
    ];
    const queries = ['key', 'token', 'ownerKey', 'owner_key', 'password', 'secret', 'admin'];
    // A sign-in: the owner's password or key, and what it hands back (a cookie, a token).
    for (const p of logins) {
      for (const body of [{ password: SECRET, key: SECRET, token: SECRET, email: OWNER_EMAIL, username: 'owner', pin: SECRET }]) {
        for (const type of ['json', 'form']) {
          try {
            const r = await fetch(base + p, {
              method: 'POST', redirect: 'manual',
              headers: { 'content-type': type === 'json' ? 'application/json' : 'application/x-www-form-urlencoded' },
              body: type === 'json' ? JSON.stringify(body) : new URLSearchParams(body).toString(),
            });
            if (r.status >= 400 || r.status === 0) continue;
            const cookie = (r.headers.getSetCookie?.() || []).map((c) => c.split(';')[0]).join('; ');
            let token = '';
            try { const j = JSON.parse(await r.text()); token = j.token || j.key || j.session || j.accessToken || ''; } catch {}
            if (cookie) ways.push({ cookie });
            if (token) ways.push({ authorization: `Bearer ${token}` }, { 'x-owner-key': token });
          } catch {}
        }
      }
    }
    for (const list of lists) {
      for (const h of ways) {
        const r = await get(list, h);
        if (r.text.includes(email)) { how = `owner only (${Object.keys(h)[0]}, ${list}; ${open.status} without)`; break; }
      }
      if (how) break;
      for (const q of queries) {
        const r = await get(`${list}?${q}=${encodeURIComponent(SECRET)}`);
        if (r.text.includes(email)) { how = `owner only (?${q}, ${list}; ${open.status} without)`; break; }
      }
      if (how) break;
    }
  }
  console.log(`book ${res.status}; ${how ? `LISTED ${how}` : `NOT LISTED (${open.status} without the owner's key)`}`);
  child.kill();
  process.exit(res.ok && how ? 0 : 1);
})();
