// Reading display: the "Aa" text sheet, focus mode and listen-only mode.
//
// Every preference becomes a class, a data attribute or a custom property on
// <html>; display.css scopes those to .view--reader so no other page changes.
// The server owns the step tables (/api/display/prefs), so the sheet, the CSS and
// the tests all read the same numbers.
import { DEFAULTS, LOCAL_OPTIONS } from './display-prefs.js';

const LS = 'lorelei-display';
const HL = 'rd-sentence';

export default function init(host) {
  const { h, icon, makeSheet, openSheet, toast, $ } = host.ui;
  const root = document.documentElement;
  const D = { prefs: { ...DEFAULTS }, options: LOCAL_OPTIONS, el: null };
  const C = {};                       // sheet controls by setting name
  let now = null;                     // the listen-only card
  let saveT = 0, pending = {};

  // ---------------------------------------------------------------- apply

  function value(key, step) {
    const table = (D.options && D.options[key]) || LOCAL_OPTIONS[key];
    const i = Math.min(table.length, Math.max(1, Number(step) || 1)) - 1;
    return table[i].value;
  }

  function apply(p, opts) {
    if (opts) D.options = opts;
    D.prefs = { ...DEFAULTS, ...p };
    root.style.setProperty('--rd-size', `${value('size', D.prefs.size)}px`);
    root.style.setProperty('--rd-lh', String(value('line', D.prefs.line)));
    root.style.setProperty('--rd-gap', `${value('para', D.prefs.para)}px`);
    root.style.setProperty('--rd-measure', `${value('measure', D.prefs.measure)}px`);
    root.dataset.rdAlign = D.prefs.align;
    root.dataset.rdFont = D.prefs.font;
    root.dataset.rdHl = D.prefs.hl;
    root.dataset.rdColor = D.prefs.color;
    root.classList.toggle('rd-focus', !!D.prefs.focus);
    root.classList.toggle('rd-listen', !!D.prefs.listen);
    if (now) now.hidden = !D.prefs.listen;
    paintSheet();
    paintNow();
    paintSentence();
    try { localStorage.setItem(LS, JSON.stringify(D.prefs)); } catch { /* private mode */ }
  }

  let touched = false;

  function set(patch) {
    touched = true;
    apply({ ...D.prefs, ...patch });
    Object.assign(pending, patch);
    clearTimeout(saveT);
    saveT = setTimeout(flush, 220);
  }

  async function flush() {
    const body = pending;
    pending = {};
    if (!Object.keys(body).length) return;
    try {
      // The local state is the newer one: re-applying the server's echo here would undo a
      // change the reader made while this request was in flight.
      await host.api.put('/api/display/prefs', body);
    } catch (e) {
      toast(`Display not saved: ${e.message}`);
    }
  }

  // ---------------------------------------------------------------- the sheet

  function bump(key, d) {
    const table = D.options[key] || LOCAL_OPTIONS[key];
    const v = Math.min(table.length, Math.max(1, (D.prefs[key] || 1) + d));
    if (v !== D.prefs[key]) set({ [key]: v });
  }

  function stepper(key, label) {
    const out = h('output', { class: 'disp-val tnum', 'aria-live': 'polite' });
    const less = h('button', { class: 'key key--sq', type: 'button', 'aria-label': `Less ${label.toLowerCase()}` }, icon('minus'));
    const more = h('button', { class: 'key key--sq', type: 'button', 'aria-label': `More ${label.toLowerCase()}` }, icon('plus'));
    less.addEventListener('click', () => bump(key, -1));
    more.addEventListener('click', () => bump(key, +1));
    C[key] = { out, less, more };
    return h('div', { class: 'disp-field' }, h('span', { class: 'disp-field__l', text: label }),
      h('div', { class: 'disp-step' }, less, out, more));
  }

  function chooser(key, label, pairs) {
    const group = h('div', { class: 'seg seg--inline', role: 'radiogroup', 'aria-label': label });
    for (const [v, text] of pairs) {
      const b = h('button', { class: 'seg__b', type: 'button', role: 'radio', dataset: { v }, text });
      b.addEventListener('click', () => set({ [key]: v }));
      group.append(b);
    }
    C[key] = { group };
    return h('div', { class: 'disp-field' }, h('span', { class: 'disp-field__l', text: label }), group);
  }

  function swatches() {
    const group = h('div', { class: 'disp-sw', role: 'radiogroup', 'aria-label': 'Highlight colour' });
    for (const [v, label] of [['mark', 'Soft'], ['accent', 'Strong'], ['ink', 'Ink']]) {
      const b = h('button', { class: 'key disp-sw__b', type: 'button', role: 'radio', dataset: { c: v }, 'aria-label': `Highlight colour: ${label}` },
        h('span', { class: 'disp-sw__dot' }), h('span', { class: 'small', text: label }));
      b.addEventListener('click', () => set({ color: v }));
      group.append(b);
    }
    C.color = { group };
    return h('div', { class: 'disp-field' }, h('span', { class: 'disp-field__l', text: 'Highlight colour' }), group);
  }

  function toggle(key, label, sub) {
    const input = h('input', { class: 'switch', type: 'checkbox', id: `disp-${key}` });
    input.addEventListener('change', () => set({ [key]: input.checked }));
    C[key] = { input };
    return h('label', { class: 'row' },
      h('span', { class: 'disp-lab' }, h('span', { text: label }),
        sub ? h('span', { class: 'small muted', text: sub }) : null), input);
  }

  function build() {
    if (D.el) return D.el;
    const el = makeSheet('displaySheet', 'Text');
    const preview = h('div', { class: 'disp-preview', 'aria-hidden': 'true' },
      h('p', { class: 'disp-sample' }, 'The river ran under the bridge all night and the town slept above it.'),
      h('p', { class: 'disp-sample' }, 'By morning the water had dropped and the stones were warm again.'));
    const reset = h('button', { class: 'key key--wide', type: 'button', text: 'Reset to default' });
    reset.addEventListener('click', () => set({ ...DEFAULTS }));
    el.body.append(preview,
      stepper('size', 'Text size'), stepper('line', 'Line spacing'),
      stepper('para', 'Paragraph spacing'), stepper('measure', 'Measure width'),
      chooser('align', 'Alignment', [['left', 'Left'], ['justify', 'Justified']]),
      chooser('font', 'Font', [['ui', 'Switzer'], ['book', 'Gambetta']]),
      chooser('hl', 'Highlight', [['mark', 'Word mark'], ['underline', 'Underline'], ['sentence', 'Sentence'], ['none', 'None']]),
      swatches(),
      toggle('focus', 'Focus mode', 'Dim everything but the paragraph being read'),
      toggle('listen', 'Listen only', 'Hide the text and show a calm now-playing card'),
      reset);
    D.el = el;
    return el;
  }

  function paintSheet() {
    if (!D.el) return;
    const p = D.prefs;
    for (const key of ['size', 'line', 'para', 'measure']) {
      const c = C[key];
      if (!c) continue;
      const table = D.options[key] || LOCAL_OPTIONS[key];
      const i = Math.min(table.length, Math.max(1, p[key])) - 1;
      const item = table[i];
      c.out.textContent = key === 'line' ? `${item.label} ${Number(item.value).toFixed(2)}` : `${item.label} ${item.value}px`;
      c.less.disabled = p[key] <= 1;
      c.more.disabled = p[key] >= table.length;
    }
    for (const key of ['align', 'font', 'hl']) {
      const c = C[key];
      if (!c) continue;
      for (const b of c.group.querySelectorAll('.seg__b')) {
        b.setAttribute('aria-checked', String(b.dataset.v === p[key]));
      }
    }
    if (C.color) {
      for (const b of C.color.group.querySelectorAll('.disp-sw__b')) {
        b.setAttribute('aria-checked', String(b.dataset.c === p.color));
      }
    }
    if (C.focus) C.focus.input.checked = !!p.focus;
    if (C.listen) C.listen.input.checked = !!p.listen;
  }

  function open() {
    build();
    paintSheet();
    openSheet(D.el.el);
  }

  // ---------------------------------------------------------------- listen only

  function ensureNow() {
    if (now) return now;
    const page = document.getElementById('page');
    if (!page) return null;
    now = h('section', { class: 'disp-now', id: 'dispNow', 'aria-label': 'Now playing', hidden: true },
      h('h2', { class: 'disp-now__t' }),
      h('p', { class: 'disp-now__c small muted' }),
      h('div', { class: 'disp-now__bar', 'aria-hidden': 'true' }, h('i')),
      h('p', { class: 'disp-now__s small muted', 'aria-live': 'polite' }));
    page.append(now);
    now.hidden = !D.prefs.listen;
    return now;
  }

  function paintNow() {
    if (!now) return;
    const R = host.reader && host.reader.R;
    const doc = R && R.doc;
    if (!doc) { now.hidden = true; return; }
    now.hidden = !D.prefs.listen;
    if (!D.prefs.listen) return;
    now.querySelector('.disp-now__t').textContent = doc.title || '';
    const ch = R.chapters && R.chapters[R.chap];
    const chap = ch && ch.title && ch.title !== doc.title ? ch.title : '';
    now.querySelector('.disp-now__c').textContent = chap || [doc.author, doc.kind === 'podcast' ? 'Conversation' : '']
      .filter(Boolean).join(' · ');
    const pct = $('#mBookPct');
    const left = $('#mBookLeft');
    const share = pct && /^\d+%$/.test(pct.textContent || '') ? parseInt(pct.textContent, 10) : 0;
    now.querySelector('.disp-now__bar i').style.width = `${share}%`;
    const state = host.player && host.player.state;
    const line = [state === 'playing' ? 'Reading' : state === 'loading' ? 'Preparing the voice' : 'Paused',
      left && left.textContent ? left.textContent : ''].filter(Boolean).join(' · ');
    now.querySelector('.disp-now__s').textContent = line;
  }

  // ---------------------------------------------------------------- sentence band

  const END = new Set(['.', '!', '?']);

  function sentenceStart(t, at) {
    for (let i = Math.min(at, t.length) - 1; i >= 0; i--) if (END.has(t[i])) return i + 1;
    return 0;
  }

  function sentenceEnd(t, at) {
    for (let i = Math.max(0, at); i < t.length; i++) {
      if (END.has(t[i])) {
        let j = i + 1;
        while (j < t.length && '"\'’”)]'.includes(t[j])) j++;
        return j;
      }
    }
    return t.length;
  }

  let lastSentKey = '';

  function paintSentence() {
    // every early exit records why, so a browser without the Custom Highlight API is diagnosable
    const why = (m) => { D.why = m; return m; };
    if (!('highlights' in CSS) || typeof Highlight !== 'function') { why('no highlight api'); return; }
    if (D.prefs.hl !== 'sentence') { CSS.highlights.delete(HL); lastSentKey = ''; why('hl is ' + D.prefs.hl); return; }
    const R = host.reader && host.reader.R;
    const span = R && R.curWord;
    if (!span || !R.paras) { CSS.highlights.delete(HL); lastSentKey = ''; why('no word'); return; }
    const paraEl = span.closest('.para');
    const p = paraEl ? Number(paraEl.dataset.p) : R.curPara >= 0 ? R.curPara : -1;
    if (!R.paras[p]) { CSS.highlights.delete(HL); lastSentKey = ''; why('no para ' + p); return; }
    const text = R.paras[p].text || '';
    const at = Number(span.dataset.o) || 0;
    const a = sentenceStart(text, at), b = sentenceEnd(text, at);
    if (b <= a) { CSS.highlights.delete(HL); lastSentKey = ''; why(`empty sentence ${a}..${b}`); return; }
    const key = `${R.id || ''}:${R.chap}:${p}:${a}:${b}`;
    if (key === lastSentKey && CSS.highlights.has(HL)) return;
    CSS.highlights.delete(HL);
    lastSentKey = '';
    const txt = span.closest('.para__text');
    if (!txt) { why('no text node'); return; }
    let off = 0, sn = null, so = 0, en = null, eo = 0;
    const walk = document.createTreeWalker(txt, NodeFilter.SHOW_TEXT);
    for (let node = walk.nextNode(); node; node = walk.nextNode()) {
      const len = (node.nodeValue || '').length;
      if (!sn && a < off + len) { sn = node; so = a - off; }
      if (!en && b - 1 < off + len) { en = node; eo = b - off; }
      off += len;
      if (sn && en) break;
    }
    if (!sn || !en) { why(`no nodes ${sn} ${en}`); return; }
    try {
      const range = document.createRange();
      range.setStart(sn, Math.max(0, Math.min(so, (sn.nodeValue || '').length)));
      range.setEnd(en, Math.max(0, Math.min(eo, (en.nodeValue || '').length)));
      CSS.highlights.set(HL, new Highlight(range));
      lastSentKey = key;
    } catch (e) { why('range failed ' + e.message); }
  }

  // ---------------------------------------------------------------- wiring

  host.add('readerButtons', {
    id: 'display', label: 'Text settings', sub: 'Size, spacing, focus, listen only', icon: 'text', order: 10,
    when: ({ doc }) => !!doc,
    run: () => open(),
    // The icon set has a single "T" for type; the reader wants the familiar "Aa".
    paint: (btn) => {
      if (btn.querySelector('.disp-aa')) return;
      btn.replaceChildren(h('span', { class: 'disp-aa', 'aria-hidden': 'true', text: 'Aa' }));
    },
  });

  for (const t of ['opened', 'chapter', 'para', 'route']) {
    host.bus.addEventListener(t, () => { ensureNow(); paintNow(); paintSentence(); });
  }
  host.bus.addEventListener('word', paintSentence);
  if (host.player) {
    host.player.addEventListener('state', paintNow);
    host.player.addEventListener('seg', paintNow);
  }

  ensureNow();
  try {
    const cached = JSON.parse(localStorage.getItem(LS) || 'null');
    if (cached && typeof cached === 'object') apply({ ...DEFAULTS, ...cached });
  } catch { /* ignore a bad mirror */ }

  (async () => {
    try {
      const r = await host.api.get('/api/display/prefs');
      if (r && r.prefs && !touched) apply(r.prefs, r.options || LOCAL_OPTIONS);
      else if (r && r.options) D.options = r.options;
    } catch { /* keep the mirror and the defaults */ }
  })();

  // Handy in devtools, and it is what the browser test drives.
  window.LoreleiDisplay = {
    prefs: () => ({ ...D.prefs }),
    apply: (p) => apply(p),
    open,
    repaint: () => { ensureNow(); paintNow(); paintSentence(); },
    why: () => D.why,
  };
}
