// Soundscape: an ambience bed under the narration, generated in the browser.
//
// The chip in the player tray opens a small sheet of scenes. Picking one previews it and
// remembers it for this document; with Auto on, the bed follows the story, crossfading to the
// scene the mood job chose for each chapter. Ambience never touches the narration audio: the
// player keeps its own <audio> elements, this module only listens to its state.
import { createEngine, SCENES as FALLBACK_SCENES } from './soundscape-audio.js';

const LS = 'lorelei-soundscape';
const DEFAULT_DB = -24;

const lsGet = (key, fallback) => {
  try {
    const raw = localStorage.getItem(key);
    return raw == null ? fallback : JSON.parse(raw);
  } catch { return fallback; }
};
const lsSet = (key, value) => {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* private mode */ }
};

export default function init(host) {
  const { h, icon, toast, makeSheet, openSheet } = host.ui;
  const enc = host.enc;
  const engine = createEngine();

  let docId = '';
  let catalog = FALLBACK_SCENES.map((s) => ({ ...s, hint: '' }));
  let moods = new Map();          // chapter -> {scene, intensity, title}
  let sceneId = '';
  let auto = false;
  let volume = lsGet(`${LS}-volume`, DEFAULT_DB);
  let on = false;                 // ambience enabled for this document
  let previewUntil = 0;
  let job = '';
  let pendingAuto = false;
  let sheet = null;
  let busy = '';

  const R = () => (host.reader && host.reader.R) || null;
  const player = () => host.player;
  const doc = () => { const r = R(); return r && r.doc; };
  const sceneLabel = (id) => (catalog.find((s) => s.id === id) || {}).label || '';
  const previewing = () => Date.now() < previewUntil;

  function persist() {
    if (!docId) return;
    lsSet(`${LS}:${docId}`, { scene: sceneId, auto, on, volume });
    lsSet(`${LS}-volume`, volume);
  }

  function adopt(id) {
    if (docId === id) return;
    docId = id;
    const saved = lsGet(`${LS}:${id}`, null) || {};
    sceneId = typeof saved.scene === 'string' ? saved.scene : '';
    auto = !!saved.auto;
    on = !!saved.on;
    volume = Number.isFinite(saved.volume) ? saved.volume : lsGet(`${LS}-volume`, DEFAULT_DB);
    moods = new Map();
    engine.setVolume(volume);
    loadMoods().catch(() => {});
  }

  async function loadMoods() {
    if (!docId) return;
    try {
      const d = await host.api.get(`/api/soundscape/${enc(docId)}/moods`);
      if (Array.isArray(d.catalog) && d.catalog.length) catalog = d.catalog;
      moods = new Map((d.scenes || []).map((m) => [m.chapter, m]));
    } catch { /* the sheet still works without moods */ }
    render();
    sync();
  }

  function desired() {
    if (!on) return '';
    if (auto && moods.size) {
      const r = R();
      const m = r && moods.get(r.chap);
      if (m) return m.scene;
    }
    return sceneId || (catalog[0] && catalog[0].id) || 'library';
  }

  function intensityOf(id) {
    if (!moods.size) return 0.5;
    for (const m of moods.values()) if (m.scene === id) return m.intensity;
    return 0.5;
  }

  // One place that decides whether sound should be coming out of the speakers right now.
  function sync() {
    const d = doc();
    if (!d || !on || (!player().playing && !previewing())) {
      if (engine.state().running) engine.setMuted(true);
      paintChip();
      return;
    }
    if (!engine.ctx && !(navigator.userActivation && navigator.userActivation.hasBeenActive)) {
      paintChip();
      return; // no gesture yet: browsers will not let a context start
    }
    engine.setMuted(false);
    const id = desired();
    if (id) {
      engine.setVolume(volume);
      engine.play(id, { intensity: intensityOf(id), fade: 3 });
    }
    paintChip();
  }

  function paintChip() {
    const b = document.querySelector('[data-feat="soundscape"]');
    if (!b) return;
    const live = engine.state().running && !engine.state().muted;
    const cur = desired() || sceneId;
    b.setAttribute('aria-pressed', String(!!on));
    b.title = on ? `Ambience on${cur ? `: ${sceneLabel(cur)}` : ''}` : 'Ambience';
    b.dataset.live = live ? '1' : '0';
  }

  function choose(id, { preview = true } = {}) {
    sceneId = id;
    on = true;
    auto = false;   // picking a scene by hand is an explicit choice, so Auto steps aside
    previewUntil = preview ? Date.now() + 12000 : previewUntil;
    persist();
    sync();
    if (preview) setTimeout(() => { if (!previewing()) sync(); }, 12100);
    render();
  }

  function silence() {
    on = false;
    previewUntil = 0;
    persist();
    engine.stop({ fade: 0.6 });
    sync();
    render();
  }

  async function scan() {
    if (!docId || job) return;
    const targetDoc = docId;
    busy = 'Reading the story';
    render();
    try {
      const r = await host.api.post(`/api/soundscape/${enc(targetDoc)}/moods`, { chapters: 0 });
      job = r.job;
      for (;;) {
        await new Promise((res) => setTimeout(res, 1500));
        const j = await host.api.get(`/api/jobs/${enc(job)}`);
        busy = j.detail || 'Reading the story';
        if (j.progress) busy = `${busy} · ${Math.round(j.progress * 100)}%`;
        render();
        if (j.status === 'done') break;
        if (j.status === 'error') throw new Error(j.detail || 'The scenes could not be read.');
      }
      if (docId !== targetDoc) return;
      await loadMoods();
      if (pendingAuto) { auto = true; on = true; pendingAuto = false; persist(); }
      toast(`Scenes ready for ${moods.size} chapter${moods.size === 1 ? '' : 's'}`);
    } catch (e) {
      if (pendingAuto) { pendingAuto = false; auto = false; }
      toast(e.message);
    } finally {
      job = '';
      busy = '';
      render();
      sync();
    }
  }

  function toggleAuto() {
    if (!moods.size) {
      pendingAuto = true;
      auto = true;
      scan();
      return;
    }
    auto = !auto;
    if (auto && !sceneId && moods.size) {
      const first = [...moods.values()][0];
      if (first) sceneId = first.scene;
    }
    on = on || auto;
    persist();
    sync();
    render();
  }

  // ---------------------------------------------------------------- the sheet

  function row(s) {
    const used = [...moods.values()].filter((m) => m.scene === s.id).length;
    const active = sceneId === s.id && on;
    const sub = [s.hint, used ? `${used} chapter${used === 1 ? '' : 's'}` : ''].filter(Boolean).join(' · ');
    const b = h('button', {
      class: 'opt ss-row', type: 'button', 'aria-pressed': String(active),
      dataset: { scene: s.id },
    }, h('span', { class: 'ss-row__t' },
      h('span', { text: s.label }),
      sub ? h('span', { class: 'small muted', text: sub }) : null));
    b.addEventListener('click', () => choose(s.id));
    return b;
  }

  function render() {
    if (!sheet || !sheet.el.open) return;
    const d = doc();
    if (!d) { sheet.body.replaceChildren(h('p', { class: 'small muted', text: 'Open a document to add ambience.' })); return; }

    const range = h('input', {
      class: 'ss-range', type: 'range', min: '-48', max: '-6', step: '1',
      value: String(Math.round(volume)), 'aria-label': 'Ambience volume',
    });
    const out = h('output', { class: 'small tnum ss-vol__v', text: `${Math.round(volume)} dB` });
    range.addEventListener('input', () => {
      volume = Number(range.value);
      out.textContent = `${Math.round(volume)} dB`;
      engine.setVolume(volume);
      persist();
    });

    const autoBtn = h('button', { class: 'key ss-auto__b', type: 'button', 'aria-pressed': String(auto) },
      icon('spark'), h('span', { text: 'Auto (follow the story)' }));
    autoBtn.addEventListener('click', toggleAuto);

    const autoNote = !moods.size
      ? (busy || 'Read the story to choose a scene for each chapter.')
      : `${moods.size} chapter${moods.size === 1 ? '' : 's'} scored${auto ? ' · follows the voice' : ''}`;

    const scanBtn = h('button', { class: 'key', type: 'button', disabled: !!job || !docId },
      icon(job ? 'retry' : 'book'), h('span', { text: job ? 'Reading' : (moods.size ? 'Read again' : 'Read the story') }));
    scanBtn.addEventListener('click', scan);

    const offBtn = h('button', { class: 'key key--ink', type: 'button', text: 'Silence' });
    offBtn.addEventListener('click', silence);

    const now = h('p', { class: 'small muted ss-now' });
    const r = R();
    const m = r && moods.get(r.chap);
    now.textContent = m ? `Chapter ${r.chap + 1}: ${sceneLabel(m.scene)}${m.why ? ` · ${m.why}` : ''}` : '';

    const list = h('div', { class: 'ss-scenes', role: 'group', 'aria-label': 'Scenes' }, ...catalog.map(row));

    sheet.body.replaceChildren(
      h('p', { class: 'small muted ss-intro', text: 'A bed of sound under the voice. Every scene is generated here, nothing is downloaded.' }),
      list,
      h('div', { class: 'ss-controls' },
        h('div', { class: 'ss-vol' }, h('span', { class: 'small muted', text: 'Volume' }), range, out),
        h('div', { class: 'ss-auto' }, autoBtn, h('p', { class: 'small muted', text: autoNote })),
        now,
        h('div', { class: 'ss-foot' }, scanBtn, offBtn)),
    );
    requestAnimationFrame(() => {
      // Bring the playing scene into view inside the list only, never by scrolling the sheet.
      const sel = list.querySelector('.ss-row[aria-pressed="true"]');
      if (!sel) return;
      const r = sel.getBoundingClientRect(); const lr = list.getBoundingClientRect();
      if (r.top < lr.top || r.bottom > lr.bottom) list.scrollTop += r.top - lr.top - (lr.height - r.height) / 2;
    });
  }

  function open() {
    sheet = sheet || makeSheet('soundscapeSheet', 'Ambience');
    sheet.el.classList.add('ss-sheet');
    openSheet(sheet.el);
    render();
    // Opening the sheet is a gesture: if ambience is already on, let it be heard at once.
    if (on && !player().playing) previewUntil = Date.now() + 12000;
    sync();
  }

  host.add('trayButtons', {
    id: 'soundscape', label: 'Ambience', icon: 'music', order: 20,
    when: ({ doc }) => !!doc,
    paint: paintChip,
    run: () => open(),
  });

  // ---------------------------------------------------------------- wiring

  host.bus.addEventListener('opened', () => {
    const r = R();
    if (r && r.doc) adopt(r.id);
    else { docId = ''; moods = new Map(); }
  });

  host.bus.addEventListener('chapter', () => {
    if (auto && on) {
      const r = R();
      const m = r && moods.get(r.chap);
      if (m) {
        sceneId = m.scene;
        persist();
        sync();
      }
    }
    render();
  });

  host.player.addEventListener('state', () => sync());
  host.player.addEventListener('seg', () => { if (previewing() && player().playing) { previewUntil = 0; } sync(); });

  host.bus.addEventListener('route', (e) => {
    if (e.detail && e.detail.name !== 'reader') { previewUntil = 0; sync(); }
  });

  document.addEventListener('visibilitychange', () => { if (document.hidden) sync(); });

  document.addEventListener('close', (e) => {
    if (e.target && e.target.id === 'soundscapeSheet') { previewUntil = 0; sync(); }
  }, true);

  // A document already open when the module loads still gets its saved bed.
  const r0 = R();
  if (r0 && r0.doc) adopt(r0.id);
  host.api.get('/api/soundscape/scenes').then((d) => {
    if (Array.isArray(d.scenes) && d.scenes.length) { catalog = d.scenes; render(); }
  }).catch(() => {});

  // Debug handle for the browser test and for tuning in devtools.
  window.LoreleiSoundscape = {
    state: () => ({ ...engine.state(), doc: docId, scene: sceneId, auto, on, moods: moods.size }),
    choose, silence, scan, toggleAuto,
    setVolume: (db) => { volume = Number(db); engine.setVolume(volume); persist(); render(); },
  };
}
