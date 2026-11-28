'use strict';
// The phone page: what /api/status says, drawn as text and kept current
// in place; taps go to the same API that scripts use.
(function () {
  const key = location.pathname.split('/')[2] || '';
  const words = document.body.dataset;
  const $ = (id) => document.getElementById(id);
  const level = $('level');

  let status = null;
  let lastUpdate = new Date();
  let failures = 0;
  let gone = false;
  let timer = 0;
  let polling = false;
  let pollAgain = false;
  // While a finger (or a key) is on the slider, the app's level doesn't
  // move it; until a moment after, so the slider doesn't jump back before
  // the app has the new level.
  let sliderHeldUntil = 0;
  let volumeSending = false;
  let volumeNext = null;
  let pendingRow = null;
  let errorTimer = 0;

  function call(method, path, body, timeoutMs) {
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), timeoutMs);
    const opts = { method: method, headers: { 'Authorization': 'Bearer ' + key }, signal: ctrl.signal, cache: 'no-store' };
    if (body !== undefined) {
      opts.headers['Content-Type'] = 'application/json';
      opts.body = JSON.stringify(body);
    }
    return fetch(path, opts).finally(() => clearTimeout(t));
  }

  function setText(el, text) {
    if (el.textContent !== text) el.textContent = text;
  }

  function clock(d) {
    const two = (n) => String(n).padStart(2, '0');
    return two(d.getHours()) + ':' + two(d.getMinutes()) + ':' + two(d.getSeconds());
  }

  // A 401 or 404 means the link was replaced or phone control is off.
  function isGone(r) {
    return r.status === 401 || r.status === 404;
  }

  async function poll() {
    if (gone) return;
    if (polling) {
      pollAgain = true;
      return;
    }
    polling = true;
    clearTimeout(timer);
    try {
      const r = await call('GET', '/api/status', undefined, 5000);
      if (isGone(r)) {
        showGone();
      } else if (!r.ok) {
        throw new Error('status ' + r.status);
      } else {
        const s = await r.json();
        failures = 0;
        lastUpdate = new Date();
        setOffline(false);
        render(s);
      }
    } catch (e) {
      failures += 1;
      if (failures >= 2) setOffline(true);
    }
    polling = false;
    if (gone) return;
    if (pollAgain) {
      pollAgain = false;
      poll();
    } else if (!document.hidden) {
      timer = setTimeout(poll, failures >= 2 ? 3000 : 1000);
    }
  }

  // A tap's request. When it is refused, the app's words say why.
  async function act(path, body, timeoutMs) {
    try {
      const r = await call('POST', path, body, timeoutMs);
      if (isGone(r)) {
        showGone();
        return;
      }
      if (r.ok) {
        hideError();
      } else {
        let text = '';
        try {
          text = (await r.json()).error || '';
        } catch (e) {
          text = '';
        }
        if (text) showError(text);
      }
    } catch (e) {
      // No answer: the status asked next says whether the PC can be
      // reached, and one more failure is enough to say it can't.
      failures = Math.max(failures, 1);
    }
    poll();
  }

  function setOffline(on) {
    document.body.classList.toggle('offline', on);
    $('controls').disabled = on;
    $('offline').hidden = !on;
    if (on) setText($('offline-text'), words.cantReach.replace('{time}', clock(lastUpdate)));
  }

  function showGone() {
    gone = true;
    clearTimeout(timer);
    $('app').hidden = true;
    $('offline').hidden = true;
    hideError();
    setText($('gone-text'), words.linkGone);
    $('gone').hidden = false;
  }

  function showError(text) {
    setText($('error-text'), text);
    $('error').hidden = false;
    clearTimeout(errorTimer);
    errorTimer = setTimeout(hideError, 12000);
  }

  function hideError() {
    $('error').hidden = true;
    clearTimeout(errorTimer);
  }

  function render(s) {
    status = s;
    $('app').hidden = false;
    const p = s.place;
    setText($('name'), p.name);
    setText($('output'), p.output ? ' · ' + p.output : '');
    setText($('state'), p.state);
    $('sign').dataset.sign = p.sign;
    renderVolume(p);
    renderPlaces(s.places);
    $('search').hidden = !s.search;
    setText($('search'), s.search || '');
    renderDelay(s.delay);
    renderMessage(s.message);
  }

  function renderVolume(p) {
    const v = p.volume;
    $('volume').hidden = !v;
    if (!v) return;
    const mute = $('mute');
    level.dataset.place = p.id;
    level.dataset.max = String(v.max);
    level.disabled = !v.enabled;
    level.setAttribute('aria-label', v.label);
    mute.disabled = !v.enabled;
    mute.setAttribute('aria-label', v.mute_label);
    mute.title = v.mute_label;
    mute.classList.toggle('muted', v.muted);
    if (Date.now() >= sliderHeldUntil) {
      level.value = String(v.level);
      setText($('number'), v.number);
    }
  }

  function renderPlaces(places) {
    const list = $('places');
    const ids = places.map((e) => e.id).join('\n');
    if (list.dataset.ids !== ids) {
      list.textContent = '';
      for (let i = 0; i < places.length; i += 1) {
        const li = document.createElement('li');
        const b = document.createElement('button');
        b.type = 'button';
        b.className = 'row';
        const name = document.createElement('span');
        name.className = 'name';
        const state = document.createElement('span');
        state.className = 'row-state';
        b.append(name, state);
        li.append(b);
        list.append(li);
      }
      list.dataset.ids = ids;
    }
    places.forEach((e, i) => {
      const b = list.children[i].firstChild;
      b.dataset.id = e.id;
      // This PC's output goes under its name, as in the panel.
      b.classList.toggle('stacked', e.id === 'this-pc');
      setText(b.children[0], e.name);
      setText(b.children[1], e.state || '');
      b.setAttribute('aria-label', e.spoken);
      b.disabled = !e.can_switch && !e.current;
      if (e.current) {
        b.setAttribute('aria-current', 'true');
      } else {
        b.removeAttribute('aria-current');
      }
      b.classList.toggle('warn', e.warn);
      b.classList.toggle('busy', e.busy || pendingRow === e.id);
    });
  }

  function renderDelay(d) {
    const box = $('delay');
    box.hidden = !d;
    if (!d) return;
    box.dataset.speaker = d.speaker_id;
    setText($('delay-text'), d.text);
    // One grid: each question over its column, and the buttons of a row
    // share its height, so they stay side by side however words wrap.
    const grid = $('columns');
    const shape = d.columns.map((c) => c.buttons.length).join(',');
    if (grid.dataset.shape !== shape) {
      grid.textContent = '';
      d.columns.forEach((c, i) => {
        const q = document.createElement('p');
        q.className = 'question';
        cell(q, i, 0);
        grid.append(q);
        for (let j = 0; j < c.buttons.length; j += 1) {
          const b = document.createElement('button');
          b.type = 'button';
          cell(b, i, j + 1);
          grid.append(b);
        }
      });
      grid.dataset.shape = shape;
    }
    let k = 0;
    for (const c of d.columns) {
      setText(grid.children[k], c.question);
      k += 1;
      for (const step of c.buttons) {
        const b = grid.children[k];
        k += 1;
        setText(b, step.label);
        b.dataset.change = step.change;
        b.dataset.ms = String(step.ms);
        b.disabled = !c.enabled;
      }
    }
    setText($('delay-line'), d.line || '');
  }

  function cell(el, column, row) {
    el.style.gridColumn = String(column + 1);
    el.style.gridRow = String(row + 1);
  }

  function renderMessage(m) {
    const box = $('message');
    box.hidden = !m;
    if (!m) return;
    const title = $('message-title');
    title.hidden = !m.title;
    setText(title, m.title || '');
    setText($('message-text'), m.text);
    box.classList.toggle('warn', !!m.warn);
  }

  function sendVolume(change) {
    volumeNext = Object.assign({ place: level.dataset.place }, change);
    if (!volumeSending) sendNextVolume();
  }

  async function sendNextVolume() {
    const body = volumeNext;
    volumeNext = null;
    if (!body) return;
    volumeSending = true;
    await act('/api/volume', body, 5000);
    volumeSending = false;
    if (volumeNext) sendNextVolume();
  }

  function sliderLevel() {
    const max = Number(level.dataset.max || 100);
    let n = Number(level.value);
    if (n > max) {
      n = max;
      level.value = String(max);
    }
    setText($('number'), String(n));
    return n;
  }

  level.addEventListener('pointerdown', () => {
    sliderHeldUntil = Infinity;
  });
  level.addEventListener('input', () => {
    sliderHeldUntil = Infinity;
    sendVolume({ level: sliderLevel() });
  });
  level.addEventListener('change', () => {
    sliderHeldUntil = Date.now() + 1500;
    sendVolume({ level: sliderLevel() });
  });
  for (const ev of ['pointerup', 'pointercancel', 'blur']) {
    level.addEventListener(ev, () => {
      if (sliderHeldUntil === Infinity) sliderHeldUntil = Date.now() + 1500;
    });
  }

  $('mute').addEventListener('click', () => {
    if (!status || !status.place.volume) return;
    act('/api/volume', { place: status.place.id, muted: !status.place.volume.muted }, 5000);
  });

  $('places').addEventListener('click', (ev) => {
    const b = ev.target.closest('button.row');
    if (!b || b.disabled || b.getAttribute('aria-current') === 'true') return;
    pendingRow = b.dataset.id;
    b.classList.add('busy');
    // A switch answers once the speaker plays, or once the app has given
    // up on it, which can take more than a minute.
    act('/api/select', { id: b.dataset.id }, 75000).finally(() => {
      pendingRow = null;
    });
  });

  $('columns').addEventListener('click', (ev) => {
    const b = ev.target.closest('button');
    if (!b || b.disabled) return;
    const body = { speaker: $('delay').dataset.speaker };
    body[b.dataset.change + '_ms'] = Number(b.dataset.ms);
    act('/api/delay', body, 10000);
  });

  $('retry').textContent = words.tryAgain;
  $('retry').addEventListener('click', () => {
    failures = 1;
    poll();
  });
  $('error-close').setAttribute('aria-label', words.close);
  $('error-close').addEventListener('click', hideError);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) poll();
  });
  poll();
})();
