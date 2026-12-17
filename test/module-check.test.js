'use strict';
const { test } = require('node:test');
const assert = require('node:assert/strict');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const { mkdtemp, rm, writeFile } = require('node:fs/promises');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const http = require('node:http');
const { createExampleModule } = require('../examples/module/server');
const { checkModule } = require('../examples/module/check');

async function localModule(t, factory) {
  const dataDir = await mkdtemp(join(tmpdir(), 'dm-module-check-'));
  t.after(() => rm(dataDir, { recursive: true, force: true }));
  const token = randomBytes(24).toString('hex');
  const file = join(dataDir, 'token');
  await writeFile(file, token, { mode: 0o600 });
  const server = await factory({ token, dataDir });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => {
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
  });
  return { token, env: { MODULE_TOKEN_FILE: file, MODULE_PORT: String(server.address().port) } };
}

test('developer smoke test checks the reference module, including a resumable byte range', async t => {
  const { env, token } = await localModule(t, createExampleModule);
  const output = [];
  await checkModule(env, line => output.push(line));
  assert.equal(output.length, 5);
  assert.match(output.at(-1), /64 bytes con If-Range/);
  assert.equal(output.join('').includes(token), false);
});

test('smoke test reports the failing step without printing responses or following redirects', async t => {
  let mode = 'redirect';
  const caps = { browse: true, search: false, audio: true, artwork: false, lyrics: false };
  let followed = 0;
  const { env, token } = await localModule(t, ({ token }) => http.createServer((req, res) => {
    const reply = (value, status = 200) => {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(value));
    };
    if (req.url === '/redirected') { followed++; return reply({}); }
    if (mode === 'redirect') {
      res.writeHead(302, { Location: '/redirected' });
      return res.end(token);
    }
    if (mode === 'invalid') return reply({ error: token }, 503);
    if (req.url === '/module/v1/') return reply({ name: 'Local', apiVersion: 1, capabilities: caps });
    if (mode === 'empty') return reply({ items: [], total: 0, limit: 1, offset: 0 });
    const sample = { id: 'song', title: 'Demo', duration: 10 };
    if (req.url.startsWith('/module/v1/catalog/tracks?')) return reply({ items: [sample], total: 1, limit: 1, offset: 0 });
    if (req.url === '/module/v1/catalog/tracks/song') return reply(sample);
    res.writeHead(200, { 'Content-Type': 'audio/wav', 'Content-Length': 100 });
    res.end(Buffer.alloc(100));
  }));
  const check = () => checkModule(env, () => {});
  await assert.rejects(check, /Manifiesto.*302/);
  assert.equal(followed, 0);
  mode = 'invalid';
  await assert.rejects(check, error => /503/.test(error.message) && !error.message.includes(token));
  mode = 'empty';
  const output = [];
  await checkModule(env, line => output.push(line));
  assert.match(output.at(-1), /MODULE_TEST_TRACK/);
  mode = 'range';
  await assert.rejects(check, /Audio Range.*206.*200/);
});
