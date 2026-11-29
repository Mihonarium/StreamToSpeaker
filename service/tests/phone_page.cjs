// Run with node --test tests/phone_page.cjs from service/.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../src/phone_page/app.js'), 'utf8');

function phone() {
  const ids = new Map();
  const scheduled = new Map();
  const requests = [];
  const posts = [];
  let counter = 0;
  function element(id) {
    if (!ids.has(id)) {
      const listeners = {};
      ids.set(id, {
        dataset: {}, classList: { toggle() {}, add() {} }, children: [],
        addEventListener(type, f) { listeners[type] = f; },
        fire(type, event = {}) { return listeners[type](event); },
        setAttribute() {}, append() {}, removeAttribute() {},
      });
    }
    return ids.get(id);
  }
  const document = element('document');
  document.body = element('body');
  document.body.dataset.cantReach = 'Last update {time}';
  document.getElementById = element;
  function response(status) {
    return { ok: true, status: 200, text: () => Promise.resolve(JSON.stringify(status)) };
  }
  vm.runInNewContext(source, {
    document, location: { pathname: '/r/test/' }, Date, AbortController,
    setTimeout(fn, ms) { scheduled.set(++counter, { fn, ms }); return counter; },
    clearTimeout(id) { scheduled.delete(id); },
    fetch(_, opts) {
      if (opts.method === 'POST') {
        posts.push(JSON.parse(opts.body));
        return Promise.resolve(response({}));
      }
      return new Promise(resolve => requests.push({ resolve, signal: opts.signal }));
    },
  });
  function timer(ms) {
    const entry = [...scheduled].find(([, task]) => task.ms === ms);
    assert.ok(entry, 'expected timer ' + ms);
    scheduled.delete(entry[0]);
    entry[1].fn();
  }
  async function healthy(owner) {
    requests.shift().resolve(response({
      place: { id: owner, volume: { owner, max: 100, level: 50, enabled: true }, offers: { buttons: [] } },
      places: [], delay: null, message: null,
    }));
    await new Promise(setImmediate);
  }
  async function stalled() {
    const { resolve, signal } = requests.shift();
    resolve({ status: 200, ok: true, text: () => new Promise((_, reject) => {
      signal.addEventListener('abort', () => reject(new Error('body deadline')));
    }) });
    await new Promise(setImmediate);
    timer(5000);
    await new Promise(setImmediate);
  }
  return { timer, healthy, stalled, element, posts };
}

test('partial status bodies time out and the next healthy poll restores controls', async () => {
  const p = phone();
  await p.healthy('Kitchen');
  for (let i = 0; i < 2; ++i) { p.timer(1000); await p.stalled(); }
  assert.equal(p.element('controls').disabled, true);
  p.timer(3000);
  await p.healthy('Den');
  assert.equal(p.element('controls').disabled, false);
  assert.equal(p.element('level').dataset.place, 'Den');
});

test('a poll during a held slider or mute press preserves its original owner', async () => {
  for (const id of ['level', 'mute']) {
    const p = phone();
    await p.healthy('pc-output:headphones');
    const control = p.element(id);
    control.fire('pointerdown');
    p.timer(1000);
    await p.healthy('pc-output:HDMI');
    control.fire(id === 'level' ? 'input' : 'click', { detail: 1 });
    assert.equal(p.posts[0].place, 'pc-output:headphones');
  }
});
