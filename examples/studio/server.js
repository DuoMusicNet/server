'use strict';
// A synthetic chime and original captions. No external API or download.
const { readFile } = require('node:fs/promises');
const { createModule } = require('../../sdk/node');

function chime() {
  const hz = 44100, samples = hz * 4;
  const buffer = Buffer.alloc(44 + samples * 4);
  buffer.write('RIFF'); buffer.writeUInt32LE(buffer.length - 8, 4);
  buffer.write('WAVEfmt ', 8); buffer.writeUInt32LE(16, 16);
  buffer.writeUInt16LE(1, 20); buffer.writeUInt16LE(2, 22); buffer.writeUInt32LE(hz, 24);
  buffer.writeUInt32LE(hz * 4, 28); buffer.writeUInt16LE(4, 32); buffer.writeUInt16LE(16, 34);
  buffer.write('data', 36); buffer.writeUInt32LE(samples * 4, 40);
  for (let frame = 0; frame < samples; frame++) {
    const time = frame / hz;
    const note = [293.66, 369.99, 440, 554.37][Math.floor(time)];
    const phase = time % 1;
    const signal = Math.sin(2 * Math.PI * phase * note) * Math.sin(Math.PI * phase) * Math.exp(-3 * phase);
    buffer.writeInt16LE(Math.round(6500 * signal * (1 + 0.3 * Math.cos(time * 4))), 44 + frame * 4);
    buffer.writeInt16LE(Math.round(6500 * signal * (1 - 0.3 * Math.cos(time * 4))), 46 + frame * 4);
  }
  return buffer;
}

function studioHandlers() {
  const samples = chime();
  const artist = { id: 'r_studio', name: 'Estudio DuoMusic', bio: 'Un pequeño sintetizador de cuatro notas.' };
  const album = { id: 'a_studio', title: 'Pruebas de sonido', year: 2026, artist: artist.name, artistId: artist.id, trackCount: 1 };
  const track = { id: 't_studio', title: 'Cuatro notas', artist: artist.name, artistId: artist.id, artists: [artist],
    album: album.title, albumId: album.id, duration: 4, genre: 'Ambient', composer: artist.name,
    codec: 'pcm_s16le', sampleRate: 44100 };
  const items = { tracks: [track], albums: [album], artists: [artist], playlists: [] };
  return {
    featured: () => items,
    search: ({ q }) => Object.fromEntries(Object.entries(items).map(([k, rows]) =>
      [k, rows.filter(row => JSON.stringify(row).toLowerCase().includes(q.toLowerCase()))])),
    list: ({ kind, offset, limit, artist: filter }) => {
      const rows = items[kind].filter(t => !filter || t.artistId === filter);
      return { total: rows.length, items: rows.slice(offset, offset + limit), offset, limit };
    },
    detail: ({ kind, id }) => {
      if (kind === 'tracks' && id === track.id) return track;
      if (kind === 'albums' && id === album.id) return { ...album, tracks: [track] };
      if (kind === 'artists' && id === artist.id) return { artist, albums: [album], tracks: [track] };
    },
    audio: ({ id }) => id === track.id ? { type: 'audio/wav', data: samples, etag: '"studio-1"' } : null,
    lyrics: ({ id }) => id === track.id ? '[00:00.00]Uno, dos\n[00:02.00]Tres, cuatro' : null,
    translation: ({ id, language }) => {
      if (id !== track.id || language !== 'en') return null;
      return { lyrics: '[00:00.00]One, two\n[00:02.00]Three, four' };
    },
    metadata: ({ id }) => id === track.id ? { ...track, producer: 'Equipo de pruebas', mood: 'Calma' } : null,
    recommendations: ({ seed }) => seed === track.id ? { tracks: [track] } : null,
    // These are demo IDs. This example never calls an external provider.
    imports: ({ id }) => id === 'demo' ? { name: 'Selección de prueba', tracks: [track] } : null,
    // Idempotent pure result for a synthetic title. A real queue must store
    // this ID persistently before scheduling work, including across restarts.
    submitRequest: ({ id, kind, song }) => {
      const title = kind === 'track' ? track.title : album.title;
      if (song.title !== title || song.artist !== artist.name) return { id, status: 'rejected' };
      return { id, status: 'ready', ...(kind === 'track' ? { trackId: track.id } : { albumId: album.id }) };
    },
    requestStatus: () => null // This module always responds synchronously.
  };
}
if (require.main === module) {
  readFile(process.env.MODULE_TOKEN_FILE || 'secrets/demo-module.token', 'utf8').then(token => {
    const server = createModule({ name: 'Estudio', token: token.trim(), handlers: studioHandlers() });
    server.listen(Number(process.env.MODULE_PORT || '4100'), '127.0.0.1', () => console.log('Estudio en escucha local.'));
  }).catch(() => { console.error('Comprueba MODULE_TOKEN_FILE.'); process.exitCode = 1; });
}
module.exports = { studioHandlers };
