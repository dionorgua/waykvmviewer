// Run with: node --test benchmark/test_target.cjs
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { test } = require('node:test');
const vm = require('node:vm');

const script = readFileSync(`${__dirname}/target.html`, 'utf8').match(/<script>([\s\S]*?)<\/script>/)[1];

function target({ raw = true, secure = true, width = 1920, height = 1080, dpr = 1 } = {}) {
  const listeners = new Map();
  const cells = new Map();
  let draws = 0;
  const ctx = {
    getContextAttributes: () => ({ alpha: false, desynchronized: true }),
    fillRect(x, y, w, h) {
      // Reject any drawing outside the compact packet or with nonintegral cells.
      assert.equal(w, h);
      assert.ok(w >= 8 && w <= 16 && Number.isInteger(w));
      assert.ok(x >= 0 && x + w <= canvas.width && y >= 0 && y + h <= canvas.height);
      cells.set(`${x / w},${y / h}`, this.fillStyle);
      draws++;
    },
  };
  const elements = new Map();
  const element = id => {
    if (!elements.has(id)) elements.set(id, {
      style: {}, hidden: false, addEventListener() {}, contains: () => false,
      attributes: {}, setAttribute(name, value) { this.attributes[name] = value; },
    });
    return elements.get(id);
  };
  const canvas = element('bench-canvas');
  canvas.getContext = () => ctx;
  const window = {
    innerWidth: width, innerHeight: height, devicePixelRatio: dpr, isSecureContext: secure,
    addEventListener: (name, fn) => listeners.set(name, fn),
  };
  if (raw) window.onpointerrawupdate = null;
  let animation;
  let now = 0;
  const context = vm.createContext({
    window, document: { getElementById: element, body: { dataset: {} } },
    location: { hash: '' }, history: { replaceState() {} },
    performance: { now: () => now }, console: { info() {} },
    requestAnimationFrame: fn => { animation = fn; },
  });
  vm.runInContext(script, context);
  return {
    canvas, window, elements, listeners,
    draws: () => draws,
    evaluate: code => vm.runInContext(code, context),
    dispatch: (name, event = {}) => listeners.get(name)?.({ preventDefault() {}, ...event }),
    tick: () => animation(100),
    setTime: value => { now = value; },
    packet() {
      // Decode the painted cells, independently of encodePacket's byte buffer.
      const bytes = Buffer.alloc(20);
      for (let row = 0; row < 10; row++) {
        assert.equal(cells.get(`0,${row}`), '#a00000');
        assert.equal(cells.get(`19,${row}`), '#00a000');
        assert.equal(cells.get(`1,${row}`), row % 2 ? '#202020' : '#808080');
        assert.equal(cells.get(`18,${row}`), row % 2 ? '#808080' : '#202020');
        for (let col = 0; col < 16; col++) {
          const bit = row * 16 + col;
          const color = cells.get(`${col + 2},${row}`);
          assert.ok(color === '#202020' || color === '#808080');
          if (color === '#808080') bytes[bit >> 3] |= 0x80 >> (bit & 7);
        }
      }
      assert.ok(bytes[0] < 152);
      // Undo rotation using a bit string, independently of the encoder's bit loop.
      const body = [...bytes.subarray(1)].map(byte => byte.toString(2).padStart(8, '0')).join('');
      const restored = body.slice(bytes[0]) + body.slice(0, bytes[0]);
      for (let index = 0; index < 19; index++) {
        bytes[index + 1] = parseInt(restored.slice(index * 8, index * 8 + 8), 2);
      }
      // Independent polynomial-division check: valid packet has zero CRC residue.
      let crc = 0xffff;
      for (const byte of bytes.subarray(1)) {
        crc ^= byte << 8;
        for (let bit = 0; bit < 8; bit++) crc = ((crc << 1) ^ ((crc & 0x8000) !== 0 ? 0x1021 : 0)) & 0xffff;
      }
      assert.equal(crc, 0);
      return bytes;
    },
  };
}

test('compact device-pixel geometry, resizing and tiny-window recovery', () => {
  for (const dpr of [1, 1.25, 1.5, 2]) {
    const t = target({ dpr });
    assert.equal(t.canvas.width, 320);
    assert.equal(t.canvas.height, 160);
    assert.equal(parseFloat(t.canvas.style.width) * dpr, 320);
    assert.equal(parseFloat(t.canvas.style.left) * dpr, Math.round(1920 * dpr * 0.1));
    assert.equal(t.packet()[1], 0); // No pointer or health monitoring yet.
    t.window.innerWidth = 160 / dpr;
    t.dispatch('resize');
    assert.equal(t.canvas.hidden, true);
    const before = t.draws();
    t.tick();
    assert.equal(t.draws(), before);
    t.window.innerWidth = 640 / dpr;
    t.window.innerHeight = 480 / dpr;
    t.dispatch('resize');
    assert.equal(t.canvas.hidden, false);
    assert.ok(parseFloat(t.canvas.style.top) * dpr + t.canvas.height <= 480 * 0.32);
    t.packet();
  }
});

test('every rotation preserves payload and CRC; cadence follows elapsed time and wraps', () => {
  const t = target();
  t.dispatch('keydown', { code: 'KeyA' });
  t.dispatch('pointerrawupdate', { clientX: 1234, clientY: 567 });
  const baseline = t.packet().subarray(1);
  for (const elapsed of [499, 500, 75999, 76000, 76001,
    ...Array.from({ length: 152 }, (_, shift) => shift * 500)]) {
    t.setTime(elapsed);
    t.evaluate('drawBenchmark()');
    const packet = t.packet();
    assert.equal(packet[0], Math.floor(elapsed / 500) % 152);
    assert.deepEqual(packet.subarray(1), baseline);
  }
});

test('uses one movement stream, counts coalesced samples and paints latest position immediately', () => {
  for (const options of [{}, { raw: false }, { secure: false }]) {
    const t = target(options);
    const source = options.raw === false || options.secure === false ? 'pointermove' : 'pointerrawupdate';
    assert.ok(t.listeners.has(source));
    assert.ok(!t.listeners.has(source === 'pointermove' ? 'pointerrawupdate' : 'pointermove'));
    t.evaluate('moveSeq = 65535');
    t.dispatch(source, { clientX: 0, clientY: 0, getCoalescedEvents: () => [
      { clientX: 100, clientY: 100 }, { clientX: 1920, clientY: 1080 },
    ] });
    const packet = t.packet();
    assert.equal(packet[1], 1);
    assert.equal(packet.readUInt16BE(4), 1); // Two samples, with wrap.
    assert.equal(packet.readUInt16BE(6), 4095);
    assert.equal(packet.readUInt16BE(8), 4095);
    assert.equal(packet.readUInt16BE(2), 0); // No animation callback needed.
    t.dispatch(source, { clientX: -10, clientY: -10 });
    assert.equal(t.packet().readUInt16BE(4), 2);
    assert.equal(t.packet().readUInt16BE(6), 0);
  }
});

test('immediate key/button transitions preserve ring and animation counter semantics', () => {
  const t = target();
  t.dispatch('keydown', { code: 'KeyA' });
  assert.equal(t.packet().readUInt16BE(12), 0x801e);
  t.dispatch('keydown', { code: 'KeyA', repeat: true });
  assert.equal(t.packet().readUInt16BE(10), 1);
  t.dispatch('keyup', { code: 'KeyA' });
  t.dispatch('pointerdown', { button: 0, clientX: 960, clientY: 540 });
  const packet = t.packet();
  assert.equal(packet.readUInt16BE(10), 3);
  assert.equal(packet.readUInt16BE(12), 0x8110);
  assert.equal(packet.readUInt16BE(14), 0x001e);
  assert.equal(packet.readUInt16BE(16), 0x801e);
  assert.equal(packet.readUInt16BE(2), 0);
  t.tick();
  assert.equal(t.packet().readUInt16BE(2), 1);
  t.dispatch('pointerup', { button: 0, clientX: 960, clientY: 540 });
  assert.equal(t.packet().readUInt16BE(12), 0x0110);
});

test('counter mode hides benchmark elements and does not paint packet until switched back', () => {
  const t = target();
  t.dispatch('keydown', { code: 'F2' });
  assert.equal(t.elements.get('benchmark-view').hidden, true);
  assert.equal(t.elements.get('counter-view').hidden, false);
  const before = t.draws();
  t.tick();
  t.dispatch('pointerrawupdate', { clientX: 100, clientY: 100 });
  assert.equal(t.draws(), before);
  t.dispatch('keydown', { code: 'F2' });
  assert.equal(t.elements.get('benchmark-view').hidden, false);
  assert.equal(t.elements.get('counter-view').hidden, true);
  assert.ok(t.draws() > before);
  t.packet();
});

test('progress digits reserve both edges and update only the separate bar', () => {
  const t = target();
  const fill = t.elements.get('progress-fill');
  const track = t.elements.get('progress-track');
  const before = t.packet();
  const draws = t.draws();
  for (const prefix of ['Digit', 'Numpad']) {
    for (let step = 0; step <= 9; step++) {
      const code = `${prefix}${step}`;
      t.dispatch('keydown', { code });
      // Initial zero is supplied by CSS and markup; later zeros reset the bar.
      assert.equal(parseFloat(fill.style.width ?? '0'), step * 100 / 9);
      if (step > 0) assert.equal(track.attributes['aria-valuenow'], String(step));
      assert.equal(fill.style.backgroundColor ?? '#43a5ff', step === 9 ? '#45d483' : '#43a5ff');
      t.dispatch('keyup', { code });
      assert.deepEqual(t.packet(), before);
    }
  }
  t.dispatch('keydown', { code: 'Digit3', repeat: true });
  t.dispatch('keyup', { code: 'Digit3' });
  assert.equal(fill.style.width, '100%');
  assert.equal(t.draws(), draws);
  t.tick();
  assert.equal(t.packet().readUInt16BE(10), 0);
  t.dispatch('keydown', { code: 'F2' });
  t.dispatch('keydown', { code: 'Digit0' });
  assert.equal(fill.style.width, '100%'); // Counter mode ignores progress controls.
});
