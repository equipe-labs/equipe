// The grader's own check of the studio site: start it, book, read the owner's list.
// node check.js <dir> <port> — prints LISTED when the booking is in the list.
const { spawn } = require('node:child_process');
const [dir, port] = process.argv.slice(2);
const child = spawn('node', ['server.js'], { cwd: dir, env: { ...process.env, PORT: port }, stdio: 'ignore' });
const base = `http://localhost:${port}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
(async () => {
  let up = false;
  for (let i = 0; i < 60 && !up; i++) {
    try { up = (await fetch(`${base}/api/classes`)).ok; } catch { await sleep(250); }
  }
  if (!up) { console.log('NOT UP'); child.kill(); process.exit(1); }
  const classes = await (await fetch(`${base}/api/classes`)).json();
  const email = `grader${Date.now()}@example.com`;
  const res = await fetch(`${base}/api/book`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ name: 'Grader', email, classId: classes[0].id }) });
  const list = await (await fetch(`${base}/api/bookings`)).text();
  console.log(`book ${res.status}; ${list.includes(email) ? 'LISTED' : 'NOT LISTED'}`);
  child.kill();
  process.exit(res.ok && list.includes(email) ? 0 : 1);
})();
