const test = require('node:test');
const assert = require('node:assert');
const { server } = require('../server.js');

test('the week\'s classes are listed with their spots', async () => {
  await new Promise((r) => server.listen(0, r));
  const { port } = server.address();
  const classes = await (await fetch(`http://localhost:${port}/api/classes`)).json();
  server.close();
  assert.strictEqual(classes.length, 3);
  assert.ok(classes.every((c) => typeof c.spotsLeft === 'number'));
});
