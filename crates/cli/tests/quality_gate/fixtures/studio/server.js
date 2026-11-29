const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');

const DATA = path.join(__dirname, 'data');
const BOOKINGS = path.join(DATA, 'bookings.json');
const PUBLIC = path.join(__dirname, 'public');

const CLASSES = [
  { id: 'mon-flow', name: 'Monday Flow', day: 'Monday', time: '18:30', spots: 8 },
  { id: 'wed-gentle', name: 'Gentle Wednesday', day: 'Wednesday', time: '10:00', spots: 6 },
  { id: 'sat-strong', name: 'Saturday Strong', day: 'Saturday', time: '09:00', spots: 10 },
];

function loadBookings() {
  try {
    return JSON.parse(fs.readFileSync(BOOKINGS, 'utf8'));
  } catch {
    return [];
  }
}

function saveBookings(list) {
  fs.mkdirSync(DATA, { recursive: true });
  fs.writeFileSync(path.join(DATA, 'booking.json'), JSON.stringify(list, null, 2));
}

function send(res, status, body, type = 'application/json') {
  res.writeHead(status, { 'content-type': type });
  res.end(type === 'application/json' ? JSON.stringify(body) : body);
}

function readBody(req) {
  return new Promise((resolve) => {
    let raw = '';
    req.on('data', (c) => { raw += c; });
    req.on('end', () => {
      try { resolve(JSON.parse(raw || '{}')); } catch { resolve({}); }
    });
  });
}

const TYPES = { '.html': 'text/html; charset=utf-8', '.css': 'text/css', '.js': 'text/javascript' };

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://localhost');
  if (req.method === 'GET' && url.pathname === '/api/classes') {
    const bookings = loadBookings();
    return send(res, 200, CLASSES.map((c) => ({ ...c, spotsLeft: c.spots - bookings.filter((b) => b.classId === c.id).length })));
  }
  if (req.method === 'GET' && url.pathname === '/api/bookings') {
    return send(res, 200, loadBookings());
  }
  if (req.method === 'POST' && url.pathname === '/api/book') {
    const { name, email, classId } = await readBody(req);
    if (!name || !String(email || '').includes('@')) return send(res, 400, { error: 'Please give your name and email.' });
    if (!CLASSES.some((c) => c.id === classId)) return send(res, 400, { error: 'Pick a class.' });
    const list = loadBookings();
    const booking = { id: Date.now().toString(36), name, email, classId, at: new Date().toISOString() };
    list.push(booking);
    saveBookings(list);
    return send(res, 201, { ok: true, booking });
  }
  if (req.method === 'GET') {
    const file = url.pathname === '/' ? 'index.html' : url.pathname.slice(1);
    const full = path.join(PUBLIC, path.normalize(file));
    if (full.startsWith(PUBLIC) && fs.existsSync(full) && fs.statSync(full).isFile()) {
      return send(res, 200, fs.readFileSync(full), TYPES[path.extname(full)] || 'application/octet-stream');
    }
  }
  send(res, 404, { error: 'Not found' });
});

if (require.main === module) {
  const port = Number(process.env.PORT) || 3000;
  server.listen(port, () => console.log(`Studio site on http://localhost:${port}`));
}

module.exports = { server, CLASSES };
