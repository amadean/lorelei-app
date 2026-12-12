// The app bridge: the same `/api` contract the web app already speaks, served by Rust.
//
// Loaded first in index.html. In a normal browser it does nothing at all, so the web app
// keeps working against its HTTP backend. Inside the Tauri app it:
//
//   * replaces the fetch transport in util.js with one `invoke('api', ...)` call
//     (`util.js` checks for `window.LoreleiBridge` in its `req()`);
//   * rewrites `/audio/...`, `/covers/...` and `/exports/...` into asset-protocol URLs the
//     web view can actually load (`convertFileSrc`), because there is no HTTP server;
//   * asks for the Fish key on first launch (`onboarding.js`);
//   * adds the "Fish key" and "AI features" rows to Settings;
//   * hides the parts of the web app that do not apply here (offline copies, the
//     extension/Android download sections — the latter two are feature plugins and
//     `/api/features` is empty in v1, so they never load).
//
// Nothing secret ever crosses this file: the key goes in and only `has_fish_key` comes out.

const internals = typeof window !== 'undefined' ? window.__TAURI_INTERNALS__ : null;
export const inApp = !!(internals && typeof internals.invoke === 'function');

const bridge = {
  inApp,
  dataDir: '',
  platform: '',
  version: '',
  mediaBase: '',
  selftest: false,
  /** set by boot(): resolves once the app info is in */
  booted: null,
};

function invoke(cmd, args = {}) {
  if (!inApp) return Promise.reject(new Error('Lorelei is not running inside the app.'));
  return internals.invoke(cmd, args);
}

// ---------- file URLs ----------
// Tauri's own convertFileSrc when the webview exposes it, otherwise the same string it
// would build: `asset://localhost/<encoded path>` on Linux/macOS and
// `http://asset.localhost/<encoded path>` on Windows and Android.
function convertFileSrc(path) {
  const own = internals && internals.convertFileSrc;
  if (typeof own === 'function') {
    try { return own(path); } catch { /* fall through */ }
  }
  const p = encodeURIComponent(String(path).replace(/\\/g, '/'));
  return bridge.platform === 'windows' || bridge.platform === 'android'
    ? `http://asset.localhost/${p}`
    : `asset://localhost/${p}`;
}

const FILE_PREFIXES = [['/audio/', 'audio'], ['/covers/', 'covers'], ['/exports/', 'exports']];
// Feature plugins return their own files as `/files/<feature>/<name>` (audio previews,
// spoken answers, quote cards...). They live in <data>/features/<feature>/.
const FEATURE_FILE = /^\/files\/([a-z][a-z0-9_-]{0,31})\/([A-Za-z0-9][A-Za-z0-9._-]{0,127})$/;
const AUDIO_EXT = /\.(mp3|m4a|ogg|opus|wav|webm)$/i;

function fileFor(url) {
  if (!bridge.dataDir) return null;
  for (const [prefix, dir] of FILE_PREFIXES) {
    if (url.startsWith(prefix)) return `${bridge.dataDir}/${dir}/${url.slice(prefix.length)}`;
  }
  const m = FEATURE_FILE.exec(url);
  if (m && !m[2].includes('..')) return `${bridge.dataDir}/features/${m[1]}/${m[2]}`;
  return null;
}

function fixString(value) {
  if (typeof value !== 'string' || !value.startsWith('/')) return value;
  // Audio comes from the loopback media server on desktop: WebKitGTK's GStreamer player
  // deadlocks on a custom scheme, and GStreamer speaks HTTP natively.
  if (bridge.mediaBase && value.startsWith('/audio/')) {
    return `${bridge.mediaBase}/${encodeURIComponent(value.slice('/audio/'.length))}`;
  }
  if (bridge.mediaBase && AUDIO_EXT.test(value)) {
    const m = FEATURE_FILE.exec(value);
    if (m) return `${bridge.mediaBase}/f/${m[1]}/${encodeURIComponent(m[2])}`;
  }
  const file = fileFor(value);
  return file ? convertFileSrc(file) : value;
}

// Large arrays of plain data (word timings, paragraphs, chapters, bookmarks) never hold
// file URLs; skipping them avoids walking tens of thousands of objects on every doc load.
const SKIP_URL_KEYS = new Set(['words', 'paras', 'chapters', 'bookmarks']);

// Walk the response once and rewrite the file URLs in place (a document with 3000
// segments is a few hundred KB; this is far cheaper than a second round trip).
function fixUrls(value) {
  if (typeof value === 'string') return fixString(value);
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      const v = value[i];
      if (typeof v === 'string') value[i] = fixString(v);
      else if (v && typeof v === 'object') fixUrls(v);
    }
    return value;
  }
  if (value && typeof value === 'object') {
    for (const key of Object.keys(value)) {
      if (SKIP_URL_KEYS.has(key)) continue;
      const v = value[key];
      if (key === 'segments' && Array.isArray(v) && v.length > 0) {
        const first = v[0];
        if (first && typeof first === 'object' && 'para' in first && !('audio' in first) && !('url' in first)) continue;
      }
      if (typeof v === 'string') value[key] = fixString(v);
      else if (v && typeof v === 'object') fixUrls(v);
    }
  }
  return value;
}

// ---------- the transport util.js calls ----------
function errText(json, status) {
  const d = json && (json.detail ?? json.error);
  if (typeof d === 'string') return d;
  if (Array.isArray(d)) return d.map((x) => x.msg || JSON.stringify(x)).join('; ');
  if (d) return JSON.stringify(d);
  return `Request failed (${status}).`;
}

function splitUrl(url) {
  const u = String(url);
  const at = u.indexOf('?');
  return at < 0 ? { path: u, query: '' } : { path: u.slice(0, at), query: u.slice(at + 1) };
}

async function readForm(fd) {
  const body = {};
  const files = [];
  for (const [key, value] of fd.entries()) {
    if (typeof value === 'string') {
      body[key] = value;
    } else if (value && typeof value.arrayBuffer === 'function') {
      const buf = await value.arrayBuffer();
      files.push({ name: value.name || key, mime: value.type || '', data: toBase64(new Uint8Array(buf)) });
    }
  }
  return { body, files };
}

// Base64 without blowing the stack on a 20 MB PDF: 32 KB at a time.
function toBase64(bytes) {
  let binary = '';
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

async function request(method, url, body, opts = {}) {
  void opts;
  const { path, query } = splitUrl(url);
  let payload = body === undefined ? null : body;
  let files = [];
  if (body instanceof FormData) {
    const form = await readForm(body);
    payload = form.body;
    files = form.files;
  }
  let res;
  try {
    res = await invoke('api', { method, path, query, body: payload, files });
  } catch (e) {
    const err = new Error(typeof e === 'string' ? e : 'Lorelei is not reachable. Try again.');
    err.status = 0;
    throw err;
  }
  const json = fixUrls(res && res.json);
  if (!res || res.status >= 400) {
    const err = new Error(errText(json, res ? res.status : 0));
    err.status = res ? res.status : 0;
    err.data = json;
    throw err;
  }
  return json;
}

// ---------- first run, settings, self-test ----------

async function hasKey() {
  try { return await invoke('has_fish_key'); } catch { return false; }
}

async function boot() {
  const info = await invoke('app_info');
  bridge.dataDir = info.data_dir;
  bridge.platform = info.platform;
  bridge.version = info.version;
  bridge.selftest = !!info.selftest;
  bridge.mediaBase = info.media_base || '';
  document.documentElement.dataset.app = info.platform;
  document.body.classList.add('in-app');
  // The API is the Rust side, so it is always reachable even when the machine has no
  // network. The UI checks navigator.onLine before calling it (and before saving progress),
  // and WebKitGTK reports false on a headless box.
  try { Object.defineProperty(navigator, 'onLine', { get: () => true, configurable: true }); } catch { /* older engines */ }
  hideWebOnly();
  addSettingsSection();
  watchExportLinks();
  return info;
}

// The web build offers things that only make sense with a server or a browser. They are
// hidden rather than removed: the modules that own them still look them up.
function hideWebOnly() {
  for (const id of ['offlineBtn', 'offlineList']) {
    const el = document.getElementById(id);
    if (el) el.hidden = true;        // offline copies need the service worker
  }
  for (const el of document.querySelectorAll('[data-feat="android"], [data-feat="extension"]')) el.remove();
}

function addSettingsSection() {
  import('./host.js').then(({ host }) => {
    const { h } = host.ui;
    host.add('settingsSections', {
      id: 'lorelei-keys',
      order: 10,
      render: (box) => {
        box.replaceChildren();
        const fish = h('div', { class: 'row' },
          h('span', {}, 'Fish key', h('span', { class: 'small muted', id: 'fishKeyNote' }, ' ')),
          h('button', { class: 'key chip', type: 'button', id: 'fishKeyBtn', text: 'Change' }));
        const ai = h('section', { class: 'ai-keys' },
          h('h3', { class: 'h3', text: 'AI features (optional)' }),
          h('p', { class: 'small muted', text: 'Any OpenAI-compatible endpoint. It unlocks conversations and translation later; everything else works without it.' }),
          h('label', { class: 'field' }, h('span', { text: 'Base URL' }), h('input', { class: 'well', type: 'url', id: 'aiBase', placeholder: 'https://api.example.com/v1' })),
          h('label', { class: 'field' }, h('span', { text: 'Model' }), h('input', { class: 'well', type: 'text', id: 'aiModel', placeholder: 'gpt-4o-mini' })),
          h('label', { class: 'field' }, h('span', { text: 'Key' }), h('input', { class: 'well', type: 'password', id: 'aiKey', placeholder: 'sk-...', autocomplete: 'off' })),
          h('div', { class: 'lex__actions' },
            h('button', { class: 'key', type: 'button', id: 'aiTest', text: 'Test' }),
            h('button', { class: 'key key--ink', type: 'button', id: 'aiSave', text: 'Save' }),
            h('button', { class: 'key', type: 'button', id: 'aiClear', text: 'Remove' })),
          h('p', { class: 'small muted', id: 'aiNote' }));
        box.append(fish, ai);

        const note = box.querySelector('#fishKeyNote');
        const paintFish = async () => {
          const has = await hasKey();
          note.textContent = has ? '· saved on this device' : '· not set';
          box.querySelector('#fishKeyBtn').textContent = has ? 'Change' : 'Add';
        };
        paintFish();
        box.querySelector('#fishKeyBtn').addEventListener('click', async () => {
          const { showOnboarding } = await import('./onboarding.js');
          await showOnboarding({ replacing: true });
          await paintFish();
        });

        const base = box.querySelector('#aiBase');
        const model = box.querySelector('#aiModel');
        const key = box.querySelector('#aiKey');
        const aiNote = box.querySelector('#aiNote');
        invoke('get_ai_config').then((cfg) => {
          base.value = cfg.base_url || '';
          model.value = cfg.model || '';
          aiNote.textContent = cfg.has_key ? 'A key is saved.' : 'No key saved.';
        }).catch(() => { aiNote.textContent = 'No key saved.'; });
        const say = (text, bad = false) => { aiNote.textContent = text; aiNote.classList.toggle('import__err', bad); };
        box.querySelector('#aiTest').addEventListener('click', async (e) => {
          const b = e.currentTarget; b.disabled = true; say('Testing…');
          try {
            const r = await invoke('test_ai_key', { baseUrl: base.value, key: key.value, model: model.value });
            say(r.ok ? 'That endpoint answered.' : (r.message || 'It did not work.'), !r.ok);
          } catch (err) { say(String(err), true); } finally { b.disabled = false; }
        });
        box.querySelector('#aiSave').addEventListener('click', async (e) => {
          const b = e.currentTarget; b.disabled = true; say('Saving…');
          try {
            const r = await invoke('set_ai_key', { baseUrl: base.value, key: key.value, model: model.value });
            say(r.ok ? 'Saved.' : (r.message || 'It did not work.'), !r.ok);
            if (r.ok) key.value = '';
          } catch (err) { say(String(err), true); } finally { b.disabled = false; }
        });
        box.querySelector('#aiClear').addEventListener('click', async () => {
          await invoke('clear_ai_key');
          key.value = '';
          say('Removed.');
        });
      },
    });
  }).catch(() => {});
}

// "Save the MP3" in the export sheet: the file is already on disk, so hand it to the
// system's own player instead of navigating the web view to an asset:// URL.
// Only intercept asset-protocol links; leave blob: and data: downloads alone.
function watchExportLinks() {
  document.addEventListener('click', (e) => {
    const a = e.target && e.target.closest ? e.target.closest('a[download]') : null;
    if (!a || !a.href) return;
    const href = String(a.href);
    if (!/^(?:asset:\/\/localhost\/|https?:\/\/asset\.localhost\/)/i.test(href)) return;
    const path = decodeURIComponent(href.replace(/^(?:asset:\/\/localhost\/|https?:\/\/asset\.localhost\/)/i, ''));
    if (!path) return;
    e.preventDefault();
    invoke('open_export', { path }).catch((err) => {
      console.warn('export open failed', err); // eslint-disable-line no-console
    });
  }, true);
}

/** Show the first-run card when there is no key yet. Resolves true when the app may start. */
async function gate() {
  if (await hasKey()) return true;
  const { showOnboarding } = await import('./onboarding.js');
  const ok = await showOnboarding({ replacing: false });
  return !!ok && (await hasKey());
}

async function maybeSelftest() {
  if (!bridge.selftest) return;
  try {
    const cfg = await invoke('selftest_config');
    if (!cfg || !cfg.enabled) return;
    const { runSelftest } = await import('./selftest.js');
    await runSelftest(cfg);
  } catch (e) {
    console.warn('self-test failed to start', e); // eslint-disable-line no-console
  }
}

Object.assign(bridge, {
  request, fixUrls, convertFileSrc, invoke, boot, gate, maybeSelftest, hasKey,
  openExternal: (url) => invoke('open_external', { url }),
  selftestStage: (stage, note = '') => invoke('selftest_stage', { stage, note }),
  selftestReport: (report) => invoke('selftest_report', { report }),
  selftestQuit: () => invoke('selftest_quit'),
});

// Only inside the app: in a plain browser the web app keeps its HTTP transport.
if (typeof window !== 'undefined' && inApp) window.LoreleiBridge = bridge;
export default bridge;
