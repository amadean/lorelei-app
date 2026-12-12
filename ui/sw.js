// Lorelei service worker: app shell (network first), audio (cache first, immutable), and per-document
// offline copies. /api/* stays network-only except for documents the user downloaded on purpose.
const SHELL_C = 'lorelei-shell-v7';
const AUDIO_C = 'lorelei-audio-v1';
const COVER_C = 'lorelei-covers-v1';
const INDEX_C = 'lorelei-offline-v1';
const INDEX_KEY = '/__offline_index';
const DOC_PREFIX = 'lorelei-doc-';
const SHELL = ['/', '/assets/app.css', '/assets/app.js', '/assets/bridge.js', '/assets/host.js', '/assets/util.js', '/assets/store.js', '/assets/theme.js',
  '/assets/library.js', '/assets/reader.js', '/assets/controls.js', '/assets/playback.js', '/assets/player.js', '/assets/native-player.js', '/assets/queue-player.js', '/assets/sheets.js', '/assets/offline.js',
  '/manifest.webmanifest', '/icons/icon.svg', '/icons/icon-192.png', '/icons/icon-512.png', '/icons/icon-maskable-512.png'];

self.addEventListener('install', (e) => {
  e.waitUntil(caches.open(SHELL_C).then((c) => Promise.all(SHELL.map((u) => c.add(u).catch(() => null)))).then(() => self.skipWaiting()));
});
self.addEventListener('activate', (e) => {
  const keep = (k) => k === SHELL_C || k === AUDIO_C || k === COVER_C || k === INDEX_C || k.startsWith(DOC_PREFIX);
  e.waitUntil(caches.keys().then((ks) => Promise.all(ks.filter((k) => !keep(k)).map((k) => caches.delete(k)))).then(() => self.clients.claim()));
});

// ---------- offline index: which documents have a local copy ----------
async function readIndex() {
  const c = await caches.open(INDEX_C);
  const r = await c.match(INDEX_KEY);
  if (!r) return {};
  try { return await r.json(); } catch { return {}; }
}
async function writeIndex(idx) {
  const c = await caches.open(INDEX_C);
  await c.put(INDEX_KEY, new Response(JSON.stringify(idx), { headers: { 'Content-Type': 'application/json' } }));
}

// ---------- saving a document ----------
async function saveDoc(id, man, reply) {
  const cache = await caches.open(DOC_PREFIX + id);
  const segs = (man && man.segments) || [];
  const total = segs.length;
  let done = 0, bytes = 0, k = 0;
  try {
    const docRes = await fetch(man.docUrl, { credentials: 'same-origin' });
    if (!docRes.ok) throw new Error('The document could not be read.');
    await cache.put(man.docUrl, docRes.clone());
    if (man.cover) {
      try { const c = await fetch(man.cover, { credentials: 'same-origin' }); if (c.ok) await cache.put(man.cover, c.clone()); } catch { /* typographic cover */ }
    }
    const worker = async () => {
      while (k < total) {
        const s = segs[k++];
        await cache.put(s.segUrl, new Response(JSON.stringify(s.entry), { headers: { 'Content-Type': 'application/json' } }));
        const a = await fetch(s.audio, { credentials: 'same-origin' });
        if (!a.ok) throw new Error(`Part ${s.i + 1} could not be saved.`);
        const blob = await a.clone().blob();
        bytes += blob.size;
        await cache.put(s.audio, a);
        done += 1;
        reply({ type: 'offline:progress', id, done, total });
      }
    };
    await Promise.all([worker(), worker(), worker()]);
    const idx = await readIndex();
    idx[id] = { title: man.title || 'Untitled', author: man.author || '', kind: man.kind || '',
      bytes, segs: total, at: Date.now(), cover: man.cover || '', chapter: man.chapter ?? null };
    await writeIndex(idx);
    reply({ type: 'offline:done', id, bytes, segs: total });
  } catch (err) {
    try { await caches.delete(DOC_PREFIX + id); } catch { /* ignore */ }
    reply({ type: 'offline:error', id, message: String((err && err.message) || err) });
  }
}
async function removeDoc(id) {
  await caches.delete(DOC_PREFIX + id);
  const idx = await readIndex();
  delete idx[id];
  await writeIndex(idx);
}

self.addEventListener('message', (e) => {
  const d = e.data || {};
  const port = e.ports && e.ports[0];
  const reply = (m) => { if (port) port.postMessage(m); else if (e.source) e.source.postMessage(m); };
  if (d.type === 'offline:save' && d.manifest) saveDoc(d.id, d.manifest, reply);
  else if (d.type === 'offline:remove') removeDoc(d.id).then(async () => reply({ type: 'offline:removed', id: d.id, list: await readIndex() }));
  else if (d.type === 'offline:list') readIndex().then((list) => reply({ type: 'offline:list', list }));
});

// ---------- serving ----------
async function ranged(res, req) {
  const range = req.headers.get('range');
  if (!range) return res;
  const m = /bytes=(\d*)-(\d*)/.exec(range);
  const blob = await res.blob(), size = blob.size;
  let start = m && m[1] ? +m[1] : 0, end = m && m[2] ? +m[2] : size - 1;
  if (m && !m[1] && m[2]) { start = Math.max(0, size - +m[2]); end = size - 1; }
  if (start >= size) return new Response(null, { status: 416, headers: { 'Content-Range': `bytes */${size}` } });
  end = Math.min(end, size - 1);
  return new Response(blob.slice(start, end + 1), { status: 206, headers: {
    'Content-Type': res.headers.get('Content-Type') || 'audio/mpeg', 'Content-Length': String(end - start + 1),
    'Content-Range': `bytes ${start}-${end}/${size}`, 'Accept-Ranges': 'bytes' } });
}
async function cacheFirst(cacheName, req, rangeable) {
  const c = await caches.open(cacheName);
  const hit = await c.match(req.url);
  if (hit) return rangeable ? ranged(hit, req) : hit;
  const res = await fetch(req.url, { credentials: 'same-origin' });
  if (res.status === 200) { await c.put(req.url, res.clone()); return rangeable ? ranged(res, req) : res; }
  return res;
}
// Audio lives in the shared audio cache, or in a downloaded document's own cache (removing the
// document then frees its audio too).
async function audioFirst(req) {
  const c = await caches.open(AUDIO_C);
  const hit = await c.match(req.url);
  if (hit) return ranged(hit, req);
  const idx = await readIndex();
  for (const id of Object.keys(idx)) {
    const dc = await caches.open(DOC_PREFIX + id);
    const dhit = await dc.match(req.url);
    if (dhit) return ranged(dhit, req);
  }
  try {
    const res = await fetch(req.url, { credentials: 'same-origin' });
    if (res.status === 200) { await c.put(req.url, res.clone()); return ranged(res, req); }
    return res;
  } catch (err) {
    return new Response('', { status: 504, statusText: 'Offline and not saved' });
  }
}
async function networkFirst(req) {
  const c = await caches.open(SHELL_C);
  try {
    // Revalidate with the server: a new deploy must reach the app, never a stale shell from the
    // browser's own HTTP cache.
    const res = await fetch(req, { cache: 'no-cache' });
    if (res.ok && res.type === 'basic') c.put(req.mode === 'navigate' ? '/' : req, res.clone());
    return res;
  } catch (err) {
    const hit = await c.match(req.mode === 'navigate' ? '/' : req);
    if (hit) return hit;
    throw err;
  }
}
// A downloaded document answers from its own cache when the network is gone; the document
// itself is always refreshed while online (position, voice, language), every other /api request
// stays network-only.
function offlineMiss() {
  return new Response(JSON.stringify({ detail: 'This part was not saved for offline listening.' }),
    { status: 504, headers: { 'Content-Type': 'application/json' } });
}
async function apiDoc(id, req) {
  const idx = await readIndex();
  if (!idx[id]) return fetch(req);
  const c = await caches.open(DOC_PREFIX + id);
  const isSeg = /\/seg\/\d+$/.test(new URL(req.url).pathname);
  if (!isSeg) {
    try {
      const res = await fetch(req, { cache: 'no-cache' });
      if (res.ok) await c.put(new URL(req.url).pathname, res.clone());
      return res;
    } catch {
      const hit = await c.match(req.url, { ignoreSearch: true });
      return hit || offlineMiss();
    }
  }
  const exact = await c.match(req.url);
  if (exact) return exact;
  try { return await fetch(req); } catch {
    const loose = await c.match(req.url, { ignoreSearch: true });
    return loose || offlineMiss();
  }
}

const DOC_RE = /^\/api\/docs\/([^/]+)(?:\/|$)/;

self.addEventListener('fetch', (e) => {
  const req = e.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith('/exports/')) return;
  if (url.pathname.startsWith('/api/')) {
    const m = DOC_RE.exec(url.pathname);
    if (m) e.respondWith(apiDoc(m[1], req));
    return;
  }
  if (url.pathname.startsWith('/audio/')) { e.respondWith(audioFirst(req)); return; }
  if (url.pathname.startsWith('/covers/')) { e.respondWith(cacheFirst(COVER_C, req, false)); return; }
  if (req.mode === 'navigate' || SHELL.includes(url.pathname) || url.pathname.startsWith('/assets/') || url.pathname.startsWith('/icons/')) {
    e.respondWith(networkFirst(req));
  }
});
