// Run with node --test tests/phone_page.cjs from service/.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../src/phone_page/app.js'), 'utf8');
const markup = fs.readFileSync(path.join(__dirname, '../src/phone_page/page.html'), 'utf8');

function phone(postReply) {
  const ids = new Map();
  const scheduled = new Map();
  const requests = [];
  const posts = [];
  let counter = 0;
  function element(id) {
    if (!ids.has(id)) {
      const listeners = {};
      const attributes = new Map();
      let content = '';
      ids.set(id, {
        dataset: {}, style: {}, classList: { toggle() {}, add() {} }, children: [],
        focus() { document.activeElement = this; }, select() {},
        contains(node) { return this === node || this.children.some(child => child.contains(node)); },
        get visible() { return !this.hidden && (!this.parentElement || this.parentElement.visible); },
        get max() { return attributes.get('max') || ''; },
        set max(value) { attributes.set('max', String(value)); },
        get textContent() { return content + this.children.map(child => child.textContent).join(''); },
        get innerText() { return this.hidden ? '' : [content, ...this.children.map(child => child.innerText)].join(' ').trim(); },
        set textContent(value) {
          if (this.children.some(child => child.contains(document.activeElement))) document.body.focus();
          this.children = [];
          content = value ?? '';
        },
        addEventListener(type, f) { listeners[type] = f; },
        fire(type, event = {}) { return listeners[type](event); },
        setAttribute(name, value) { attributes.set(name, value); },
        getAttribute(name) { return attributes.get(name); },
        removeAttribute(name) { attributes.delete(name); },
        append(...children) {
          for (const child of children) child.parentElement = this;
          this.children.push(...children);
        },
        get firstChild() { return this.children[0]; },
      });
    }
    return ids.get(id);
  }
  const document = element('document');
  document.body = element('body');
  document.body.focus();
  // Keep the template's nesting and hidden sections in the text a person sees.
  const stack = [document.body];
  const body = markup.match(/<body[^>]*>([\s\S]*)<\/body>/)[1];
  for (const part of body.match(/<[^>]+>|[^<]+/g)) {
    if (part.startsWith('</')) { stack.pop(); continue; }
    if (!part.startsWith('<')) {
      if (part.trim()) {
        const text = element(Symbol());
        text.textContent = part.trim();
        stack.at(-1).append(text);
      }
      continue;
    }
    const child = element(part.match(/\bid="([^"]+)"/)?.[1] || Symbol());
    child.hidden = /\shidden\b/.test(part);
    if (part.startsWith('<input')) child.max = part.match(/\bmax="([^"]+)"/)?.[1] || '';
    stack.at(-1).append(child);
    if (!part.endsWith('/>') && !/^<(?:input|hr|br|img)\b/.test(part)) stack.push(child);
  }
  Object.assign(document.body.dataset, {
    cantReach: 'Last update {time}', cantReachYet: 'Can’t reach Desktop.',
    noAnswer: 'Desktop didn’t answer.', actionFailed: 'That didn’t work. Try again.', waiting: 'Waiting for Desktop…', reload: 'Reload',
  });
  document.getElementById = element;
  document.createElement = () => element(Symbol());
  function response(status) {
    return { ok: true, status: 200, text: () => Promise.resolve(JSON.stringify(status)) };
  }
  vm.runInNewContext(source, {
    document, window: element('window'), location: { pathname: '/r/test/' }, Date, AbortController,
    setTimeout(fn, ms) { scheduled.set(++counter, { fn, ms }); return counter; },
    clearTimeout(id) { scheduled.delete(id); },
    fetch(url, opts) {
      assert.ok(url.startsWith('/phone/'));
      if (opts.method === 'POST') {
        posts.push(JSON.parse(opts.body));
        return postReply ? postReply() : Promise.resolve(response({}));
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
  async function healthy(owner, places = [], delay = null, { volume, message = null } = {}) {
    requests.shift().resolve(response({
      place: { id: owner, name: owner, volume: { owner, max: 100, level: 50, enabled: true, ...volume }, offers: { buttons: [] } },
      places, delay, message,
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
  async function statusCode(code) {
    requests.shift().resolve({ status: code, ok: false, text: async () => '' });
    await new Promise(setImmediate);
  }
  const shownText = () => document.body.innerText.replace(/\s+/g, ' ').trim();
  return { timer, healthy, stalled, statusCode, element, posts, shownText };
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

test('a held volume control only acts while its output is still displayed', async () => {
  for (const id of ['level', 'mute']) for (const replaced of [false, true]) {
    const p = phone();
    await p.healthy('pc-output:headphones');
    const control = p.element(id);
    control.fire('pointerdown');
    p.timer(1000);
    await p.healthy(replaced ? 'pc-output:HDMI' : 'pc-output:headphones');
    control.fire(id === 'level' ? 'input' : 'click', { detail: 1 });
    assert.deepEqual(p.posts.map(body => body.place), replaced ? [] : ['pc-output:headphones']);
  }
});

test('delay buttons and offered actions reject a release on a replacement', async () => {
  function delay(connection) {
    return { connection, speaker_id: 'Kitchen', columns: [{ question: 'Too early?', enabled: true,
      buttons: [{ label: '50 ms', change: 'add', ms: 50 }] }],
      exact: { ms: 200, min_ms: 0, max_ms: 2000, default: { label: 'Use it', act: connection } } };
  }
  for (const control of ['columns', 'exact-open', 'exact-set', 'exact-default']) {
    for (const replaced of [false, true]) {
      const p = phone();
      await p.healthy('Kitchen', [], delay('first'));
      if (control === 'exact-set') p.element('exact-open').fire('click');
      const element = p.element(control);
      const button = control === 'columns' ? element.children[1] : element;
      const listener = control === 'exact-default' ? p.element('document') : element;
      const event = { detail: 1, target: { closest: () => button } };
      listener.fire('pointerdown', event);
      p.timer(1000);
      await p.healthy('Kitchen', [], delay(replaced ? 'second' : 'first'));
      await listener.fire('click', event);
      if (control === 'exact-open') {
        assert.equal(p.element('exact-form').hidden === false, !replaced);
      } else {
        assert.equal(p.posts.length, replaced ? 0 : 1, control);
      }
    }
  }
});

test('before the first status, a timeout has no last update and a starting PC is reachable', async () => {
  const p = phone();
  await p.stalled();
  assert.equal(p.element('offline-text').textContent, 'Can’t reach Desktop.');
  assert.equal(p.element('controls').disabled, true);
  p.timer(1000);
  await p.statusCode(503);
  assert.equal(p.element('connecting').hidden, false);
  assert.equal(p.element('offline').hidden, true);
  p.timer(1000);
  await p.healthy('Kitchen');
  assert.equal(p.element('connecting').hidden, true);
  assert.equal(p.element('controls').disabled, false);
  for (let i = 0; i < 2; ++i) { p.timer(1000); await p.stalled(); }
  assert.match(p.element('offline-text').textContent, /^Last update \d\d:\d\d:\d\d$/);
});

test('every failed tap gets an explanation', async () => {
  for (const [code, error, expected] of [
    [0, '', 'Desktop didn’t answer.'], [409, '', 'That didn’t work. Try again.'],
    [503, 'acts unavailable', 'That didn’t work. Try again.'], [409, 'That is no longer offered.', 'That is no longer offered.'],
  ]) {
    const p = phone(async () => {
      if (!code) throw Error('connection closed');
      return { status: code, ok: false, text: async () => JSON.stringify({ error }) };
    });
    await p.healthy('Kitchen');
    p.element('mute').fire('click', { detail: 0 });
    await new Promise(setImmediate);
    assert.equal(p.element('error-text').textContent, expected);
    assert.equal(p.element('error').hidden, false);
  }
});

test('a pending output switch names the wait until the PC replies', async () => {
  let finish;
  const p = phone(() => new Promise(resolve => { finish = resolve; }));
  const output = { id: 'pc-output:headphones', name: 'This PC: Headphones', spoken: 'This PC: Headphones', can_switch: true };
  await p.healthy('Kitchen', [output]);
  const list = p.element('places');
  const row = list.firstChild.firstChild;
  list.fire('click', { target: { closest: () => row } });
  assert.equal(p.posts[0].id, output.id);
  assert.equal(row.children[1].textContent, 'Waiting for Desktop…');
  assert.equal(row.getAttribute('aria-label'), 'This PC: Headphones. Waiting for Desktop…');
  finish({ status: 200, ok: true, text: async () => '{}' });
  await new Promise(setImmediate);
  assert.equal(row.children[1].textContent, '');
});

test('a late tap reply after a link is retired keeps the link instructions visible', async () => {
  let finish;
  const p = phone(() => new Promise(resolve => { finish = resolve; }));
  await p.healthy('Kitchen');
  p.element('mute').fire('click', { detail: 0 });
  p.timer(1000);
  await p.statusCode(401);
  finish({ status: 500, ok: false, text: async () => '{"error":"try again"}' });
  await new Promise(setImmediate);
  assert.equal(p.element('gone').hidden, false);
  assert.equal(p.element('error').hidden, true);
});

test('a link that stops working is asked again slowly, works again by itself, and can be reloaded', async () => {
  const p = phone();
  await p.healthy('Kitchen');
  // Phone control turned off on the PC.
  p.timer(1000);
  await p.statusCode(404);
  assert.equal(p.element('gone').hidden, false);
  assert.equal(p.element('app').hidden, true);
  // The page keeps asking, every half minute, not every second.
  assert.throws(() => p.timer(1000));
  p.timer(30000);
  await p.statusCode(401);
  assert.equal(p.element('gone').hidden, false);
  // A page from before an update, or a new link: its link to the page
  // loads it again.
  assert.equal(p.element('reload').textContent, 'Reload');
  // Turned on again: the page comes back by itself.
  p.timer(30000);
  await p.healthy('Den');
  assert.equal(p.element('gone').hidden, true);
  assert.equal(p.element('app').hidden, false);
  assert.equal(p.element('controls').disabled, false);
  p.timer(1000);
});

test('exact delay explains the floor and sends the corrected value only after confirmation', async () => {
  const p = phone();
  const exact = { open: 'Type an exact delay…', label: 'Delay', ms: 200, min_ms: 120, max_ms: 2000,
    range: 'Kitchen’s delay can be from 120 to 2000 ms.',
    below: 'Kitchen can’t play with less delay than 0.12 s.', above: 'The nearest delay Kitchen can use is 2000 ms.' };
  await p.healthy('Kitchen', [], { connection: 'c', speaker_id: 'k', columns: [], exact });
  p.element('exact-open').fire('click');
  const input = p.element('exact-ms');
  assert.equal(input.value, '200');
  assert.equal(p.element('exact-label').textContent, 'Delay');
  assert.equal(p.element('exact-range').textContent, exact.range);
  input.value = '80';
  input.fire('input');
  assert.equal(p.element('exact-set').disabled, true);
  assert.equal(p.element('exact-bound').textContent, exact.below);
  input.fire('keydown', { key: 'Enter', preventDefault() {} });
  assert.equal(input.value, '120');
  assert.equal(p.posts.length, 0);
  await p.element('exact-set').fire('click');
  assert.deepEqual(p.posts[0], { speaker: 'k', connection: 'c', delay_ms: 120 });
});

test('each phone choice shows its connection and announces the same name and delay', async () => {
  const p = phone();
  const choices = [
    ['UPnP', 'about 0.15 s delay'],
    ['AirPlay · Real time', 'about 0.3 s delay'],
    ['AirPlay · Buffered', 'about 2 s delay · cuts out less'],
  ];
  const options = choices.map(([name, gives], i) => ({ name, gives, spoken: name + ' · ' + gives, chosen: i === 1 }));
  await p.healthy('Kitchen', [], { columns: [], ways: { label: 'How this PC sends sound to Kitchen', options } });
  const buttons = p.element('way-options').children;
  assert.deepEqual(buttons.map(b => b.children.map(span => span.textContent)), choices);
  assert.deepEqual(buttons.map(b => b.getAttribute('aria-label')), options.map(o => o.spoken));
  assert.deepEqual(buttons.map(b => b.getAttribute('aria-pressed')), ['false', 'true', 'false']);
});

test('a speaker that became busy before the tap keeps playing', async () => {
  const p = phone();
  const kitchen = { id: 'kitchen', name: 'Kitchen', spoken: 'Kitchen', can_switch: true };
  await p.healthy('pc', [kitchen]);
  const list = p.element('places');
  const row = list.firstChild.firstChild;
  assert.equal(row.disabled, false);
  p.timer(1000);
  await p.healthy('pc', [{ ...kitchen, state: 'Playing something else', can_switch: false }]);
  assert.equal(row.disabled, true);
  list.fire('click', { target: { closest: () => row } });
  assert.deepEqual(p.posts, []);
});

test('cancelling a pending selection leaves the phone showing the successful cancellation', async () => {
  let finishSelection;
  const p = phone(() => p.posts.length === 1
    ? new Promise(resolve => { finishSelection = resolve; })
    : Promise.resolve({ status: 200, ok: true, text: async () => '{"ok":true}' }));
  const office = { id: 'office', name: 'Office', spoken: 'Office', can_switch: true };
  await p.healthy('This PC', [office]);
  const list = p.element('places');
  list.fire('click', { target: { closest: () => list.firstChild.firstChild } });
  p.timer(1000);
  await p.healthy('This PC', [office], null, { message: { text: 'Connecting to Office…',
    offers: { buttons: [{ label: 'Cancel', act: 'cancel-office' }] } } });
  const cancel = p.element('message-offers').firstChild;
  await p.element('document').fire('click', { target: { closest: () => cancel } });
  assert.deepEqual(p.posts, [{ id: 'office' }, { act: 'cancel-office' }]);
  await new Promise(setImmediate);
  await p.healthy('This PC', [office]);
  finishSelection({ status: 500, ok: false, text: async () => '{"error":"superseded by a newer choice"}' });
  await new Promise(setImmediate);
  assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
});

test('the phone shows where the speaker volume stops', async () => {
  const p = phone();
  await p.healthy('Kitchen', [], null, {
    volume: { level: 60, max: 60, number: '60', label: 'Kitchen volume, limited to 60' },
  });
  const slider = p.element('level');
  const visible = p.shownText();
  assert.ok(Number(slider.max) === Number(slider.value) || /(?:limit|max|out of|of|\/)\D*60/i.test(visible),
    `thumb at ${slider.value} of ${slider.max}, visible text: ${visible.trim()}`);
});

function exactDelay(speaker) {
  return { connection: speaker + '-connection', speaker_id: speaker, columns: [],
    exact: { ms: 200, min_ms: 0, max_ms: 2000, open: 'Type an exact delay…', set: 'Set',
      // What the app sends for a draft the page has to drop (`Exact::dropped`).
      dropped: 'The delay typed for ' + speaker + ' wasn’t set.' } };
}

test('a late delay reply leaves the next speaker’s draft open', async () => {
  let finish;
  const p = phone(() => new Promise(resolve => { finish = resolve; }));
  await p.healthy('Kitchen', [], exactDelay('Kitchen'));
  p.element('exact-open').fire('click');
  const input = p.element('exact-ms');
  input.value = '220';
  const submitted = p.element('exact-set').fire('click');
  assert.deepEqual(p.posts, [{ speaker: 'Kitchen', connection: 'Kitchen-connection', delay_ms: 220 }]);
  p.timer(1000);
  await p.healthy('Office', [], exactDelay('Office'));
  p.element('exact-open').fire('click');
  input.value = '245';
  input.fire('input');
  assert.equal(p.element('exact-form').hidden, false);
  finish({ status: 200, ok: true, text: async () => '{"ok":true}' });
  await submitted;
  assert.equal(input.visible, true, 'Kitchen’s reply closed Office’s draft');
  assert.equal(input.value, '245');
});

test('switching away explains what happened to the unfinished exact delay', async () => {
  const p = phone();
  const kitchen = exactDelay('Kitchen');
  await p.healthy('Kitchen', [], kitchen);
  p.element('exact-open').fire('click');
  p.element('exact-ms').value = '240';
  p.element('exact-ms').fire('input');
  p.timer(1000);
  await p.healthy('Kitchen', [], kitchen);
  assert.equal(p.element('exact-form').hidden, false);
  assert.equal(p.element('exact-ms').value, '240');
  p.timer(1000);
  await p.healthy('Speakers');
  const visible = p.shownText();
  assert.ok(p.element('exact-ms').visible || /not (applied|set|saved|changed)|wasn.t (applied|set|saved|changed)|discard|cancel|unsaved/i.test(visible),
    `unfinished 240 ms draft disappeared: ${visible.trim()}`);
  assert.deepEqual(p.posts, []);
});

test('removing another output preserves keyboard focus on the available speaker', async () => {
  const p = phone();
  const output = { id: 'pc-output:headphones', name: 'Headphones', can_switch: true };
  const office = { id: 'office', name: 'Office', can_switch: true };
  await p.healthy('Kitchen', [output, office]);
  const list = p.element('places');
  list.children[1].firstChild.focus();
  p.timer(1000);
  await p.healthy('Kitchen', [office]);
  assert.equal(list.firstChild.firstChild.dataset.id, 'office');
  assert.equal(p.element('document').activeElement.dataset.id, 'office', 'focus left the still-available Office row');
});

// The rule behind the two late-answer cases above, for every kind of tap.
test('an answer that comes after the page has moved on changes nothing on it', async () => {
  const failed = error => ({ status: 500, ok: false, text: async () => JSON.stringify({ error }) });
  const done = { status: 200, ok: true, text: async () => '{"ok":true}' };
  const rows = [
    { id: 'kitchen', name: 'Kitchen', spoken: 'Kitchen', can_switch: true },
    { id: 'den', name: 'Den', spoken: 'Den', can_switch: true },
  ];
  // A row, then another row: the first one's answer is about nothing on the page.
  for (const first of [failed('Kitchen didn’t respond'), done]) {
    const replies = [];
    const p = phone(() => new Promise(resolve => replies.push(resolve)));
    await p.healthy('This PC', rows);
    const list = p.element('places');
    const [kitchen, den] = list.children.map(li => li.firstChild);
    list.fire('click', { target: { closest: () => kitchen } });
    list.fire('click', { target: { closest: () => den } });
    assert.equal(kitchen.children[1].textContent, '', 'Kitchen stopped waiting');
    assert.equal(den.children[1].textContent, 'Waiting for Desktop…');
    if (first.ok) {
      // Den's own answer shows, and Kitchen's late success leaves it there.
      replies[1](failed('Den didn’t respond'));
      await new Promise(setImmediate);
      replies[0](first);
      await new Promise(setImmediate);
      assert.equal(p.element('error').hidden, false);
      assert.equal(p.element('error-text').textContent, 'Den didn’t respond');
    } else {
      replies[0](first);
      await new Promise(setImmediate);
      assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
      assert.equal(den.children[1].textContent, 'Waiting for Desktop…', 'Kitchen’s answer ended Den’s wait');
      replies[1](failed('Den didn’t respond'));
      await new Promise(setImmediate);
      assert.equal(p.element('error-text').textContent, 'Den didn’t respond');
      assert.equal(den.children[1].textContent, '');
    }
  }
  // The volume of a place that is no longer the one on the page.
  {
    let finish;
    const p = phone(() => new Promise(resolve => { finish = resolve; }));
    await p.healthy('Kitchen');
    p.element('mute').fire('click', { detail: 0 });
    p.timer(1000);
    await p.healthy('Den');
    finish(failed('Kitchen didn’t take the volume'));
    await new Promise(setImmediate);
    assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
  }
  // A delay button of a speaker whose delay is no longer the one on the page.
  {
    let finish;
    const p = phone(() => new Promise(resolve => { finish = resolve; }));
    const delay = speaker => ({ connection: speaker + '-connection', speaker_id: speaker, columns: [{ question: 'Too early?',
      enabled: true, buttons: [{ label: '50 ms', change: 'add', ms: 50 }] }] });
    await p.healthy('Kitchen', [], delay('Kitchen'));
    const columns = p.element('columns');
    columns.fire('click', { detail: 0, target: { closest: () => columns.children[1] } });
    assert.deepEqual(p.posts, [{ speaker: 'Kitchen', connection: 'Kitchen-connection', add_ms: 50 }]);
    p.timer(1000);
    await p.healthy('Office', [], delay('Office'));
    finish(failed('Kitchen’s delay can’t change now'));
    await new Promise(setImmediate);
    assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
  }
  // While the tap is still what the page shows, its answer is shown as before.
  {
    const p = phone(async () => failed('Kitchen didn’t respond'));
    await p.healthy('This PC', rows);
    const list = p.element('places');
    list.fire('click', { target: { closest: () => list.firstChild.firstChild } });
    await new Promise(setImmediate);
    assert.equal(p.element('error-text').textContent, 'Kitchen didn’t respond');
    assert.equal(p.element('error').hidden, false);
  }
});

test('a delay being typed stays with its speaker, and the page says when it is dropped', async () => {
  const dropped = 'The delay typed for Kitchen wasn’t set.';
  const typing = async (value) => {
    const p = phone();
    await p.healthy('Kitchen', [], exactDelay('Kitchen'));
    p.element('exact-open').fire('click');
    if (value !== undefined) {
      p.element('exact-ms').value = value;
      p.element('exact-ms').fire('input');
    }
    p.timer(1000);
    return p;
  };
  // The same speaker, sent another way: the draft stays and is set for the delay it has now.
  {
    const p = await typing('240');
    await p.healthy('Kitchen', [], { ...exactDelay('Kitchen'), connection: 'another-way' });
    assert.equal(p.element('exact-form').hidden, false);
    assert.equal(p.element('exact-ms').value, '240');
    assert.equal(p.element('error').hidden, true);
    await p.element('exact-set').fire('click', { detail: 0 });
    assert.deepEqual(p.posts, [{ speaker: 'Kitchen', connection: 'another-way', delay_ms: 240 }]);
  }
  // Another speaker, with a delay of its own, and a place with none: the field closes and the page says so.
  for (const next of [exactDelay('Office'), null, { ...exactDelay('Kitchen'), exact: undefined }]) {
    const p = await typing('240');
    await p.healthy(next ? next.speaker_id : 'Speakers', [], next);
    assert.equal(p.element('exact-form').hidden, true);
    assert.equal(p.element('error').hidden, false);
    assert.equal(p.element('error-text').textContent, dropped);
    assert.deepEqual(p.posts, []);
  }
  // Nothing was typed: nothing was dropped.
  {
    const p = await typing();
    await p.healthy('Speakers');
    assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
  }
  // The person closed the field: nothing is said later.
  {
    const p = await typing('240');
    p.element('exact-close').fire('click');
    await p.healthy('Speakers');
    assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
  }
  // It was sent, and the answer is on its way: it isn't a draft any more.
  {
    const p = phone(() => new Promise(() => {}));
    await p.healthy('Kitchen', [], exactDelay('Kitchen'));
    p.element('exact-open').fire('click');
    p.element('exact-ms').value = '240';
    p.element('exact-set').fire('click', { detail: 0 });
    assert.equal(p.posts.length, 1);
    p.timer(1000);
    await p.healthy('Speakers');
    assert.equal(p.element('error').hidden, true, p.element('error-text').textContent);
  }
});

test('keyboard focus follows the speaker by its id while its row remains', async () => {
  const p = phone();
  const row = id => ({ id, name: id, can_switch: true });
  await p.healthy('Kitchen', [row('a'), row('b'), row('c')]);
  const list = p.element('places');
  const document = p.element('document');
  list.children[2].firstChild.focus();
  // The same list again: the row is the same element, focused as it was.
  const before = document.activeElement;
  p.timer(1000);
  await p.healthy('Kitchen', [row('a'), row('b'), row('c')]);
  assert.equal(document.activeElement, before);
  // Rows added, removed and in another order: the focus is on the same speaker.
  p.timer(1000);
  await p.healthy('Kitchen', [row('d'), row('c'), row('a')]);
  assert.equal(document.activeElement.dataset.id, 'c');
  assert.equal(document.activeElement, list.children[1].firstChild);
  // Its row is gone: the focus isn't given to another speaker.
  p.timer(1000);
  await p.healthy('Kitchen', [row('d'), row('a')]);
  assert.equal(document.activeElement, p.element('body'));
  // A focus outside the list stays where it is.
  p.element('mute').focus();
  p.timer(1000);
  await p.healthy('Kitchen', [row('a')]);
  assert.equal(document.activeElement, p.element('mute'));
});

test('the volume slider’s track ends at the speaker’s limit', async () => {
  const p = phone();
  const slider = p.element('level');
  await p.healthy('Kitchen', [], null, { volume: { level: 30, max: 60, number: '30' } });
  assert.equal(slider.max, '60');
  assert.equal(slider.value, '30');
  // Nothing above the limit is asked for.
  slider.value = '90';
  slider.fire('input');
  assert.deepEqual(p.posts, [{ place: 'Kitchen', level: 60 }]);
  assert.equal(p.element('number').textContent, '60');
  // Without a limit the track is the whole range, as before.
  slider.fire('change');
  p.timer(1000);
  await p.healthy('Den');
  assert.equal(slider.max, '100');
});

test('a row whose help is on the PC says where, under the row', async () => {
  const p = phone();
  await p.healthy('This PC', [
    { id: 'garage', name: 'Garage', state: 'Not found', can_switch: false, on_pc: 'On the PC, choose “Why?”.' },
    { id: 'den', name: 'Den', can_switch: true },
  ]);
  const [garage, den] = p.element('places').children;
  assert.equal(garage.children[1].hidden, false);
  assert.equal(garage.children[1].textContent, 'On the PC, choose “Why?”.');
  assert.match(p.shownText(), /Garage Not found On the PC, choose “Why\?”\./);
  assert.equal(den.children[1].hidden, true);
  assert.equal(den.children[1].textContent, '');
});
