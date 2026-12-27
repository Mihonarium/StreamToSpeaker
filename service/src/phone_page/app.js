'use strict';
// The phone page: what /phone/status says, drawn as text and kept current
// in place; taps go to the controls enabled by the phone link.
(function () {
  const key = location.pathname.split('/')[2] || '';
  const words = document.body.dataset;
  const $ = (id) => document.getElementById(id);
  const level = $('level');

  let status = null;
  let lastUpdate = null;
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
  // The row tapped or the offered button pressed last: a row waits only
  // while it is that choice.
  let choice = 0;
  let errorTimer = 0;
  // The speaker whose delay is being typed in, while the field is open.
  let exactFor = null;

  async function call(method, path, body, timeoutMs) {
    const ctrl = new AbortController();
    const t = setTimeout(() => ctrl.abort(), timeoutMs);
    const opts = { method: method, headers: { 'Authorization': 'Bearer ' + key }, signal: ctrl.signal, cache: 'no-store' };
    if (body !== undefined) {
      opts.headers['Content-Type'] = 'application/json';
      opts.body = JSON.stringify(body);
    }
    try {
      const response = await fetch(path, opts);
      const text = await response.text();
      return { status: response.status, ok: response.ok, json: () => JSON.parse(text) };
    } finally {
      clearTimeout(t);
    }
  }

  function setText(el, text) {
    if (el.textContent !== text) el.textContent = text;
  }

  function clock(d) {
    const two = (n) => String(n).padStart(2, '0');
    return two(d.getHours()) + ':' + two(d.getMinutes()) + ':' + two(d.getSeconds());
  }

  // A 401 or 404 means the link was replaced or phone control is off.
  // Either can end (phone control turned on again; this page from before
  // an update, which a reload replaces): the page keeps asking, slowly.
  function isGone(r) {
    return r.status === 401 || r.status === 404;
  }
  const GONE_RETRY_MS = 30000;

  async function poll() {
    if (polling) {
      pollAgain = true;
      return;
    }
    polling = true;
    clearTimeout(timer);
    try {
      const r = await call('GET', '/phone/status', undefined, 5000);
      if (isGone(r)) {
        showGone();
      } else if (r.status === 503) {
        leaveGone();
        failures = 0;
        setOffline(false);
        $('controls').disabled = true;
        $('connecting').hidden = false;
      } else if (!r.ok) {
        throw new Error('status ' + r.status);
      } else {
        const s = await r.json();
        leaveGone();
        failures = 0;
        render(s);
        lastUpdate = new Date();
        setOffline(false);
      }
    } catch (e) {
      failures += 1;
      if (!gone && (!lastUpdate || failures >= 2)) setOffline(true);
    }
    polling = false;
    if (pollAgain) {
      pollAgain = false;
      poll();
    } else if (!document.hidden) {
      timer = gone ? setTimeout(poll, GONE_RETRY_MS) : setTimeout(poll, failures >= 2 ? 3000 : 1000);
    }
  }

  // A tap's request: whether the app did it. When it refused, its words
  // say why. `shown` says whether the page still shows what was tapped:
  // an answer that comes after the page has moved on says nothing on it.
  async function act(path, body, timeoutMs, shown) {
    let done = false;
    try {
      const r = await call('POST', path, body, timeoutMs);
      if (gone) return false;
      if (isGone(r)) {
        showGone();
        return false;
      }
      if (r.ok) {
        done = true;
        if (shown()) hideError();
      } else if (shown()) {
        let text = words.actionFailed;
        if (r.status === 409 || r.status === 500) {
          try {
            const message = (await r.json()).error;
            if (typeof message === 'string' && message.trim()) text = message;
          } catch (e) { /* The reply had no usable explanation. */ }
        }
        showError(text);
      }
    } catch (e) {
      if (gone) return false;
      if (shown()) showError(words.noAnswer);
      failures = Math.max(failures, 1);
    }
    poll();
    return done;
  }

  // The volume on the page is still this output's or speaker's.
  const volumeShown = (place) => status?.place.volume?.owner === place;
  // The delay on the page is still this speaker's, sent this way.
  const delayShown = (body) => status?.delay?.speaker_id === body.speaker && status.delay.connection === body.connection;

  function setOffline(on) {
    document.body.classList.toggle('offline', on);
    $('connecting').hidden = true;
    $('controls').disabled = on;
    $('offline').hidden = !on;
    if (on) setText($('offline-text'), lastUpdate ? words.cantReach.replace('{time}', clock(lastUpdate)) : words.cantReachYet);
  }

  function showGone() {
    gone = true;
    $('connecting').hidden = true;
    clearTimeout(timer);
    closeExact();
    $('app').hidden = true;
    $('offline').hidden = true;
    hideError();
    setText($('gone-text'), words.linkGone);
    $('gone').hidden = false;
  }

  // The link works again: the page as it was, from the next status.
  function leaveGone() {
    if (!gone) return;
    gone = false;
    $('gone').hidden = true;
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

  // What plays now comes first (the place, its volume, its delay or what
  // the app says about it), then the list.
  function render(s) {
    status = s;
    $('app').hidden = false;
    const p = s.place;
    setText($('name'), p.name);
    setText($('output'), p.output ? ' · ' + p.output : '');
    setText($('state'), p.state);
    $('sign').dataset.sign = p.sign;
    renderOffers($('place-offers'), p.offers);
    renderVolume(p);
    renderDelay(s.delay);
    renderMessage(s.message);
    renderPlaces(s.places);
    $('search').hidden = !s.search;
    if (s.search) {
      setText($('search-text'), s.search.text);
      renderOffers($('search-offers'), s.search.offers);
    }
  }

  // The app's buttons at one spot, then the sentence that says where on
  // the PC the rest is done. Built again only when they change, so a
  // button isn't replaced under a finger.
  function renderOffers(box, offers) {
    const shape = JSON.stringify(offers);
    if (box.dataset.shape === shape) return;
    box.dataset.shape = shape;
    box.textContent = '';
    for (const o of offers.buttons) box.append(actButton(o, ''));
    if (offers.on_pc) {
      const p = document.createElement('p');
      p.className = 'on-pc';
      p.textContent = offers.on_pc;
      box.append(p);
    }
  }

  function actButton(o, className) {
    const b = document.createElement('button');
    b.type = 'button';
    if (className) b.className = className;
    b.textContent = o.label;
    if (o.spoken) b.setAttribute('aria-label', o.spoken);
    b.dataset.act = o.act;
    return b;
  }

  function renderVolume(p) {
    const v = p.volume;
    $('volume').hidden = !v;
    if (!v) return;
    const mute = $('mute');
    if (sliderHeldUntil !== Infinity) level.dataset.place = v.owner;
    // The track ends at the highest level that can be chosen (a volume
    // limit).
    level.max = String(v.max);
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

  let displayedPlaces = [];
  let overPlaces = false;
  let pressingPlace = false;

  function renderPlaces(places) {
    if ((overPlaces || pressingPlace) && displayedPlaces.length) {
      const current = new Map(places.map((p) => [p.id, p]));
      places = displayedPlaces.map((p) => current.get(p.id) || { ...p, can_switch: false, current: false });
    }
    displayedPlaces = places;
    const list = $('places');
    const ids = places.map((e) => e.id).join('\n');
    // The rows are made again when the list changes: the keyboard's focus
    // goes with the speaker it was on, by its id, while that row remains.
    let focused;
    if (list.dataset.ids !== ids) {
      const active = document.activeElement;
      if (active && list.contains(active)) focused = active.dataset.id;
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
        const onPc = document.createElement('p');
        onPc.className = 'on-pc';
        li.append(b, onPc);
        list.append(li);
      }
      list.dataset.ids = ids;
    }
    places.forEach((e, i) => {
      const b = list.children[i].firstChild;
      b.dataset.id = e.id;
      // Where on the PC the row's help is.
      const onPc = list.children[i].children[1];
      onPc.hidden = !e.on_pc;
      setText(onPc, e.on_pc || '');
      // This PC's output goes under its name, as in the panel.
      b.classList.toggle('stacked', e.id === 'this-pc');
      setText(b.children[0], e.name);
      const waiting = pendingRow === e.id;
      setText(b.children[1], waiting ? words.waiting : e.state || '');
      b.setAttribute('aria-label', waiting ? e.spoken + '. ' + words.waiting : e.spoken);
      b.disabled = !e.can_switch && !e.current;
      if (e.current) {
        b.setAttribute('aria-current', 'true');
      } else {
        b.removeAttribute('aria-current');
      }
      b.classList.toggle('warn', e.warn);
      b.classList.toggle('busy', e.busy || pendingRow === e.id);
      if (e.id === focused) b.focus({ preventScroll: true });
    });
  }

  function renderDelay(d) {
    const box = $('delay');
    box.hidden = !d;
    if (!d) {
      dropExact();
      return;
    }
    box.dataset.speaker = d.speaker_id;
    box.dataset.connection = d.connection;
    renderWays(d.ways);
    const text = $('delay-text');
    text.hidden = !!d.ways;
    setText(text, d.text);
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
        b.disabled = !c.enabled || step.enabled === false;
      }
    }
    for (const [id, button, prefix] of [
      ['recovery', d.recovery && d.recovery[1], d.recovery && d.recovery[0]],
      ['delay-offer', d.offer, ''],
    ]) {
      const box = $(id);
      box.hidden = !button;
      const shape = JSON.stringify([button, prefix]);
      if (box.dataset.shape !== shape) {
        box.dataset.shape = shape;
        box.textContent = prefix ? prefix + ' ' : '';
        if (button) box.append(actButton(button, id === 'recovery' ? 'link' : ''));
      }
    }
    setText($('delay-line'), d.line || '');
    renderExact(d);
  }

  // What the app says about the place instead of the delay: a note, a
  // question or a line, with its buttons.
  function renderMessage(m) {
    const box = $('message');
    box.hidden = !m;
    if (!m) return;
    const title = $('message-title');
    title.hidden = !m.title;
    setText(title, m.title || '');
    setText($('message-text'), m.text);
    box.classList.toggle('warn', !!m.warn);
    renderOffers($('message-offers'), m.offers);
  }

  function cell(el, column, row) {
    el.style.gridColumn = String(column + 1);
    el.style.gridRow = String(row + 1);
  }

  // The ways to the speaker: the one in use marked, a tap on another
  // switches to it.
  function renderWays(ways) {
    $('ways').hidden = !ways;
    if (!ways) return;
    setText($('ways-label'), ways.label);
    const list = $('way-options');
    const shape = JSON.stringify(ways.options);
    if (list.dataset.shape === shape) return;
    list.dataset.shape = shape;
    list.textContent = '';
    for (const o of ways.options) {
      const b = document.createElement('button');
      b.type = 'button';
      b.className = 'way';
      b.setAttribute('aria-pressed', String(o.chosen));
      b.setAttribute('aria-label', o.spoken);
      const name = document.createElement('span');
      name.className = 'way-name';
      name.textContent = o.name;
      const gives = document.createElement('span');
      gives.className = 'way-gives';
      gives.textContent = o.gives;
      b.append(name, gives);
      if (o.act) {
        b.dataset.act = o.act;
      } else {
        b.disabled = true;
      }
      list.append(b);
      if (o.cancel) list.append(actButton(o.cancel, 'way-cancel'));
    }
  }

  // The delay typed in: a link that opens the field with the delay in
  // use, and the way back to the speaker's own delay.
  function renderExact(d) {
    const e = d.exact;
    $('exact').hidden = !e;
    if (exactFor !== null) {
      // The same speaker, sent another way: what was typed stays, for the
      // delay it has now.
      if (e && exactFor.speaker === d.speaker_id) exactFor.connection = d.connection;
      else dropExact();
    }
    if (!e) return;
    setText($('exact-open'), e.open);
    const def = $('exact-default');
    def.hidden = !e.default;
    if (e.default) {
      setText(def, e.default.label);
      def.dataset.act = e.default.act;
    }
    setText($('exact-label'), e.label);
    setText($('exact-unit'), e.unit);
    setText($('exact-set'), e.set);
    if (exactFor) validateExact(false);
  }

  function openExact() {
    const d = status && status.delay;
    if (!d || !d.exact) return;
    const input = $('exact-ms');
    input.value = String(d.exact.ms);
    exactFor = { speaker: d.speaker_id, connection: d.connection, opened: input.value, dropped: d.exact.dropped };
    $('exact-help').hidden = false;
    validateExact(false);
    $('exact-open').hidden = true;
    $('exact-form').hidden = false;
    input.focus();
    input.select();
  }

  function closeExact() {
    exactFor = null;
    $('exact-help').hidden = true;
    $('exact-form').hidden = true;
    $('exact-open').hidden = false;
  }

  // The sound went elsewhere while a delay was being typed: the field
  // closes, and the page says that what was typed wasn't set. Not when
  // nothing was typed, nor when it was sent already.
  function dropExact() {
    const draft = exactFor;
    closeExact();
    if (draft && !draft.sent && draft.dropped && $('exact-ms').value.trim() !== draft.opened) showError(draft.dropped);
  }

  function typedMs() {
    const text = $('exact-ms').value.trim();
    return /^-?[0-9]+$/.test(text) && Number.isSafeInteger(Number(text)) ? Number(text) : null;
  }

  function validateExact(correct) {
    const e = status && status.delay && status.delay.exact;
    if (!e || !exactFor) return false;
    const value = typedMs();
    const outside = value !== null && (value < e.min_ms || value > e.max_ms);
    if (outside) {
      exactFor.detail = value < e.min_ms ? e.below : e.above;
      if (correct) $('exact-ms').value = String(Math.max(e.min_ms, Math.min(e.max_ms, value)));
    }
    setText($('exact-range'), e.range || '');
    setText($('exact-bound'), exactFor.detail || '');
    $('exact-set').disabled = value === null || (outside && !correct);
    return value !== null && !outside;
  }

  async function setExact() {
    const ms = typedMs();
    if (!validateExact(true)) return;
    // The answer closes the field it was sent from, not one opened since.
    const draft = exactFor;
    const body = { delay_ms: ms, speaker: draft.speaker, connection: draft.connection };
    draft.sent = true;
    const done = await act('/phone/delay', body, 10000, () => delayShown(body));
    draft.sent = false;
    if (done && exactFor === draft) closeExact();
  }

  function sendVolume(change) {
    if (level.dataset.place !== status?.place.volume?.owner) return;
    volumeNext = Object.assign({ place: level.dataset.place }, change);
    if (!volumeSending) sendNextVolume();
  }

  async function sendNextVolume() {
    const body = volumeNext;
    volumeNext = null;
    if (!body) return;
    volumeSending = true;
    await act('/phone/volume', body, 5000, () => volumeShown(body.place));
    volumeSending = false;
    if (volumeNext) sendNextVolume();
  }

  function sliderLevel() {
    const max = Number(level.max || 100);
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

  // A poll may change what a persistent button acts on while a finger is down.
  function onTargetClick(element, targetOf, activate, keyOf = target => target) {
    let pressed;
    element.addEventListener('pointerdown', event => { pressed = targetOf(event); });
    element.addEventListener('pointercancel', () => { pressed = undefined; });
    element.addEventListener('click', event => {
      const current = targetOf(event);
      const target = event.detail ? pressed : current;
      pressed = undefined;
      if (target != null && current != null && keyOf(target) === keyOf(current)) return activate(event, target);
    });
  }

  const muteTarget = () => {
    const v = status?.place.volume;
    return v && { place: v.owner, muted: !v.muted };
  };
  onTargetClick($('mute'), muteTarget, (_, target) => act('/phone/volume', target, 5000, () => volumeShown(target.place)), target => target.place);

  const placesList = $('places');
  placesList.addEventListener('pointerenter', () => { overPlaces = true; });
  placesList.addEventListener('pointerleave', () => {
    overPlaces = false;
    if (!pressingPlace && status) renderPlaces(status.places);
  });
  placesList.addEventListener('pointerdown', () => { pressingPlace = true; });
  for (const event of ['pointerup', 'pointercancel']) {
    window.addEventListener(event, () => {
      if (!pressingPlace) return;
      pressingPlace = false;
      // Allow the resulting click to reach the button that received the press.
      setTimeout(() => { if (!overPlaces && status) renderPlaces(status.places); }, 0);
    });
  }
  $('places').addEventListener('click', (ev) => {
    const b = ev.target.closest('button.row');
    if (!b || b.disabled || b.getAttribute('aria-current') === 'true') return;
    const id = b.dataset.id;
    const mine = ++choice;
    pendingRow = id;
    renderPlaces(status.places);
    // A switch answers once the speaker plays, or once the app has given
    // up on it, which can take more than a minute. By then the person may
    // have chosen something else: the answer is then about nothing the
    // page shows.
    act('/phone/select', { id }, 75000, () => mine === choice).finally(() => {
      if (mine === choice) pendingRow = null;
      if (status) renderPlaces(status.places);
    });
  });

  const delayConnection = () => status?.delay?.connection;
  onTargetClick($('columns'), delayConnection, (ev, connection) => {
    const b = ev.target.closest('button');
    if (!b || b.disabled) return;
    const body = { speaker: status.delay.speaker_id, connection };
    body[b.dataset.change + '_ms'] = Number(b.dataset.ms);
    act('/phone/delay', body, 10000, () => delayShown(body));
  });

  // Every other button is one the app offered by name.
  const offeredAct = ev => ev.target.closest('button[data-act]')?.dataset.act;
  onTargetClick(document, offeredAct, (ev, actId) => {
    if (ev.target.closest('button').disabled) return undefined;
    // A newer choice than a row that waits: that row stops waiting.
    const mine = ++choice;
    if (pendingRow !== null) {
      pendingRow = null;
      if (status) renderPlaces(status.places);
    }
    return act('/phone/act', { act: actId }, 15000, () => mine === choice);
  });

  onTargetClick($('exact-open'), delayConnection, openExact);
  $('exact-close').addEventListener('click', closeExact);
  $('exact-close').setAttribute('aria-label', words.close);
  onTargetClick($('exact-set'), () => exactFor?.connection, setExact);
  $('exact-ms').addEventListener('input', () => {
    if (exactFor) exactFor.detail = '';
    validateExact(false);
  });
  $('exact-ms').addEventListener('blur', () => validateExact(true));
  $('exact-ms').addEventListener('keydown', (ev) => {
    if (ev.key === 'Enter') {
      ev.preventDefault();
      setExact();
    } else if (ev.key === 'Escape') {
      closeExact();
    }
  });

  // A link to this page: it loads the page again, with the script the app
  // serves now.
  $('reload').textContent = words.reload;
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
