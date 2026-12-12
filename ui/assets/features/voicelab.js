// Voicelab: the voice library page, in-browser recording, cloning and delivery presets.
//
// The page at #/x/voices lists Fish's public voices with real filters, a synthesized
// preview per voice, a favorite star and a "Use" action that makes a voice the default.
// Each row also carries a three-step Delivery control (Subtle / Balanced / Expressive)
// that writes {temperature, top_p} for that voice; the reader's synthesis reads it.
// "Create a voice" records 10 to 30 seconds in the browser (or takes an upload), sends it
// with consent, and polls the clone job. Cloned voices are listed under "Mine".
import { saveSettings } from '../store.js';

const READ = 'At the edge of the harbour the water kept its own slow time, lifting the boats and letting them down again. I walked the length of the pier twice before the light changed, and by then the gulls had gone quiet over the roofs.';

const LEVELS = [
  ['subtle', 'Subtle'],
  ['balanced', 'Balanced'],
  ['expressive', 'Expressive'],
];
const MIN_S = 10;
const MAX_S = 30;

const VL = {
  filters: { lang: '', gender: '', age: '', style: '', q: '', sort: 'popular' },
  facets: { languages: [], genders: [], ages: [], styles: [] },
  items: [], page: 1, more: false, seq: 0, loading: false, finished: 0,
  favs: new Map(), presets: {}, levels: {}, mine: [],
  ui: null, el: null,
  audio: null, playing: null, clipUrl: '', testClip: '',
  rec: { mr: null, stream: null, ctx: null, raf: 0, chunks: [], t0: 0, tick: 0, url: '' },
  take: null,
  cloning: false,
};

const FALLBACK = {
  languages: [{ code: 'en', label: 'English' }, { code: 'es', label: 'Spanish' }, { code: 'fr', label: 'French' },
    { code: 'de', label: 'German' }, { code: 'ja', label: 'Japanese' }, { code: 'ko', label: 'Korean' },
    { code: 'zh', label: 'Chinese' }, { code: 'ar', label: 'Arabic' }],
  genders: [{ code: 'female', label: 'Female' }, { code: 'male', label: 'Male' }],
  ages: [{ code: 'young', label: 'Young' }, { code: 'middle-aged', label: 'Middle aged' }, { code: 'old', label: 'Older' }],
  styles: [{ code: 'narration', label: 'Narration' }, { code: 'conversational', label: 'Conversational' },
    { code: 'calm', label: 'Calm' }, { code: 'storytelling', label: 'Storytelling' },
    { code: 'character-voice', label: 'Character' }, { code: 'social-media', label: 'Social media' }],
};

export default function init(host) {
  const { h, icon, toast, fillFace } = host.ui;
  const api = host.api;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  if (!VL.audio) {
    VL.audio = new Audio();
    VL.audio.preload = 'none';
    VL.audio.addEventListener('ended', () => stopPreview());
  }

  // ---------------------------------------------------------------- small pieces

  const snap = (v) => ({ id: v.id, title: v.title, lang: v.lang || [], tags: v.tags || [],
    description: v.description || '', cover: v.cover || null, uses: v.uses || 0, author: v.author || '' });

  // Fish serves a "Thumbnail not found" placeholder for a cover path without its hash, so only
  // a complete coverimage/<id>/<hash> URL gets shown; otherwise the initial is used.
  const coverOk = (v) => {
    const c = v && v.cover;
    return typeof c === 'string' && /^https:\/\/[^/]*fish\.audio\/coverimage\/[0-9a-f]{32}\/[^/]+$/.test(c) ? c : null;
  };
  const faceFor = (v) => fillFace(h('span', { class: 'vc-face' }), { ...v, cover: coverOk(v) });

  const langName = (code) => (VL.facets.names || {})[code] || (VL.facets.languages.find((l) => l.code === code) || {}).label || String(code).toUpperCase();

  function tagline(v) {
    const bits = [];
    const lang = (v.lang || [])[0];
    if (lang) bits.push(langName(lang));
    for (const t of v.tags || []) {
      if (['female', 'male'].includes(t)) bits.push(t === 'female' ? 'Female' : 'Male');
      else if (['young', 'middle-aged', 'old'].includes(t)) bits.push(t === 'middle-aged' ? 'Middle aged' : t[0].toUpperCase() + t.slice(1));
      else if (['narration', 'conversational', 'calm', 'storytelling', 'character-voice', 'social-media'].includes(t)) bits.push(t.replace('-', ' ').replace(/^./, (c) => c.toUpperCase()));
      if (bits.length >= 4) break;
    }
    if (!bits.length && v.description) return v.description;
    return bits.join(' · ');
  }

  function levelOf(id) {
    const p = VL.presets[id];
    if (!p) return 'balanced';
    for (const [k, v] of Object.entries(VL.levels || {})) {
      if (Math.abs(v.temperature - p.temperature) < 0.02 && Math.abs(v.top_p - p.top_p) < 0.02) return k;
    }
    return '';
  }

  const msg = (text, extra) => h('li', { class: 'sheet-msg' }, extra || null, h('span', { text }));

  // ---------------------------------------------------------------- preview

  function stopPreview() {
    if (VL.audio) {
      VL.audio.pause();
      VL.audio.removeAttribute('src');
    }
    if (VL.clipUrl) { URL.revokeObjectURL(VL.clipUrl); VL.clipUrl = ''; }
    if (VL.playing && VL.playing.btn) {
      const b = VL.playing.btn;
      b.classList.remove('is-playing');
      b.setAttribute('aria-busy', 'false');
      const use = b.querySelector('use');
      if (use) use.setAttribute('href', '#i-play');
    }
    VL.playing = null;
  }

  async function preview(v, btn) {
    if (VL.playing && VL.playing.id === v.id) { stopPreview(); return; }
    stopPreview();
    btn.setAttribute('aria-busy', 'true');
    btn.disabled = true;
    try {
      const r = await api.post('/api/voicelab/preview', { voice: v.id });
      await playClip(r.url);
      VL.playing = { id: v.id, btn };
      btn.classList.add('is-playing');
      const use = btn.querySelector('use');
      if (use) use.setAttribute('href', '#i-pause');
    } catch (e) {
      VL.lastError = e.message;
      toast(`Preview failed: ${e.message}`);
    } finally {
      btn.disabled = false;
      btn.setAttribute('aria-busy', 'false');
    }
  }

  // Play a clip from a fetched blob, not straight from the URL: Chrome's media loader can
  // wedge on an HTTP clip whose earlier download was aborted, and a blob never does.
  async function playClip(url) {
    const r = await fetch(url, { cache: 'no-store' });
    if (!r.ok) throw new Error(`The preview could not load (HTTP ${r.status}).`);
    const blob = await r.blob();
    if (!blob.size) throw new Error('The preview came back empty.');
    if (VL.clipUrl) URL.revokeObjectURL(VL.clipUrl);
    VL.clipUrl = URL.createObjectURL(blob);
    VL.audio.src = VL.clipUrl;
    await Promise.race([
      VL.audio.play(),
      new Promise((_, reject) => setTimeout(() => reject(new Error('The preview did not start.')), 8000)),
    ]);
  }

  async function setTestClip(url) {
    const r = await fetch(url, { cache: 'no-store' });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    const blob = await r.blob();
    if (VL.testClip) URL.revokeObjectURL(VL.testClip);
    VL.testClip = URL.createObjectURL(blob);
    const ui = VL.ui;
    if (!ui) return;
    ui.test.src = VL.testClip;
    ui.test.hidden = false;
  }

  // ---------------------------------------------------------------- favorites

  async function loadFavs() {
    try {
      const d = await api.get('/api/voicelab/favs');
      VL.favs = new Map((d.items || []).map((i) => [i.id, i]));
    } catch { /* the library still works without the favorite list */ }
    paintFavSettings();
  }

  async function toggleFav(v, btn) {
    const on = btn.getAttribute('aria-pressed') !== 'true';
    btn.disabled = true;
    try {
      const d = on
        ? await api.put(`/api/voicelab/favs/${v.id}`, { voice: snap(v) })
        : await api.del(`/api/voicelab/favs/${v.id}`);
      VL.favs = new Map((d.items || []).map((i) => [i.id, i]));
      for (const b of document.querySelectorAll(`.vl__row[data-id="${v.id}"] .vl__fav`)) {
        b.setAttribute('aria-pressed', String(on));
        b.setAttribute('aria-label', `${on ? 'Remove' : 'Add'} ${v.title} ${on ? 'from' : 'to'} favorites`);
      }
      paintFavSettings();
      toast(on ? `${v.title} is in your favorites` : `${v.title} is no longer a favorite`);
    } catch (e) {
      toast(e.message);
    } finally {
      btn.disabled = false;
    }
  }

  // ---------------------------------------------------------------- delivery presets

  async function loadPresets() {
    try {
      const d = await api.get('/api/voicelab/presets');
      VL.presets = d.presets || {};
      VL.levels = d.levels || {};
      if (host.store && host.store.S) host.store.S.presets = { ...VL.presets };
    } catch { /* balanced by default */ }
    paintDelivery();
  }

  function paintDelivery() {
    for (const b of document.querySelectorAll('.vl__d')) {
      const id = b.closest('.vl__row') && b.closest('.vl__row').dataset.id;
      b.setAttribute('aria-pressed', String(levelOf(id) === b.dataset.level));
    }
  }

  async function setDelivery(v, level, group) {
    const preset = (VL.levels || {})[level];
    if (!preset) return;
    const before = { ...VL.presets };
    VL.presets[v.id] = { ...preset };
    for (const b of group.querySelectorAll('.vl__d')) b.setAttribute('aria-pressed', String(b.dataset.level === level));
    try {
      const d = await api.put('/api/voicelab/presets', { [v.id]: preset });
      VL.presets = d.presets || VL.presets;
      if (host.store && host.store.S) host.store.S.presets = { ...VL.presets };
      toast(`${v.title}: ${level} delivery`);
    } catch (e) {
      VL.presets = before;
      paintDelivery();
      toast(`Delivery not saved: ${e.message}`);
    }
  }

  // ---------------------------------------------------------------- one row

  function row(v, { mine = false } = {}) {
    const isDefault = host.store && host.store.S && host.store.S.settings && host.store.S.settings.voice === v.id;
    const face = faceFor(v);

    const group = h('div', { class: 'vl__delivery', role: 'group', 'aria-label': `Delivery for ${v.title}` });
    for (const [key, label] of LEVELS) {
      const b = h('button', { class: 'vl__d', type: 'button', dataset: { level: key }, 'aria-pressed': 'false', text: label });
      b.addEventListener('click', () => setDelivery(v, key, group));
      group.append(b);
    }

    const prev = h('button', { class: 'key key--icon vl__prev', type: 'button', 'aria-label': `Preview ${v.title}`, 'aria-busy': 'false' }, icon('play', 'ico ico--fill'));
    prev.addEventListener('click', () => preview(v, prev));

    const fav = h('button', { class: 'key key--icon vl__fav', type: 'button', 'aria-pressed': String(!!v.fav || VL.favs.has(v.id)),
      'aria-label': `${v.fav || VL.favs.has(v.id) ? 'Remove' : 'Add'} ${v.title} ${v.fav || VL.favs.has(v.id) ? 'from' : 'to'} favorites` }, icon('bookmark'));
    fav.addEventListener('click', () => toggleFav(v, fav));

    const use = h('button', { class: 'key vl__use', type: 'button', 'aria-label': `Use ${v.title} as the default voice` },
      icon('check'), h('span', { text: 'Use' }));
    use.addEventListener('click', async () => {
      await saveSettings({ voice: v.id });
      toast(`${v.title} is your default voice`);
      document.dispatchEvent(new CustomEvent('defaultvoice'));
      paintDefaults();
    });

    const end = h('div', { class: 'slip__end vl__end' }, prev, fav, use);

    if (mine) {
      const del = h('button', { class: 'key key--icon slip__del vl__del', type: 'button', 'aria-label': `Delete ${v.title}` }, icon('trash'));
      let armed = 0;
      del.addEventListener('click', async () => {
        if (!armed) {
          armed = setTimeout(() => { armed = 0; del.classList.remove('is-armed'); del.setAttribute('aria-label', `Delete ${v.title}`); }, 4000);
          del.classList.add('is-armed');
          del.setAttribute('aria-label', `Tap again to delete ${v.title}`);
          toast(`Tap delete again to remove ${v.title}`);
          return;
        }
        clearTimeout(armed);
        armed = 0;
        del.disabled = true;
        try {
          await api.del(`/api/voicelab/mine/${v.id}`);
          toast(`${v.title} was deleted`);
          await loadMine();
        } catch (e) {
          toast(e.message);
          del.disabled = false;
        }
      });
      end.append(del);
    }

    const title = h('p', { class: 'slip__title' }, h('span', { text: v.title }), isDefault ? h('span', { class: 'vl__badge', text: 'Default' }) : null);
    const li = h('li', { class: 'slip vl__row' },
      h('span', { class: 'vl__face' }, face),
      h('div', { class: 'slip__body' }, title, h('p', { class: 'slip__by' }, h('span', { text: tagline(v) })), group),
      end);
    li.dataset.id = v.id;
    li.dataset.lang = (v.lang || []).join(' ');
    li.dataset.tags = (v.tags || []).join(' ');
    if (mine) li.dataset.mine = '1';
    return li;
  }

  function paintDefaults() {
    const cur = host.store && host.store.S && host.store.S.settings && host.store.S.settings.voice;
    for (const r of document.querySelectorAll('.vl__row')) {
      const t = r.querySelector('.slip__title');
      if (!t) continue;
      const badge = t.querySelector('.vl__badge');
      if (r.dataset.id === cur && !badge) t.append(h('span', { class: 'vl__badge', text: 'Default' }));
      else if (r.dataset.id !== cur && badge) badge.remove();
    }
  }

  // ---------------------------------------------------------------- browse

  function chipRow(key, label, options) {
    const box = h('div', { class: 'vl__chips', role: 'group', 'aria-label': label });
    const paint = () => {
      const cur = VL.filters[key];
      box.replaceChildren(...[{ code: '', label: 'All' }, ...options].map((o) => {
        const b = h('button', { class: 'key chip', type: 'button', dataset: { v: o.code }, 'aria-pressed': String(cur === o.code), text: o.label });
        b.addEventListener('click', () => {
          VL.filters[key] = o.code;
          paint();
          loadBrowse(1);
        });
        return b;
      }));
    };
    paint();
    return h('div', { class: 'vl__frow', dataset: { k: key } },
      h('span', { class: 'vl__flabel small muted', text: label }), box);
  }

  async function ensureFacets() {
    try {
      const d = await api.get('/api/voicelab/languages');
      VL.facets = {
        languages: d.items || [], names: d.names || {},
        genders: d.genders || [], ages: d.ages || [], styles: d.styles || [],
      };
    } catch {
      VL.facets = FALLBACK;
    }
    if (!VL.facets.languages.length) VL.facets.languages = FALLBACK.languages;
  }

  async function loadBrowse(page, { append = false } = {}) {
    const ui = VL.ui;
    if (!ui) return;
    const seq = ++VL.seq;
    VL.loading = true;
    if (!append) ui.list.replaceChildren(msg('Loading voices', h('span', { class: 'spin' })));
    ui.more.disabled = true;
    const params = new URLSearchParams();
    for (const [k, v] of Object.entries(VL.filters)) if (v) params.set(k, v);
    params.set('page', String(page));
    let d;
    try {
      d = await api.get(`/api/voicelab/browse?${params.toString()}`);
    } catch (e) {
      if (seq !== VL.seq) return;
      VL.loading = false;
      ui.list.replaceChildren(h('li', { class: 'vl__err' }, h('p', { class: 'import__err', text: e.message }),
        h('button', { class: 'key', type: 'button', onclick: () => loadBrowse(page) }, icon('retry'), h('span', { text: 'Retry' }))));
      ui.count.textContent = '';
      ui.more.hidden = true;
      ui.more.disabled = false;
      return;
    }
    if (seq !== VL.seq) return;
    VL.loading = false;
    VL.finished += 1;
    VL.page = page;
    VL.more = !!d.more;
    if (!append) VL.items = [];
    const seen = new Set(VL.items.map((i) => i.id));
    const fresh = (d.items || []).filter((i) => !seen.has(i.id));
    VL.items.push(...fresh);
    const rows = fresh.map((v) => row(v));
    if (append) ui.list.append(...rows);
    else if (rows.length) ui.list.replaceChildren(...rows);
    else ui.list.replaceChildren(h('li', { class: 'vl__empty' },
      h('p', { class: 'empty__t', text: 'No voices match those filters.' }),
      h('p', { class: 'small muted', text: 'Try a different language, or clear the filters.' }),
      h('button', { class: 'key', type: 'button', onclick: clearFilters }, h('span', { text: 'Clear filters' }))));
    ui.count.textContent = VL.items.length ? `${VL.items.length} ${VL.items.length === 1 ? 'voice' : 'voices'} shown` : '';
    ui.more.hidden = !VL.more;
    ui.more.disabled = false;
    paintDelivery();
  }

  function clearFilters() {
    VL.filters = { lang: '', gender: '', age: '', style: '', q: '', sort: 'popular' };
    const ui = VL.ui;
    if (ui) {
      ui.q.value = '';
      for (const b of ui.sort.querySelectorAll('.seg__b')) b.setAttribute('aria-checked', String(b.dataset.v === 'popular'));
      for (const rowEl of ui.filters.querySelectorAll('.vl__frow')) {
        const key = rowEl.dataset.k;
        for (const b of rowEl.querySelectorAll('.chip')) b.setAttribute('aria-pressed', String(b.dataset.v === ''));
        void key;
      }
    }
    loadBrowse(1);
  }

  async function loadMine() {
    const ui = VL.ui;
    if (!ui) return;
    try {
      const d = await api.get('/api/voicelab/browse?mine=1');
      VL.mine = d.items || [];
    } catch (e) {
      ui.mineList.replaceChildren(h('p', { class: 'small muted', text: `Your voices could not load: ${e.message}` }));
      return;
    }
    if (!VL.mine.length) {
      ui.mineList.replaceChildren(h('p', { class: 'small muted', text: 'No voices of your own yet. Record one above and it will appear here.' }));
      return;
    }
    ui.mineList.replaceChildren(...VL.mine.map((v) => row(v, { mine: true })));
    paintDelivery();
  }

  // ---------------------------------------------------------------- recording

  const mimePick = () => {
    if (typeof MediaRecorder === 'undefined') return '';
    for (const m of ['audio/webm;codecs=opus', 'audio/webm', 'audio/ogg;codecs=opus', 'audio/mp4']) {
      try { if (MediaRecorder.isTypeSupported(m)) return m; } catch { /* keep looking */ }
    }
    return '';
  };

  const extFor = (mime) => (mime.includes('webm') ? 'webm' : mime.includes('ogg') ? 'ogg' : mime.includes('mp4') ? 'm4a' : 'webm');

  // The length of an uploaded take, so the clone route can check it without ffprobe.
  function clipSeconds(file) {
    return new Promise((resolve) => {
      let url = '';
      try {
        url = URL.createObjectURL(file);
        const a = new Audio();
        const done = (v) => { URL.revokeObjectURL(url); resolve(v); };
        a.preload = 'metadata';
        a.addEventListener('loadedmetadata', () => done(Number.isFinite(a.duration) ? a.duration : 0));
        a.addEventListener('error', () => done(0));
        a.src = url;
      } catch {
        if (url) URL.revokeObjectURL(url);
        resolve(0);
      }
    });
  }
  const clock = (s) => `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, '0')}`;

  function setTake(blob, name, source, seconds = 0) {
    if (VL.take && VL.take.url) URL.revokeObjectURL(VL.take.url);
    const url = URL.createObjectURL(blob);
    VL.take = { blob, name, source, url, seconds, ext: source === 'file' ? (name.split('.').pop() || 'webm').toLowerCase() : extFor(blob.type || '') };
    const ui = VL.ui;
    if (!ui) return;
    ui.takeName.textContent = `${name} · ${(blob.size / 1024 / 1024).toFixed(1)} MB`;
    ui.take.hidden = false;
    ui.test.src = url;
    ui.test.hidden = false;
    ui.status.textContent = 'Sample ready. Name it, tick the consent box, then create the voice.';
    ui.status.classList.remove('import__err');
  }

  function paintTimer() {
    const ui = VL.ui;
    if (!ui) return;
    const elapsed = VL.rec.t0 ? (Date.now() - VL.rec.t0) / 1000 : 0;
    ui.time.textContent = `${clock(elapsed)} / ${clock(MAX_S)}`;
    const ready = elapsed >= MIN_S;
    ui.recBtn.disabled = !ready && !!VL.rec.mr;
    ui.recHint.textContent = !VL.rec.mr ? 'Up to 30 seconds. Ten seconds is enough.'
      : ready ? 'You can stop now, or keep going to 30 seconds.' : `Keep reading. ${Math.ceil(MIN_S - elapsed)} s more before you can stop.`;
  }

  function meter() {
    const { ctx, stream } = VL.rec;
    if (!ctx || !stream) return;
    const src = ctx.createMediaStreamSource(stream);
    const an = ctx.createAnalyser();
    an.fftSize = 1024;
    src.connect(an);
    const buf = new Uint8Array(an.fftSize);
    const step = () => {
      an.getByteTimeDomainData(buf);
      let sum = 0;
      for (const x of buf) { const v = (x - 128) / 128; sum += v * v; }
      const rms = Math.sqrt(sum / buf.length);
      const ui = VL.ui;
      if (ui) ui.meterFill.style.width = `${Math.min(100, Math.round(rms * 320))}%`;
      VL.rec.raf = requestAnimationFrame(step);
    };
    step();
  }

  async function startRec() {
    const ui = VL.ui;
    if (!ui) return;
    const mime = mimePick();
    if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia || !mime) {
      ui.status.textContent = 'This browser cannot record. Upload a recording instead.';
      ui.status.classList.add('import__err');
      return;
    }
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true, noiseSuppression: true } });
      VL.rec.stream = stream;
      VL.rec.chunks = [];
      VL.rec.mr = new MediaRecorder(stream, { mimeType: mime });
      VL.rec.mr.addEventListener('dataavailable', (e) => { if (e.data && e.data.size) VL.rec.chunks.push(e.data); });
      VL.rec.mr.addEventListener('stop', () => {
        const type = VL.rec.mr && VL.rec.mr.mimeType ? VL.rec.mr.mimeType.split(';')[0] : (mime.split(';')[0] || 'audio/webm');
        const blob = new Blob(VL.rec.chunks, { type });
        const secs = VL.rec.t0 ? (Date.now() - VL.rec.t0) / 1000 : 0;
        stopRec();
        if (blob.size < 2000) {
          ui.status.textContent = 'That take was empty. Check the microphone and try again.';
          ui.status.classList.add('import__err');
          return;
        }
        setTake(blob, `take ${clock(secs)}.${extFor(type)}`, 'rec', secs);
      });
      VL.rec.t0 = Date.now();
      VL.rec.mr.start(250);
      ui.recLabel.textContent = 'Stop';
      ui.recBtn.classList.add('is-rec');
      ui.recBtn.disabled = true;
      ui.recBtn.setAttribute('aria-label', 'Stop recording');
      ui.status.textContent = 'Recording. Read the paragraph above at your own pace.';
      ui.status.classList.remove('import__err');
      try {
        VL.rec.ctx = new (window.AudioContext || window.webkitAudioContext)();
        meter();
      } catch { /* the meter is a nicety */ }
      VL.rec.tick = setInterval(() => {
        paintTimer();
        const elapsed = (Date.now() - VL.rec.t0) / 1000;
        if (elapsed >= MAX_S && VL.rec.mr && VL.rec.mr.state === 'recording') VL.rec.mr.stop();
      }, 200);
      paintTimer();
    } catch (e) {
      const why = e && e.name === 'NotAllowedError' ? 'Microphone access was blocked.' : 'No microphone was found.';
      ui.status.textContent = `${why} Upload a recording instead.`;
      ui.status.classList.add('import__err');
      stopRec();
    }
  }

  function stopRec() {
    clearInterval(VL.rec.tick);
    cancelAnimationFrame(VL.rec.raf);
    if (VL.rec.ctx) { try { VL.rec.ctx.close(); } catch { /* already closed */ } VL.rec.ctx = null; }
    if (VL.rec.stream) { for (const t of VL.rec.stream.getTracks()) t.stop(); VL.rec.stream = null; }
    const mr = VL.rec.mr;
    VL.rec.mr = null;
    VL.rec.t0 = 0;
    const ui = VL.ui;
    if (ui) {
      ui.recLabel.textContent = 'Record';
      ui.recBtn.classList.remove('is-rec');
      ui.recBtn.disabled = false;
      ui.recBtn.setAttribute('aria-label', 'Start recording');
      ui.meterFill.style.width = '0%';
      ui.time.textContent = `0:00 / ${clock(MAX_S)}`;
      ui.recHint.textContent = 'Up to 30 seconds. Ten seconds is enough.';
    }
    if (mr && mr.state === 'recording') mr.stop();
  }

  function toggleRec() {
    if (VL.rec.mr) {
      const elapsed = VL.rec.t0 ? (Date.now() - VL.rec.t0) / 1000 : 0;
      if (elapsed >= MIN_S && VL.rec.mr.state === 'recording') VL.rec.mr.stop();
      return;
    }
    startRec();
  }

  // ---------------------------------------------------------------- cloning

  async function cloneVoice() {
    const ui = VL.ui;
    if (!ui || VL.cloning) return;
    const title = ui.title.value.trim();
    const consent = ui.consent.checked;
    if (!VL.take) { ui.status.textContent = 'Record or upload a sample first.'; ui.status.classList.add('import__err'); return; }
    if (!consent) { ui.status.textContent = 'Tick the consent box before creating a voice.'; ui.status.classList.add('import__err'); ui.consent.focus(); return; }
    if (title.length < 2) { ui.status.textContent = 'Give the voice a name (two letters at least).'; ui.status.classList.add('import__err'); ui.title.focus(); return; }

    VL.cloning = true;
    ui.cloneBtn.disabled = true;
    ui.progress.hidden = false;
    ui.progBar.style.width = '6%';
    ui.progText.textContent = 'Sending the sample';
    ui.status.textContent = '';
    ui.status.classList.remove('import__err');

    const fd = new FormData();
    fd.append('title', title);
    fd.append('consent', 'true');
    fd.append('sample', VL.take.blob, VL.take.name.replace(/[^\w.\-]+/g, '-'));
    if (VL.take.source === 'rec') fd.append('transcript', READ);
    // The app has no ffmpeg: mp3/wav headers are checked on the server, other containers
    // trust this timer (the recorder stops itself at 30 s; an upload reports its own length).
    if (VL.take.seconds) fd.append('seconds', String(VL.take.seconds));

    try {
      const r = await api.post('/api/voicelab/clone', fd);
      ui.progText.textContent = r.seconds ? `Cloning from ${r.seconds} s of audio` : 'Cloning from your sample';
      let job = null;
      for (let i = 0; i < 240; i++) {
        await sleep(1200);
        job = await api.get(`/api/voicelab/clone/${encodeURIComponent(r.job)}`);
        const p = Math.max(0.08, Math.min(0.99, Number(job.progress) || 0));
        ui.progBar.style.width = `${Math.round(p * 100)}%`;
        if (job.detail) ui.progText.textContent = job.detail;
        if (job.status === 'done' || job.status === 'error') break;
      }
      if (!job || job.status !== 'done') throw new Error((job && job.detail) || 'The clone did not finish.');
      ui.progBar.style.width = '100%';
      ui.progText.textContent = 'Voice ready';
      const v = job.voice || { id: job.result, title };
      toast(`${v.title || title} is ready`);
      await loadMine();
      ui.status.textContent = 'Created. It is listed under Mine, and you can test it above.';
      ui.status.classList.remove('import__err');
      ui.test.hidden = false;
      try {
        const p = await api.post('/api/voicelab/preview', { voice: v.id });
        await setTestClip(p.url);
      } catch { /* the preview may lag a moment behind the clone */ }
      if (VL.take && VL.take.url) URL.revokeObjectURL(VL.take.url);
      VL.take = null;
      ui.take.hidden = true;
      ui.consent.checked = false;
      if (VL.mine.length) ui.mine.scrollIntoView({ behavior: 'smooth', block: 'start' });
    } catch (e) {
      ui.progText.textContent = '';
      ui.progress.hidden = true;
      ui.status.textContent = e.message;
      ui.status.classList.add('import__err');
    } finally {
      VL.cloning = false;
      ui.cloneBtn.disabled = false;
    }
  }

  // ---------------------------------------------------------------- the page

  function build(box) {
    const ui = {};

    ui.q = h('input', { class: 'well', type: 'search', id: 'vlQ', placeholder: 'Search by name', 'aria-label': 'Search voices by name' });
    ui.sort = h('div', { class: 'seg seg--inline vl__sort', role: 'radiogroup', 'aria-label': 'Sort' });
    for (const [v, label] of [['popular', 'Popular'], ['new', 'New']]) {
      const b = h('button', { class: 'seg__b', type: 'button', role: 'radio', dataset: { v }, text: label, 'aria-checked': String(VL.filters.sort === v) });
      b.addEventListener('click', () => {
        VL.filters.sort = v;
        for (const x of ui.sort.querySelectorAll('.seg__b')) x.setAttribute('aria-checked', String(x.dataset.v === v));
        loadBrowse(1);
      });
      ui.sort.append(b);
    }
    let typing = 0;
    ui.q.addEventListener('input', () => {
      clearTimeout(typing);
      typing = setTimeout(() => { VL.filters.q = ui.q.value.trim(); loadBrowse(1); }, 320);
    });
    const search = h('form', { class: 'vl__search', onsubmit: (e) => { e.preventDefault(); clearTimeout(typing); VL.filters.q = ui.q.value.trim(); loadBrowse(1); } }, ui.q, ui.sort);

    ui.filters = h('div', { class: 'vl__filters' },
      chipRow('lang', 'Language', VL.facets.languages),
      chipRow('gender', 'Gender', VL.facets.genders),
      chipRow('age', 'Age', VL.facets.ages),
      chipRow('style', 'Style', VL.facets.styles));

    ui.count = h('p', { class: 'vl__count small muted', 'aria-live': 'polite' });
    ui.list = h('ol', { class: 'stack vl__list', 'aria-label': 'Voices' });
    ui.more = h('button', { class: 'key key--wide vl__more', type: 'button', hidden: true }, h('span', { text: 'Show more' }));
    ui.more.addEventListener('click', () => loadBrowse(VL.page + 1, { append: true }));

    // create
    ui.recBtn = h('button', { class: 'key key--ink vl__recbtn', type: 'button', 'aria-label': 'Start recording' }, icon('mic'), h('span', { text: 'Record' }));
    ui.recLabel = ui.recBtn.querySelector('span');
    ui.recBtn.addEventListener('click', toggleRec);
    ui.time = h('span', { class: 'vl__time tnum', text: `0:00 / ${clock(MAX_S)}` });
    ui.meterFill = h('i', { class: 'vl__meterfill' });
    ui.recHint = h('p', { class: 'small muted vl__hint', text: 'Up to 30 seconds. Ten seconds is enough.' });
    ui.takeName = h('p', { class: 'small muted vl__take', text: '' });
    ui.take = h('div', { class: 'vl__takerow', hidden: true }, ui.takeName);
    ui.file = h('input', { type: 'file', accept: 'audio/*,.webm,.ogg,.m4a,.mp3,.wav', hidden: true, id: 'vlFile' });
    ui.fileBtn = h('button', { class: 'key', type: 'button' }, icon('file'), h('span', { text: 'Upload a recording' }));
    ui.fileBtn.addEventListener('click', () => ui.file.click());
    ui.file.addEventListener('change', async () => {
      const f = ui.file.files && ui.file.files[0];
      if (!f) return;
      setTake(f, f.name, 'file', await clipSeconds(f));
    });
    ui.title = h('input', { class: 'well', type: 'text', id: 'vlTitle', placeholder: 'Name this voice', maxlength: '60', 'aria-label': 'Voice name' });
    ui.consent = h('input', { class: 'switch', type: 'checkbox', id: 'vlConsent' });
    ui.cloneBtn = h('button', { class: 'key key--ink key--wide', type: 'button' }, icon('spark'), h('span', { text: 'Create the voice' }));
    ui.cloneBtn.addEventListener('click', cloneVoice);
    ui.progBar = h('i');
    ui.progress = h('div', { class: 'vl__progress', hidden: true }, h('div', { class: 'line' }, ui.progBar), h('p', { class: 'small muted', text: '' }));
    ui.progText = ui.progress.querySelector('p');
    ui.status = h('p', { class: 'small vl__status', 'aria-live': 'polite', text: '' });
    ui.test = h('audio', { class: 'vl__test', controls: true, hidden: true, 'aria-label': 'Test the voice' });

    ui.mineList = h('div', { class: 'stack vl__mine' });
    ui.mine = h('section', { class: 'vl__minewrap', id: 'vlMine' },
      h('div', { class: 'vl__sechead' }, h('h3', { class: 'h3', text: 'Mine' }),
        h('p', { class: 'small muted', text: 'Voices cloned from your own recordings.' })),
      ui.mineList);

    const create = h('section', { class: 'vl__create', id: 'vlCreate' },
      h('div', { class: 'vl__sechead' }, h('h3', { class: 'h3', text: 'Create a voice' }),
        h('p', { class: 'small muted', text: 'Record your own voice for ten to thirty seconds, or upload a take. Fish clones it privately; the first twenty voices are free.' })),
      h('blockquote', { class: 'vl__read', text: READ }),
      h('div', { class: 'vl__recrow' }, ui.recBtn,
        h('div', { class: 'vl__meter', 'aria-hidden': 'true' }, ui.meterFill), ui.time),
      ui.recHint,
      h('div', { class: 'vl__or' }, h('span', { class: 'small muted', text: 'or' }), ui.fileBtn, ui.file),
      ui.take,
      h('label', { class: 'vl__field' }, h('span', { class: 'small muted', text: 'Name' }), ui.title),
      h('label', { class: 'row vl__consent' },
        h('span', {}, 'This is my own voice, or I have permission to clone it.',
          h('span', { class: 'small muted', text: 'Only clone a voice you own or are allowed to use.' })), ui.consent),
      ui.cloneBtn, ui.progress, ui.status, ui.test);

    box.replaceChildren(
      h('header', { class: 'vl__head' },
        h('div', {}, h('h2', { class: 'h2', text: 'Voices' }),
          h('p', { class: 'small muted', text: 'The public library, your favorites, and a voice of your own.' })),
        h('button', { class: 'key', type: 'button', onclick: () => create.scrollIntoView({ behavior: 'smooth', block: 'start' }) }, icon('mic'), h('span', { text: 'Create a voice' }))),
      search, ui.filters, ui.count, ui.list, ui.more, create, ui.mine);

    return ui;
  }

  async function renderVoices(box) {
    stopPreview();
    VL.items = [];
    VL.seq++;
    const ui = build(box);
    VL.ui = ui;
    VL.el = box;
    await Promise.all([ensureFacets(), loadFavs(), loadPresets()]);
    // facets may have arrived after the chips were built
    const rows = ui.filters.querySelectorAll('.vl__frow');
    const wanted = [['lang', 'Language', VL.facets.languages], ['gender', 'Gender', VL.facets.genders],
      ['age', 'Age', VL.facets.ages], ['style', 'Style', VL.facets.styles]];
    rows.forEach((el, i) => {
      const [key, label, opts] = wanted[i];
      el.replaceWith(chipRow(key, label, opts));
    });
    await Promise.all([loadBrowse(1), loadMine()]);
  }

  // ---------------------------------------------------------------- settings block

  function paintFavSettings() {
    const box = document.getElementById('vlFavSettings');
    if (!box) return;
    const items = [...VL.favs.values()];
    box.replaceChildren(
      h('div', { class: 'vl__sechead' }, h('h3', { class: 'h3', text: 'Favorite voices' }),
        h('p', { class: 'small muted', text: items.length ? 'Tap one to make it the default.' : 'Star a voice on the Voices page to keep it here.' })),
      items.length ? h('div', { class: 'stack vl__favlist' }, ...items.map((v) => {
        const use = h('button', { class: 'key chip', type: 'button' }, faceFor(v),
          h('span', { text: v.title || 'Voice' }));
        use.addEventListener('click', async () => {
          await saveSettings({ voice: v.id });
          toast(`${v.title || 'That voice'} is your default voice`);
          document.dispatchEvent(new CustomEvent('defaultvoice'));
          paintDefaults();
        });
        const rm = h('button', { class: 'key key--icon slip__del', type: 'button', 'aria-label': `Remove ${v.title || 'voice'} from favorites` }, icon('x'));
        rm.addEventListener('click', async () => {
          try {
            const d = await api.del(`/api/voicelab/favs/${v.id}`);
            VL.favs = new Map((d.items || []).map((i) => [i.id, i]));
            paintFavSettings();
            for (const b of document.querySelectorAll(`.vl__row[data-id="${v.id}"] .vl__fav`)) b.setAttribute('aria-pressed', 'false');
          } catch (e) { toast(e.message); }
        });
        return h('div', { class: 'vl__favrow' }, use, rm);
      })) : null);
  }

  host.add('settingsSections', {
    id: 'voicelab', order: 30,
    render: async (container) => {
      const box = h('div', { class: 'vl__settings', id: 'vlFavSettings' });
      container.append(box);
      if (!VL.favs.size) await loadFavs();
      paintFavSettings();
    },
  });

  host.add('views', {
    id: 'voices', title: 'Voices', nav: 'Voices', order: 35,
    render: (box) => renderVoices(box),
  });

  host.bus.addEventListener('route', (e) => {
    if (e.detail && e.detail.key !== 'x:voices') { stopPreview(); if (VL.rec.mr) stopRec(); }
  });
  addEventListener('pagehide', () => {
    stopPreview();
    if (VL.testClip) { URL.revokeObjectURL(VL.testClip); VL.testClip = ''; }
    if (VL.rec.mr) stopRec();
  });

  // Handy in devtools, and what the browser test drives.
  window.LoreleiVoicelab = {
    state: () => ({
      filters: { ...VL.filters }, count: VL.items.length, mine: VL.mine.length,
      favs: [...VL.favs.keys()], presets: { ...VL.presets }, playing: VL.playing ? VL.playing.id : null,
      take: VL.take ? VL.take.name : '', recording: !!VL.rec.mr, cloning: VL.cloning,
      levels: Object.keys(VL.levels || {}), loading: VL.loading, finished: VL.finished,
    }),
    rows: () => [...document.querySelectorAll('.vl__row')].map((r) => r.dataset.id),
    audio: () => (VL.audio ? {
      src: VL.audio.currentSrc || VL.audio.src, paused: VL.audio.paused,
      t: VL.audio.currentTime, ready: VL.audio.readyState,
      err: VL.audio.error ? VL.audio.error.code : 0, why: VL.lastError || '',
    } : null),
    reload: () => loadBrowse(1),
    preview: (id) => {
      const r = document.querySelector(`.vl__row[data-id="${id}"] .vl__prev`);
      if (r) r.click();
      return !!r;
    },
  };
}
