// Procedural ambience for Lorelei. Every sound is synthesised with the Web Audio API from
// filtered noise, oscillators and envelopes: no files, no fetches, nothing to cache.
//
// The same builder runs in two contexts:
//   * live     (AudioContext)        one scene at a time, crossfaded on a gain node
//   * offline  (OfflineAudioContext) ten seconds rendered for the tests and for tuning
//
// Random one-shot events (drops, crackles, birds, crickets) are scheduled by a small cursor
// per event type, so a scene can be advanced to any horizon: the live engine advances a
// couple of seconds every tick, the offline render advances the whole take at once. Nothing
// loops on a fixed period; the noise beds loop from a random offset inside a long buffer.

export const SCENES = [
  { id: 'rain', label: 'Rain' },
  { id: 'fireplace', label: 'Fireplace' },
  { id: 'ocean', label: 'Ocean' },
  { id: 'forest', label: 'Forest' },
  { id: 'cafe', label: 'Cafe' },
  { id: 'night', label: 'Night' },
  { id: 'library', label: 'Library' },
  { id: 'pad-d', label: 'Drone in D' },
  { id: 'pad-a', label: 'Drone in A' },
  { id: 'pad-f', label: 'Drone in F' },
];
export const SCENE_IDS = SCENES.map((s) => s.id);

const clamp = (v, a, b) => Math.max(a, Math.min(b, v));
const rnd = (a, b) => a + Math.random() * (b - a);

// ---------------------------------------------------------------- noise buffers

function noiseBuffer(ctx, kind) {
  if (!ctx.__ssNoise) ctx.__ssNoise = {};
  if (ctx.__ssNoise[kind]) return ctx.__ssNoise[kind];
  const seconds = kind === 'brown' ? 8 : 6;
  const n = Math.floor(ctx.sampleRate * seconds);
  const buf = ctx.createBuffer(2, n, ctx.sampleRate);
  for (let ch = 0; ch < 2; ch++) {
    const d = buf.getChannelData(ch);
    let b0 = 0; let b1 = 0; let b2 = 0; let b3 = 0; let b4 = 0; let b5 = 0; let b6 = 0; let last = 0;
    for (let i = 0; i < n; i++) {
      const w = Math.random() * 2 - 1;
      if (kind === 'white') d[i] = w * 0.55;
      else if (kind === 'pink') {
        b0 = 0.99886 * b0 + w * 0.0555179;
        b1 = 0.99332 * b1 + w * 0.0750759;
        b2 = 0.969 * b2 + w * 0.153852;
        b3 = 0.8665 * b3 + w * 0.3104856;
        b4 = 0.55 * b4 + w * 0.5329522;
        b5 = -0.7616 * b5 - w * 0.016898;
        d[i] = (b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362) * 0.14;
        b6 = w * 0.115926;
      } else {
        last = (last + 0.021 * w) / 1.021;
        d[i] = last * 6.5;
      }
    }
  }
  ctx.__ssNoise[kind] = buf;
  return buf;
}

function noiseSource(ctx, kind) {
  const s = ctx.createBufferSource();
  s.buffer = noiseBuffer(ctx, kind);
  s.loop = true;
  s.playbackRate.value = rnd(0.97, 1.03);
  return s;
}

// ---------------------------------------------------------------- one scene instance

class Scene {
  constructor(ctx, dest, id, intensity) {
    this.ctx = ctx;
    this.dest = dest;
    this.id = id;
    this.i = clamp(Number(intensity) || 0, 0, 1);
    // A denser scene at a higher intensity, but never silent at zero.
    this.k = 0.6 + 0.75 * this.i;
    this.sources = new Set();
    this.events = [];
    this.stopped = false;
  }

  keep(node) { this.sources.add(node); return node; }
  drop(node) { this.sources.delete(node); }

  // One random event type: first occurrence early, then every [min, max] seconds.
  every(min, max, fn) {
    this.events.push({ next: rnd(min * 0.2, min), min, max, fn });
  }

  advance(to) {
    if (this.stopped) return;
    for (const e of this.events) {
      let guard = 0;
      while (e.next < to && guard++ < 400) {
        try { e.fn(e.next); } catch { /* one bad event must not stop the bed */ }
        e.next += rnd(e.min, e.max);
      }
    }
  }

  stop(at) {
    if (this.stopped) return;
    this.stopped = true;
    const t = at == null ? this.ctx.currentTime : at;
    for (const s of this.sources) { try { s.stop(t + 0.06); } catch { /* already ended */ } }
    this.sources.clear();
  }
}

// ---------------------------------------------------------------- primitives

function layer(scene, { kind = 'pink', type = 'lowpass', freq = 800, q = 0.7, gain = 0.1, pan = 0 }) {
  const c = scene.ctx;
  const s = noiseSource(c, kind);
  const f = c.createBiquadFilter();
  f.type = type; f.frequency.value = freq; f.Q.value = q;
  const g = c.createGain(); g.gain.value = gain;
  const p = c.createStereoPanner(); p.pan.value = clamp(pan, -1, 1);
  s.connect(f); f.connect(g); g.connect(p); p.connect(scene.dest);
  s.start(c.currentTime, Math.random() * (s.buffer.duration - 0.2));
  scene.keep(s);
  return { source: s, filter: f, gain: g, pan: p };
}

// A slow sine on any AudioParam: the breathing that keeps a bed from sounding static.
function lfo(scene, param, rate, depth, phase = 0) {
  const c = scene.ctx;
  const o = c.createOscillator();
  o.type = 'sine';
  o.frequency.value = rate;
  const g = c.createGain(); g.gain.value = depth;
  o.connect(g); g.connect(param);
  o.start(c.currentTime + phase);
  scene.keep(o);
  return o;
}

// A short noise burst through a band filter: drops, crackles, rustle, foam.
function burst(scene, at, { kind = 'white', type = 'bandpass', freq = 1500, q = 1, gain = 0.1, dur = 0.08, pan = 0, sweep = 0 }) {
  const c = scene.ctx;
  const s = noiseSource(c, kind);
  const f = c.createBiquadFilter();
  f.type = type; f.frequency.setValueAtTime(freq, at); f.Q.value = q;
  if (sweep) f.frequency.exponentialRampToValueAtTime(Math.max(60, sweep), at + dur);
  const g = c.createGain();
  const peak = Math.max(0.0002, gain);
  g.gain.setValueAtTime(0.0001, at);
  g.gain.exponentialRampToValueAtTime(peak, at + Math.min(0.012, dur * 0.3));
  g.gain.exponentialRampToValueAtTime(0.0001, at + dur);
  const p = c.createStereoPanner(); p.pan.value = clamp(pan, -1, 1);
  s.connect(f); f.connect(g); g.connect(p); p.connect(scene.dest);
  s.onended = () => {
    scene.drop(s);
    try { s.disconnect(); f.disconnect(); g.disconnect(); p.disconnect(); } catch { /* already disconnected */ }
  };
  s.start(at, Math.random() * 3);
  s.stop(at + dur + 0.08);
  scene.keep(s);
}

// A tuned blip with a falling tail: a water plink, a cup, a hoot.
function tone(scene, at, { freq = 1200, gain = 0.03, dur = 0.15, pan = 0, type = 'sine', slide = 0.88, vibrato = 0 }) {
  const c = scene.ctx;
  const o = c.createOscillator();
  o.type = type;
  o.frequency.setValueAtTime(freq, at);
  o.frequency.exponentialRampToValueAtTime(Math.max(30, freq * slide), at + dur);
  let vibO = null, vibG = null;
  if (vibrato) {
    vibO = c.createOscillator();
    vibO.type = 'sine';
    vibO.frequency.value = 5.5;
    vibG = c.createGain();
    vibG.gain.value = vibrato;
    vibO.connect(vibG); vibG.connect(o.frequency);
    vibO.start(at); vibO.stop(at + dur + 0.05);
    scene.keep(vibO);
  }
  const g = c.createGain();
  g.gain.setValueAtTime(0.0001, at);
  g.gain.exponentialRampToValueAtTime(Math.max(0.0002, gain), at + Math.min(0.02, dur * 0.2));
  g.gain.exponentialRampToValueAtTime(0.0001, at + dur);
  const p = c.createStereoPanner(); p.pan.value = clamp(pan, -1, 1);
  o.connect(g); g.connect(p); p.connect(scene.dest);
  o.onended = () => {
    scene.drop(o);
    if (vibO) scene.drop(vibO);
    try {
      o.disconnect(); g.disconnect(); p.disconnect();
      if (vibO) vibO.disconnect();
      if (vibG) vibG.disconnect();
    } catch { /* already disconnected */ }
  };
  o.start(at); o.stop(at + dur + 0.05);
  scene.keep(o);
}

// ---------------------------------------------------------------- the scenes

function rain(scene) {
  const k = scene.k;
  const a = layer(scene, { kind: 'white', type: 'highpass', freq: 900, q: 0.5, gain: 0.15 * k, pan: -0.35 });
  const b = layer(scene, { kind: 'pink', type: 'bandpass', freq: 1500, q: 0.5, gain: 0.22 * k, pan: 0.35 });
  const room = layer(scene, { kind: 'brown', type: 'lowpass', freq: 170, q: 0.8, gain: 0.17 * k, pan: 0 });
  lfo(scene, b.filter.frequency, 0.037, 420);
  lfo(scene, a.gain.gain, 0.021, 0.04 * k);
  lfo(scene, room.gain.gain, 0.013, 0.05 * k);

  const drop = (t, heavy) => {
    const pan = rnd(-0.8, 0.8);
    burst(scene, t, { freq: rnd(1400, 4200), q: heavy ? 2.5 : 9, gain: (heavy ? 0.09 : rnd(0.025, 0.07)) * k,
      dur: heavy ? 0.14 : rnd(0.04, 0.09), pan });
    if (heavy) tone(scene, t + 0.01, { freq: rnd(700, 1500), gain: 0.018 * k, dur: 0.14, pan });
  };
  scene.every(0.22, 1.3, (t) => drop(t, false));
  scene.every(3.5, 9, (t) => drop(t, true));
}

function fireplace(scene) {
  const k = scene.k;
  const bed = layer(scene, { kind: 'brown', type: 'lowpass', freq: 430, q: 0.8, gain: 0.34 * k, pan: -0.1 });
  const air = layer(scene, { kind: 'pink', type: 'bandpass', freq: 1600, q: 0.6, gain: 0.05 * k, pan: 0.3 });
  lfo(scene, bed.filter.frequency, 0.07, 130);
  lfo(scene, air.gain.gain, 0.13, 0.022 * k);
  lfo(scene, bed.gain.gain, 0.043, 0.06 * k);

  scene.every(0.07, 0.5, (t) => {
    burst(scene, t, { type: 'highpass', freq: rnd(900, 3200), q: 1.4, gain: rnd(0.03, 0.16) * k,
      dur: rnd(0.012, 0.045), pan: rnd(-0.7, 0.7) });
  });
  // now and then a real pop with a body under it
  scene.every(2.5, 8, (t) => {
    burst(scene, t, { freq: rnd(700, 1500), q: 1.1, gain: 0.12 * k, dur: 0.09, pan: rnd(-0.5, 0.5) });
    tone(scene, t, { freq: rnd(120, 220), gain: 0.03 * k, dur: 0.18, slide: 0.6 });
  });
  // the fire settling
  scene.every(9, 24, (t) => {
    burst(scene, t, { kind: 'brown', type: 'lowpass', freq: 260, q: 0.7, gain: 0.10 * k, dur: 1.1, sweep: 90 });
  });
}

function ocean(scene) {
  const k = scene.k;
  const a = layer(scene, { kind: 'pink', type: 'lowpass', freq: 700, q: 0.6, gain: 0.30 * k, pan: -0.4 });
  const b = layer(scene, { kind: 'pink', type: 'lowpass', freq: 900, q: 0.6, gain: 0.26 * k, pan: 0.4 });
  const foam = layer(scene, { kind: 'white', type: 'highpass', freq: 2600, q: 0.5, gain: 0.02 * k, pan: 0 });
  lfo(scene, a.filter.frequency, 0.055, 420);
  lfo(scene, a.gain.gain, 0.055, 0.15 * k);
  lfo(scene, b.filter.frequency, 0.041, 480, 1.7);
  lfo(scene, b.gain.gain, 0.041, 0.14 * k, 1.7);
  lfo(scene, foam.gain.gain, 0.055, 0.018 * k);

  // a wave arriving: a long swell with foam on top, then the drag back
  scene.every(6, 13, (t) => {
    burst(scene, t, { kind: 'pink', type: 'lowpass', freq: 900, q: 0.7, gain: 0.10 * k, dur: 2.2, sweep: 380, pan: rnd(-0.4, 0.4) });
    burst(scene, t + 0.7, { type: 'highpass', freq: 2200, q: 0.6, gain: 0.035 * k, dur: 1.6, sweep: 4200, pan: rnd(-0.6, 0.6) });
  });
}

function forest(scene) {
  const k = scene.k;
  const leaves = layer(scene, { kind: 'pink', type: 'bandpass', freq: 1100, q: 0.4, gain: 0.16 * k, pan: -0.25 });
  const air = layer(scene, { kind: 'white', type: 'highpass', freq: 3200, q: 0.5, gain: 0.028 * k, pan: 0.3 });
  lfo(scene, leaves.filter.frequency, 0.09, 320);
  lfo(scene, leaves.gain.gain, 0.05, 0.05 * k);
  lfo(scene, air.gain.gain, 0.031, 0.012 * k);

  const call = (t, far) => {
    const pan = rnd(-0.75, 0.75);
    const base = rnd(2100, 3600);
    const notes = 2 + Math.floor(Math.random() * 4);
    for (let n = 0; n < notes; n++) {
      const at = t + n * rnd(0.05, 0.13);
      const f = base * rnd(0.92, 1.12);
      tone(scene, at, { freq: f, gain: (far ? 0.016 : rnd(0.03, 0.055)) * k, dur: rnd(0.045, 0.11),
        pan, slide: rnd(1.05, 1.35), vibrato: 40 });
    }
  };
  scene.every(1.6, 5.5, (t) => call(t, false));
  scene.every(8, 18, (t) => call(t, true));
}

function cafe(scene) {
  const k = scene.k;
  const c = scene.ctx;

  // Two talkers: noise through two formant bands, gated by a syllabic wobble.
  const voice = (pan, syllabic, drift) => {
    const s = noiseSource(c, 'pink');
    const am = c.createGain(); am.gain.value = 0.55;
    const f1 = c.createBiquadFilter(); f1.type = 'bandpass'; f1.frequency.value = 520; f1.Q.value = 2.6;
    const f2 = c.createBiquadFilter(); f2.type = 'bandpass'; f2.frequency.value = 1650; f2.Q.value = 3.4;
    const g1 = c.createGain(); g1.gain.value = 0.26 * k;
    const g2 = c.createGain(); g2.gain.value = 0.10 * k;
    const p = c.createStereoPanner(); p.pan.value = pan;
    s.connect(am);
    am.connect(f1); f1.connect(g1); g1.connect(p);
    am.connect(f2); f2.connect(g2); g2.connect(p);
    p.connect(scene.dest);
    s.start(c.currentTime, Math.random() * (s.buffer.duration - 0.2));
    scene.keep(s);
    lfo(scene, am.gain, syllabic, 0.3);
    lfo(scene, f1.frequency, drift, 110);
    lfo(scene, f2.frequency, drift * 0.7, 320, 0.9);
    lfo(scene, g1.gain, drift * 0.5, 0.06 * k);
  };
  voice(-0.35, 4.1, 0.27);
  voice(0.4, 3.2, 0.19);

  const room = layer(scene, { kind: 'brown', type: 'lowpass', freq: 300, q: 0.7, gain: 0.10 * k, pan: 0 });
  lfo(scene, room.gain.gain, 0.037, 0.03 * k);

  scene.every(4, 12, (t) => tone(scene, t, { freq: rnd(2300, 3100), gain: 0.012 * k, dur: 0.22, slide: 0.97, pan: rnd(-0.6, 0.6) }));
  scene.every(6, 16, (t) => burst(scene, t, { freq: rnd(1200, 2400), q: 3, gain: 0.02 * k, dur: 0.16, pan: rnd(-0.7, 0.7) }));
}

function night(scene) {
  const k = scene.k;
  const bed = layer(scene, { kind: 'brown', type: 'lowpass', freq: 260, q: 0.7, gain: 0.15 * k, pan: 0 });
  const air = layer(scene, { kind: 'pink', type: 'highpass', freq: 2400, q: 0.5, gain: 0.018 * k, pan: 0.2 });
  lfo(scene, air.gain.gain, 0.047, 0.008 * k);

  const cricket = (t, freq, pan, pulses, rate) => {
    const c = scene.ctx;
    const o = c.createOscillator(); o.type = 'sine'; o.frequency.value = freq;
    const g = c.createGain(); g.gain.setValueAtTime(0.0001, t);
    const p = c.createStereoPanner(); p.pan.value = pan;
    o.connect(g); g.connect(p); p.connect(scene.dest);
    for (let n = 0; n < pulses; n++) {
      const at = t + n / rate;
      g.gain.setValueAtTime(0.0001, at);
      g.gain.exponentialRampToValueAtTime(0.022 * k, at + 0.006);
      g.gain.exponentialRampToValueAtTime(0.0001, at + 0.7 / rate);
    }
    o.onended = () => {
      scene.drop(o);
      try { o.disconnect(); g.disconnect(); p.disconnect(); } catch { /* already disconnected */ }
    };
    o.start(t); o.stop(t + pulses / rate + 0.1);
    scene.keep(o);
  };
  scene.every(0.45, 1.4, (t) => cricket(t, rnd(4200, 4900), rnd(-0.75, 0.75), 3 + Math.floor(Math.random() * 3), rnd(16, 24)));
  scene.every(2.4, 7, (t) => cricket(t, rnd(3200, 3700), rnd(-0.85, 0.85), 4, rnd(12, 18)));
  scene.every(20, 45, (t) => {
    tone(scene, t, { freq: 380, gain: 0.02 * k, dur: 0.5, slide: 0.82, vibrato: 14, pan: rnd(-0.4, 0.4) });
    tone(scene, t + 0.6, { freq: 360, gain: 0.016 * k, dur: 0.6, slide: 0.8, vibrato: 12, pan: rnd(-0.4, 0.4) });
  });
}

function library(scene) {
  const k = scene.k;
  const tone_ = layer(scene, { kind: 'brown', type: 'lowpass', freq: 190, q: 0.7, gain: 0.15 * k, pan: 0 });
  const hiss = layer(scene, { kind: 'pink', type: 'bandpass', freq: 950, q: 0.5, gain: 0.03 * k, pan: 0.15 });
  lfo(scene, hiss.gain.gain, 0.04, 0.011 * k);
  lfo(scene, tone_.gain.gain, 0.017, 0.02 * k);

  // a page turned somewhere in the room
  scene.every(8, 17, (t) => {
    const pan = rnd(-0.6, 0.6);
    for (let n = 0; n < 3; n++) {
      burst(scene, t + n * rnd(0.06, 0.13), { freq: rnd(1400, 2600), q: 1.6, gain: rnd(0.012, 0.024) * k,
        dur: rnd(0.08, 0.16), pan, sweep: rnd(2600, 3800) });
    }
  });
  scene.every(24, 50, (t) => tone(scene, t, { freq: rnd(180, 260), gain: 0.012 * k, dur: 0.7, slide: 0.85, pan: rnd(-0.5, 0.5) }));
}

function pad(notes) {
  return (scene) => {
    const c = scene.ctx;
    const k = scene.k;
    const bus = c.createGain(); bus.gain.value = 0.85;
    const lp = c.createBiquadFilter(); lp.type = 'lowpass'; lp.frequency.value = 1050; lp.Q.value = 0.5;
    bus.connect(lp); lp.connect(scene.dest);
    lfo(scene, lp.frequency, 0.031, 340);
    lfo(scene, lp.frequency, 0.011, 180, 2.3);

    for (const [freq, amp] of notes) {
      for (const detune of [-5, 5]) {
        const o = c.createOscillator();
        o.type = freq < 120 ? 'sine' : 'triangle';
        o.frequency.value = freq;
        o.detune.value = detune + rnd(-1.5, 1.5);
        const g = c.createGain();
        const peak = amp * k * (freq < 120 ? 1.25 : 1);
        g.gain.setValueAtTime(0.0001, c.currentTime);
        g.gain.linearRampToValueAtTime(peak, c.currentTime + rnd(3, 8));
        lfo(scene, g.gain, rnd(0.017, 0.06), peak * 0.3);
        o.connect(g); g.connect(bus);
        o.start(c.currentTime);
        scene.keep(o);
      }
    }
  };
}

const BUILDERS = {
  rain, fireplace, ocean, forest, cafe, night, library,
  'pad-d': pad([[73.42, 0.09], [110.0, 0.06], [174.61, 0.045], [220.0, 0.035]]),
  'pad-a': pad([[55.0, 0.10], [82.41, 0.055], [130.81, 0.045], [220.0, 0.035]]),
  'pad-f': pad([[87.31, 0.09], [130.81, 0.05], [174.61, 0.04], [261.63, 0.03]]),
};

// Output trims, measured from the offline renders so every scene sits at a similar level
// (roughly -22 dBFS RMS at intensity 0.6). Tuned by measurement, not by ear alone.
const TRIM = {
  rain: 0.75, fireplace: 0.5, ocean: 0.62, forest: 1.8, cafe: 1.0, night: 1.0,
  library: 0.72, 'pad-d': 0.55, 'pad-a': 0.55, 'pad-f': 0.55,
};

export function buildScene(ctx, dest, id, { intensity = 0.5 } = {}) {
  const scene = new Scene(ctx, dest, id, intensity);
  const trim = ctx.createGain();
  trim.gain.value = TRIM[id] == null ? 1 : TRIM[id];
  trim.connect(dest);
  scene.dest = trim;
  (BUILDERS[id] || BUILDERS.library)(scene);
  return scene;
}

// ---------------------------------------------------------------- offline render (tests, tuning)

export async function renderScene(id, seconds = 10, sampleRate = 44100) {
  const OAC = window.OfflineAudioContext || window.webkitOfflineAudioContext;
  if (!OAC) throw new Error('This browser has no OfflineAudioContext.');
  const ctx = new OAC(2, Math.ceil(seconds * sampleRate), sampleRate);
  const out = ctx.createGain(); out.gain.value = 1;
  const comp = ctx.createDynamicsCompressor();
  comp.threshold.value = -18; comp.knee.value = 18; comp.ratio.value = 3;
  comp.attack.value = 0.01; comp.release.value = 0.3;
  out.connect(comp); comp.connect(ctx.destination);
  const scene = buildScene(ctx, out, id, { intensity: 0.6 });
  scene.advance(seconds + 0.6);
  return ctx.startRendering();
}

export function bufferToWav(buffer) {
  const ch = Math.min(2, buffer.numberOfChannels);
  const sr = buffer.sampleRate;
  const n = buffer.length;
  const ab = new ArrayBuffer(44 + n * ch * 2);
  const v = new DataView(ab);
  const str = (at, s) => { for (let i = 0; i < s.length; i++) v.setUint8(at + i, s.charCodeAt(i)); };
  str(0, 'RIFF'); v.setUint32(4, 36 + n * ch * 2, true); str(8, 'WAVE');
  str(12, 'fmt '); v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, ch, true);
  v.setUint32(24, sr, true); v.setUint32(28, sr * ch * 2, true); v.setUint16(32, ch * 2, true); v.setUint16(34, 16, true);
  str(36, 'data'); v.setUint32(40, n * ch * 2, true);
  const data = [];
  for (let c = 0; c < ch; c++) data.push(buffer.getChannelData(c));
  let at = 44;
  for (let i = 0; i < n; i++) {
    for (let c = 0; c < ch; c++) {
      const s = clamp(data[c][i], -1, 1);
      v.setInt16(at, s < 0 ? s * 0x8000 : s * 0x7fff, true);
      at += 2;
    }
  }
  return ab;
}

export function rms(buffer) {
  let sum = 0; let count = 0;
  for (let c = 0; c < buffer.numberOfChannels; c++) {
    const d = buffer.getChannelData(c);
    for (let i = 0; i < d.length; i++) { sum += d[i] * d[i]; count++; }
  }
  return Math.sqrt(sum / Math.max(1, count));
}

// ---------------------------------------------------------------- the live engine

const dbToGain = (db) => Math.pow(10, db / 20);

export function createEngine() {
  let ctx = null;
  let master = null;
  let comp = null;
  let analyser = null;
  let buf = null;
  let volumeDb = -24;
  let muted = false;
  let current = null;      // { id, scene, gain }
  let timer = 0;
  let switches = 0;

  function ensure() {
    if (ctx) {
      if (ctx.state === 'suspended') ctx.resume().catch(() => {});
      return ctx;
    }
    const AC = window.AudioContext || window.webkitAudioContext;
    if (!AC) throw new Error('This browser cannot play ambience.');
    ctx = new AC({ latencyHint: 'playback' });
    comp = ctx.createDynamicsCompressor();
    comp.threshold.value = -18; comp.knee.value = 18; comp.ratio.value = 3;
    comp.attack.value = 0.01; comp.release.value = 0.3;
    master = ctx.createGain();
    master.gain.value = muted ? 0.0001 : dbToGain(volumeDb);
    analyser = ctx.createAnalyser();
    analyser.fftSize = 2048;
    analyser.smoothingTimeConstant = 0.3;
    comp.connect(master); master.connect(analyser); analyser.connect(ctx.destination);
    buf = new Float32Array(analyser.fftSize);
    return ctx;
  }

  function tick() {
    if (!current || !ctx) return;
    current.scene.advance(ctx.currentTime + 2.2);
  }

  function run(active) {
    clearInterval(timer);
    timer = 0;
    if (active) { tick(); timer = setInterval(tick, 600); }
  }

  function level() {
    if (!analyser) return 0;
    analyser.getFloatTimeDomainData(buf);
    let sum = 0;
    for (let i = 0; i < buf.length; i++) sum += buf[i] * buf[i];
    return Math.sqrt(sum / buf.length);
  }

  function play(id, { intensity = 0.5, fade = 3 } = {}) {
    const c = ensure();
    const now = c.currentTime;
    if (current && current.id === id) {
      current.gain.gain.setTargetAtTime(1, now, 0.25);
      run(true);
      return current.id;
    }
    const gain = c.createGain();
    gain.gain.setValueAtTime(0.0001, now);
    gain.connect(comp);
    const scene = buildScene(c, gain, id, { intensity });
    scene.advance(now + 1.5);
    gain.gain.linearRampToValueAtTime(1, now + Math.max(0.15, fade));
    const old = current;
    current = { id, scene, gain };
    switches += 1;
    if (old) {
      const g = old.gain.gain;
      if (typeof g.cancelAndHoldAtTime === 'function') g.cancelAndHoldAtTime(now);
      else g.cancelScheduledValues(now);
      g.setValueAtTime(Math.max(0.0001, g.value), now);
      g.linearRampToValueAtTime(0.0001, now + Math.max(0.15, fade));
      old.scene.stop(now + Math.max(0.15, fade));
    }
    run(!muted);
    return id;
  }

  function stop({ fade = 0.8 } = {}) {
    if (!ctx || !current) { run(false); return; }
    const now = ctx.currentTime;
    const old = current;
    current = null;
    const g = old.gain.gain;
    if (typeof g.cancelAndHoldAtTime === 'function') g.cancelAndHoldAtTime(now);
    else g.cancelScheduledValues(now);
    g.setValueAtTime(Math.max(0.0001, g.value), now);
    g.linearRampToValueAtTime(0.0001, now + fade);
    old.scene.stop(now + fade);
    run(false);
  }

  function setVolume(db) {
    volumeDb = clamp(Number(db), -60, 0);
    if (master && ctx) master.gain.setTargetAtTime(muted ? 0.0001 : dbToGain(volumeDb), ctx.currentTime, 0.06);
    return volumeDb;
  }

  // Mute without tearing the scene down: narration paused, the bed waits for it.
  function setMuted(on) {
    muted = !!on;
    if (master && ctx) {
      master.gain.cancelScheduledValues(ctx.currentTime);
      master.gain.setTargetAtTime(muted ? 0.0001 : dbToGain(volumeDb), ctx.currentTime, 0.12);
    }
    run(!muted && !!current);
    return muted;
  }

  return {
    ensure, play, stop, setVolume, setMuted, level,
    get ctx() { return ctx; },
    state: () => ({
      ctxState: ctx ? ctx.state : 'none',
      id: current ? current.id : '',
      running: !!current,
      muted,
      volume: volumeDb,
      level: level(),
      switches,
    }),
  };
}
