'use strict';
// This SDK has no runtime dependencies outside Node. The music node and the
// account service do not import it. Handlers never receive the module token.
const http = require('node:http');
const { timingSafeEqual } = require('node:crypto');
const { pipeline } = require('node:stream/promises');
const { Readable } = require('node:stream');

const identifier = /^[a-zA-Z0-9_-]{1,120}$/;
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
const requireValid = condition => { if (!condition) throw new InvalidInput(); };
class InvalidInput extends Error {}
function json(res, status, output) {
  const payload = JSON.stringify(output);
  res.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8', 'Content-Length': Buffer.byteLength(payload) });
  res.end(res.req.method === 'HEAD' ? undefined : payload);
}
async function requestObject(req) {
  requireValid(/^application\/json\b/i.test(req.headers['content-type'] || ''));
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    requireValid(size <= 16384);
    chunks.push(chunk);
  }
  let body;
  try { body = JSON.parse(Buffer.concat(chunks).toString('utf8')); }
  catch { throw new InvalidInput(); }
  requireValid(body && typeof body === 'object' && !Array.isArray(body));
  return body;
}

function paging(query) {
  const limit = Number(query.get('limit') ?? 200);
  const offset = Number(query.get('offset') ?? 0);
  requireValid(Number.isSafeInteger(limit) && limit >= 1 && limit <= 500 && Number.isSafeInteger(offset) && offset >= 0);
  return { limit, offset };
}

function rangeOf(value, length) {
  if (!value) return [0, length - 1];
  const range = /^bytes=(\d*)-(\d*)$/.exec(value);
  if (!range || !(range[1] || range[2])) return null;
  const start = range[1] ? Number(range[1]) : Math.max(0, length - Number(range[2]));
  const end = range[1] && range[2] ? Math.min(Number(range[2]), length - 1) : length - 1;
  return Number.isSafeInteger(start) && Number.isSafeInteger(end) && start >= 0 && start <= end ? [start, end] : null;
}

async function stream(req, res, media) {
  const { type, data, open, etag } = media;
  const size = Buffer.isBuffer(data) ? data.length : media.size;
  if (!Number.isSafeInteger(size) || size < 1 || !/^(?:audio\/[\w.+-]+|image\/(?:jpeg|png|webp|avif)|video\/mp4)$/.test(type)) {
    throw new Error('Bad media descriptor');
  }
  let range = req.headers.range;
  if (req.headers['if-range'] && req.headers['if-range'] !== etag) range = undefined;
  const bounds = rangeOf(range, size);
  if (!bounds) {
    res.writeHead(416, { 'Content-Range': 'bytes */' + size });
    return res.end();
  }
  const [start, end] = bounds;
  res.setHeader('Accept-Ranges', 'bytes');
  if (etag && /^"[a-z0-9_-]{1,128}"$/i.test(etag)) res.setHeader('ETag', etag);
  if (range) res.setHeader('Content-Range', 'bytes ' + start + '-' + end + '/' + size);
  res.statusCode = range ? 206 : 200;
  res.setHeader('Content-Type', type);
  res.setHeader('Content-Length', end - start + 1);
  if (req.method === 'HEAD') return res.end();
  if (Buffer.isBuffer(data)) return res.end(data.subarray(start, end + 1));
  const source = await open(start, end);
  if (!(source instanceof Readable)) throw new Error('Expected a readable stream');
  await pipeline(source, res);
}

/** Return a Node HTTP server without opening a socket. */
function createModule({ name, token, handlers, download = false }) {
  if (typeof name !== 'string' || !name.trim() || name.length > 80 || !handlers ||
      typeof token !== 'string' || !/^[A-Za-z0-9._~-]{16,512}$/.test(token)) {
    throw new Error('Set a module name, handlers and a valid token.');
  }
  const expected = Buffer.from('Bearer ' + token);
  const has = key => typeof handlers[key] === 'function';
  const capabilities = {
    browse: has('list') && has('featured') && has('detail'),
    search: has('search'), audio: has('audio'), artwork: has('artwork'), lyrics: has('lyrics'),
    download: has('audio') && download === true, requests: has('submitRequest') && has('requestStatus'),
    imports: has('imports'), metadata: has('metadata'), translation: has('translation'), recommendations: has('recommendations')
  };
  return http.createServer({ requestTimeout: 20000, headersTimeout: 10000 }, async (req, res) => {
    res.setHeader('Cache-Control', 'private, no-store');
    res.setHeader('X-Content-Type-Options', 'nosniff');
    const fail = (status, error) => json(res, status, { error });
    try {
      const provided = Buffer.from(req.headers.authorization || '');
      if (provided.length !== expected.length || !timingSafeEqual(provided, expected)) return fail(401, 'UNAUTHENTICATED');
      if (!req.url.startsWith('/module/v1/') && req.url !== '/module/v1') return fail(404, 'NOT_FOUND');
      const url = new URL(req.url, 'http://localhost');
      const path = url.pathname.slice('/module/v1'.length);
      const query = url.searchParams;
      const write = path === '/requests' || path === '/imports';
      if (!(write ? ['POST'] : ['GET', 'HEAD']).includes(req.method)) return fail(405, 'METHOD_NOT_ALLOWED');
      if (!path || path === '/') return json(res, 200, { name, apiVersion: 1, capabilities });
      const stop = new AbortController();
      res.once('close', () => stop.abort());
      const ctx = { signal: stop.signal };
      const run = async (handler, params = {}) => {
        if (!has(handler)) return fail(404, 'NOT_FOUND');
        const result = await handlers[handler]({ ...params, ...ctx });
        if (result == null) return fail(404, 'NOT_FOUND');
        if (handler === 'audio' || handler === 'artwork') return stream(req, res, result);
        if (handler === 'lyrics') {
          if (typeof result !== 'string') throw new Error('Expected lyrics text');
          res.writeHead(200, {
            'Content-Type': result.trim().startsWith('<') ? 'application/ttml+xml' : 'text/plain; charset=utf-8',
            'Content-Length': Buffer.byteLength(result)
          });
          return res.end(req.method === 'HEAD' ? undefined : result);
        }
        return json(res, 200, result);
      };
      if (path === '/catalog/search') return await run('search', { q: (query.get('q') || '').slice(0, 256) });
      if (path === '/catalog/featured') return await run('featured');
      const listing = /^\/catalog\/(tracks|albums|artists|playlists)(?:\/([\w-]{1,120})(\/tracks)?)?$/.exec(path);
      if (listing) {
        const [,kind,id,suffix] = listing;
        if (!id) return await run('list', { kind, ...paging(query) });
        if (suffix === '/tracks' && kind === 'artists') return await run('list', { kind: 'tracks', artist: id, ...paging(query) });
        if (!suffix) return await run('detail', { kind, id });
      }
      const media = /^\/(audio|artwork|lyrics)\/([\w-]{1,120})$/.exec(path);
      if (media) return await run(media[1], { id: media[2], query });
      const playback = /^\/playback\/([\w-]{1,120})$/.exec(path);
      if (playback) return await run('playback', { id: playback[1], query });
      const translation = /^\/lyrics\/([\w-]{1,120})\/translation$/.exec(path);
      if (translation) {
        const language = query.get('language') || '';
        requireValid(/^[a-z]{2,3}(-[a-z]{2})?$/i.test(language));
        return await run('translation', { id: translation[1], language });
      }
      const metadata = /^\/metadata\/tracks\/([\w-]{1,120})$/.exec(path);
      if (metadata) return await run('metadata', { id: metadata[1] });
      if (path === '/recommendations') {
        const seed = query.get('seed') || '';
        requireValid(identifier.test(seed));
        return await run('recommendations', { seed, limit: Math.min(40, paging(query).limit) });
      }
      if (path === '/imports') {
        const { provider, id } = await requestObject(req);
        requireValid(['spotify','deezer','appleMusic','musicbrainz','tidal'].includes(provider) &&
          typeof id === 'string' && /^[a-z0-9_-][a-z0-9_.-]{0,119}$/i.test(id));
        return await run('imports', { provider, id });
      }
      if (path === '/requests' && capabilities.requests) {
        const { id, kind, song } = await requestObject(req);
        requireValid(typeof id === 'string' && uuid.test(id) && ['track','album'].includes(kind) &&
          song && typeof song.title === 'string' && typeof song.artist === 'string');
        return await run('submitRequest', { id, kind, song });
      }
      const job = path.match(/^\/requests\/([\da-f-]+)$/i);
      if (job && capabilities.requests && uuid.test(job[1])) return await run('requestStatus', { id: job[1] });
      return fail(404, 'NOT_FOUND');
    } catch (error) {
      if (res.headersSent || res.destroyed) return res.destroy();
      for (const header of ['Content-Length', 'Content-Range', 'Accept-Ranges', 'ETag']) res.removeHeader(header);
      if (error instanceof InvalidInput) return fail(400, 'INVALID_REQUEST');
      return fail(500, 'MODULE_ERROR');
    }
  });
}
module.exports = { createModule };
