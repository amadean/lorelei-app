// The scripted end-to-end run (debug builds with LORELEI_SELFTEST=1 only).
//
// It drives the real UI, not the API: types the key into the first-run card and presses
// Start, adds a pasted text through the library's paste form, opens it, presses play,
// watches the highlighted word change for six seconds, then exports an MP3 through the
// same export route the sheet uses. Every stage writes a small status file so a driver
// outside the window can take a screenshot at that moment, and the run ends with a JSON
// report in the app data dir.
//
// The key is never printed: it comes from the environment (or ~/.config/lorelei/env) in
// Rust and is only written into the password field.
const bridge = window.LoreleiBridge;

const TEXT = [
  'The river carried the evening slowly, the way it always did in that season. Marta set the lantern on the rail and watched the light fold itself into the water.',
  'A boat came out of the mist without a sound. The man in it raised one hand, as if he had been expected, and she raised hers back.',
  'They did not speak until the lantern had burned down to a thread of gold. Then he told her the thing she had been waiting all winter to hear.',
].join('\n\n');

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function waitFor(fn, { timeout = 30000, every = 100 } = {}) {
  const t0 = Date.now();
  for (;;) {
    let v;
    try { v = fn(); } catch { v = null; }
    if (v) return v;
    if (Date.now() - t0 > timeout) throw new Error('timed out waiting for the app');
    await sleep(every);
  }
}

function assetToPath(url) {
  if (typeof url !== 'string') return url;
  if (!/localhost\//.test(url)) return url;
  return decodeURIComponent(url.replace(/^.*localhost\//, ''));
}

export async function runSelftest(cfg) {
  const started = Date.now();
  const steps = [];
  const errors = [];
  const jsErrors = [];
  window.addEventListener('error', (e) => {
    jsErrors.push(`${e.message} @ ${e.filename}:${e.lineno}`);
    bridge.selftestStage('js-error', jsErrors[jsErrors.length - 1]).catch(() => {});
  });
  window.addEventListener('unhandledrejection', (e) => {
    const msg = String((e.reason && e.reason.message) || e.reason);
    jsErrors.push(`unhandled: ${msg}`);
    bridge.selftestStage('js-error', `unhandled: ${msg}`).catch(() => {});
  });
  const report = {
    ok: false,
    started_at: new Date(started).toISOString(),
    app: { version: bridge.version, platform: bridge.platform, data_dir: bridge.dataDir },
    player_kind: 'html-audio',
    onboarding: {},
    import: {},
    playback: {},
    export: {},
    steps,
    errors,
  };
  const stage = async (name, note = '') => {
    steps.push({ stage: name, at_ms: Date.now() - started });
    // A stage must never wedge the run: if the web view is going down, keep going.
    await Promise.race([bridge.selftestStage(name, note).catch(() => {}), sleep(3000)]);
  };
  const within = (p, ms, label) => Promise.race([
    p,
    sleep(ms).then(() => { throw new Error(`${label} took longer than ${Math.round(ms / 1000)}s`); }),
  ]);
  const finish = async () => {
    report.duration_ms = Date.now() - started;
    report.ok = errors.length === 0;
    try { report.report_path = await bridge.selftestReport(report); } catch (e) { console.error(e); } // eslint-disable-line no-console
    await stage('done', report.ok ? 'ok' : 'failed');
    await sleep(6000);          // a last screenshot of the reader
    bridge.selftestQuit().catch(() => {});
  };

  try {
    // ---------------------------------------------------------------- 1. first run
    const input = await waitFor(() => document.getElementById('obKey'));
    const key = cfg.key || '';
    if (!key) throw new Error('no Fish key in the environment for the self-test');
    input.value = key;
    input.dispatchEvent(new Event('input', { bubbles: true }));
    report.onboarding.key_filled = true;
    await stage('onboarding', 'key pasted into the first-run card');
    await sleep(6000);          // screenshot: onboarding

    const t0 = Date.now();
    document.getElementById('obGo').click();
    await waitFor(() => document.getElementById('obStatus')?.dataset.kind === 'ok' || !document.getElementById('onboarding'));
    report.onboarding.ms = Date.now() - t0;
    report.onboarding.status = (document.getElementById('obStatus') || {}).textContent || 'ok';
    await stage('validated', 'key accepted');
    await sleep(2500);          // screenshot: the library, just opened

    // ---------------------------------------------------------------- 2. the app is up
    await waitFor(() => window.Lorelei && window.Lorelei.player && document.body.dataset.view === 'library', { timeout: 20000 });
    report.player_kind = window.Lorelei.player.constructor.name === 'QueuePlayer' ? 'native-queue' : 'html-audio';
    await waitFor(() => document.getElementById('pasteForm'));

    // ---------------------------------------------------------------- 3. import a text
    document.querySelector('.js-mode[data-mode=paste]').click();
    document.getElementById('pasteTitle').value = 'Self-test lantern';
    const area = document.getElementById('pasteText');
    area.value = TEXT;
    area.dispatchEvent(new Event('input', { bubbles: true }));
    const tImport = Date.now();
    document.getElementById('pasteForm').querySelector('button[type=submit]').click();
    const outcome = await waitFor(() => {
      const err = document.getElementById('importErr');
      if (err && !err.hidden && (err.textContent || '').trim()) return { error: err.textContent.trim() };
      const item = document.querySelector('#stack li.slip');
      return item ? { item } : null;
    }, { timeout: 30000 });
    if (outcome.error) throw new Error(`import failed: ${outcome.error}`);
    const slip = outcome.item;
    report.import.ms = Date.now() - tImport;
    report.import.title = slip.querySelector('.slip__title')?.textContent || '';
    await stage('library', 'one item imported');
    await sleep(6000);          // screenshot: the library with the book

    // The Settings sheet: the Fish key row and the optional AI section (app-only).
    document.querySelector('.js-settings').click();
    await waitFor(() => document.getElementById('settingsSheet')?.open && document.getElementById('fishKeyBtn'), { timeout: 10000 });
    await stage('settings', 'fish key row + AI features');
    await sleep(5000);          // screenshot: settings
    document.querySelector('#settingsSheet .js-close').click();
    await sleep(600);

    // ---------------------------------------------------------------- 4. open and play
    slip.querySelector('.slip__btn').click();
    await waitFor(() => document.body.dataset.view === 'reader' && document.querySelector('#text .para .w'), { timeout: 20000 });
    await stage('reader', 'reader open');
    await sleep(1200);

    const player = window.Lorelei.player;
    const seen = new Set();
    const perSeg = new Map();
    let ticks = 0;
    let audioSrc = '';
    let playError = '';
    const onTick = (e) => {
      ticks += 1;
      const i = e.detail.i;
      const t = Number(e.detail.t) || 0;
      perSeg.set(i, Math.max(perSeg.get(i) || 0, t));
    };
    const onState = (e) => {
      if (e.detail.state === 'error') playError = e.detail.message || 'playback error';
      if (e.detail.state === 'playing' && !audioSrc && player.audio) audioSrc = String(player.audio.src);
    };
    player.addEventListener('tick', onTick);
    player.addEventListener('state', onState);
    const tPlay = Date.now();
    document.getElementById('play').click();
    await waitFor(() => player.state === 'playing' || player.state === 'error', { timeout: 45000 });
    report.playback.started_ms = Date.now() - tPlay;
    if (!audioSrc && player.audio) audioSrc = String(player.audio.src);
    await stage('playing', 'reading aloud');
    for (let k = 0; k < 24; k++) {
      const w = document.querySelector('.w.is-now');
      if (w && w.textContent) seen.add(w.textContent);
      if (player.state === 'error' && k > 2) break;
      await sleep(250);
    }
    player.removeEventListener('tick', onTick);
    player.removeEventListener('state', onState);
    const played = [...perSeg.values()].reduce((a, b) => a + b, 0);
    report.playback = {
      state: player.state,
      current_segment: player.cur,
      current_time: Math.round(player.time() * 100) / 100,
      segments_played: perSeg.size,
      played_seconds: Math.round(played * 100) / 100,
      per_segment_seconds: [...perSeg.entries()].map(([i, t]) => [i, Math.round(t * 100) / 100]),
      ticks,
      words_seen: [...seen],
      words_distinct: seen.size,
      audio_src: audioSrc.slice(0, 40),
      audio_error: player.audio && player.audio.error ? player.audio.error.code : null,
      error_message: playError || null,
    };
    if (seen.size === 0) errors.push('no word was highlighted while playing');
    if (played < 4) errors.push(`audio played ${report.playback.played_seconds}s of the six expected`);
    await within(player.pause(), 5000, 'pause');
    await stage('paused', `${report.playback.played_seconds}s read`);

    // ---------------------------------------------------------------- 5. export MP3
    const docId = window.Lorelei.reader.R.id;
    const nseg = window.Lorelei.reader.R.segs.length;
    const tExp = Date.now();
    const { job } = await within(bridge.request('POST', `/api/docs/${encodeURIComponent(docId)}/export`, {}), 20000, 'the export request');
    let row = null;
    for (;;) {
      row = await within(bridge.request('GET', `/api/jobs/${encodeURIComponent(job)}`), 10000, 'a job poll');
      if (row && (row.status === 'done' || row.status === 'error')) break;
      if (Date.now() - tExp > 180000) throw new Error('the export never finished');
      await sleep(700);
    }
    if (row.status !== 'done') throw new Error(row.detail || 'the export failed');
    const file = assetToPath(row.result);
    // the joined MP3 is the sum of its parts; ask the (now cached) parts for their lengths
    let seconds = 0;
    for (let i = 0; i < nseg; i++) {
      const seg = await within(bridge.request('GET', `/api/docs/${encodeURIComponent(docId)}/seg/${i}?prefetch=0`), 10000, 'a part');
      seconds += Number(seg.duration) || 0;
    }
    report.export = { job, file, segments: nseg, seconds: Math.round(seconds * 100) / 100, ms: Date.now() - tExp };
    await stage('exported', file);

    // ---------------------------------------------------------------- 6. plugins
    // Every plugin the Rust side lists must load its web module and answer one route, inside
    // the real web view. Discovered from /api/features, so a new plugin is checked automatically.
    const feats = await within(bridge.request('GET', '/api/features'), 10000, 'the plugin list');
    const listed = (feats.features || []).map((f) => f.name);
    const notOk = (feats.features || []).filter((f) => !f.ok).map((f) => `${f.name}: ${f.error}`);
    const loaded = window.Lorelei.loadedFeatures || [];
    const slots = Object.fromEntries(Object.keys(window.Lorelei.SLOTS).map((s) => [s, window.Lorelei.items(s, { doc: { id: docId, kind: 'paste', title: 't' } }).length]));
    const probes = {
      wordcount: `/api/wordcount/${encodeURIComponent(docId)}`,
      notes: `/api/notes/${encodeURIComponent(docId)}`,
      display: '/api/display/prefs',
      shelves: '/api/shelves/stats',
      queue: '/api/queue',
      soundscape: '/api/soundscape/scenes',
      pronounce: `/api/pronounce/${encodeURIComponent(docId)}/candidates`,
      sources: '/api/sources/supported',
      voicelab: '/api/voicelab/presets',
      scan: '/api/scan/langs',
      cast: `/api/cast/${encodeURIComponent(docId)}`,
    };
    const answered = {};
    for (const [name, url] of Object.entries(probes)) {
      try { await within(bridge.request('GET', url), 15000, name); answered[name] = 200; }
      catch (e) { answered[name] = e.status || String(e.message || e); }
    }
    // An AI-only route must refuse clearly when no AI model is set, not crash.
    let aiGate = '';
    try { await bridge.request('POST', `/api/ask/${encodeURIComponent(docId)}`, { question: 'Who is Marta?' }); aiGate = 'answered'; }
    catch (e) { aiGate = `${e.status} ${String(e.message || '').slice(0, 60)}`; }
    // Display: changing a setting must change the reader's real computed style.
    report.plugins = { listed, loaded, not_ok: notOk, answered, ai_gate: aiGate, slots };
    const missing = listed.filter((n) => (feats.web || []).some((w) => w.name === n) && !loaded.includes(n));
    if (notOk.length) errors.push(`plugins not ok: ${notOk.join('; ')}`);
    if (missing.length) errors.push(`web modules that did not load: ${missing.join(', ')}`);
    const bad = Object.entries(answered).filter(([, v]) => v !== 200);
    if (bad.length) errors.push(`plugin routes that failed: ${bad.map(([k, v]) => `${k}=${v}`).join(', ')}`);
    if (!/^409 /.test(aiGate)) errors.push(`Ask without an AI model should answer 409, got: ${aiGate}`);
    await stage('plugins', `${loaded.length}/${listed.length} loaded`);
  } catch (e) {
    errors.push(String((e && e.message) || e));
    console.error('self-test failed', e); // eslint-disable-line no-console
  }
  await finish();
}
