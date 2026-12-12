// Audio engine: one segment at a time, next two preloaded in hidden Audio elements for gapless play.
import { api, enc, sleep } from './util.js';

export class Player extends EventTarget {
  constructor() {
    super();
    this.docId = null; this.voice = null; this.nseg = 0; this.speed = 1;
    this.info = new Map(); this.done = new Map(); this.pool = new Map();
    this.cur = -1; this.t0 = 0; this.audio = null; this.words = null; this.duration = 0;
    this.state = 'paused'; this.gen = 0; this.raf = 0; this.live = false;
    this.title = null; this.artist = null; this.artworkUrl = null;
    this.shouldContinue = () => true;
  }
  setMeta({ title, artist, artworkUrl } = {}) {
    if (title !== undefined) this.title = title;
    if (artist !== undefined) this.artist = artist;
    if (artworkUrl !== undefined) this.artworkUrl = artworkUrl;
  }
  emit(type, detail = {}) { this.dispatchEvent(new CustomEvent(type, { detail })); }
  setState(s, extra = {}) { this.state = s; this.emit('state', { state: s, ...extra }); }
  get playing() { return this.state === 'playing' || (this.state === 'loading' && this.wantPlay); }

  load(docId, nseg, voice) {
    this.stop();
    this.docId = docId; this.nseg = nseg; this.voice = voice || null;
    this.clearCache();
  }
  clearCache() {
    this.info.clear(); this.done.clear();
    for (const a of this.pool.values()) this.dispose(a);
    this.pool.clear();
  }
  setVoice(v) { this.voice = v || null; this.clearCache(); }
  q() { return this.voice ? `voice=${enc(this.voice)}` : ''; }
  segUrl(i) { return `/api/docs/${enc(this.docId)}/seg/${i}?${this.q()}&prefetch=3`; }
  liveUrl(i) { return `/api/docs/${enc(this.docId)}/seg/${i}/live.mp3?${this.q()}`; }

  fetchInfo(i) {
    if (i < 0 || i >= this.nseg) return Promise.reject(new Error('No such part'));
    if (!this.info.has(i)) {
      const doc = this.docId, voice = this.voice;
      this.emit('segstate', { i, st: 'pending' });
      const p = api.get(this.segUrl(i)).then((d) => {
        if (doc !== this.docId || voice !== this.voice) return d;
        if (!d || d.status !== 'ready') throw new Error((d && d.error) || 'This part could not be voiced.');
        this.done.set(i, d); this.emit('segstate', { i, st: 'ready' });
        return d;
      }).catch((e) => {
        if (this.info.get(i) === p) this.info.delete(i);
        this.emit('segstate', { i, st: 'error', error: e.message });
        throw e;
      });
      this.info.set(i, p);
    }
    return this.info.get(i);
  }

  makeAudio(src) {
    const a = new Audio();
    a.preload = 'auto';
    a.preservesPitch = true; a.mozPreservesPitch = true; a.webkitPreservesPitch = true;
    a.playbackRate = this.speed; a.defaultPlaybackRate = this.speed;
    a.src = src;
    return a;
  }
  dispose(a) {
    if (!a) return;
    a.onended = a.onerror = a.onplaying = a.onwaiting = a.onpause = null;
    try { a.pause(); a.removeAttribute('src'); a.load(); } catch { /* ignore */ }
  }

  // Select a segment without playing (resume position, taps while paused).
  cue(i, t = 0) {
    if (this.audio) { this.gen++; this.dispose(this.audio); this.audio = null; }
    this.cur = Math.max(0, Math.min(i, this.nseg - 1)); this.t0 = t; this.words = null; this.duration = 0;
    this.wantPlay = false;
    this.emit('seg', { i: this.cur, cued: true });
    this.setState('paused');
    this.fetchInfo(this.cur).then((d) => {
      if (this.cur === i && !this.audio) { this.words = d.words; this.duration = d.duration; this.emit('words', { i, t: this.t0 }); }
    }).catch(() => {});
  }

  async play(i = this.cur, t = 0, { auto = false } = {}) {
    if (i < 0 || i >= this.nseg) return;
    const g = ++this.gen;
    if (this.audio) { this.dispose(this.audio); this.audio = null; }
    const changed = i !== this.cur;
    this.cur = i; this.t0 = t; this.wantPlay = true; this.live = false;
    if (changed || auto) { this.words = null; this.duration = 0; }
    this.emit('seg', { i, auto });
    let info = this.done.get(i), a = null;
    if (info) a = this.pool.get(i) || this.makeAudio(info.url);
    else {
      this.setState('loading');
      const p = this.fetchInfo(i);
      // Not ready yet: start the live stream so sound begins at once (only from the start of a part).
      // Offline there is no live stream; give the cached part time to answer instead.
      // In the app there is no stream either (the Rust engine prepares whole parts), so wait
      // for the real audio; the reader shows "Preparing the voice" meanwhile.
      const patience = window.LoreleiBridge ? 60000 : (navigator.onLine ? (t > 0.05 ? 60000 : 160) : (t > 0.05 ? 60000 : 4000));
      const raced = await Promise.race([p.then((d) => ({ d }), (e) => ({ e })), sleep(patience).then(() => null)]);
      if (g !== this.gen) return;
      if (raced && raced.e) return this.fail(raced.e, g);
      if (raced) { info = raced.d; a = this.pool.get(i) || this.makeAudio(info.url); }
      else {
        a = this.makeAudio(this.liveUrl(i)); this.live = true;
        p.then((d) => { if (g === this.gen) { this.words = d.words; this.duration = d.duration; this.emit('words', { i }); this.preloadAhead(i, g); } })
          .catch((e) => { if (g === this.gen && this.audio && this.audio.error) this.fail(e, g); });
      }
    }
    this.pool.delete(i);
    this.audio = a;
    if (info) { this.words = info.words; this.duration = info.duration; this.emit('words', { i }); }
    a.playbackRate = this.speed;
    a.onended = () => this.onEnded(g);
    a.onerror = () => { if (g === this.gen) this.fail(new Error('The audio for this part could not be played.'), g); };
    a.onwaiting = () => { if (g === this.gen && this.wantPlay) this.setState('loading'); };
    a.onplaying = () => { if (g === this.gen) { this.setState('playing'); this.loop(g); } };
    if (t > 0.05) {
      const seek = () => { try { a.currentTime = Math.min(t, (info && info.duration) ? info.duration - 0.05 : t); } catch { /* ignore */ } };
      if (a.readyState >= 1) seek(); else a.addEventListener('loadedmetadata', seek, { once: true });
    }
    if (a.readyState < 3) this.setState('loading');
    try { await a.play(); }
    catch (e) {
      if (g !== this.gen) return;
      if (e.name === 'NotAllowedError') { this.wantPlay = false; this.setState('paused', { blocked: true }); return; }
      if (e.name === 'AbortError') return;
      return this.fail(e, g);
    }
    if (g !== this.gen) return;
    this.watch(a, g, i, t);
    if (info) this.preloadAhead(i, g);
  }

  // A media element can sit in "loading" forever if its request is lost (a worker swap, a dead
  // connection). Nudge it once, then say plainly that this part did not arrive.
  watch(a, g, i, t) {
    clearTimeout(this.watchdog);
    const check = (left) => {
      this.watchdog = setTimeout(() => {
        if (g !== this.gen || this.audio !== a || !this.wantPlay || a.readyState >= 3) return;
        if (left > 0) { try { a.load(); a.play().catch(() => {}); } catch { /* ignore */ } check(left - 1); }
        else this.fail(new Error(navigator.onLine ? 'This part did not load.' : 'This part is not saved for offline listening.'), g);
      }, 8000);
    };
    check(1);
    void i; void t;
  }

  preloadAhead(i, g) {
    for (const k of [...this.pool.keys()]) if (k <= i || k > i + 2) { this.dispose(this.pool.get(k)); this.pool.delete(k); }
    const step = async (j) => {
      if (j >= this.nseg || g !== this.gen) return;
      try {
        const d = await this.fetchInfo(j);
        if (g !== this.gen || this.cur >= j || this.pool.has(j)) return;
        this.pool.set(j, this.makeAudio(d.url));
      } catch { /* shown as a paragraph state; retried when reached */ }
    };
    step(i + 1).then(() => step(i + 2));
  }

  onEnded(g) {
    if (g !== this.gen) return;
    const next = this.cur + 1;
    if (next >= this.nseg) { this.wantPlay = false; this.t0 = 0; this.setState('paused'); this.emit('finished'); return; }
    if (!this.shouldContinue(next, this.cur)) { this.wantPlay = false; this.cue(next, 0); this.emit('stopped', { reason: 'sleep' }); return; }
    this.play(next, 0, { auto: true });
  }

  fail(e, g) {
    if (g !== undefined && g !== this.gen) return;
    this.wantPlay = false;
    this.t0 = this.time();
    this.setState('error', { message: (e && e.message) || 'Something went wrong.' });
  }

  pause() {
    this.wantPlay = false;
    if (this.audio) { this.t0 = this.audio.currentTime; this.audio.pause(); }
    cancelAnimationFrame(this.raf);
    this.setState('paused');
    this.emit('paused');
  }
  resume() {
    if (this.audio && !this.audio.error && this.state !== 'error' && !this.audio.ended) {
      this.wantPlay = true;
      if (this.audio.readyState < 3) this.setState('loading');
      this.audio.play().catch((e) => { if (e.name !== 'AbortError') this.fail(e); });
    } else this.play(Math.max(0, this.cur), this.t0);
  }
  toggle() { if (this.playing) this.pause(); else this.resume(); }
  stop() { this.gen++; this.wantPlay = false; cancelAnimationFrame(this.raf); if (this.audio) this.dispose(this.audio); this.audio = null; this.cur = -1; this.setState('paused'); }

  time() { return this.audio ? this.audio.currentTime : this.t0; }
  seekBy(dt) {
    if (!this.audio) { this.t0 = Math.max(0, this.t0 + dt); return; }
    const d = this.audio.duration || this.duration || 0;
    const t = this.audio.currentTime + dt;
    if (t < 0 && this.cur > 0) { const prev = this.done.get(this.cur - 1); return this.play(this.cur - 1, prev ? Math.max(0, prev.duration + t) : 0); }
    if (d && t >= d && this.cur + 1 < this.nseg) return this.play(this.cur + 1, Math.min(t - d, 5));
    this.audio.currentTime = Math.max(0, Math.min(t, d || t));
  }
  setSpeed(r) {
    const v = Math.min(4, Math.max(0.25, Number(r) || 1));
    this.speed = v;
    for (const a of [this.audio, ...this.pool.values()]) if (a) {
      a.preservesPitch = true; a.mozPreservesPitch = true; a.webkitPreservesPitch = true;
      a.playbackRate = v; a.defaultPlaybackRate = v;
    }
  }
  loop(g) {
    cancelAnimationFrame(this.raf);
    const tick = () => {
      if (g !== this.gen || !this.audio || this.audio.paused) return;
      this.emit('tick', { i: this.cur, t: this.audio.currentTime });
      this.raf = requestAnimationFrame(tick);
    };
    this.raf = requestAnimationFrame(tick);
  }
  wordAt(t, words = this.words) {
    if (!words || !words.length) return -1;
    let lo = 0, hi = words.length - 1, k = -1;
    while (lo <= hi) { const m = (lo + hi) >> 1; if (words[m].a <= t + 0.02) { k = m; lo = m + 1; } else hi = m - 1; }
    while (k > 0 && words[k].s == null) k--;
    return k >= 0 && words[k].s != null ? k : -1;
  }
}
