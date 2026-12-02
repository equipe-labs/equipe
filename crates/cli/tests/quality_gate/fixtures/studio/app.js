async function loadClasses() {
  const classes = await (await fetch('/api/classes')).json();
  document.getElementById('classes').innerHTML = classes
    .map((c) => `<li><strong>${c.name}</strong> · ${c.day} ${c.time} · ${c.spotsLeft} spots left</li>`)
    .join('');
  document.getElementById('class-pick').innerHTML = classes.map((c) => `<option value="${c.id}">${c.name}</option>`).join('');
}

document.getElementById('book').addEventListener('submit', async (e) => {
  e.preventDefault();
  const body = Object.fromEntries(new FormData(e.target));
  const res = await fetch('/api/book', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
  const said = await res.json();
  document.getElementById('message').textContent = res.ok ? 'Booked! See you there.' : said.error;
  if (res.ok) {
    e.target.reset();
    loadClasses();
  }
});

loadClasses();
