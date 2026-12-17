'use strict';
// A local smoke test for a developer's module. No package install or running
// DoubleMusic node is required. Never log the token, URLs or response bodies.
const { readFile } = require('node:fs/promises');

class CheckError extends Error {}
function requireValue(ok, message) {
  if (!ok) throw new CheckError(message);
}
function track(value) {
  requireValue(typeof value?.id === 'string' && /^[A-Za-z0-9_-]{1,120}$/.test(value.id),
    'La pista necesita un ID local estable sin prefijo.');
  requireValue(typeof value.title === 'string' && value.title.trim(), 'La pista necesita un título.');
  requireValue(Number.isFinite(value.duration) && value.duration >= 0, 'duration debe ser un número de segundos.');
  return value;
}

async function checkModule(env = process.env, log = console.log) {
  const port = Number(env.MODULE_PORT || 4000);
  requireValue(Number.isInteger(port) && port > 0 && port <= 65535, 'Revisa MODULE_PORT.');
  const token = await readFile(env.MODULE_TOKEN_FILE || 'secrets/demo-module.token', 'utf8')
    .then(s => s.trim()).catch(() => '');
  requireValue(/^[A-Za-z0-9._~-]{16,512}$/.test(token), 'Revisa MODULE_TOKEN_FILE y la clave del módulo.');
  async function request(path, { method = 'GET', headers = {}, status = 200, limit = 8 * 1024 * 1024 } = {}) {
    const response = await fetch('http://127.0.0.1:' + port + '/module/v1' + path, {
      method, redirect: 'manual', signal: AbortSignal.timeout(path === '/' ? 5000 : 15000),
      headers: { Authorization: 'Bearer ' + token, 'Accept-Encoding': 'identity', ...headers }
    });
    if (response.status !== status) {
      await response.body?.cancel();
      throw new CheckError('Se esperaba HTTP ' + status + ' y llegó ' + response.status + '.');
    }
    const chunks = [];
    let size = 0;
    if (response.body) {
      for await (const chunk of response.body) {
        size += chunk.length;
        requireValue(size <= limit, 'La respuesta supera el tamaño permitido.');
        chunks.push(chunk);
      }
    }
    return { headers: response.headers, bytes: Buffer.concat(chunks) };
  }
  async function json(path, limit) {
    const { headers, bytes } = await request(path, { limit });
    requireValue(/^application\/json(?:$|;)/i.test(headers.get('content-type') || ''), 'Se esperaba application/json.');
    try { return JSON.parse(bytes.toString('utf8')); }
    catch { throw new CheckError('La respuesta JSON no es válida.'); }
  }

  let step = 'Manifiesto';
  try {
    const manifest = await json('/', 16384);
    requireValue(manifest?.apiVersion === 1 && typeof manifest.name === 'string' && manifest.name.trim(),
      'Se necesitan apiVersion 1 y name.');
    const caps = manifest.capabilities;
    for (const key of ['browse', 'search', 'audio', 'artwork', 'lyrics']) {
      requireValue(typeof caps?.[key] === 'boolean', 'capabilities.' + key + ' debe ser booleano.');
    }
    requireValue(caps.download === undefined || typeof caps.download === 'boolean' && (!caps.download || caps.audio),
      'download debe ser booleano y requiere audio cuando está activado.');
    log('✓ Manifiesto v1 y capacidades');
    let sample;
    if (caps.browse) {
      step = 'Catálogo';
      const page = await json('/catalog/tracks?limit=1&offset=0');
      requireValue(page?.limit === 1 && page.offset === 0 && Number.isSafeInteger(page.total) && page.total >= 0
        && Array.isArray(page.items) && page.items.length === Math.min(1, page.total), 'Revisa items, total, limit y offset.');
      if (page.items.length) sample = track(page.items[0]);
      log('✓ Primera página del catálogo');
    }
    if (caps.search) {
      step = 'Búsqueda';
      const query = env.MODULE_TEST_QUERY || sample?.title || 'demo';
      const found = await json('/catalog/search?q=' + encodeURIComponent(query.slice(0, 100)));
      requireValue(found && typeof found === 'object' && !Array.isArray(found), 'Se esperaba un objeto.');
      for (const key of ['tracks', 'albums', 'artists', 'playlists']) {
        if (key in found) requireValue(Array.isArray(found[key]) && found[key].length <= 200, 'Revisa la lista ' + key + '.');
      }
      if (found.tracks?.length) sample = track(found.tracks[0]);
      log('✓ Formato de búsqueda');
    }
    const id = env.MODULE_TEST_TRACK || sample?.id;
    if (!id) {
      log('Sin pista de muestra. Para probar la ficha y el audio, indica MODULE_TEST_TRACK.');
      return;
    }
    step = 'Ficha de pista';
    requireValue(/^[A-Za-z0-9_-]{1,120}$/.test(id), 'Revisa MODULE_TEST_TRACK.');
    requireValue(track(await json('/catalog/tracks/' + id)).id === id, 'El ID devuelto no coincide con el solicitado.');
    log('✓ Ficha de pista e identificador');
    if (!caps.audio) return;
    const path = '/audio/' + id;
    step = 'Audio HEAD';
    const { headers } = await request(path, { method: 'HEAD' });
    const length = Number(headers.get('content-length'));
    const mime = headers.get('content-type')?.split(';')[0].trim().toLowerCase();
    requireValue(mime?.startsWith('audio/') || mime === 'application/ogg' || mime === 'video/mp4',
      'Falta un Content-Type de audio válido.');
    requireValue(Number.isSafeInteger(length) && length > 0, 'Falta un Content-Length positivo.');
    step = 'Audio Range';
    const end = Math.min(63, length - 1);
    const range = { Range: 'bytes=0-' + end };
    const etag = headers.get('etag');
    if (caps.download) {
      requireValue(etag && /^"[^"]*"$/.test(etag), 'Para reanudar las descargas se necesita un ETag fuerte.');
      range['If-Range'] = etag;
    }
    const part = await request(path, { headers: range, status: 206, limit: end + 1 });
    requireValue(part.bytes.length === end + 1 && part.headers.get('content-range') === 'bytes 0-' + end + '/' + length,
      'Comprueba Content-Range y el número de bytes enviados.');
    log('✓ Audio HEAD y GET parcial de ' + part.bytes.length + ' bytes' + (caps.download ? ' con If-Range' : ''));
  } catch (error) {
    const reason = error instanceof CheckError ? error.message : 'Revisa la conexión y el tiempo de respuesta del módulo local.';
    throw new CheckError(step + ' · ' + reason);
  }
}

if (require.main === module) {
  checkModule().catch(error => {
    console.error(error instanceof CheckError ? error.message : 'No se pudo completar la comprobación.');
    process.exitCode = 1;
  });
}
module.exports = { checkModule };
