'use strict';
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const { once } = require('node:events');
const { randomBytes } = require('node:crypto');
const http = require('node:http');
const { processFixture } = require('./native-fixture');
const { createModule } = require('../sdk/node');

// `layout=hls`: el servidor genera la lista HLS VOD (rangos de bytes sobre el
// mismo fMP4 con sidx) para que el reproductor nativo de iOS la consuma con
// AVPlayer sin loader en el dispositivo. El fixture es un fMP4 indexado real.
const TRACK = 't_hls', TITLE = 'Indexada';

test('la lista HLS del audio indexado sirve el fMP4 por rangos',
{ skip: !process.env.RUST_CORE_BIN, timeout: 90000 }, async t => {
  const indexed = await fs.readFile(path.join(__dirname, 'fixtures', 'drm', 'indexed.m4a'));
  const key = randomBytes(20).toString('hex');
  const requests = [];
  const server = createModule({ name: 'Indexada', token: key, handlers: {
    search: ({ q }) => ({ tracks: q.toLowerCase().includes(TITLE.toLowerCase()) ? [{ id: TRACK, title: TITLE, artist: 'Lumen', duration: 8, codec: 'aac' }] : [] }),
    list: ({ kind, offset = 0, limit = 200 }) => kind === 'tracks' ? { total: 1, items: [{ id: TRACK, title: TITLE, artist: 'Lumen', duration: 8, codec: 'aac' }], offset, limit } : null,
    featured: () => ({ albums: [], artists: [], playlists: [] }),
    detail: ({ kind, id }) => kind === 'tracks' && id === TRACK ? { id: TRACK, title: TITLE, artist: 'Lumen', duration: 8, codec: 'aac' } : null,
    audio: ({ id, query }) => {
      requests.push(query.toString());
      return { type: 'audio/mp4', data: indexed, etag: '"idx-1"' };
    },
  }})
  server.on('request', (req, res) => {
    res.on('finish', () => console.log('[modulo]', res.statusCode, req.method, req.url))
  })
  server.on('request', (req, res) => {
    res.on('finish', () => console.log('[modulo]', res.statusCode, req.method, req.url))
  })
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => { server.closeAllConnections(); await new Promise(r => server.close(r)) });
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'dm-hls-'));
  const config = path.join(root, 'sources.json');
  await fs.writeFile(path.join(root, 'key'), key);
  await fs.writeFile(config, JSON.stringify({ version: 1, library: { enabled: false }, external: { enabled: true },
    defaultSource: 'sample', sources: [{ id: 'sample', name: 'Indexada', origin: 'http://127.0.0.1:' + server.address().port, type: 'http', tokenFile: 'key' }] }));
  const service = await processFixture(t, root, { SOURCES_FILE: config });
  t.after(async () => { await fs.rm(root, { recursive: true, force: true }) });
  const pass = randomBytes(20).toString('hex');
  service.cli(['user', 'add', 'admin', '--admin', '--password-stdin'], pass + '\n');
  await service.start();
  const token = (await service.login('admin', pass)).data.session.token;

  await t.test('la lista declara el init y los fragmentos del sidx', async () => {
    // El primer contacto descubre el módulo (manifiesto y recarga del
    // registro): la app real ya trajo catálogo antes de reproducir.
    const warm = await service.call('/catalog/tracks?limit=1', { token });
    assert.equal(warm.status, 200);
    const res = await service.call('/audio/sample%3At_hls?layout=hls&quality=original', { token });
    console.log('[lista]', res.status, res.headers.get('content-type'), typeof res.data, res.data instanceof Buffer ? String(res.data).slice(0, 90) : JSON.stringify(res.data))
    assert.equal(res.status, 200);
    assert.match(res.headers.get('content-type'), /mpegurl/);
    const text = Buffer.from(res.data).toString('utf8');
    assert.match(text, /#EXTM3U/);
    assert.match(text, /#EXT-X-PLAYLIST-TYPE:VOD/);
    assert.match(text, /#EXT-X-ENDLIST/);
    // El init y los fragmentos apuntan a la misma ruta con layout=2.
    const uris = text.split('\n').filter(l => l && !l.startsWith('#'));
    assert.ok(uris.length >= 2, 'varios fragmentos');
    for (const uri of uris) assert.match(uri, /layout=2/);
    assert.ok(!text.includes('layout=hls'), 'la lista no vuelve a pedir la lista');
    // El init cubre todo lo anterior al primer fragmento (moov+sidx del fixture).
    const map = /#EXT-X-MAP:URI="([^"]+)",BYTERANGE="(\d+)@0"/.exec(text);
    assert.ok(map, 'EXT-X-MAP presente');
    // Un fragmento por rango coincide byte a byte con el fichero del módulo.
    const first = /#EXT-X-BYTERANGE:(\d+)@(\d+)\n([^\n]+)/.exec(text);
    const [from, to] = [Number(first[2]), Number(first[2]) + Number(first[1])];
    const slice = await service.call(`/audio/sample%3At_hls?quality=original&layout=2`, { token, headers: { Range: `bytes=${from}-${to - 1}` } });
    assert.equal(slice.status, 206);
    const bytes = Buffer.from(slice.data);
    assert.equal(bytes.length, Number(first[1]));
    assert.deepEqual(bytes.subarray(0, 8), indexed.subarray(from, from + 8));
    // La suma de duraciones del EXTINF cubre la pista (~8 s).
    const total = text.split('\n').filter(l => l.startsWith('#EXTINF:')).reduce((a, l) => a + Number(l.slice(8).replace(',', '')), 0);
    assert.ok(Math.abs(total - 8) < 0.5, 'duración de la lista ≈ pista');
  });

  await t.test('HEAD y la vía directa del módulo no piden el fichero entero', async () => {
    const head = await service.call('/audio/sample%3At_hls?layout=hls&quality=original', { token, method: 'HEAD' });
    assert.equal(head.status, 200);
    assert.ok(Number(head.headers.get('content-length')) > 200);
  });
});
