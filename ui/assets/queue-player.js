// The web Player's surface, backed by the native Android queue.
//
// reader.js and controls.js talk to `player` the same way on every platform: play(i, t),
// pause, resume, toggle, setSpeed, time, seekBy, and the seg/tick/state/words events.
// On Android those calls go to the Media3 queue in a foreground service instead of an
// <audio> element, so playback survives the screen going off.
//
// The queue is fed with the local file path of each synthesized part (`entry.file`, which
// the Rust `api` command adds next to the `/audio/...` URL). Parts are appended as they
// finish synthesizing; word timings still come from the engine, so highlighting is the
// same as on desktop.
import { Player } from './player.js';
import { NativeQueuePlayer } from './native-player.js';

const AHEAD = 12;         // how many parts to keep queued past the one playing (screen-off runway)
const itemId = (i) => `seg-${i}`;

export class QueuePlayer extends Player {
  constructor() {
    super();
    this.native = new NativeQueuePlayer();
    this.base = 0;          // the segment index of native queue item 0
    this.loadedDoc = null;  // which document the native queue currently holds
    this.filling = 0;
    this.native.addEventListener('seg', (e) => this.onNativeSeg(e.detail));
    this.native.addEventListener('tick', (e) => {
      const i = this.base + (Number(e.detail && e.detail.i) || 0);
      if (i !== this.cur) return;
      this.emit('tick', { i, t: Number(e.detail.t) || 0 });
    });
    this.native.addEventListener('state', (e) => {
      const st = e.detail.state;
      if (st === 'playing') this.setState('playing');
      else if (st === 'loading') this.setState('loading');
      else if (st === 'paused' && !this.wantPlay) this.setState('paused');
    });
    this.native.addEventListener('ended', () => {
      const next = this.cur + 1;
      if (this.cur >= 0 && next < this.nseg) {
        if (!this.shouldContinue(next, this.cur)) {
          this.wantPlay = false;
          this.cue(next, 0);
          this.emit('stopped', { reason: 'sleep' });
          return;
        }
        this.play(next, 0, { auto: true });
        return;
      }
      this.wantPlay = false;
      this.setState('paused');
      this.emit('finished');
    });
  }

  setMeta(meta) {
    super.setMeta(meta);
    if (meta) {
      if (meta.title !== undefined) this.native.title = meta.title;
      if (meta.artist !== undefined) this.native.artist = meta.artist;
      if (meta.artworkUrl !== undefined) this.native.artworkUrl = meta.artworkUrl;
    }
  }

  get playing() { return this.state === 'playing' || (this.state === 'loading' && this.wantPlay); }

  load(docId, nseg, voice) {
    super.load(docId, nseg, voice);
    this.native.stop().catch(() => {});
    this.loadedDoc = null;
    this.base = 0;
  }

  clearCache() {
    super.clearCache();
    this.loadedDoc = null;
  }

  setVoice(v) { super.setVoice(v); this.native.stop().catch(() => {}); }

  /** Parts that are ready, as native queue items (absolute paths, not URLs). */
  itemsFrom(start, count) {
    const items = [];
    for (let i = start; i < Math.min(this.nseg, start + count); i++) {
      const info = this.done.get(i);
      if (!info) continue;
      const src = info.file || info.url;
      if (!src) continue;
      items.push({ id: itemId(i), src, title: `Part ${i + 1}`, duration: info.duration || 0 });
    }
    return items;
  }

  async ensureQueue(i, t) {
    if (this.loadedDoc !== this.docId) {
      const items = this.itemsFrom(i, AHEAD);
      await this.native.load(items, { index: 0, position: t, title: this.title, artist: this.artist, artworkUrl: this.artworkUrl });
      this.base = i;
      this.loadedDoc = this.docId;
      return;
    }
    const k = i - this.base;
    if (k < 0 || k > this.native.items.length - 1) {
      // the requested part is not in the queue any more: start a fresh window there
      const items = this.itemsFrom(i, AHEAD);
      await this.native.load(items, { index: 0, position: t, title: this.title, artist: this.artist, artworkUrl: this.artworkUrl });
      this.base = i;
      return;
    }
    if (k !== this.native.index) await this.native.skipTo(k, t);
    else if (t > 0.05) await this.native.seek(t);
  }

  /** Fetch and append the next few parts without interrupting playback. */
  fill(i) {
    const seq = ++this.filling;
    const step = async (j) => {
      if (j >= this.nseg || seq !== this.filling) return;
      try {
        const d = await this.fetchInfo(j);
        if (seq !== this.filling) return;
        if (this.loadedDoc === this.docId && j >= this.base) {
          await this.native.append(this.itemsFrom(j, 1));
        }
      } catch { /* a part that will not voice is shown by the reader */ }
    };
    (async () => { for (let j = i + 1; j <= i + AHEAD; j++) await step(j); })();
  }

  async play(i = this.cur, t = 0, { auto = false } = {}) {
    if (i < 0 || i >= this.nseg) return;
    const g = ++this.gen;
    const changed = i !== this.cur;
    this.cur = i; this.t0 = t; this.wantPlay = true;
    if (changed || auto) { this.words = null; this.duration = 0; }
    this.emit('seg', { i, auto });
    this.setState('loading');
    let info;
    try {
      info = await this.fetchInfo(i);
    } catch (e) {
      if (g === this.gen) this.fail(e, g);
      return;
    }
    if (g !== this.gen) return;
    this.words = info.words; this.duration = info.duration;
    this.emit('words', { i });
    try {
      await this.ensureQueue(i, t);
      if (g !== this.gen) return;
      await this.native.setSpeed(this.speed);
      await this.native.play();
    } catch (e) {
      if (g === this.gen) this.fail(e, g);
      return;
    }
    if (g !== this.gen) return;
    this.watchdog = null;
    this.fill(i);
  }

  onNativeSeg(detail) {
    const i = this.base + (Number(detail && detail.i) || 0);
    if (!Number.isFinite(i) || i < 0 || i >= this.nseg) return;
    const prev = this.cur;
    if (prev >= 0 && i !== prev && !this.shouldContinue(i, prev)) {
      this.wantPlay = false;
      this.native.pause().catch(() => {});
      this.cue(i, 0);
      this.emit('stopped', { reason: 'sleep' });
      return;
    }
    this.cur = i;
    const info = this.done.get(i);
    if (info) {
      this.words = info.words; this.duration = info.duration;
      this.emit('words', { i });
    }
    this.emit('seg', { i, auto: true });
    this.fill(i);
  }

  cue(i, t = 0) {
    this.gen++;
    this.cur = Math.max(0, Math.min(i, this.nseg - 1));
    this.t0 = t;
    this.words = null; this.duration = 0;
    this.wantPlay = false;
    this.native.pause().catch(() => {});
    this.emit('seg', { i: this.cur, cued: true });
    this.setState('paused');
    this.fetchInfo(this.cur).then((d) => {
      if (this.cur === i && !this.wantPlay) {
        this.words = d.words; this.duration = d.duration;
        this.emit('words', { i, t: this.t0 });
      }
    }).catch(() => {});
  }

  async pause() {
    this.wantPlay = false;
    this.t0 = this.time();
    try { await this.native.pause(); } catch { /* the service may already be stopped */ }
    this.setState('paused');
    this.emit('paused');
  }

  async resume() {
    if (this.state === 'paused' && this.loadedDoc === this.docId && this.native.index >= 0) {
      this.wantPlay = true;
      try { await this.native.play(); } catch (e) { this.fail(e); }
      return;
    }
    await this.play(Math.max(0, this.cur), this.t0);
  }

  async toggle() { if (this.playing) await this.pause(); else await this.resume(); }

  async stop() {
    this.gen++;
    this.wantPlay = false;
    this.cur = -1;
    try { await this.native.stop(); } catch { /* nothing playing */ }
    this.loadedDoc = null;
    this.setState('paused');
  }

  time() { return this.native.position || this.t0 || 0; }

  async seekBy(dt) {
    const pos = this.time() + dt;
    if (pos < 0) {
      if (this.cur > 0) return this.play(this.cur - 1, 0);
      await this.native.seek(0);
      return;
    }
    const dur = this.duration || this.native.duration || 0;
    if (dur && pos >= dur && this.cur + 1 < this.nseg) return this.play(this.cur + 1, Math.min(pos - dur, 5));
    await this.native.seek(Math.max(0, dur ? Math.min(pos, dur - 0.05) : pos));
  }

  async setSpeed(rate) {
    super.setSpeed(rate);
    try { await this.native.setSpeed(this.speed); } catch { /* applied on the next play */ }
  }
}

export default QueuePlayer;
