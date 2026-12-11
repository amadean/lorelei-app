// The popup: two actions, the recent imports, and a way into the full app.
// All network work happens in background.js; this file only paints and reports.
'use strict';

const DEFAULTS = { server: '__LORELEI_SERVER__' };
const $ = (id) => document.getElementById(id);

let base = DEFAULTS.server;

const storeGet = (defaults) => new Promise((res) => chrome.storage.sync.get(defaults, (v) => res(v || defaults)));
const send = (msg) => new Promise((res) => {
  chrome.runtime.sendMessage(msg, (reply) => res(reply || { ok: false, error: 'Lorelei did not answer.' }));
});

function setStatus(text, kind) {
  const el = $('status');
  el.textContent = text || '';
  el.dataset.kind = kind || '';
  el.hidden = !text;
}

function setBadge(text, colour) {
  try {
    chrome.action.setBadgeBackgroundColor({ color: colour });
    chrome.action.setBadgeText({ text });
  } catch (e) { /* cosmetic */ }
}

function ago(seconds) {
  const t = Number(seconds) || 0;
  if (!t) return '';
  const mins = Math.round((Date.now() / 1000 - t) / 60);
  if (mins < 1) return 'just now';
  if (mins < 60) return mins + ' min ago';
  const hours = Math.round(mins / 60);
  if (hours < 24) return hours + ' h ago';
  return Math.round(hours / 24) + ' d ago';
}

function row(item) {
  const li = document.createElement('li');
  const b = document.createElement('button');
  b.type = 'button';
  b.className = 'rec';
  const title = document.createElement('span');
  title.textContent = item.title || 'Untitled';
  b.append(title);
  const when = ago(item.created);
  if (when) {
    const small = document.createElement('small');
    small.textContent = when;
    b.append(small);
  }
  b.addEventListener('click', () => {
    chrome.tabs.create({ url: `${base}/#/read/${encodeURIComponent(item.id)}` });
    window.close();
  });
  li.append(b);
  return li;
}

function paintRecent(items) {
  const list = $('recent');
  list.replaceChildren();
  if (!items || !items.length) {
    const li = document.createElement('li');
    li.className = 'note';
    li.textContent = 'Nothing here yet. Send a page from any tab.';
    list.append(li);
    return;
  }
  for (const item of items) list.append(row(item));
}

async function loadRecent() {
  const res = await send({ type: 'recent' });
  if (!res.ok) {
    paintRecent([]);
    return;
  }
  paintRecent(res.items || []);
}

async function act(type, already, button, failText) {
  button.disabled = true;
  setStatus(already, 'busy');
  const res = await send({ type });
  button.disabled = false;
  if (res.ok) {
    setStatus('Added ' + (res.title || 'the page') + '. It is in your library.', 'ok');
    setBadge('\u2713', '#1D5C4B');
    loadRecent();
    return;
  }
  setStatus(res.error || failText, 'err');
  setBadge('!', '#9A3B30');
}

async function init() {
  const got = await storeGet(DEFAULTS);
  base = String(got.server || DEFAULTS.server).trim().replace(/\/+$/, '');

  $('page').addEventListener('click', (e) => act('page', 'Reading the page', e.currentTarget, 'The page was not added.'));
  $('selection').addEventListener('click', (e) => act('selection', 'Reading the selection', e.currentTarget, 'The selection was not added.'));
  $('open').addEventListener('click', () => {
    chrome.tabs.create({ url: base });
    window.close();
  });
  $('opts').addEventListener('click', () => {
    chrome.runtime.openOptionsPage();
    window.close();
  });

  await loadRecent();
}

document.addEventListener('DOMContentLoaded', init);
