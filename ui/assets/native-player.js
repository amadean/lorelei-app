// Native queue player for Android: keeps a book reading with the screen off.
//
// WHY THIS EXISTS
// On Android the web view pauses <audio> as soon as the app leaves the foreground, and it has
// no navigator.mediaSession, so a read-aloud app dies when the screen turns off. The vendored
// tauri-plugin-native-audio (Media3 ExoPlayer + MediaSessionService + notification) plays in a
// foreground service instead, so it keeps going. Version 1.1.0-lorelei adds a *queue*: Lorelei
// stores a book as many short MP3s (one per text segment, 2-20 s each) under the app data dir,
// and the native player plays them back to back with no JavaScript involved.
//
// HOW THE SHELL BUILDER WIRES IT (not done here on purpose)
//   import { NATIVE_QUEUE_AVAILABLE, NativeQueuePlayer } from './native-player.js';
//
//   // 1. At startup, once the doc is open, decide who plays:
//   const player = NATIVE_QUEUE_AVAILABLE ? new NativeQueuePlayer() : new Player();
//
//   // 2. Feed it segments. `src` is the on-disk path the engine already wrote, or the URL the
//   //    bridge hands out. Absolute paths and file:// both work; http(s) works too.
//   await player.load([
//     { id: 'seg-0', src: '/data/user/0/app.lorelei.reader/files/audio/<doc>/0.mp3', title: 'Part 1' },
//     { id: 'seg-1', src: '.../1.mp3', title: 'Part 2' },
//   ], { index: startSeg, position: startSeconds, title: doc.title, artist: doc.author, artworkUrl: coverUrl });
//   player.play();
//
//   // 3. As later segments finish synthesizing, append them (the queue keeps playing meanwhile):
//   await player.append([{ id: 'seg-7', src: '.../7.mp3' }]);
//
//   // 4. Listen with the same event names the web Player uses:
//   player.addEventListener('seg',   (e) => showSegment(e.detail.i));      // {i, id, reason}
//   player.addEventListener('tick',  (e) => highlightWord(e.detail.t));    // {i, t} every 250 ms
//   player.addEventListener('state', (e) => paintTray(e.detail.state));    // 'playing'|'paused'|'loading'
//   player.addEventListener('ended', () => markFinished());
//
//   // 5. Controls map straight across: play(), pause(), toggle(), setSpeed(r), seek(t) (seconds
//   //    inside the current segment), skipTo(i, t), time().
//
//   Nothing else changes: word timings, bookmarks and progress still come from the Rust engine.
//   Progress while backgrounded is checkpointed natively (get_progress_checkpoint returns
//   {itemId, itemIndex, currentTime}), so read that back on next launch instead of trusting a
//   JS timer that stopped when the screen went off.
//
// AVAILABILITY
// Only true inside the Tauri Android app. Desktop and the browser keep using the web Player,
// whose <audio> element works fine with the screen on. The plugin's Rust side answers these
// commands on desktop with "native audio queue is unsupported on desktop".

const PLUGIN = 'native-audio';
const POLL_MS = 250;

function detect() {
  try {
    const tauri = typeof window !== 'undefined' && !!window.__TAURI_INTERNALS__;
    const android = typeof navigator !== 'undefined' && /Android/i.test(navigator.userAgent || '');
    return !!(tauri && android);
  } catch {
    return false;
  }
}

/** True only inside the Tauri Android app. */
export const NATIVE_QUEUE_AVAILABLE = detect();

/** The flag the shell should test before choosing this player (same value, plainer name). */
export const available = NATIVE_QUEUE_AVAILABLE;

async function call(command, payload) {
  const internals = globalThis.__TAURI_INTERNALS__;
  if (internals && typeof internals.invoke === 'function') {
    return internals.invoke(`plugin:${PLUGIN}|${command}`, payload);
  }
  // Bundled builds may resolve the API package instead of the global.
  const mod = await import('@tauri-apps/api/core');
  return mod.invoke(`plugin:${PLUGIN}|${command}`, payload);
}

async function listenPlugin(event, handler) {
  const tauri = globalThis.__TAURI__;
  if (tauri && tauri.core && typeof tauri.core.addPluginListener === 'function') {
    return tauri.core.addPluginListener(PLUGIN, event, handler);
  }
  const internals = globalThis.__TAURI_INTERNALS__;
  if (!internals || typeof internals.transformCallback !== 'function') return null;
  let nextIdx = 0;
  const pending = Object.create(null);
  let endIdx = -1;
  const dispatch = (msg) => { try { handler(msg); } catch { /* listener error */ } };
  const cleanup = () => { try { internals.unregisterCallback(id); } catch { /* ignore */ } };
  const id = internals.transformCallback((e) => {
    if (!e || typeof e !== 'object' || !('index' in e)) { dispatch(e); return; }
    const idx = e.index;
    if ('end' in e) {
      if (idx === nextIdx) cleanup();
      else endIdx = idx;
      return;
    }
    if (idx === nextIdx) {
      dispatch(e.message);
      nextIdx += 1;
      while (nextIdx in pending) {
        const msg = pending[nextIdx];
        delete pending[nextIdx];
        dispatch(msg);
        nextIdx += 1;
      }
      if (nextIdx === endIdx) cleanup();
    } else {
      pending[idx] = e.message;
    }
  }, false);
  const channel = {
    id,
    __TAURI_TO_IPC_KEY__: () => `__CHANNEL__:${id}`,
    toJSON: () => `__CHANNEL__:${id}`,
  };
  try {
    await call('register_listener', { event, handler: channel });
  } catch {
    try {
      await call('registerListener', { event, handler: channel });
    } catch {
      cleanup();
      return null;
    }
  }
  return {
    unregister: async () => {
      try { await call('remove_listener', { event, channelId: id }); } catch { /* ignore */ }
      cleanup();
    },
  };
}

/**
 * Queue player over the native plugin. Same shape as the web Player for the parts the reader
 * touches: load / append / play / pause / setSpeed / seek, and seg / tick / state / ended events.
 */
export class NativeQueuePlayer extends EventTarget {
  constructor({ title = null, artist = null, artworkUrl = null } = {}) {
    super();
    this.title = title;
    this.artist = artist;
    this.artworkUrl = artworkUrl;
    this.items = [];
    this.index = -1;
    this.id = null;
    this.state = 'paused';
    this.speed = 1;
    this.duration = 0;
    this.position = 0;
    this.wantPlay = false;
    this.timer = 0;
    this.polling = false;
    this.finished = false;
    this._listeners = [];
    this._onVisibility = () => this.syncPolling();
    if (typeof document !== 'undefined' && document.addEventListener) {
      document.addEventListener('visibilitychange', this._onVisibility);
    }
    this._wireNativeEvents();
  }

  _wireNativeEvents() {
    if (!NATIVE_QUEUE_AVAILABLE) return;
    Promise.all([
      listenPlugin('native_audio_queue_item', (detail) => this.handleNativeEvent('item', detail || {})),
      listenPlugin('native_audio_queue_ended', (detail) => this.handleNativeEvent('ended', detail || {})),
    ]).then((list) => {
      for (const l of list) if (l) this._listeners.push(l);
    }).catch(() => {});
  }

  get playing() {
    return this.state === 'playing' || this.state === 'loading';
  }

  emit(type, detail = {}) {
    this.dispatchEvent(new CustomEvent(type, { detail }));
  }

  setState(state, extra = {}) {
    if (this.state === state) return;
    this.state = state;
    this.emit('state', { state, ...extra });
  }

  /** Load a whole book. `items` = [{id, src, title?, artist?, artworkUrl?, duration?}]. */
  async load(items, { index = 0, position = 0, title, artist, artworkUrl } = {}) {
    if (title !== undefined) this.title = title;
    if (artist !== undefined) this.artist = artist;
    if (artworkUrl !== undefined) this.artworkUrl = artworkUrl;
    this.items = (items || []).slice();
    this.finished = false;
    this.wantPlay = false;
    this.setState('loading');
    const state = await call('set_queue', {
      items: this.items,
      startIndex: Math.max(0, index | 0),
      startPosition: Math.max(0, Number(position) || 0),
      title: this.title || undefined,
      artist: this.artist || undefined,
      artworkUrl: this.artworkUrl || undefined,
    });
    this.applyState(state, 'playlist');
    this.syncPolling();
    return state;
  }

  /** Append the next synthesized segments; playback is not interrupted. */
  async append(items) {
    const list = (items || []).filter((it) => it && it.id && it.src);
    if (!list.length) return null;
    const known = new Set(this.items.map((it) => it.id));
    const fresh = list.filter((it) => !known.has(it.id));
    if (!fresh.length) return null;
    const state = await call('append_to_queue', { items: fresh });
    this.items.push(...fresh);
    return state;
  }

  async play() {
    this.finished = false;
    this.wantPlay = true;
    this.setState('loading');
    const state = await call('play');
    this.applyState(state, 'play');
    this.syncPolling();
    return state;
  }

  async pause() {
    const state = await call('pause');
    this.wantPlay = false;
    this.applyState(state, 'pause');
    this.stopPolling();
    this.setState('paused');
    this.emit('paused');
    return state;
  }

  async toggle() {
    return this.playing ? this.pause() : this.play();
  }

  /** Speed is a player-wide setting, so it survives paragraph transitions natively. */
  async setSpeed(rate) {
    const v = Math.min(4, Math.max(0.25, Number(rate) || 1));
    this.speed = v;
    await call('set_rate', { rate: v });
    return v;
  }

  /** Seek inside the current segment (seconds). */
  async seek(position) {
    const t = Math.max(0, Number(position) || 0);
    const state = await call('seek_to', { position: t });
    this.applyState(state, 'seek');
    return state;
  }

  /** Jump to another segment. `position` is seconds into that segment. */
  async skipTo(index, position = 0) {
    const state = await call('skip_to', { index: index | 0, position: Math.max(0, Number(position) || 0) });
    this.applyState(state, 'seek');
    return state;
  }

  time() {
    return this.position;
  }

  /**
   * Resume point written by the native service, not by a JS timer: survives the screen going
   * off. Returns {itemId, itemIndex, currentTime, updatedAtMs} or null.
   */
  async progress() {
    const checkpoint = await call('get_progress_checkpoint');
    return checkpoint || null;
  }

  async stop() {
    this.stopPolling();
    this.items = [];
    this.index = -1;
    this.id = null;
    this.position = 0;
    this.duration = 0;
    this.setState('paused');
    await call('dispose');
  }

  destroy() {
    this.stopPolling();
    for (const l of this._listeners) {
      if (l && typeof l.unregister === 'function') l.unregister().catch(() => {});
    }
    this._listeners = [];
    if (typeof document !== 'undefined' && document.removeEventListener) {
      document.removeEventListener('visibilitychange', this._onVisibility);
    }
  }

  /** Ask the plugin now (also the resume path: it reports where the native player really is). */
  async refresh() {
    const state = await call('get_queue_state');
    this.applyState(state, 'poll');
    return state;
  }

  /** Lets the shell forward the plugin's own native events if it subscribes to them. */
  handleNativeEvent(type, detail = {}) {
    if (type === 'item') {
      const i = Number(detail.index);
      if (Number.isFinite(i) && i !== this.index) {
        this.index = i;
        this.id = detail.id || (this.items[i] && this.items[i].id) || null;
        this.emit('seg', { i, id: this.id, reason: detail.reason || 'auto' });
      }
    } else if (type === 'ended') {
      this.finished = true;
      this.stopPolling();
      this.setState('paused');
      this.emit('ended', { i: this.index });
    }
  }

  applyState(state, reason) {
    if (!state || typeof state !== 'object') return;
    const index = Number.isFinite(Number(state.index)) ? Number(state.index) : this.index;
    const id = state.id || (this.items[index] && this.items[index].id) || null;
    if (index !== this.index) {
      this.index = index;
      this.id = id;
      this.emit('seg', { i: index, id, reason: reason || 'poll' });
    }
    this.id = id;
    this.position = Number(state.position) || 0;
    this.duration = Number(state.duration) || 0;
    if (Number(state.speed) > 0) this.speed = Number(state.speed);
    this.emit('tick', { i: this.index, t: this.position });
    if (state.isPlaying) this.setState('playing');
    else if (this.wantPlay) this.setState('loading');
    else if (this.state !== 'error') this.setState('paused');
  }

  syncPolling() {
    const visible = typeof document === 'undefined' || document.visibilityState !== 'hidden';
    if (!visible || this.state === 'paused') {
      this.stopPolling();
      return;
    }
    this.startPolling();
  }

  startPolling() {
    if (this.polling) return;
    this.polling = true;
    const tick = async () => {
      if (!this.polling) return;
      try {
        const state = await call('get_queue_state');
        if (!this.polling) return;
        this.applyState(state, 'poll');
        // The queue ran out: ExoPlayer reports the last item, not playing, at its end.
        const last = Number(state.queueLength) > 0 ? Number(state.queueLength) - 1 : this.items.length - 1;
        if (!state.isPlaying && last >= 0 && this.index >= last && this.duration > 0 &&
            this.position >= this.duration - 0.35 && !this.finished) {
          this.finished = true;
          this.wantPlay = false;
          this.stopPolling();
          this.setState('paused');
          this.emit('ended', { i: this.index });
          return;
        }
      } catch {
        // Transient: the service may be starting. Keep polling while visible.
      }
      this.timer = setTimeout(tick, POLL_MS);
    };
    this.timer = setTimeout(tick, POLL_MS);
  }

  stopPolling() {
    this.polling = false;
    if (this.timer) clearTimeout(this.timer);
    this.timer = 0;
  }
}

export default NativeQueuePlayer;
