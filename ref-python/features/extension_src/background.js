// Send to Lorelei, service worker: imports, context menus, badge, and the popup's bridge.
//
// The popup never talks to the network itself; every action goes through a message to this worker,
// so the context menus and the toolbar button share one code path.

const DEFAULT_SERVER = '__LORELEI_SERVER__';
const MAX_TEXT = 200000;
const MENU = { page: 'lorelei-page', link: 'lorelei-link', selection: 'lorelei-selection' };

// ---------------------------------------------------------------- server and requests

async function server() {
  const got = await chrome.storage.sync.get({ server: DEFAULT_SERVER });
  return String(got.server || DEFAULT_SERVER).trim().replace(/\/+$/, '');
}

function problem(text) {
  const e = new Error(text);
  e.userText = text;
  return e;
}

function message(data) {
  const d = data && (data.detail || data.error);
  if (typeof d === 'string' && d) return d;
  if (Array.isArray(d) && d.length) return d.map((x) => x.msg || 'invalid field').join('; ');
  return '';
}

async function post(path, fields) {
  const base = await server();
  const body = new FormData();
  for (const [k, v] of Object.entries(fields)) if (v) body.append(k, v);
  let r;
  try {
    r = await fetch(base + path, { method: 'POST', body });
  } catch (e) {
    throw problem('Cannot reach Lorelei at ' + base + '. Check the server address in Options.');
  }
  const type = r.headers.get('content-type') || '';
  const data = type.includes('json') ? await r.json().catch(() => null) : await r.text().catch(() => null);
  if (!r.ok) throw problem(message(data) || 'Lorelei answered HTTP ' + r.status + '.');
  return data || {};
}

async function importUrl(url, title) {
  const clean = String(url || '').trim();
  if (!/^https?:\/\//i.test(clean)) throw problem('That tab has no web page to read.');
  const d = await post('/api/import', { url: clean, title: String(title || '').trim() });
  return { id: d.id, title: d.title };
}

async function importText(text, title) {
  const clean = String(text || '').trim();
  if (!clean) throw problem('Select some text first, then try again.');
  if (clean.length > MAX_TEXT) throw problem('That selection is too long. Use Read this page instead.');
  const d = await post('/api/import', { text: clean, title: String(title || '').trim() || 'Selection' });
  return { id: d.id, title: d.title };
}

async function recent() {
  const base = await server();
  let r;
  try {
    r = await fetch(base + '/api/library');
  } catch (e) {
    throw problem('Cannot reach Lorelei at ' + base + '.');
  }
  if (!r.ok) throw problem('Lorelei answered HTTP ' + r.status + '.');
  const data = await r.json().catch(() => null);
  const items = ((data && data.items) || []).slice().sort((a, b) => (b.created || 0) - (a.created || 0));
  return { items: items.slice(0, 6).map((d) => ({ id: d.id, title: d.title, kind: d.kind, created: d.created })) };
}

// ---------------------------------------------------------------- the page we are on

async function activeTab() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!tab || tab.id == null) throw problem('No page is open.');
  return tab;
}

async function selectionOf(tab) {
  let found;
  try {
    [found] = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: () => ({ text: String(window.getSelection() || ''), title: document.title || '' }),
    });
  } catch (e) {
    throw problem('This page does not allow reading the selection. Right-click the selection instead.');
  }
  return (found && found.result) || { text: '', title: '' };
}

// ---------------------------------------------------------------- badge

async function badge(text, colour) {
  try {
    await chrome.action.setBadgeBackgroundColor({ color: colour || '#1D5C4B' });
    await chrome.action.setBadgeText({ text });
    if (text) setTimeout(() => chrome.action.setBadgeText({ text: '' }).catch(() => {}), 20000);
  } catch (e) { /* the badge is decoration; never fail an import over it */ }
}

// Two characters at most: the badge is a glance, not a message.
const ok = () => badge('\u2713', '#1D5C4B');
const bad = () => badge('!', '#9A3B30');

// ---------------------------------------------------------------- actions

const actions = {
  async page() {
    const tab = await activeTab();
    return importUrl(tab.url, tab.title);
  },
  async selection() {
    const tab = await activeTab();
    const s = await selectionOf(tab);
    return importText(s.text, s.title);
  },
  async link(msg) {
    return importUrl(msg.url, msg.title);
  },
  async recent() {
    return recent();
  },
  async open() {
    const base = await server();
    await chrome.tabs.create({ url: base });
    return { opened: base };
  },
};

chrome.runtime.onMessage.addListener((msg, sender, respond) => {
  const run = actions[(msg && msg.type) || ''];
  if (!run) {
    respond({ ok: false, error: 'Unknown action.' });
    return false;
  }
  run(msg || {})
    .then((data) => respond({ ok: true, ...data }))
    .catch((e) => respond({ ok: false, error: e.userText || e.message || 'That did not work.' }));
  return true;
});

// ---------------------------------------------------------------- context menus

function buildMenus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({ id: MENU.page, title: 'Send this page to Lorelei', contexts: ['page'] });
    chrome.contextMenus.create({ id: MENU.link, title: 'Send the linked page to Lorelei', contexts: ['link'] });
    chrome.contextMenus.create({ id: MENU.selection, title: 'Send the selection to Lorelei', contexts: ['selection'] });
  });
}

chrome.runtime.onInstalled.addListener(buildMenus);
chrome.runtime.onStartup.addListener(buildMenus);

chrome.contextMenus.onClicked.addListener((info, tab) => {
  (async () => {
    if (info.menuItemId === MENU.page) return importUrl(tab && tab.url, tab && tab.title);
    if (info.menuItemId === MENU.link) return importUrl(info.linkUrl, tab && tab.title);
    if (info.menuItemId === MENU.selection) return importText(info.selectionText, tab && tab.title);
    return null;
  })()
    .then((doc) => { if (doc) ok(); })
    .catch(() => bad());
});
