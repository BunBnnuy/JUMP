(function () {
  'use strict';
  const raw = globalThis.__jump_host_call;
  delete globalThis.__jump_host_call;
  if (typeof raw !== 'function') throw new Error('JUMP host bridge missing');

  function call(method, args) {
    const res = JSON.parse(raw(method, JSON.stringify(args === undefined ? null : args)));
    if (!res.ok) {
      const err = new Error(res.error || 'host call failed');
      err.code = res.code || 'host_error';
      err.structured = { code: err.code, message: err.message, operation: method };
      throw err;
    }
    return res.value;
  }
  function opt(o) { return (o && typeof o === 'object' && !Array.isArray(o)) ? o : {}; }
  function pt(p) {
    if (Array.isArray(p)) return { x: Number(p[0]), y: Number(p[1]) };
    if (p && typeof p === 'object') return { x: Number(p.x), y: Number(p.y) };
    throw new Error('point must be [x, y] or {x, y}');
  }
  function sel(target) {
    if (typeof target === 'number') return { id: target };
    if (typeof target === 'string') return { any: target };
    if (target && typeof target === 'object') return target;
    throw new Error('window target must be an id (number), a string, or {id, app, title, any}');
  }
  function str(v) { return v === undefined || v === null ? '' : String(v); }
  function delayMs(v, dflt) {
    const n = (v === undefined || v === null) ? dflt : Number(v);
    return (isFinite(n) && n >= 0) ? n : dflt;
  }
  function reTest(v, re) { re.lastIndex = 0; return re.test(String(v === undefined || v === null ? '' : v)); }
  function hasRegexSelector(t) {
    if (t instanceof RegExp) return true;
    if (!t || typeof t !== 'object') return false;
    return ['any', 'app', 'title'].some(function (k) { return t[k] instanceof RegExp; });
  }
  function windowMatches(w, filter) {
    if (filter === undefined || filter === null) return true;
    if (typeof filter === 'number') return w.id === filter;
    if (typeof filter === 'string') {
      const q = filter.toLowerCase();
      return String(w.title || '').toLowerCase().indexOf(q) !== -1 || String(w.app || '').toLowerCase().indexOf(q) !== -1;
    }
    if (filter instanceof RegExp) return reTest(w.title, filter) || reTest(w.app, filter);
    const o = opt(filter);
    if (o.id !== undefined && o.id !== null && w.id !== o.id) return false;
    const keys = ['app', 'title'];
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      const q = o[k];
      if (q === undefined || q === null || q === '') continue;
      const ok = (q instanceof RegExp) ? reTest(w[k], q)
        : String(w[k] || '').toLowerCase().includes(String(q).toLowerCase());
      if (!ok) return false;
    }
    const any = o.any;
    if (any !== undefined && any !== null && any !== '') {
      const ok = (any instanceof RegExp) ? (reTest(w.title, any) || reTest(w.app, any))
        : (String(w.title || '').toLowerCase().includes(String(any).toLowerCase())
           || String(w.app || '').toLowerCase().includes(String(any).toLowerCase()));
      if (!ok) return false;
    }
    return true;
  }
  async function windowsFiltered(filter) {
    if (filter === undefined || filter === null) return call('windows', {});
    if (typeof filter === 'string') return call('windows', { any: filter });
    if (filter instanceof RegExp) {
      const all = await call('windows', {});
      return all.filter(function (w) { return windowMatches(w, filter); });
    }
    const o = opt(filter);
    if (!hasRegexSelector(o)) return call('windows', o);
    const all = await call('windows', {});
    return all.filter(function (w) { return windowMatches(w, o); });
  }
  async function resolveWindowRef(w) {
    if (w === undefined || w === null) return w;
    if (typeof w === 'number') return { id: w };
    if (typeof w === 'string') return { any: w };
    if (w instanceof RegExp) {
      const ws = await windowsFiltered(w);
      if (!ws.length) throw new Error('window not found for ' + String(w));
      return { id: ws[0].id };
    }
    if (typeof w === 'object' && hasRegexSelector(w)) {
      const ws = await windowsFiltered(w);
      if (!ws.length) throw new Error('window not found for selector');
      return { id: ws[0].id };
    }
    return w;
  }

  function fmtArg(a) {
    if (typeof a === 'string') return a;
    if (a instanceof Error) return a.stack || a.message || String(a);
    if (a === undefined) return 'undefined';
    try {
      const s = JSON.stringify(a);
      return s === undefined ? String(a) : s;
    } catch (e) { return String(a); }
  }
  function log(level, args) {
    let msg = args.map(fmtArg).join(' ');
    if (msg.length > 2000) msg = msg.slice(0, 2000) + '...(truncated)';
    try { call('log', { level: level, message: msg }); } catch (e) {}
  }
  globalThis.console = {
    log: function () { log('log', Array.prototype.slice.call(arguments)); },
    info: function () { log('info', Array.prototype.slice.call(arguments)); },
    warn: function () { log('warn', Array.prototype.slice.call(arguments)); },
    error: function () { log('error', Array.prototype.slice.call(arguments)); },
    debug: function () { log('debug', Array.prototype.slice.call(arguments)); }
  };

  globalThis.__jump_format_result = function (v) {
    if (v === undefined) return JSON.stringify({ text: '', isString: true });
    if (v === null) return JSON.stringify({ text: 'null', isString: false });
    if (typeof v === 'string') return JSON.stringify({ text: v, isString: true });
    try {
      const s = JSON.stringify(v);
      if (s !== undefined) return JSON.stringify({ text: s, isString: false });
    } catch (e) {}
    return JSON.stringify({ text: String(v), isString: false });
  };

  function sleep(ms) { return call('wait', { ms: Number(ms) }); }

  // ---------------------------------------------------------------------
  // UIA helpers
  // ---------------------------------------------------------------------
  const UIA_FILTER_KEYS = ['role', 'name', 'value', 'equals', 'contains', 'enabled', 'focused', 'interactiveOnly', 'includeText', 'maxElements'];

  function pickFilter(o) {
    const f = {};
    for (let i = 0; i < UIA_FILTER_KEYS.length; i++) {
      const k = UIA_FILTER_KEYS[i];
      if (o[k] !== undefined && o[k] !== null) f[k] = o[k];
    }
    return f;
  }

  // UIA query (single pass). Supports RegExp in `name`/`value` by filtering in JS.
  async function uiaQueryInternal(o) {
    const winRef = o.window;
    const filter = pickFilter(o);
    const nameRe = (o.name instanceof RegExp) ? o.name : null;
    const valueRe = (o.value instanceof RegExp) ? o.value : null;
    if (nameRe) delete filter.name;
    if (valueRe) delete filter.value;
    if ((nameRe || valueRe) && filter.maxElements === undefined) filter.maxElements = 300;
    let w = null;
    if (winRef !== undefined && winRef !== null) w = await resolveWindowRef(winRef);
    const res = await call('uia.query', { window: w, opts: filter });
    let els = res.elements || [];
    if (nameRe) els = els.filter(function (e) { return reTest(e.name, nameRe); });
    if (valueRe) els = els.filter(function (e) { return reTest((e.value === undefined || e.value === null) ? '' : e.value, valueRe); });
    return { window: res.window, elements: els, count: els.length, total: res.count, elapsedMs: res.elapsedMs };
  }

  // Polling for a UIA condition: `predicate(els)` returns the matching element (or null).
  async function pollUia(winRef, filter, predicate, timeoutMs, pollMs) {
    const start = Date.now();
    for (;;) {
      let w = null;
      let ready = (winRef === undefined || winRef === null);
      try {
        if (!ready) {
          if (hasRegexSelector(winRef)) {
            const ws = await windowsFiltered(winRef);
            if (ws.length) { w = { id: ws[0].id }; ready = true; }
          } else {
            w = await resolveWindowRef(winRef);
            ready = true;
          }
        }
      } catch (e) { ready = false; }
      if (ready) {
        let res = null;
        try {
          const q = Object.assign({}, filter);
          q.maxElements = Math.max(Number(q.maxElements) || 0, 300);
          res = await call('uia.query', { window: w, opts: q });
        } catch (e) { res = null; }
        if (res) {
          let els = res.elements || [];
          const nameRe = (filter && filter.name instanceof RegExp) ? filter.name : null;
          if (nameRe) els = els.filter(function (e) { return reTest(e.name, nameRe); });
          const hit = els.find(predicate);
          if (hit) return { found: hit, window: res.window, elapsedMs: Date.now() - start };
        }
      }
      const elapsed = Date.now() - start;
      if (elapsed >= timeoutMs) return { found: null, window: null, elapsedMs: elapsed };
      await sleep(Math.max(1, Math.min(pollMs, timeoutMs - elapsed)));
    }
  }

  const jump = {
    // Capture: attaches the image to the result (attach:true by default) and returns metadata.
    // window: id | "text" | /regex/ | {id,app,title,any} → captures only that window (region relative to it).
    screenshot: async function (opts) {
      const o = Object.assign({}, opt(opts));
      if (o.window !== undefined && o.window !== null) o.window = await resolveWindowRef(o.window);
      return call('screenshot', o);
    },

    // Mouse: x,y in pixels of the last attached screenshot; pass {screen:true} for physical pixels.
    move: async function (x, y, opts) {
      return call('move', { x: Number(x), y: Number(y), opts: opt(opts) });
    },
    click: async function (x, y, opts) {
      return call('click', { x: Number(x), y: Number(y), opts: opt(opts) });
    },
    drag: async function (from, to, opts) {
      return call('drag', { from: pt(from), to: pt(to), opts: opt(opts) });
    },
    scroll: async function (x, y, dy, dx, opts) {
      if (x && typeof x === 'object' && !Array.isArray(x)) {
        const o = x;
        return call('scroll', {
          x: (o.x === undefined || o.x === null) ? null : Number(o.x),
          y: (o.y === undefined || o.y === null) ? null : Number(o.y),
          dy: Number(o.dy || 0), dx: Number(o.dx || 0), screen: !!o.screen
        });
      }
      if (dx && typeof dx === 'object') { opts = dx; dx = 0; }
      return call('scroll', {
        x: (x === undefined || x === null) ? null : Number(x),
        y: (y === undefined || y === null) ? null : Number(y),
        dy: Number(dy || 0), dx: Number(dx || 0), screen: !!(opts && opts.screen)
      });
    },

    // Keyboard.
    press: async function (combo, opts) {
      return call('press', { combo: str(combo), opts: opt(opts) });
    },
    keyDown: async function (key) { return call('keyDown', { key: str(key) }); },
    keyUp: async function (key) { return call('keyUp', { key: str(key) }); },
    type: async function (text, opts) {
      return call('type', { text: str(text), opts: opt(opts) });
    },

    // Windows and apps. windows("text" | /regex/ | {app,title,any,id}) — text fields accept regex.
    windows: async function (filter) { return windowsFiltered(filter); },
    focus: async function (target) {
      const r = await resolveWindowRef(target);
      return call('focus', { target: r });
    },
    // launch(app, {args?, cwd?, waitForWindow?, timeoutMs?, pollMs?}):
    // if waitForWindow is passed, waits for that window after launching and returns {found, window, waitedMs}.
    launch: async function (app, opts) {
      const o = Object.assign({}, opt(opts));
      const waitSel = o.waitForWindow;
      const waitTimeout = delayMs(o.timeoutMs, 20000);
      const waitPoll = o.pollMs;
      delete o.waitForWindow; delete o.timeoutMs; delete o.pollMs;
      const res = await call('launch', { app: str(app), opts: o });
      if (waitSel !== undefined && waitSel !== null) {
        const w = await jump.waitForWindow(waitSel, { timeoutMs: waitTimeout, pollMs: waitPoll });
        res.found = !!w.found;
        res.window = w.found;
        res.waitedMs = w.elapsedMs;
      }
      return res;
    },
    waitForWindow: async function (target, opts) {
      const o = opt(opts);
      if (!hasRegexSelector(target)) return call('waitForWindow', { selector: sel(target), opts: o });
      const timeout = delayMs(o.timeoutMs, 8000);
      const poll = Math.max(15, delayMs(o.pollMs, 60));
      const start = Date.now();
      for (;;) {
        const ws = await windowsFiltered(target);
        if (ws.length) return { found: ws[0], elapsedMs: Date.now() - start };
        const elapsed = Date.now() - start;
        if (elapsed >= timeout) return { found: null, elapsedMs: elapsed };
        await sleep(Math.max(1, Math.min(poll, timeout - elapsed)));
      }
    },
    // Waits for ALL windows matching the selector at the start to have closed.
    waitForWindowClosed: async function (target, opts) {
      const o = opt(opts);
      const timeout = delayMs(o.timeoutMs, 8000);
      const poll = Math.max(15, delayMs(o.pollMs, 60));
      let ws;
      try { ws = await windowsFiltered(target); } catch (e) { ws = []; }
      if (!ws.length) return { closed: true, elapsedMs: 0, id: null, title: null };
      const id = ws[0].id;
      const title = ws[0].title;
      const start = Date.now();
      for (;;) {
        const elapsed = Date.now() - start;
        if (elapsed >= timeout) return { closed: false, elapsedMs: elapsed, id: id, title: title };
        await sleep(Math.max(1, Math.min(poll, timeout - elapsed)));
        ws = await windowsFiltered(target);
        if (!ws.some(function (w) { return w.id === id; })) {
          return { closed: true, elapsedMs: Date.now() - start, id: id, title: title };
        }
      }
    },
    // Waits for the window matching the selector to be the foreground window.
    waitForFocus: async function (target, opts) {
      const o = opt(opts);
      const timeout = delayMs(o.timeoutMs, 5000);
      const poll = Math.max(15, delayMs(o.pollMs, 60));
      const start = Date.now();
      for (;;) {
        let fg = null;
        try {
          const st = await call('state', {});
          fg = st.foreground;
        } catch (e) { fg = null; }
        const ok = fg && (target === undefined || target === null || windowMatches(fg, target));
        if (ok) return { focused: fg, elapsedMs: Date.now() - start };
        const elapsed = Date.now() - start;
        if (elapsed >= timeout) return { focused: null, elapsedMs: elapsed };
        await sleep(Math.max(1, Math.min(poll, timeout - elapsed)));
      }
    },

    // --- Conditional waits on UIA (no screenshots) ---
    // waitForElement(target, opts?) — target: {window?, role?, name?, value?, equals?, contains?,
    //   enabled?, focused?, interactiveOnly?, includeText?, timeoutMs?, pollMs?} or a window selector.
    // name/value accept a string (substring / value) or RegExp. Returns {found, window, elapsedMs}.
    waitForElement: async function (target, opts) {
      const o = Object.assign({}, opt(opts));
      if (typeof target === 'number' || typeof target === 'string' || target instanceof RegExp) o.window = target;
      else Object.assign(o, opt(target));
      const timeoutMs = delayMs(o.timeoutMs, 8000);
      const pollMs = Math.max(15, delayMs(o.pollMs, 60));
      const filter = pickFilter(o);
      const nameRe = (o.name instanceof RegExp) ? o.name : null;
      const valueRe = (o.value instanceof RegExp) ? o.value : null;
      if (nameRe) delete filter.name;
      if (valueRe) delete filter.value;
      const pred = (nameRe || valueRe) ? function (e) {
        if (nameRe && !reTest(e.name, nameRe)) return false;
        if (valueRe && !reTest((e.value === undefined || e.value === null) ? '' : e.value, valueRe)) return false;
        return true;
      } : function () { return true; };
      return pollUia(o.window, filter, pred, timeoutMs, pollMs);
    },
    // waitForValue(target, value, opts?) or waitForValue({window?, role?, name?, equals?|contains?|value?, ...}):
    // waits for the located field to have the specified value (exact string, RegExp, or contains:true).
    waitForValue: async function (target, value, opts) {
      const o = Object.assign({}, opt(opts));
      if (typeof target === 'number' || typeof target === 'string' || target instanceof RegExp) o.window = target;
      else Object.assign(o, opt(target));
      let mode = 'equals';
      if (value === undefined) {
        if (o.value instanceof RegExp) { value = o.value; mode = 'regex'; }
        else if (o.value !== undefined) { value = o.value; mode = 'equals'; }
        else if (o.equals !== undefined) { value = o.equals; mode = 'equals'; }
        else if (o.contains !== undefined) { value = o.contains; mode = 'contains'; }
        else throw new Error('waitForValue: missing value (pass waitForValue(target, value) or {equals|contains|value})');
      } else if (o.contains === true) {
        mode = 'contains';
      }
      if (value instanceof RegExp) mode = 'regex';
      if (value === undefined || value === null) throw new Error('waitForValue: missing value');
      const timeoutMs = delayMs(o.timeoutMs, 8000);
      const pollMs = Math.max(15, delayMs(o.pollMs, 60));
      const filter = {};
      ['role', 'name', 'enabled', 'focused', 'interactiveOnly', 'includeText', 'maxElements'].forEach(function (k) {
        if (o[k] !== undefined && o[k] !== null) filter[k] = o[k];
      });
      const nameRe = (filter.name instanceof RegExp) ? filter.name : null;
      if (nameRe) delete filter.name;
      const pred = function (e) {
        const v = (e.value === undefined || e.value === null) ? '' : String(e.value);
        if (mode === 'regex') return reTest(v, value);
        if (mode === 'contains') return v.toLowerCase().indexOf(String(value).toLowerCase()) !== -1;
        return v === String(value);
      };
      return pollUia(o.window, filter, pred, timeoutMs, pollMs);
    },

    // mark saves a screen sample; waitForChange({since: mark.id}) compares against it
    // (detects immediate or delayed changes). observe(action, opts) does mark + action + wait.
    mark: async function (opts) { return call('mark', opt(opts)); },
    waitForChange: async function (opts) { return call('waitForChange', opt(opts)); },
    observe: async function (action, opts) {
      const o = opt(opts);
      const m = await call('mark', o);
      await action();
      return call('waitForChange', Object.assign({}, o, { since: m.id }));
    },
    // actAndVerify(action, opts): runs action (async fn) and verifies the observable effect.
    // expect: "change" (default; visual change in region/window/monitor), "element" (UIA element appears),
    //   "value" (UIA field with equals/contains/value), "window" (window from target/window appears),
    //   "windowClosed" (the window closes), "focus" (it becomes foreground).
    // opts: window?, region?, monitor?, role?, name?, equals?, contains?, value?, target?, timeoutMs?,
    //   pollMs?, intervalMs?, threshold?, pixelDelta?, retries? (retries action if not verified),
    //   retryDelayMs?. Returns {verified, expect, elapsedMs, attempts, action, detail}.
    actAndVerify: async function (action, opts) {
      if (typeof action !== 'function') throw new Error('actAndVerify(action, opts): action must be a function');
      const o = opt(opts);
      const expect = o.expect || 'change';
      const timeoutMs = delayMs(o.timeoutMs, 4000);
      const pollMs = Math.max(15, delayMs(o.pollMs, 60));
      const retries = Math.max(0, Math.min(5, Math.floor(delayMs(o.retries, 0))));
      const retryDelayMs = delayMs(o.retryDelayMs, 200);
      let targetId = null;
      if (expect === 'windowClosed') {
        const ws = await windowsFiltered(o.target !== undefined ? o.target : o.window);
        if (!ws.length) {
          return { verified: true, expect: expect, elapsedMs: 0, attempts: 0, action: null, detail: { closed: true, elapsedMs: 0 } };
        }
        targetId = ws[0].id;
      }
      let last = null;
      for (let attempt = 1; attempt <= retries + 1; attempt++) {
        const t0 = Date.now();
        let mark = null;
        if (expect === 'change') {
          const mo = {};
          if (o.monitor !== undefined) mo.monitor = o.monitor;
          if (o.region !== undefined) mo.region = o.region;
          else if (o.window !== undefined && o.window !== null) {
            const ws = await windowsFiltered(o.window);
            if (ws.length) mo.region = ws[0].rect;
          }
          if (o.threshold !== undefined) mo.threshold = o.threshold;
          if (o.pixelDelta !== undefined) mo.pixelDelta = o.pixelDelta;
          mark = await call('mark', mo);
        }
        const actionResult = await action();
        const remaining = function () { return Math.max(1, timeoutMs - (Date.now() - t0)); };
        let verified = false;
        let detail = null;
        if (expect === 'change') {
          const wopts = { since: mark.id, timeoutMs: remaining(), intervalMs: delayMs(o.intervalMs, 50) };
          if (o.threshold !== undefined) wopts.threshold = o.threshold;
          if (o.pixelDelta !== undefined) wopts.pixelDelta = o.pixelDelta;
          if (o.monitor !== undefined) wopts.monitor = o.monitor;
          if (o.region !== undefined) wopts.region = o.region;
          detail = await call('waitForChange', wopts);
          verified = !!detail.changed;
        } else if (expect === 'element') {
          const q = Object.assign({}, o, { expect: undefined, timeoutMs: remaining(), pollMs: pollMs });
          detail = await jump.waitForElement(q);
          verified = !!(detail && detail.found);
        } else if (expect === 'value') {
          const q = Object.assign({}, o, { expect: undefined, timeoutMs: remaining(), pollMs: pollMs });
          detail = await jump.waitForValue(q);
          verified = !!(detail && detail.found);
        } else if (expect === 'window') {
          detail = await jump.waitForWindow(o.target !== undefined ? o.target : o.window, { timeoutMs: remaining(), pollMs: pollMs });
          verified = !!(detail && detail.found);
        } else if (expect === 'windowClosed') {
          const s2 = Date.now();
          for (;;) {
            const ws = await windowsFiltered(o.target !== undefined ? o.target : o.window);
            if (!ws.some(function (w) { return w.id === targetId; })) {
              detail = { closed: true, elapsedMs: Date.now() - s2 };
              break;
            }
            const el2 = Date.now() - s2;
            if (el2 >= timeoutMs) { detail = { closed: false, elapsedMs: el2 }; break; }
            await sleep(Math.max(1, Math.min(pollMs, timeoutMs - el2)));
          }
          verified = !!detail.closed;
        } else if (expect === 'focus') {
          detail = await jump.waitForFocus(o.target !== undefined ? o.target : o.window, { timeoutMs: remaining(), pollMs: pollMs });
          verified = !!(detail && detail.focused);
        } else {
          throw new Error('actAndVerify: unknown expect "' + expect + '" (use change|element|value|window|windowClosed|focus)');
        }
        last = {
          verified: verified,
          expect: expect,
          elapsedMs: Date.now() - t0,
          attempts: attempt,
          action: actionResult === undefined ? null : actionResult,
          detail: detail
        };
        if (verified || attempt > retries) return last;
        await sleep(retryDelayMs);
      }
      return last;
    },
    wait: async function (ms) { return sleep(ms); },

    // State / utilities.
    state: async function () { return call('state', {}); },
    monitors: async function () { return call('monitors', {}); },
    apps: async function (query, opts) {
      if (typeof query === 'string') {
        return call('apps', { query: query, refresh: !!(opts && opts.refresh) });
      }
      return call('apps', opt(query));
    },
    // UI Automation: discovers fields/buttons (name, value, rect) without screenshots; interacts by id.
    uia: {
      // tree({window?, role?, name?, value?, equals?, contains?, interactiveOnly?, includeText?,
      //        enabled?, focused?, maxElements?}) -> {window, count, elements}
      tree: async function (opts) {
        const o = Object.assign({}, opt(opts));
        const winRef = o.window;
        const nameRe = (o.name instanceof RegExp) ? o.name : null;
        const valueRe = (o.value instanceof RegExp) ? o.value : null;
        const q = pickFilter(o);
        if (winRef !== undefined && winRef !== null) q.window = await resolveWindowRef(winRef);
        if (nameRe || valueRe) {
          q.maxElements = Math.max(Number(q.maxElements) || 0, 300);
        }
        if (nameRe) delete q.name;
        if (valueRe) delete q.value;
        const res = await call('uia.tree', q);
        let els = res.elements || [];
        if (nameRe) els = els.filter(function (e) { return reTest(e.name, nameRe); });
        if (valueRe) els = els.filter(function (e) { return reTest((e.value === undefined || e.value === null) ? '' : e.value, valueRe); });
        return { window: res.window, count: els.length, elements: els };
      },
      // query(opts) -> {window, elements, count, total, elapsedMs} (all that match the filter).
      query: async function (opts) { return uiaQueryInternal(opt(opts)); },
      // find(target, opts?) -> {found: element|null, window, count, elapsedMs}
      find: async function (target, opts) {
        const o = Object.assign({}, opt(opts));
        if (typeof target === 'number' || typeof target === 'string' || target instanceof RegExp) o.window = target;
        else Object.assign(o, opt(target));
        const res = await uiaQueryInternal(o);
        return { found: res.elements.length ? res.elements[0] : null, window: res.window, count: res.count, elapsedMs: res.elapsedMs };
      },
      // clickText(text, {window?, role?, exact?, index?, pattern?}) — searches by name and clicks.
      clickText: async function (text, opts) {
        const o = Object.assign({}, opt(opts));
        const q = {};
        ['window', 'role', 'enabled', 'focused'].forEach(function (k) {
          if (o[k] !== undefined && o[k] !== null) q[k] = o[k];
        });
        if (q.role === undefined) q.interactiveOnly = true;
        const nameRe = (text instanceof RegExp) ? text : null;
        if (!nameRe && o.exact !== true) q.name = String(text);
        const res = await uiaQueryInternal(q);
        let cands = res.elements;
        if (nameRe) cands = cands.filter(function (e) { return reTest(e.name, nameRe); });
        else if (o.exact === true) {
          const want = String(text).trim().toLowerCase();
          cands = cands.filter(function (e) { return String(e.name || '').trim().toLowerCase() === want; });
        }
        const idx = Math.max(0, Math.floor(Number(o.index || 0)));
        if (cands.length <= idx) {
          throw new Error('uia.clickText: no interactive element ' + (nameRe ? 'matching ' + String(text) : (o.exact === true ? 'equal to "' : 'containing "') + String(text) + '"') + ' (found ' + cands.length + '). Use jump.uia.tree() to inspect the window.');
        }
        const el = cands[idx];
        if (o.pattern === true) await call('uia.invoke', { id: el.id, pattern: true });
        else await call('uia.click', { id: el.id });
        return { clicked: el, name: el.name, role: el.role, count: cands.length };
      },
      // fill(label, value, {window?, pattern?}) — associates a visible label with its nearest field
      // (same row to the right, aligned below, or to the left) and writes the value.
      fill: async function (label, value, opts) {
        const o = Object.assign({}, opt(opts));
        let w = null;
        if (o.window !== undefined && o.window !== null) w = await resolveWindowRef(o.window);
        const res = await call('uia.fill', { window: w, label: String(label) });
        if (!res.field) {
          throw new Error('uia.fill: no editable field found for label "' + String(label) + '"' + (res.window ? ' in window "' + res.window.title + '"' : '') + '. Use jump.uia.tree({includeText:true}) to inspect labels and fields.');
        }
        const sv = await call('uia.setValue', { id: res.field.id, value: str(value), pattern: !!o.pattern });
        // Protected fields return an empty value from uia.setValue; never echo the input back.
        return { label: res.label, field: res.field, value: sv.value, via: sv.via, window: res.window };
      },
      click: async function (id) { return call('uia.click', { id: Number(id) }); },
      invoke: async function (id, opts) {
        const o = opt(opts);
        return call('uia.invoke', { id: Number(id), pattern: !!o.pattern });
      },
      setValue: async function (id, value, opts) {
        const o = opt(opts);
        return call('uia.setValue', { id: Number(id), value: str(value), pattern: !!o.pattern });
      }
    },
    // Saved flows (reusable JS recipes) in .jump/flows/<name>.js (or JUMP_FLOWS_DIR).
    // The flow body runs as `async (args) => { <code> }` with `jump`, `args`, `console`, and `sleep`.
    flows: {
      list: async function () { return call('flows.list', {}); },
      read: async function (name) { return call('flows.read', { name: str(name) }); },
      save: async function (name, code, opts) {
        const o = opt(opts);
        return call('flows.save', { name: str(name), code: str(code), description: str(o.description) });
      },
      remove: async function (name) { return call('flows.remove', { name: str(name) }); },
      run: async function (name, args) {
        const src = await call('flows.read', { name: str(name) });
        const fn = new Function('args', 'return (async () => {\n' + src + '\n})();');
        return await fn(args === undefined ? {} : args);
      }
    },
    clipboard: {
      read: async function () { return call('clipboard.read', {}).text; },
      write: async function (text) { return call('clipboard.write', { text: str(text) }); }
    }
  };
  jump.sleep = jump.wait;
  jump.help = async function () { return call('help', {}); };
  jump.uia.waitForElement = jump.waitForElement;
  jump.uia.waitForValue = jump.waitForValue;
  globalThis.jump = Object.freeze(jump);
  globalThis.sleep = jump.wait;
  // help() is also available directly inside the script (returns the API reference).
  globalThis.help = function () { return call('help', {}); };
})();
