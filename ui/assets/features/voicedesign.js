// Voicedesign: describe the narrator you want in words and get the free Fish voices that fit.
import { saveSettings } from '../store.js';

export default function init(host) {
  const { h, icon, toast, makeSheet, openSheet, closeSheet, fillFace } = host.ui;
  const { api, enc } = host;

  const CHIPS = [['warmer', 'Warmer'], ['deeper', 'Deeper'], ['younger', 'Younger'], ['older', 'Older'],
    ['calmer', 'Calmer'], ['more dramatic', 'More dramatic'], ['british', 'British'], ['american', 'American']];
  const LANG_NAME = { en: 'English', es: 'Spanish', fr: 'French', de: 'German', ja: 'Japanese', ko: 'Korean',
    zh: 'Chinese', ar: 'Arabic', it: 'Italian', pt: 'Portuguese', ru: 'Russian', hi: 'Hindi' };

  const T = { doc: '', prompt: '', items: [], hints: {}, seen: 0, state: 'idle', playId: '', keywords: false };
  let sheet = null, audio = null, seq = 0, box = {};

  // ---------------------------------------------------------------- prompt chips

  function phrases() {
    return T.prompt.split(/[,;]/).map((x) => x.trim()).filter(Boolean);
  }

  function bump(word) {
    const list = phrases();
    const at = list.findIndex((p) => p.toLowerCase() === word);
    if (at >= 0) list.splice(at, 1);
    else list.push(word);
    T.prompt = list.join(', ');
    box.prompt.value = T.prompt;
    paintChips();
    if (T.state === 'results' || T.state === 'empty') design();
    else box.prompt.focus();
  }

  function paintChips() {
    const have = new Set(phrases().map((p) => p.toLowerCase()));
    for (const b of box.chips.querySelectorAll('button')) {
      b.setAttribute('aria-pressed', String(have.has(b.dataset.w)));
    }
  }

  // ---------------------------------------------------------------- state

  function setState(state, message = '') {
    T.state = state;
    sheet.el.dataset.state = state;
    box.state.hidden = state !== 'loading' && state !== 'error' && state !== 'empty';
    if (state === 'loading') {
      box.state.replaceChildren(h('p', { class: 'sheet-msg' }, h('span', { class: 'spin' }),
        'Reads your words, searches the library, then picks the closest.'));
    } else if (state === 'error') {
      const again = h('button', { class: 'key', type: 'button', text: 'Try again' });
      again.addEventListener('click', () => design());
      box.state.replaceChildren(h('p', { class: 'import__err', text: message || 'That did not work.' }), again);
    } else if (state === 'empty') {
      box.state.replaceChildren(h('p', { class: 'small muted', text: 'No voice matched that. Try other words, or add British or American.' }));
    }
  }

  // ---------------------------------------------------------------- results

  function truths(id) { return T.playId === id; }

  function paintPlay(btn, on) {
    btn.setAttribute('aria-pressed', String(on));
    btn.setAttribute('aria-busy', 'false');
    btn.replaceChildren(icon(on ? 'pause' : 'play', on ? 'ico' : 'ico ico--fill'));
    btn.setAttribute('aria-label', `${on ? 'Stop' : 'Play'} a sample of ${btn.dataset.title || 'this voice'}`);
  }

  function resetPlay() {
    T.playId = '';
    for (const b of box.list.querySelectorAll('.vd__play')) paintPlay(b, false);
  }

  async function play(v, btn) {
    if (!audio) {
      audio = new Audio();
      audio.preload = 'none';
      audio.addEventListener('ended', () => resetPlay());
    }
    if (truths(v.id)) { audio.pause(); resetPlay(); return; }
    audio.pause();
    T.playId = v.id;
    for (const b of box.list.querySelectorAll('.vd__play')) paintPlay(b, b === btn);
    btn.setAttribute('aria-busy', 'true');
    try {
      let url = v.sample || '';
      if (!url) url = (await api.post('/api/voicedesign/preview', { voice: v.id })).url;
      audio.src = url;
      await audio.play();
      btn.setAttribute('aria-busy', 'false');
    } catch (e) {
      // a signed Fish link can expire: fall back to a short line made here
      try {
        const r = await api.post('/api/voicedesign/preview', { voice: v.id });
        audio.src = r.url;
        await audio.play();
        btn.setAttribute('aria-busy', 'false');
      } catch (err) {
        resetPlay();
        toast(err.message || 'That sample would not play.');
      }
    }
  }

  async function useForDoc(v) {
    if (!T.doc) return;
    try {
      await api.patch(`/api/docs/${enc(T.doc)}`, { voice: v.id });
    } catch (e) { toast(e.message); return; }
    const R = host.reader && host.reader.R;
    if (R && R.id === T.doc) {
      try {
        R.doc.voice = v.id;
        host.player.setVoice(v.id);
        if (R.segSt && R.segSt.clear) R.segSt.clear();
        host.emit('chapter', { doc: R.doc });
      } catch { /* the patch is what matters */ }
    }
    if (host.store && host.store.forgetDoc) host.store.forgetDoc(T.doc);
    toast(`This document will be read by ${v.title}`);
  }

  async function makeDefault(v) {
    await saveSettings({ voice: v.id });
    document.dispatchEvent(new CustomEvent('defaultvoice'));
    toast(`${v.title} is your default voice`);
    for (const r of box.list.querySelectorAll('.vd__row')) {
      const badge = r.querySelector('.vd__badge');
      const mine = r.dataset.vid === v.id;
      if (mine && !badge) r.querySelector('.vd__name').append(h('span', { class: 'vd__badge small', text: 'Default' }));
      else if (!mine && badge) badge.remove();
    }
  }

  async function tune(v, kind) {
    const prompt = T.prompt.trim();
    if (!prompt) return;
    const mine = ++seq;
    setState('loading');
    try {
      const d = await api.post('/api/voicedesign/refine', {
        prompt, liked: kind === 'like' ? [v.id] : [], disliked: kind === 'like' ? [] : [v.id],
      });
      if (mine !== seq) return;
      T.items = d.items || [];
      T.hints = d.hints || {};
      T.seen = d.seen || 0;
      T.keywords = d.hints_from === 'keywords';
      paintResults();
      setState(T.items.length ? 'results' : 'empty');
      const n = d.nudged || {};
      const toward = (n.boost || []).slice(0, 2).join(', ');
      const away = (n.penalize || []).slice(0, 2).join(', ');
      toast(kind === 'like' ? `Leaning toward ${toward || 'that voice'}` : `Steering away from ${away || 'that voice'}`);
    } catch (e) {
      if (mine !== seq) return;
      setState('error', e.message);
    }
  }

  function row(v, k, curVoice) {
    const face = fillFace(h('span', { class: 'vc-face vd__face' }), v);
    const langs = (v.lang || []).map((c) => LANG_NAME[c] || c.toUpperCase());
    const tags = (v.tags || []).slice(0, 5);
    const name = h('p', { class: 'vd__name' }, h('span', { text: v.title }),
      v.id === curVoice ? h('span', { class: 'vd__badge small', text: 'Default' }) : null);
    const meta = h('p', { class: 'vd__meta small muted' },
      langs.length ? h('span', { text: langs.join(', ') }) : null,
      tags.length ? h('span', { class: 'vd__dots', text: tags.join(' · ') }) : null);
    const why = h('p', { class: 'vd__why small' },
      h('span', { class: 'vd__whyK', text: 'Why' }), v.why || 'Close on tags and popularity.');

    const playB = h('button', { class: 'key key--icon vd__play', type: 'button', 'aria-pressed': 'false',
      'aria-busy': 'false', dataset: { title: v.title }, 'aria-label': `Play a sample of ${v.title}` },
      icon('play', 'ico ico--fill'));
    playB.addEventListener('click', () => play(v, playB));

    const useB = T.doc ? h('button', { class: 'key vd__use', type: 'button' }, icon('check'),
      h('span', { text: 'Use for this document' })) : null;
    if (useB) useB.addEventListener('click', () => useForDoc(v));

    const defB = h('button', { class: 'key vd__def', type: 'button' }, h('span', { text: 'Make default' }));
    defB.addEventListener('click', () => makeDefault(v));

    const likeB = h('button', { class: 'vd__tuneB', type: 'button', text: 'More like this' });
    likeB.addEventListener('click', () => tune(v, 'like'));
    const lessB = h('button', { class: 'vd__tuneB', type: 'button', text: 'Less like this' });
    lessB.addEventListener('click', () => tune(v, 'less'));

    const actions = h('div', { class: 'vd__acts' }, playB, useB, defB);
    const foot = h('div', { class: 'vd__foot' }, actions, h('div', { class: 'vd__tune' }, likeB, lessB));
    return h('li', { class: 'slip vd__row', dataset: { vid: v.id, rank: String(k + 1) } },
      h('span', { class: 'vd__faceWrap' }, face),
      h('div', { class: 'vd__body' }, name, meta, why, foot));
  }

  function describeHints() {
    const hh = T.hints || {};
    const bits = [...(hh.tags || []), ...(hh.styles || [])].slice(0, 5);
    const lang = hh.language ? LANG_NAME[hh.language] || hh.language.toUpperCase() : '';
    if (!bits.length && !lang) return '';
    return `Read as ${bits.length ? bits.join(', ') : 'any voice'}${lang ? ` in ${lang}` : ''}`;
  }

  function paintResults() {
    const cur = (host.store && host.store.S && host.store.S.settings && host.store.S.settings.voice) || '';
    const summary = h('p', { class: 'vd__summary small muted' },
      h('span', { text: `${T.items.length} ${T.items.length === 1 ? 'voice' : 'voices'}, closest first` }),
      T.seen > T.items.length ? h('span', { class: 'vd__dots', text: `from ${T.seen} looked at` }) : null,
      describeHints() ? h('span', { class: 'vd__dots', text: describeHints() }) : null,
      // The server matched on the prompt's own words when no AI model is set; say so.
      T.keywords ? h('span', { class: 'vd__dots', text: 'matched by keywords — add an AI model in Settings for a finer read' }) : null);
    box.list.replaceChildren(...(T.items.length
      ? [h('li', { class: 'vd__head' }, summary), ...T.items.map((v, k) => row(v, k, cur))]
      : []));
    sheet.el.dataset.count = String(T.items.length);
    if (T.items[0]) sheet.el.dataset.top = T.items[0].id;
  }

  // ---------------------------------------------------------------- design run

  async function design() {
    const prompt = T.prompt.trim();
    if (prompt.length < 4) { toast('Describe the narrator in a few words.'); box.prompt.focus(); return; }
    const mine = ++seq;
    setState('loading');
    box.go.disabled = true;
    try {
      const d = await api.post('/api/voicedesign/match', { prompt });
      if (mine !== seq) return;
      T.items = d.items || [];
      T.hints = d.hints || {};
      T.seen = d.seen || 0;
      T.keywords = d.hints_from === 'keywords';
      if (d.prompt) { T.prompt = d.prompt; box.prompt.value = d.prompt; paintChips(); }
      paintResults();
      setState(T.items.length ? 'results' : 'empty');
    } catch (e) {
      if (mine !== seq) return;
      setState('error', e.message);
    } finally {
      if (mine === seq) box.go.disabled = false;
    }
  }

  // ---------------------------------------------------------------- the sheet

  function buildSheet() {
    sheet = makeSheet('vdSheet', 'Design a narrator');
    box.prompt = h('textarea', { class: 'well well--area vd__prompt', id: 'vdPrompt', rows: '3',
      maxlength: '400', placeholder: 'A deep, calm man who sounds like a documentary narrator',
      'aria-label': 'Describe the narrator' });
    box.prompt.addEventListener('input', () => { T.prompt = box.prompt.value; paintChips(); });

    box.chips = h('div', { class: 'vd__chips', role: 'group', 'aria-label': 'Quick changes' },
      ...CHIPS.map(([w, label]) => {
        const b = h('button', { class: 'key chip', type: 'button', dataset: { w }, 'aria-pressed': 'false', text: label });
        b.addEventListener('click', () => bump(w));
        return b;
      }));

    box.go = h('button', { class: 'key key--ink vd__go', id: 'vdGo', type: 'button' }, icon('spark'),
      h('span', { text: 'Design' }));
    box.go.addEventListener('click', () => design());

    box.state = h('div', { class: 'vd__state', id: 'vdState', 'aria-live': 'polite', hidden: true });
    box.list = h('ol', { class: 'vd__list stack', id: 'vdList' });

    sheet.body.replaceChildren(
      h('p', { class: 'small muted', text: 'Describe the voice you want to hear. Six free Fish voices are matched to it.' }),
      h('label', { class: 'field vd__field' }, h('span', { text: 'The narrator' }), box.prompt),
      box.chips,
      h('div', { class: 'vd__goRow' }, box.go, h('span', { class: 'small muted', text: 'Free voices only' })),
      box.state, box.list);
  }

  function openDesign(doc) {
    if (!sheet) buildSheet();
    T.doc = doc ? doc.id : '';
    box.prompt.value = T.prompt;
    T.items = []; T.hints = {}; T.playId = ''; T.keywords = false;
    paintResults();
    setState('idle');
    sheet.head.textContent = doc ? 'Design a narrator for this document' : 'Design a narrator';
    openSheet(sheet.el);
    setTimeout(() => box.prompt.focus(), 40);
  }

  // ---------------------------------------------------------------- slots

  host.add('docActions', {
    id: 'voicedesign', label: 'Design a narrator', order: 34, icon: 'wand',
    sub: 'Describe the voice you want, in words', when: ({ doc }) => !!doc,
    run: ({ doc }) => openDesign(doc),
  });

  host.add('settingsSections', {
    id: 'voicedesign', order: 34,
    render: (container) => {
      const open = h('button', { class: 'key', type: 'button', id: 'vdSettingsOpen' }, icon('wand'),
        h('span', { text: 'Design a narrator' }));
      open.addEventListener('click', () => { closeSheet(document.getElementById('settingsSheet')); openDesign(null); });
      container.append(h('section', { class: 'vd__settings' },
        h('h3', { class: 'h3', text: 'Narrator by description' }),
        h('p', { class: 'small muted', text: 'Say what kind of voice you want and pick from the free voices that fit.' }),
        open));
    },
  });
}
