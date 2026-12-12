// Notes: highlights in four colors, margin notes, the notebook page and shareable quote cards.
//
// A highlight is one exact character range in one paragraph, stored on the server. This module
// paints those ranges onto the word spans the reader already builds, so tapping a highlighted word
// keeps seeking exactly as before and every re-render repaints from the same source of truth.
export default function init(host) {
  const { h, icon, toast, makeSheet, openSheet, closePopover } = host.ui;
  const enc = host.enc;

  const COLORS = [
    { id: 'yellow', label: 'Yellow' },
    { id: 'green', label: 'Green' },
    { id: 'blue', label: 'Blue' },
    { id: 'pink', label: 'Pink' },
  ];
  const COLOR = new Map(COLORS.map((c) => [c.id, c]));
  const cache = new Map();      // doc id -> [items]
  const byId = new Map();       // highlight id -> item
  let lastSel = null;           // the last real selection: {doc, p, range, rect}
  let pendingJump = null;       // {doc, para} to honour after the reader opens
  let lastColor = 'yellow';
  try { lastColor = localStorage.getItem('lorelei-notes-color') || 'yellow'; } catch { /* private mode */ }
  if (!COLOR.has(lastColor)) lastColor = 'yellow';

  const readerR = () => (host.reader && host.reader.R) || null;
  const textEl = () => document.getElementById('text');
  const when = (ts) => new Date((ts || 0) * 1000).toLocaleDateString(undefined, { day: 'numeric', month: 'short' });

  function setColor(c) {
    lastColor = c;
    try { localStorage.setItem('lorelei-notes-color', c); } catch { /* private mode */ }
  }

  function remember(items) {
    for (const it of items) byId.set(it.id, it);
  }

  function itemsFor(docId) { return cache.get(docId) || []; }

  const reqSeq = new Map();     // per-document request token, so a slow early load never overwrites a newer one

  async function load(docId) {
    const n = (reqSeq.get(docId) || 0) + 1;
    reqSeq.set(docId, n);
    const d = await host.api.get(`/api/notes/${enc(docId)}`);
    if (reqSeq.get(docId) !== n) return itemsFor(docId);
    const list = d.items || [];
    cache.set(docId, list);
    remember(list);
    return list;
  }

  // ---------------------------------------------------------------- painting

  function paint() {
    const R = readerR();
    if (!R || !R.doc) return;
    for (const el of R.els.values()) {
      for (const w of el.querySelectorAll('.w.nt-hl')) {
        w.classList.remove('nt-hl', 'nt-yellow', 'nt-green', 'nt-blue', 'nt-pink');
        w.removeAttribute('data-nt');
        if (w.dataset.ntFirst) {
          delete w.dataset.ntFirst;
          w.removeAttribute('tabindex');
          w.removeAttribute('aria-label');
        }
      }
    }
    const byPara = new Map();
    for (const it of itemsFor(R.id)) {
      if (!byPara.has(it.para)) byPara.set(it.para, []);
      byPara.get(it.para).push(it);
    }
    for (const [p, list] of byPara) {
      const W = R.words.get(p);
      if (!W) continue;
      for (const it of list) {
        let first = null;
        for (let j = 0; j < W.starts.length; j++) {
          const s = W.starts[j];
          const e = s + W.spans[j].textContent.length;
          if (s >= it.end || e <= it.start) continue;
          const w = W.spans[j];
          w.classList.add('nt-hl', `nt-${it.color}`);
          if (it.note) w.dataset.nt = it.id;
          if (!first) first = w;
        }
        if (first && it.note) {
          first.dataset.ntFirst = '1';
          first.tabIndex = 0;
          first.setAttribute('aria-label', `Highlight: ${it.text}. Note: ${it.note}`);
        }
      }
    }
  }

  // ---------------------------------------------------------------- note tooltip

  let tip = null;
  function tipBox() {
    if (!tip) {
      tip = h('div', { class: 'nt-tip', role: 'tooltip', hidden: true });
      document.body.append(tip);
    }
    return tip;
  }
  function hideTip() { if (tip) tip.hidden = true; }
  function showTip(w) {
    const it = byId.get(w.dataset.nt);
    if (!it || !it.note) return;
    const t = tipBox();
    t.replaceChildren(h('span', { class: `nt-dot nt-dot--${it.color}` }), h('span', { class: 'nt-tip__t', text: it.note }));
    t.hidden = false;
    const r = w.getBoundingClientRect();
    const mw = t.offsetWidth, mh = t.offsetHeight;
    const left = Math.min(Math.max(8, r.left - 8), innerWidth - mw - 8);
    let top = r.top - mh - 10;
    if (top < 8) top = r.bottom + 10;
    t.style.left = `${left}px`;
    t.style.top = `${top}px`;
  }

  // ---------------------------------------------------------------- selection capture

  function paraOf(node) {
    const el = node && (node.nodeType === 1 ? node : node.parentElement);
    return el && el.closest ? el.closest('.para') : null;
  }
  function offsetIn(el, node, off) {
    const txt = el && el.querySelector('.para__text');
    if (!txt || !node || !txt.contains(node)) return null;
    const rg = document.createRange();
    rg.setStart(txt, 0);
    rg.setEnd(node, off);
    return rg.toString().length;
  }

  document.addEventListener('selectionchange', () => {
    const R = readerR();
    const sel = getSelection();
    if (!R || !R.doc || !sel || sel.isCollapsed || !sel.rangeCount) { lastSel = null; return; }
    const range = sel.getRangeAt(0);
    const a = paraOf(range.startContainer), b = paraOf(range.endContainer);
    if (!a || a !== b || !textEl() || !textEl().contains(a)) { lastSel = null; return; }
    const p = +a.dataset.p;
    const s = offsetIn(a, range.startContainer, range.startOffset);
    const e = offsetIn(a, range.endContainer, range.endOffset);
    const full = (R.paras[p] && R.paras[p].text) || '';
    if (s == null || e == null || e <= s || !full.slice(s, e).trim()) { lastSel = null; return; }
    const r = range.getBoundingClientRect();
    lastSel = { doc: R.id, p, range: range.cloneRange(), rect: { left: r.left, right: r.right, top: r.top, bottom: r.bottom } };
  });

  // The exact range to store: the live selection if it survived the tap, else what the toolbar saw.
  function resolve(ctx) {
    const R = readerR();
    if (!R || !R.doc || !ctx) return null;
    const el = R.els.get(ctx.p);
    if (lastSel && lastSel.doc === R.id && lastSel.p === ctx.p && lastSel.range) {
      const s = offsetIn(el, lastSel.range.startContainer, lastSel.range.startOffset);
      const e = offsetIn(el, lastSel.range.endContainer, lastSel.range.endOffset);
      const full = (R.paras[ctx.p] && R.paras[ctx.p].text) || '';
      if (s != null && e != null && e > s && full.slice(s, e).trim()) {
        return { doc: R.id, para: ctx.p, start: s, end: e, rect: lastSel.rect };
      }
    }
    const full = (R.paras[ctx.p] && R.paras[ctx.p].text) || '';
    const text = String(ctx.text || '');
    let start = Number(ctx.start), end = Number(ctx.end);
    if (!(end > start) || full.slice(start, end) !== text) {
      const at = full.indexOf(text);
      if (at < 0) return null;
      start = at;
      end = at + text.length;
    }
    return { doc: R.id, para: ctx.p, start, end, rect: lastSel && lastSel.rect };
  }

  // ---------------------------------------------------------------- writing

  async function create({ doc, para, start, end, color, note }) {
    try {
      const r = await host.api.post('/api/notes', { doc, para, start, end, color: color || lastColor, note: note || '' });
      setColor(r.item.color);
      await load(doc);
      paint();
      toast(r.created ? 'Highlighted' : 'Highlight updated');
      host.emit('notes', { doc });
      return r.item;
    } catch (e) {
      toast(e.message);
      return null;
    }
  }

  async function patch(id, body) {
    try {
      const r = await host.api.patch(`/api/notes/${enc(id)}`, body);
      byId.set(r.item.id, r.item);
      const list = itemsFor(r.item.doc).map((it) => (it.id === r.item.id ? r.item : it));
      cache.set(r.item.doc, list);
      paint();
      host.emit('notes', { doc: r.item.doc });
      return r.item;
    } catch (e) { toast(e.message); return null; }
  }

  async function remove(id) {
    try {
      const r = await host.api.del(`/api/notes/${enc(id)}`);
      cache.set(r.doc, itemsFor(r.doc).filter((it) => it.id !== id));
      byId.delete(id);
      paint();
      toast('Highlight removed');
      host.emit('notes', { doc: r.doc });
      return true;
    } catch (e) { toast(e.message); return false; }
  }

  // ---------------------------------------------------------------- color chooser

  let picker = null;
  function closePicker() { if (picker) { picker.remove(); picker = null; } }
  addEventListener('pointerdown', (e) => { if (picker && !picker.contains(e.target)) closePicker(); }, true);
  addEventListener('keydown', (e) => { if (e.key === 'Escape' && picker) { e.stopPropagation(); closePicker(); } }, true);
  addEventListener('scroll', closePicker, { passive: true });

  function chooseColor(sel) {
    closePicker();
    const box = h('div', { class: 'nt-pick', role: 'group', 'aria-label': 'Highlight color' });
    for (const c of COLORS) {
      const b = h('button', {
        class: `nt-pick__b nt-pick__b--${c.id}`, type: 'button', 'aria-label': c.label,
        'aria-pressed': String(lastColor === c.id), title: c.label,
      });
      b.addEventListener('click', () => { closePicker(); create({ ...sel, color: c.id }); });
      box.append(b);
    }
    document.body.append(box);
    const r = sel.rect;
    const mw = box.offsetWidth, mh = box.offsetHeight;
    let left = r ? Math.min(Math.max(8, r.left - 4), innerWidth - mw - 8) : (innerWidth - mw) / 2;
    let top = r ? r.bottom + 8 : 160;
    if (top + mh > innerHeight - 8) top = r ? Math.max(8, r.top - mh - 8) : 160;
    box.style.left = `${left}px`;
    box.style.top = `${top}px`;
    picker = box;
    const b0 = box.querySelector('button');
    if (b0) b0.focus({ preventScroll: true });
  }

  // ---------------------------------------------------------------- add note sheet

  function openNote(sel) {
    const sheet = makeSheet('notesNoteSheet', 'Add note');
    let color = lastColor;
    const area = h('textarea', { class: 'well well--area', rows: 4, maxlength: 4000, placeholder: 'What do you want to remember?' });
    const chips = h('div', { class: 'nt-chips', role: 'group', 'aria-label': 'Highlight color' });
    const paintChips = () => {
      chips.replaceChildren(...COLORS.map((c) => {
        const b = h('button', {
          class: `nt-pick__b nt-pick__b--${c.id}`, type: 'button', 'aria-label': c.label,
          'aria-pressed': String(color === c.id), title: c.label,
        });
        b.addEventListener('click', () => { color = c.id; paintChips(); });
        return b;
      }));
    };
    paintChips();
    const save = h('button', { class: 'key key--ink', type: 'button', text: 'Save note' });
    save.addEventListener('click', async () => {
      const made = await create({ ...sel, color, note: area.value });
      if (made) sheet.el.close();
    });
    const cancel = h('button', { class: 'key', type: 'button', text: 'Cancel' });
    cancel.addEventListener('click', () => sheet.el.close());
    sheet.body.replaceChildren(
      h('p', { class: 'nt-quote', text: sel.text }),
      h('div', { class: 'field' }, h('span', { text: 'Color' }), chips),
      h('label', { class: 'field' }, h('span', { text: 'Note' }), area),
      h('div', { class: 'nt-actions' }, save, cancel),
    );
    openSheet(sheet.el);
    setTimeout(() => area.focus(), 30);
  }

  // ---------------------------------------------------------------- share card

  function roundRect(g, x, y, w, hh, r) {
    g.beginPath();
    g.moveTo(x + r, y);
    g.arcTo(x + w, y, x + w, y + hh, r);
    g.arcTo(x + w, y + hh, x, y + hh, r);
    g.arcTo(x, y + hh, x, y, r);
    g.arcTo(x, y, x + w, y, r);
    g.closePath();
  }

  function wrap(g, text, maxW, maxLines) {
    const words = text.replace(/\s+/g, ' ').trim().split(' ');
    const lines = [];
    let line = '';
    for (const word of words) {
      const probe = line ? `${line} ${word}` : word;
      if (g.measureText(probe).width <= maxW || !line) { line = probe; continue; }
      lines.push(line);
      line = word;
      if (lines.length === maxLines) break;
    }
    if (lines.length < maxLines && line) lines.push(line);
    const clipped = words.join(' ').length > lines.join(' ').length;
    if (clipped) lines[lines.length - 1] = `${lines[lines.length - 1].replace(/[.,;:!?]?$/, '')}…`;
    return lines;
  }

  function drawCard({ text, title, author }) {
    return new Promise((resolve, reject) => {
      const W = 1080, H = 1350;
      const cv = document.createElement('canvas');
      cv.width = W; cv.height = H;
      const g = cv.getContext('2d');
      if (!g) { reject(new Error('This browser cannot draw the card.')); return; }
      const cs = getComputedStyle(document.documentElement);
      const v = (name, fallback) => (cs.getPropertyValue(name) || '').trim() || fallback;
      const paper = v('--paper', '#E3EAE6'), raised = v('--raised', '#EDF2EF'), ink = v('--ink', '#0F3329');
      const ink2 = v('--ink-2', '#47605A'), accent = v('--accent', '#1D5C4B'), line = v('--line', '#BFCCC5');

      g.fillStyle = paper;
      g.fillRect(0, 0, W, H);
      roundRect(g, 56, 56, W - 112, H - 112, 40);
      g.fillStyle = raised;
      g.fill();

      // wordmark and a hairline rule
      g.fillStyle = accent;
      g.font = '500 38px Gambetta, Georgia, serif';
      g.fillText('Lorelei', 112, 158);
      g.strokeStyle = line;
      g.lineWidth = 2;
      g.beginPath();
      g.moveTo(112, 196);
      g.lineTo(W - 112, 196);
      g.stroke();

      // the quote, optically centred between the rule and the title block
      const raw = String(text || '').slice(0, 520).trim();
      const quoted = /^[“"‘']/.test(raw) ? raw : `“${raw}”`;
      g.font = '400 62px Gambetta, Georgia, serif';
      const lines = wrap(g, quoted, W - 300, 9);
      const lh = 84;
      const zoneTop = 250, zoneBottom = H - 330;
      const top = Math.round(zoneTop + Math.max(0, (zoneBottom - zoneTop - lines.length * lh) / 2) + 60);
      g.fillStyle = ink;
      g.textBaseline = 'alphabetic';
      lines.forEach((one, i) => g.fillText(one, 152, top + i * lh));
      g.fillStyle = accent;
      roundRect(g, 112, top - 62, 6, Math.max(40, lines.length * lh - 22), 3);
      g.fill();

      // title and author
      g.fillStyle = ink;
      g.font = '500 44px Gambetta, Georgia, serif';
      const tLines = wrap(g, String(title || ''), W - 240, 2);
      const titleTop = H - 250;
      tLines.forEach((one, i) => g.fillText(one, 112, titleTop + i * 54));
      if (author) {
        g.fillStyle = ink2;
        g.font = '400 28px Switzer, system-ui, sans-serif';
        g.fillText(String(author).slice(0, 70), 112, titleTop + tLines.length * 54 + 34);
      }

      cv.toBlob((blob) => {
        if (blob) resolve(blob);
        else reject(new Error('The card could not be saved.'));
      }, 'image/png');
    });
  }

  const slug = (s) => String(s || 'quote').toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 50) || 'quote';

  let shareUrl = '';
  const revokeShare = () => { if (shareUrl) { URL.revokeObjectURL(shareUrl); shareUrl = ''; } };

  async function openShare(sel) {
    const R = readerR();
    if (!R || !R.doc) return;
    const doc = R.doc;
    const sheet = makeSheet('notesShareSheet', 'Share the quote');
    revokeShare();
    sheet.body.replaceChildren(h('div', { class: 'loading-page' }, h('span', { class: 'spin' }), 'Drawing the card'));
    openSheet(sheet.el);
    let blob;
    try { blob = await drawCard({ text: sel.text, title: doc.title, author: doc.author }); }
    catch (e) { sheet.body.replaceChildren(h('p', { class: 'import__err', text: e.message })); return; }
    const name = `${slug(doc.title)}-quote.png`;
    revokeShare();
    const url = URL.createObjectURL(blob);
    shareUrl = url;
    sheet.el.addEventListener('close', revokeShare, { once: true });
    const img = h('img', { class: 'nt-card', src: url, alt: `Quote card from ${doc.title}` });
    const file = new File([blob], name, { type: 'image/png' });
    const dl = h('a', { class: 'key key--ink', href: url, download: name, text: 'Download PNG' });
    const actions = h('div', { class: 'nt-actions' }, dl);
    if (navigator.canShare && navigator.canShare({ files: [file] })) {
      const share = h('button', { class: 'key', type: 'button' }, icon('share'), 'Share');
      share.addEventListener('click', async () => {
        try { await navigator.share({ files: [file], text: `${sel.text} — ${doc.title}` }); }
        catch (e) { if (e && e.name !== 'AbortError') toast('Sharing was not available.'); }
      });
      actions.append(share);
    }
    const close = h('button', { class: 'key', type: 'button', text: 'Close' });
    close.addEventListener('click', () => sheet.el.close());
    actions.append(close);
    sheet.body.replaceChildren(img, actions);
  }

  // ---------------------------------------------------------------- lists

  function noteRow(it, { onJump, onDelete, showDoc } = {}) {
    const open = h('button', { class: 'nt-open', type: 'button', 'aria-label': `Go to highlight: ${it.text.slice(0, 60)}` },
      h('span', { class: 'nt-row__q', text: it.text }),
      it.note ? h('span', { class: 'nt-row__n', text: it.note }) : null,
      h('span', { class: 'nt-row__m small muted', text: [showDoc ? it.doc_title : '', it.chapter || '', when(it.created)].filter(Boolean).join(' · ') }));
    if (onJump) open.addEventListener('click', () => onJump(it));
    const del = h('button', { class: 'key key--icon nt-del', type: 'button', 'aria-label': 'Delete highlight', title: 'Delete highlight' }, icon('trash'));
    del.addEventListener('click', async (e) => { e.stopPropagation(); if (await onDelete(it)) del.closest('.nt-row')?.remove(); });
    return h('div', { class: `nt-row nt-row--${it.color}` }, open, del);
  }

  function emptyBox(text, sub) {
    return h('div', { class: 'nt-empty' }, h('p', { class: 'h3', text }), sub ? h('p', { class: 'small muted', text: sub }) : null);
  }

  // The app answers the export routes with {url, filename} (the Markdown lives in the plugin's
  // own folder) instead of an attachment; read it through the bridge and hand the bytes to the
  // browser. Detached anchors are used so the bridge's export-link handler leaves them alone.
  async function saveMarkdown(path, fallbackName) {
    try {
      const r = await host.api.get(path);
      const res = await fetch(r.url);
      if (!res.ok) throw new Error('The export could not be read.');
      const blob = await res.blob();
      const a = document.createElement('a');
      a.href = URL.createObjectURL(blob);
      a.download = r.filename || fallbackName;
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 30000);
    } catch (e) {
      toast(e.message || 'The export could not be saved.');
    }
  }

  function markdownButton(path, fallbackName, cls = 'nt-link small') {
    const b = h('button', { class: cls, type: 'button' }, icon('download'), 'Markdown');
    b.addEventListener('click', () => saveMarkdown(path, fallbackName));
    return b;
  }

  function jumpTo(it) {
    const R = readerR();
    if (!R) return;
    if (R.id !== it.doc) { pendingJump = { doc: it.doc, para: it.para }; location.hash = `#/read/${enc(it.doc)}`; return; }
    seekPara(it.para);
  }
  function seekPara(para) {
    const R = readerR();
    if (!R || !R.doc) return;
    const list = R.paraSegs.get(para);
    if (list && list.length) { host.reader.goSeg(list[0], { play: false }); }
    else host.reader.renderChapter(host.reader.chapterOfPara(para));
  }

  // ---------------------------------------------------------------- Contents tab

  async function renderTab(box, ctx) {
    const R = readerR();
    const doc = ctx && ctx.doc ? ctx.doc : ctx;   // the Contents tab passes {doc, reader}; a sheet passes the doc
    if (!doc || !doc.id) { box.replaceChildren(emptyBox('No document open')); return; }
    box.replaceChildren(h('div', { class: 'nt-loading' }, h('span', { class: 'spin' }), 'Reading your notes'));
    let list;
    try { list = await load(doc.id); } catch (e) { box.replaceChildren(h('p', { class: 'small import__err', text: e.message })); return; }
    if (!R || R.id !== doc.id) return;
    if (!list.length) {
      box.replaceChildren(emptyBox('No highlights yet', 'Select text in the chapter, then choose Highlight.'));
      return;
    }
    const head = h('div', { class: 'nt-group__h' },
      h('span', { class: 'small muted', text: `${list.length} highlight${list.length === 1 ? '' : 's'}` }),
      markdownButton(`/api/notes/${enc(doc.id)}/export.md`, 'highlights.md'));
    box.replaceChildren(head, h('div', { class: 'nt-list' }, ...list.map((it) => noteRow(it, {
      onJump: (x) => { const d = box.closest('dialog'); if (d) d.close(); seekPara(x.para); },
      onDelete: (x) => remove(x.id),
    }))));
  }

  host.add('tocTabs', { id: 'notes', label: 'Notes', order: 30, render: renderTab });

  // ---------------------------------------------------------------- reader actions

  host.add('selectionActions', {
    id: 'notes-highlight', label: 'Highlight', icon: 'highlight', order: 10,
    when: () => true,
    run: (ctx) => { const sel = resolve(ctx); if (sel) chooseColor(sel); else toast('Select some text first.'); },
  });

  host.add('selectionActions', {
    id: 'notes-note', label: 'Add note', icon: 'note', order: 11,
    when: () => true,
    run: (ctx) => { const sel = resolve(ctx); if (sel) openNote(sel); else toast('Select some text first.'); },
  });

  host.add('selectionActions', {
    id: 'notes-share', label: 'Share quote', icon: 'share', order: 12,
    when: () => true,
    run: (ctx) => { const sel = resolve(ctx); if (sel) openShare({ ...sel, text: (readerR().paras[sel.para].text || '').slice(sel.start, sel.end) }); },
  });

  host.add('wordActions', {
    id: 'notes-paragraph', label: 'Highlight paragraph', icon: 'highlight', order: 20,
    when: () => true,
    run: (ctx) => {
      const text = String(ctx.text || '');
      if (!text.trim()) { toast('This paragraph has no text to keep.'); return; }
      create({ doc: ctx.doc.id, para: ctx.p, start: 0, end: text.length, color: lastColor });
    },
  });

  host.add('docActions', {
    id: 'notes-sheet', label: 'Highlights and notes', sub: 'Everything you marked in this document', icon: 'note', order: 40,
    when: ({ doc }) => !!doc,
    run: ({ doc }) => {
      const sheet = makeSheet('notesListSheet', 'Highlights and notes');
      sheet.body.replaceChildren(h('div', { class: 'nt-loading' }, h('span', { class: 'spin' }), 'Reading your notes'));
      openSheet(sheet.el);
      renderTab(sheet.body, doc).catch((e) => sheet.body.replaceChildren(h('p', { class: 'small import__err', text: e.message })));
    },
  });

  // ---------------------------------------------------------------- notebook page

  let notebookBox = null;
  let notebookQuery = '';

  async function renderNotebook(box) {
    notebookBox = box;
    box.replaceChildren(h('div', { class: 'nt-loading' }, h('span', { class: 'spin' }), 'Gathering your highlights'));
    let data;
    try { data = await host.api.get('/api/notes'); }
    catch (e) { box.replaceChildren(h('p', { class: 'import__err', text: e.message })); return; }
    remember(data.items || []);
    const all = data.items || [];
    const groups = new Map();
    for (const it of all) {
      if (!groups.has(it.doc)) groups.set(it.doc, { doc: it.doc, title: it.doc_title, author: it.doc_author, items: [] });
      groups.get(it.doc).items.push(it);
    }

    const search = h('input', {
      class: 'nt-input', type: 'search', placeholder: 'Search quotes and notes', 'aria-label': 'Search quotes and notes',
      value: notebookQuery,
    });
    const listBox = h('div', { class: 'nt-groups' });
    const count = h('p', { class: 'small muted nt-count' });
    const head = h('div', { class: 'nt-head' },
      h('div', {}, h('h2', { class: 'h2', text: 'Notes' }), h('p', { class: 'small muted', text: 'Highlights and notes from every document in your library.' })),
      all.length ? markdownButton('/api/notes/export.md', 'lorelei-notebook.md', 'key chip') : null);
    box.replaceChildren(head, h('div', { class: 'nt-search' }, h('div', { class: 'well nt-well' }, icon('search'), search)), count, listBox);

    function draw() {
      const q = notebookQuery.trim().toLowerCase();
      const shown = [];
      for (const grp of groups.values()) {
        const hits = q ? grp.items.filter((it) => `${it.text} ${it.note} ${grp.title} ${it.chapter}`.toLowerCase().includes(q)) : grp.items;
        if (hits.length) shown.push([grp, hits]);
      }
      const total = shown.reduce((n, [, hits]) => n + hits.length, 0);
      count.textContent = !all.length ? '' : `${total} highlight${total === 1 ? '' : 's'} in ${shown.length} document${shown.length === 1 ? '' : 's'}${q ? ` matching “${notebookQuery.trim()}”` : ''}`;
      if (!all.length) {
        listBox.replaceChildren(emptyBox('Nothing highlighted yet', 'Open a document, select a passage, and choose Highlight.'));
        return;
      }
      if (!total) {
        listBox.replaceChildren(emptyBox('No matches', 'Try another word.'));
        return;
      }
      const section = ([grp, hits]) => h('section', { class: 'nt-group' },
        h('div', { class: 'nt-group__h' },
          h('div', {},
            h('h3', { class: 'h3', text: grp.title }),
            h('p', { class: 'small muted', text: [grp.author, `${hits.length} highlight${hits.length === 1 ? '' : 's'}`].filter(Boolean).join(' · ') })),
          markdownButton(`/api/notes/${enc(grp.doc)}/export.md`, 'highlights.md')),
        h('div', { class: 'nt-list' }, ...hits.map((it) => noteRow(it, {
          onJump: (x) => jumpTo(x),
          onDelete: async (x) => {
            const ok = await remove(x.id);
            if (ok) {
              grp.items = grp.items.filter((y) => y.id !== x.id);
              if (!grp.items.length) groups.delete(grp.doc);
              draw();
            }
            return ok;
          },
        }))));
      listBox.replaceChildren(...shown.map(section));
    }

    search.addEventListener('input', () => { notebookQuery = search.value; draw(); });
    draw();
  }

  host.add('views', { id: 'notebook', title: 'Notes', nav: 'Notes', order: 30, render: renderNotebook });

  // ---------------------------------------------------------------- wiring

  const onChapter = () => paint();
  host.bus.addEventListener('chapter', onChapter);
  host.bus.addEventListener('opened', async (e) => {
    const R = readerR();
    if (!R || !R.doc) return;
    try { await load(R.id); } catch { return; }
    paint();
    const jump = pendingJump;
    if (jump && jump.doc === R.id) { pendingJump = null; setTimeout(() => seekPara(jump.para), 60); }
    void e;
  });

  const tx = textEl();
  if (tx) {
    tx.addEventListener('pointerover', (e) => {
      const w = e.target.closest && e.target.closest('.w.nt-hl[data-nt]');
      if (w) showTip(w);
    });
    tx.addEventListener('pointerout', (e) => {
      const to = e.relatedTarget;
      if (to && to.closest && to.closest('.w.nt-hl[data-nt]')) return;
      hideTip();
    });
    tx.addEventListener('focusin', (e) => {
      const w = e.target.closest && e.target.closest('.w.nt-hl[data-nt]');
      if (w) showTip(w);
    });
    tx.addEventListener('focusout', hideTip);
  }
  addEventListener('scroll', hideTip, { passive: true });
  host.bus.addEventListener('route', () => { hideTip(); closePicker(); closePopover(); });

  // A reader that was already open when this module loaded still deserves its paint.
  if (readerR() && readerR().doc) paint();
}
