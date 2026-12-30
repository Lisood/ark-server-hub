import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import { createHash, webcrypto } from 'node:crypto';

const asset = name => readFileSync(new URL('../assets/' + name, import.meta.url), 'utf8');
// Insert the scripts verbatim, as Rust does. A replacement string would
// reinterpret JavaScript tokens such as $& inside the embedded scripts.
const html = asset('web.html').replace('/* HUB_OPERATIONS */', () =>
  ['operations.js', 'breeding.js', 'calendar.js', 'recovery.js'].map(asset).join('\n'));
const script = new vm.Script(html.match(/<script>([\s\S]*?)<\/script>/)[1], { filename: 'web.html' });
const pause = () => new Promise(resolve => setImmediate(resolve));

// Only the DOM operations the shipped script uses. Moving a child preserves
// its identity and removing text also removes children, just as in the browser.
class Element {
  children = [];
  attributes = new Map();
  style = {};
  offsetWidth = 244;
  offsetHeight = 300;
  getBoundingClientRect() { return { right: 500, top: 50, bottom: 90 }; }
  text = '';
  parent = null;

  constructor(tagName, document) { this.tagName = tagName; this.document = document; }
  setAttribute(key, value) { this.attributes.set(key, value); }
  getAttribute(key) { return this.attributes.get(key) ?? null; }
  removeAttribute(key) { this.attributes.delete(key); }
  get parentNode() { return this.parent; }
  get options() { return this.children.filter(c => c.tagName === 'option'); }
  add(option) { this.append(option); }
  get nextSibling() { return this.parent?.children[this.parent.children.indexOf(this) + 1] ?? null; }
  contains(node) { return node === this || this.children.some(child => child.contains(node)); }
  set textContent(text) { this.replaceChildren(); this.text = String(text); }
  get textContent() { return this.text + this.children.map(child => child.textContent).join(''); }
  append(...children) { for (const child of children) this.insertBefore(child, null); }
  insertBefore(child, before) {
    if (child === before) return;
    child.remove();
    const index = before ? this.children.indexOf(before) : this.children.length;
    assert.notEqual(index, -1);
    this.children.splice(index, 0, child);
    child.parent = this;
  }
  remove() {
    if (!this.parent) return;
    if (this.contains(this.document.activeElement)) this.document.activeElement = null;
    this.parent.children.splice(this.parent.children.indexOf(this), 1);
    this.parent = null;
  }
  replaceChildren(...children) { for (const child of [...this.children]) child.remove(); this.text = ''; this.append(...children); }
  focus() { this.document.activeElement = this; }
}

const server = (id, name = id, state = 'Stopped') => ({ id, name, state, playerCount: 0 });
const response = (data, status = 200, headers = {}) => ({
  status, ok: status >= 200 && status < 300, json: async () => data,
  headers: { get: name => Object.entries(headers).find(([key]) => key.toLowerCase() === name.toLowerCase())?.[1] ?? null },
});
const deferred = () => {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
};

function harness() {
  const listeners = {};
  const document = {
    documentElement: { clientWidth: 800, clientHeight: 600 },
    activeElement: null, hidden: false,
    createElement: tag => new Element(tag, document),
    getElementById: id => dom[id],
    addEventListener: (type, handler) => { listeners[type] = handler; },
  };
  const ids = ['login', 'pw', 'reveal', 'note', 'queue-note', 'list', 'overview', 'disconnect', 'filter', 'find', 'reset', 'matches', 'empty',
    'views', 'stats', 'running', 'online', 'starting', 'waiting', 'servers', 'rail', 'tabs', 'home', 'back',
    'widen', 'goto', 'connection', 'page-title', 'context', 'titlebar', 'server-menu'];
  const dom = Object.fromEntries(ids.map(id => [id, document.createElement(id)]));
  dom.login.hidden = false;
  dom.disconnect.hidden = true;
  const calls = [];
  const unexpected = [];
  const replies = [];
  const timers = new Map();
  let sequence = 0;
  const page = vm.createContext({
    document,
    window: { addEventListener: document.addEventListener },
    AbortController,
    Option: class extends Element {
      constructor(label, value) {
        super('option', document);
        this.textContent = label;
        this.value = value;
      }
    },
    URLSearchParams,
    TextEncoder,
    confirm: () => true,
    crypto: { getRandomValues: bytes => bytes.fill(42) },
    fetch: (url, options) => {
      calls.push({ url, options });
      if (!replies.length) {
        unexpected.push(url);
        return Promise.reject(new Error(`Unexpected request: ${url}`));
      }
      const reply = replies.shift();
      return typeof reply === 'function' ? reply(options) : Promise.resolve(reply);
    },
    setTimeout: (fire, delay) => { timers.set(++sequence, { fire, delay }); return sequence; },
    clearTimeout: id => timers.delete(id),
  });
  script.runInContext(page);
  return {
    dom,
    document,
    calls,
    delays: () => Array.from(timers.values(), timer => timer.delay),
    fire: async delay => {
      const timer = [...timers].find(([, task]) => task.delay === delay);
      assert.ok(timer, `no pending ${delay} ms timer`);
      timers.delete(timer[0]);
      return timer[1].fire();
    },
    page,
    listeners,
    reply: (...next) => replies.push(...next),
    load: () => vm.runInContext('load()', page),
    connect: async (password = 'test password') => {
      dom.pw.value = password;
      dom.login.onsubmit({ preventDefault() {} });
      await pause();
    },
    cardinality: () => dom.list.children.length,
    card: id => dom.list.children.find(child => child.title === `Server id ${id}`),
    button: (id, action) => dom.list.children.find(child => child.title === `Server id ${id}`)
      .children.filter(child => ['actions', 'extras'].includes(child.className))
      .flatMap(group => group.children).find(child => child.tagName === 'button' && child.textContent === action),
    done() {
      assert.deepEqual(unexpected, []);
      assert.equal(replies.length, 0, 'all queued replies used');
    },
  };
}

test('finding servers is local, survives refresh and clears between sessions', async () => {
  const page = harness();
  const { find, filter, matches, reset, disconnect } = page.dom;
  const servers = ['North', 'South', 'East', 'West'].map(id => server(id));
  page.reply(response(servers));
  await page.connect();
  assert.equal(filter.hidden, false);
  const north = page.card('North');
  find.value = '  nOr ';
  find.oninput();
  assert.equal(north.hidden, false);
  assert.equal(page.card('East').hidden, true);
  assert.equal(matches.textContent, 'Showing 1 of 4');
  assert.equal(page.calls.length, 1);
  page.reply(response([server('North', 'Island')]));
  await page.load();
  assert.equal(page.card('North'), north);
  assert.equal(north.hidden, true);
  assert.match(matches.textContent, /No matching/);
  assert.equal(filter.hidden, false);
  reset.onclick();
  assert.equal(north.hidden, false);
  assert.equal(page.document.activeElement, find);
  find.value = 'secret';
  find.oninput();
  disconnect.onclick();
  assert.equal(find.value, '');
  assert.equal(filter.hidden, true);
  assert.equal(matches.textContent, '');
  page.done();
});

test('leaving the dashboard clears the session before history navigation', async () => {
  const page = harness();
  page.reply(response([server('North')]));
  await page.connect();
  assert.equal(page.dom.login.hidden, true);
  page.dom.tabs.children[0].oncontextmenu({ preventDefault() {} });
  assert.match(page.dom['server-menu'].getAttribute('aria-label'), /North/);
  assert.equal(page.dom.running.textContent, '0 / 1');
  page.listeners.pagehide();
  page.dom.pw.value = 'restored by browser';
  page.listeners.pageshow({ persisted: true });
  assert.equal(page.dom.login.hidden, false);
  assert.equal(page.dom.pw.value, '');
  assert.equal(page.dom.list.children.length, 0);
  assert.equal(page.dom['server-menu'].getAttribute('aria-label'), null);
  for (const id of ['running', 'online', 'starting', 'waiting']) assert.equal(page.dom[id].textContent, '');
  assert.deepEqual(page.delays(), []);
  page.done();
});

test('editing a pending login ignores its late result and keeps the new credential local', async () => {
  const page = harness();
  const pending = deferred();
  page.reply(pending.promise);
  await page.connect('previous');
  page.dom.pw.value = 'replacement';
  page.dom.pw.oninput();
  assert.equal(page.calls[0].options.signal.aborted, true);
  pending.resolve(response([server('previous')]));
  await pause();
  assert.equal(page.dom.login.hidden, false);
  assert.equal(page.cardinality(), 0);
  assert.equal(page.dom.pw.value, 'replacement');
  assert.deepEqual(page.delays(), []);
  assert.equal(page.calls.length, 1);
  page.reply(response([]));
  await page.connect(page.dom.pw.value);
  assert.equal(page.calls[1].options.headers.Authorization, 'Bearer replacement');
  page.done();
});

test('clearing the key cancels retries and a hidden tab masks a revealed replacement', async () => {
  const page = harness();
  page.reply(response({}, 503));
  await page.connect();
  assert.deepEqual(page.delays(), [10000]);
  page.dom.pw.value = '';
  page.dom.pw.oninput();
  assert.deepEqual(page.delays(), []);
  page.dom.pw.value = 'private';
  page.dom.reveal.onclick();
  page.document.hidden = true;
  page.listeners.visibilitychange();
  assert.equal(page.dom.pw.type, 'password');
  page.document.hidden = false;
  page.listeners.visibilitychange();
  assert.equal(page.calls.length, 1);
  page.done();
});

test('a filtered roster stops polling and refreshes when it is visible again', async () => {
  const page = harness();
  const servers = ['West', 'East', 'North', 'South'].map(id => ({ ...server(id, id, 'Running'), playerCount: 1 }));
  const roster = response({id: 'West', players: [{ id: 'one', profileName: 'Maple' }]});
  page.reply(response(servers), roster);
  await page.connect();
  const players = page.card('West').children.find(item => item.className === 'players');
  players.open = true;
  await players.ontoggle();
  assert.match(players.textContent, /Maple/);
  page.dom.find.value = 'North';
  page.dom.find.oninput();
  page.reply(response(servers));
  await page.load();
  assert.equal(page.calls.length, 3);
  page.reply(roster);
  page.dom.reset.onclick();
  await pause();
  assert.equal(page.calls.length, 4);
  assert.equal(players.open, true);
  page.done();
});

test('a revealed key is masked on submit and the header totals players across servers', async () => {
  const page = harness();
  page.dom.reveal.onclick();
  assert.equal(page.dom.pw.type, 'text');
  assert.equal(page.dom.reveal.textContent, 'Hide');
  page.reply(response([{ ...server('north', 'North', 'Running'), playerCount: 4 }, { ...server('west', 'West', 'Running'), playerCount: 3 }]));
  await page.connect();
  assert.equal(page.dom.pw.type, 'password');
  assert.equal(page.dom.reveal.textContent, 'Show');
  assert.equal(page.dom.running.textContent, '2 / 2');
  assert.equal(page.dom.online.textContent, '7');
  page.done();
});

test('an empty server list confirms login and disconnect cancels polling without keeping the input', async () => {
  const page = harness();
  await page.connect('');
  assert.equal(page.calls.length, 0);
  assert.match(page.dom.note.textContent, /password or access key/);
  page.reply(response([]));
  await page.connect();
  assert.match(page.dom.overview.textContent, /Connected/);
  assert.equal(page.dom.empty.hidden, false);
  assert.match(html, /No servers yet[\s\S]*Add server/);
  assert.equal(page.dom.login.hidden, true);
  assert.equal(page.dom.pw.value, '');
  assert.equal(page.dom.disconnect.hidden, false);
  const slow = deferred();
  page.reply(slow.promise);
  const read = page.fire(5000);
  page.dom.disconnect.onclick();
  assert.equal(page.calls.at(-1).options.signal.aborted, true);
  assert.equal(page.dom.login.hidden, false);
  assert.equal(page.dom.empty.hidden, true);
  assert.equal(page.dom.disconnect.hidden, true);
  assert.equal(page.document.activeElement, page.dom.pw);
  slow.resolve(response([server('north')]));
  await read;
  page.listeners.visibilitychange();
  assert.equal(page.cardinality(), 0);
  assert.equal(page.dom.overview.textContent, '');
  assert.deepEqual(page.delays(), []);
  page.done();
});

test('effective access disables controls before a first command and follows permission changes', async () => {
  const page = harness();
  const access = value => response(running, 200, { 'X-Hub-Access': value });
  page.reply(access('watch'), response(roster), access('control'), response(roster), access('watch'), response(roster));
  await page.connect();
  const players = page.card('north').children.find(child => child.className === 'players');
  players.open = true;
  await players.ontoggle();
  const stop = page.button('north', 'Stop');
  const kick = kickButton(players);
  assert.match(page.dom.note.textContent, /Watch only/);
  for (const button of [stop, kick]) {
    assert.equal(button.getAttribute('aria-disabled'), 'true');
    await button.onclick();
  }
  assert.equal(page.calls.length, 2, 'no policy or action request');
  await page.fire(5000);
  await pause();
  for (const button of [stop, kick]) {
    assert.equal(button.getAttribute('aria-disabled'), 'false');
    assert.equal(button.getAttribute('aria-describedby'), null);
    assert.equal(button.title, '');
  }
  await page.fire(5000);
  assert.equal(stop.getAttribute('aria-disabled'), 'true');
  assert.equal(kick.getAttribute('aria-disabled'), 'true');
  page.done();
});

test('operator permission failures do not say the network is blocked', async () => {
  const page = harness();
  page.reply(response({ error: 'permission_required' }, 403));
  await page.connect();
  assert.match(page.dom.note.textContent, /permission to read servers/);
  assert.deepEqual(page.delays(), []);
  page.done();
});

test('a reply for another server or another action is never reported as a success', async () => {
  for (const changed of [{ id: 'south' }, { action: 'stop' }]) {
    const page = harness();
    const list = [server('north')];
    page.reply(response(list), response({ id: 'north', action: 'start', status: 'started', ...changed }), response(list));
    await page.connect();
    await page.button('north', 'Start').onclick();
    assert.match(page.card('north').textContent, /outcome is unknown/);
    assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 1);
    page.done();
  }
});

test('a completed action stays locked until the follow-up sees current state, even across a failed refresh', async () => {
  const page = harness();
  const old = deferred(), fresh = deferred();
  const list = [server('north')];
  page.reply(response(list), old.promise, response({ status: 'started' }), fresh.promise, response(running));
  await page.connect();
  const start = page.button('north', 'Start');
  const reading = page.load();
  await start.onclick();
  await start.onclick();
  assert.equal(start.getAttribute('aria-disabled'), 'true');
  old.resolve(response(list));
  await pause();
  assert.equal(start.getAttribute('aria-disabled'), 'true');
  fresh.resolve(response({}, 503));
  await reading;
  await start.onclick();
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 1);
  await page.fire(10000);
  assert.equal(page.button('north', 'Stop').getAttribute('aria-disabled'), 'false');
  page.done();
});

test('tab switches never retry an unanswered login', async () => {
  const page = harness();
  const login = deferred();
  page.reply(login.promise);
  await page.connect();
  for (const hidden of [true, false, true, false]) {
    page.document.hidden = hidden;
    page.listeners.visibilitychange();
  }
  assert.equal(page.calls.length, 1);
  assert.equal(page.calls[0].options.signal.aborted, false);
  login.resolve(response({}, 401));
  await pause();
  assert.match(page.dom.note.textContent, /Wrong password/);
  assert.deepEqual(page.delays(), []);
  page.done();
});

test('a successful login answered while hidden requires a fresh list before actions', async () => {
  const page = harness();
  const login = deferred(), fresh = deferred();
  page.reply(login.promise, fresh.promise);
  await page.connect();
  page.document.hidden = true;
  page.listeners.visibilitychange();
  login.resolve(response([server('north')]));
  await pause();
  assert.equal(page.dom.login.hidden, true);
  assert.deepEqual(page.delays(), []);
  page.document.hidden = false;
  page.listeners.visibilitychange();
  const start = page.button('north', 'Start');
  assert.equal(start.getAttribute('aria-disabled'), 'true');
  await start.onclick();
  assert.equal(page.calls.length, 2);
  fresh.resolve(response([server('north')]));
  await pause();
  assert.equal(start.getAttribute('aria-disabled'), 'false');
  page.done();
});

test('a busy login answered while hidden still honors the retry delay', async () => {
  const page = harness();
  const login = deferred();
  page.reply(login.promise, response(running));
  await page.connect();
  page.document.hidden = true;
  page.listeners.visibilitychange();
  login.resolve(response({ error: 'too_many_requests' }, 429, { 'Retry-After': '25' }));
  await pause();
  page.document.hidden = false;
  page.listeners.visibilitychange();
  assert.equal(page.calls.length, 1);
  assert.deepEqual(page.delays(), [25000]);
  await page.fire(25000);
  assert.equal(page.dom.login.hidden, true);
  page.done();
});

test('returning from a hidden tab respects a busy server’s retry delay', async () => {
  const page = harness();
  page.reply(response(running), response({ error: 'too_many_requests' }, 429, { 'Retry-After': '25' }), response(running));
  await page.connect();
  await page.fire(5000);
  assert.match(page.dom.note.textContent, /25 seconds/);
  page.document.hidden = true;
  page.listeners.visibilitychange();
  page.document.hidden = false;
  page.listeners.visibilitychange();
  assert.equal(page.calls.length, 2);
  assert.deepEqual(page.delays(), [25000]);
  await page.fire(25000);
  assert.equal(page.dom.note.textContent, '');
  page.done();
});

test('reg_web01_many_refresh_requests_coalesce_and_skip_the_superseded_snapshot', async () => {
  const page = harness();
  page.reply(response([server('north', 'North')]));
  await page.connect();
  const button = page.button('north', 'Start');

  const slow = deferred();
  page.reply(() => slow.promise, response([server('north', 'New North')]));
  const stale = page.load();
  await Promise.all([page.load(), page.load(), page.load()]);
  assert.equal(page.calls.length, 2, 'only the initial poll and the one in flight');
  slow.resolve(response([server('south', 'Stale South')]));
  await stale;
  assert.equal(page.calls.length, 3, 'a burst of requests gets one follow-up');
  assert.equal(page.button('north', 'Start'), button);
  assert.match(page.card('north').textContent, /New North/);
  assert.equal(page.cardinality(), 1);
  assert.deepEqual(page.delays(), [5000]);
  page.done();
});

test('reconnecting_cancels_the_previous_read_without_cancelling_or_replaying_a_command', async () => {
  const page = harness();
  page.reply(response([server('north', 'North')]));
  await page.connect('first');

  const oldAction = deferred(), oldRead = deferred();
  page.reply(() => oldAction.promise, () => oldRead.promise, response([server('south', 'South')]));
  const action = page.button('north', 'Start').onclick();
  const read = page.load();
  await page.connect('second');
  assert.equal(page.calls[2].options.signal.aborted, true);
  assert.equal(page.calls[1].options.signal.aborted, false);
  assert.equal(page.calls[3].options.headers.Authorization, 'Bearer second');
  oldRead.resolve(response({}, 401));
  oldAction.resolve(response({ error: 'old session' }, 500));
  await Promise.all([read, action]);
  assert.equal(page.calls.length, 4);
  assert.equal(page.dom.note.textContent, '');
  assert.match(page.card('south').textContent, /South/);
  page.done();
});

test('dashboard filters combine with search and keep global totals when a queue clears', async () => {
  const page = harness();
  const list = [
    { ...server('a', 'North', 'Running'), maxPlayers: 70, playerCount: 2, cpu: 0.2, memory: 8 * 1024 ** 3, map: 'TheIsland_WP' },
    { ...server('b', 'South'), queuedAction: 'start', queuePosition: 1 },
    server('c', 'West', 'Starting'), server('d', 'East'),
  ];
  page.reply(response(list), response([list[0], server('b', 'South', 'Starting'), ...list.slice(2)]));
  await page.connect();
  const { views, find, running, starting, waiting, stats, servers } = page.dom;
  const status = label => views.children.find(button => button.textContent === label).onclick();
  assert.equal(running.textContent, '1 / 4');
  assert.equal(waiting.textContent, '1');
  assert.deepEqual(page.card('a').children.slice(2, 5).map(item => item.textContent), ['2 / 70', '< 1%', '8.0 GB']);
  assert.match(page.card('a').children[0].textContent, /TheIsland$/);
  assert.equal(page.card('d').children[4].textContent, '–');
  page.button('a', 'Open').onclick();
  assert.equal(page.button('a', 'Close').getAttribute('aria-expanded'), 'true');
  assert.equal(page.dom.tabs.children[0].getAttribute('aria-current'), 'page');
  assert.equal(page.card('b').hidden, true);
  assert.equal(stats.hidden, true);
  page.dom.back.onclick();
  status('Waiting');
  assert.equal(page.card('a').hidden, true);
  assert.equal(page.card('b').hidden, false);
  find.value = 'north';
  find.oninput();
  assert.equal(servers.hidden, true);
  assert.equal(stats.hidden, false);
  status('Running');
  assert.equal(page.card('a').hidden, false);
  page.dom.reset.onclick();
  status('Waiting');
  await page.fire(5000);
  assert.equal(servers.hidden, true);
  assert.equal(waiting.textContent, '0');
  assert.equal(starting.textContent, '2');
  status('All');
  assert.equal(servers.hidden, false);
  assert.equal(page.button('a', 'Open').getAttribute('aria-expanded'), 'false');
  page.dom.disconnect.onclick();
  assert.equal(stats.hidden, true);
  assert.equal(servers.hidden, true);
  page.done();
});

test('row and sidebar menus keep focus, fit the viewport and close without leaving a server', async () => {
  const page = harness();
  const popup = page.dom['server-menu'];
  page.reply(response([server('north', 'North', 'Running')]));
  await page.connect();
  const row = page.card('north');
  let prevented = false;
  row.oncontextmenu({ target: row, clientX: 799, clientY: 599, preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(popup.style.left, '548px');
  assert.equal(popup.style.top, '292px');
  assert.equal(page.document.activeElement.textContent, 'Open server');
  page.listeners.keydown({ key: 'ArrowUp', preventDefault() {} });
  assert.equal(page.document.activeElement.textContent, 'Force stop');
  page.listeners.keydown({ key: 'Escape', preventDefault() {} });
  assert.equal(page.document.activeElement, page.button('north', '⋯'));
  assert.equal(popup.hidden, true);
  row.ondblclick({ target: { closest: () => null } });
  const tab = page.dom.tabs.children[0];
  tab.onkeydown({ key: 'F10', shiftKey: true, preventDefault() {} });
  assert.equal(page.document.activeElement.textContent, 'All servers');
  page.listeners.keydown({ key: 'Escape', preventDefault() {} });
  assert.equal(page.dom['page-title'].textContent, 'North');
  assert.equal(page.document.activeElement, tab);
  page.done();
});

test('menus close on bad queue data or network loss, and old controls cannot run after recovery', async () => {
  const page = harness();
  const north = server('north', 'North');
  const popup = page.dom['server-menu'];
  page.reply(response([north]), response([{ ...north, queuePosition: 1 }]), response([north]),
    () => Promise.reject(new Error('offline')), response([north]));
  await page.connect();
  const more = page.button('north', '⋯');
  for (let i = 0; i < 2; i++) {
    more.onclick();
    const command = popup.children.find(b => b.textContent === 'Start');
    await page.fire(5000);
    assert.equal(popup.hidden, true);
    assert.equal(page.button('north', 'Start').getAttribute('aria-disabled'), 'true');
    await page.fire(10000);
    assert.equal(page.button('north', 'Start').getAttribute('aria-disabled'), 'false');
    await command.onclick();
  }
  assert.equal(page.calls.length, 5);
  page.done();
});

test('an unanswered menu command is sent once and credentials stay on the original origin', async () => {
  const page = harness();
  const north = server('north', 'North');
  const popup = page.dom['server-menu'];
  page.reply(response([north]), () => Promise.reject(new Error('redirect blocked')), response([north]));
  await page.connect();
  page.button('north', '⋯').onclick();
  const command = popup.children.find(b => b.textContent === 'Start');
  await Promise.all([command.onclick(), command.onclick()]);
  await pause();
  assert.match(page.card('north').textContent, /outcome is unknown/i);
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 1);
  for (const { options } of page.calls) {
    assert.equal(options.redirect, 'error');
    assert.equal(options.mode, 'same-origin');
    assert.equal(options.cache, 'no-store');
  }
  page.done();
});

test('menu commands track permissions, queued actions, removal and stale polls', async () => {
  const page = harness();
  const popup = page.dom['server-menu'];
  const north = server('north', 'North');
  page.reply(response([north]), response([north], 200, { 'X-Hub-Access': 'watch' }),
    response([{ ...north, queuedAction: 'start', queuePosition: 1 }]), response([]));
  await page.connect();
  const more = page.button('north', '⋯');
  more.onclick();
  const start = popup.children.find(b => b.textContent === 'Start');
  await page.fire(5000);
  assert.equal(start.getAttribute('aria-disabled'), 'true');
  assert.ok(popup.children.some(b => b.textContent === 'History' && b.getAttribute('aria-disabled') !== 'true'));
  await start.onclick();
  await page.fire(5000);
  assert.equal(popup.hidden, true);
  more.onclick();
  assert.doesNotMatch(popup.textContent, /Start|Update/);
  await start.onclick();
  await page.fire(5000);
  assert.equal(popup.hidden, true);
  more.onclick();
  assert.equal(popup.hidden, true);
  assert.equal(page.calls.length, 4);
  page.done();
});

test('sidebar commands follow server identity through reorder and reuse the confirmation', async () => {
  const page = harness();
  const popup = page.dom['server-menu'];
  const north = server('north', 'North', 'Running'), south = server('south', 'South', 'Running');
  page.reply(response([north, south]), response([south, north]), response({ manualCountdownMinutes: 5 }));
  await page.connect();
  page.button('south', 'Open').onclick();
  const tab = page.dom.tabs.children[0];
  tab.oncontextmenu({ preventDefault() {} });
  const restart = popup.children.find(b => b.textContent === 'Restart');
  await page.fire(5000);
  let question;
  page.page.confirm = text => { question = text; return false; };
  await restart.onclick();
  assert.match(question, /^North\n\nRestart this server with a 5-minute countdown/);
  assert.equal(page.dom['page-title'].textContent, 'North');
  assert.equal(page.calls.length, 3);
  assert.equal(popup.hidden, true);
  page.done();
});

test('Enter opens the first visible search result in the latest server order', async () => {
  const page = harness();
  const north = server('north', 'Island North');
  const south = server('south', 'Island South');
  const other = server('other', 'The Center');
  page.reply(response([north, south, other]), response([other, south, north]));
  await page.connect();
  page.listeners.keydown({ key: 'k', metaKey: true, preventDefault() {} });
  const { find } = page.dom;
  find.value = 'island';
  find.oninput();
  await page.fire(5000);
  find.onkeydown({ key: 'Enter' });
  assert.equal(page.dom['page-title'].textContent, 'Island South');
  page.listeners.keydown({ key: 'Escape' });
  assert.equal(page.card('other').hidden, true);
  assert.equal(page.card('north').hidden, false);
  page.dom.disconnect.onclick();
  page.done();
});

test('the same state and words drive the row, rail and menu through queue and update transitions', async () => {
  const page = harness();
  const base = server('north', 'North');
  const snapshots = [
    [base, 'Stopped', 'Stopped'],
    [{ ...base, queuedAction: 'start', queuePosition: 2 }, 'Queued', 'Queued #2'],
    [{ ...base, state: 'Starting' }, 'Starting', 'Starting'],
    [{ ...base, state: 'Running', updateAvailable: true }, 'Running', 'Running'],
    [{ ...base, state: 'Stopping', countdownSeconds: 12 }, 'Stopping', 'Stopping'],
    [{ ...base, state: 'Updating' }, 'Updating', 'Updating'],
  ];
  for (const [snapshot, mark, words] of snapshots) {
    page.reply(response([snapshot]));
    if (page.calls.length) await page.fire(5000);
    else await page.connect();
    const tab = page.dom.tabs.children[0];
    const row = page.card('north').children.find(el => el.className === 'state');
    const info = row.children.find(el => el.className === 'info');
    const popup = page.dom['server-menu'];
    const more = page.button('north', '⋯');
    more.onclick();
    const caption = popup.children[0].children[0].children[0];
    for (const el of [row.children[0], tab, caption]) assert.equal(el.getAttribute('data-state'), mark);
    assert.equal(row.children[0].textContent, words);
    assert.equal(caption.textContent, words);
    assert.equal(tab.getAttribute('aria-label'), 'North · ' + words);
    assert.equal(info.getAttribute('data-update'), String(!!snapshot.updateAvailable));
    if (mark === 'Running') assert.equal(info.textContent, 'Update available');
    if (mark === 'Stopping') assert.equal(info.textContent, 'Stopping in 0:12');
    page.listeners.keydown({ key: 'Escape', preventDefault() {} });
    assert.equal(page.document.activeElement, more);
  }
  assert.equal(page.calls.length, snapshots.length);
  page.done();
});

test('menu symbols stay paired with the full action names, including force stop and update and restart', async () => {
  const page = harness();
  page.reply(response([server('a'), server('b', 'South', 'Running'), { ...server('c', 'East', 'Stopping'), countdownSeconds: 10 }]));
  await page.connect();
  const commands = id => {
    page.button(id, '⋯').onclick();
    const buttons = page.dom['server-menu'].children.filter(el => el.getAttribute('data-command'));
    return buttons.map(el => [el.getAttribute('data-command'), el.textContent]);
  };
  assert.deepEqual(commands('a'), [['start', 'Start'], ['update', 'Update']]);
  assert.deepEqual(commands('b'), [['restart', 'Restart'], ['stop', 'Stop'], ['update', 'Update and restart'], ['kill', 'Force stop']]);
  assert.deepEqual(commands('c'), [['cancel', 'Cancel countdown'], ['kill', 'Force stop']]);
  assert.equal(page.calls.length, 1);
  page.done();
});

test('the server rail follows identity, keyboard navigation and removals across polls', async () => {
  const page = harness();
  const north = server('north', 'The Island 2');
  const south = server('south', 'The Center');
  page.reply(response([north, south]), response([south, { ...north, name: 'Renamed' }]), response([south]));
  await page.connect();
  const { tabs, widen, find, rail, back } = page.dom;
  widen.onclick();
  assert.equal(rail.getAttribute('data-wide'), 'true');
  const tab = tabs.children[0];
  assert.equal(tab.getAttribute('data-letter'), 'T2');
  assert.equal(tabs.children[1].getAttribute('data-letter'), 'TC');
  assert.equal(tab.getAttribute('data-tone'), page.card('north').children[0].getAttribute('data-tone'));
  tab.onclick();
  assert.equal(page.dom['page-title'].textContent, 'The Island 2');
  assert.equal(page.document.activeElement, back);
  page.listeners.keydown({ key: 'k', ctrlKey: true, preventDefault() {} });
  assert.equal(page.document.activeElement, find);
  find.value = 'island';
  find.oninput();
  find.onkeydown({ key: 'Enter' });
  await page.fire(5000);
  assert.equal(tabs.children[1], tab);
  assert.equal(tab.getAttribute('aria-current'), 'page');
  assert.equal(page.dom['page-title'].textContent, 'Renamed');
  await page.fire(5000);
  assert.equal(page.dom['page-title'].textContent, 'Server dashboard');
  assert.equal(tabs.children.length, 1);
  page.dom.home.onclick();
  assert.equal(page.card('south').hidden, false);
  page.dom.disconnect.onclick();
  assert.equal(tabs.children.length, 0);
  assert.equal(rail.hidden, true);
  page.done();
});

test('an_action_keeps_keyboard_focus_when_it_survives_a_state_change', async () => {
  const page = harness();
  const north = server('north', 'North');
  page.reply(
    response([north, server('south', 'South', 'Starting')]),
    response([server('south', 'South', 'Running'), north]),
    response([server('south', 'South'), north]),
  );
  await page.connect();
  const action = page.button('south', 'Force stop');
  action.focus();
  await page.fire(5000);
  assert.equal(page.button('south', 'Force stop'), action);
  assert.equal(page.document.activeElement, page.button('south', 'Open'), 'focus follows a control that moved inside the server view');
  page.button('south', 'Restart').focus();
  await page.fire(5000);
  assert.equal(page.document.activeElement, page.card('south'), 'retired control moves focus to its card');
  page.done();
});

test('a refused command stops polling and invalid credentials stay local on visibility changes', async () => {
  const page = harness();
  page.reply(response([server('north')]), response({}, 401));
  await page.connect();
  await page.button('north', 'Start').onclick();
  assert.equal(page.cardinality(), 0);
  assert.match(page.dom.note.textContent, /Access refused/);
  assert.deepEqual(page.delays(), []);
  await page.connect(' trailing space ');
  page.listeners.visibilitychange();
  await pause();
  assert.match(page.dom.note.textContent, /drops spaces/);
  assert.equal(page.calls.length, 2);
  page.done();
});

test('replacing a card drops old controls and action feedback for the same endpoint', async () => {
  const page = harness();
  const slow = deferred();
  const replacement = [server('north', 'Current')];
  page.reply(response([server('north', 'Earlier')]), slow.promise, response([]), response(replacement), response(replacement));
  await page.connect();
  const old = page.button('north', 'Start');
  const started = old.onclick();
  await page.load();
  await page.load();
  slow.resolve(response({status: 'started'}, 202));
  await started;
  await pause();
  assert.doesNotMatch(page.card('north').textContent, /Earlier/);
  assert.equal(page.button('north', 'Start').getAttribute('aria-disabled'), 'false');
  await old.onclick();
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 1);
  page.done();
});

test('reg_web02_timeout_does_not_resend_a_command_with_an_unknown_outcome', async () => {
  const page = harness();
  page.reply(response([server('north', 'North')]));
  await page.connect();
  page.reply(
    ({ signal }) => new Promise((_, reject) => signal.addEventListener('abort', () => reject(new Error('aborted')))),
    response([server('north', 'North')]),
  );
  const button = page.button('north', 'Start');
  button.focus();
  const waiting = button.onclick();
  assert.equal(button.getAttribute('aria-disabled'), 'true');
  assert.equal(page.document.activeElement, button);
  await button.onclick();
  await page.fire(15000);
  await waiting;
  await pause();
  assert.equal(button.getAttribute('aria-disabled'), 'false');
  assert.match(page.card('north').textContent, /North, Start: .*outcome is unknown/);
  assert.equal(page.calls.filter(call => call.options.method === 'POST').length, 1);
  assert.deepEqual(page.delays(), [5000]);
  page.done();
});

test('server navigation keeps its labels and compact status indicators retain their shapes', () => {
  const css = html.match(/<style>([\s\S]*?)<\/style>/)[1];
  assert.match(html, /<input id="find"[^>]+aria-label="Find a server by name"/);
  assert.match(html, /<button id="back"[^>]*>All servers<\/button>/);
  assert.match(css, /\.state b::before[^{]*\{[^}]*display:\s*inline-block/);
  assert.doesNotMatch(css, /\.state b::before[^{]*\{[^}]*display:\s*none/);
});

test('reg_web03_connect_button_has_wcag_text_contrast', () => {
  const form = html.match(/<form id="login">([\s\S]*?)<\/form>/)[1];
  assert.match(form, /<button[^>]*\bclass="go"[^>]*>Connect<\/button>/);
  const stylesheet = html.match(/<style>([\s\S]*?)<\/style>/)[1].replace(/\/\*[\s\S]*?\*\//g, '');
  const declarations = [...stylesheet.matchAll(/(?:^|})\s*button\.go\s*\{([^}]+)(?=})/g)]
    .flatMap(([, style]) => style.split(';')).filter(part => part.trim());
  const colors = Object.fromEntries(declarations.map(part => part.split(':').map(x => x.trim())));
  const luminance = color => {
    assert.match(color, /^#(?:[0-9a-f]{3}|[0-9a-f]{6})$/i);
    const hex = color.length === 4 ? [...color.slice(1)].map(c => c + c).join('') : color.slice(1);
    const channels = hex.match(/../g).map(pair => parseInt(pair, 16) / 255);
    const linear = channels.map(v => v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
    return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2];
  };
  const a = luminance(colors.background), b = luminance(colors.color);
  const ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
  assert.ok(ratio >= 4.5, `Connect text contrast was ${ratio.toFixed(2)}:1`);
});

test('reg_n16_concurrent_results_keep_each_failure_until_dismissed', async () => {
  const page = harness();
  const list = [server('north', 'North'), server('south', 'South')];
  page.reply(response(list));
  await page.connect();

  const north = deferred(), south = deferred();
  page.reply(() => north.promise, () => south.promise, response(list), response(list));
  const first = page.button('north', 'Start').onclick();
  const second = page.button('south', 'Start').onclick();
  south.resolve(response({ message: 'Insufficient free space' }, 409));
  await second;
  north.resolve(response({ status: 'started' }, 202));
  await first;
  assert.match(page.card('north').textContent, /North, Start: started/);
  assert.match(page.card('south').textContent, /South, Start: Insufficient free space/);
  assert.doesNotMatch(page.card('north').textContent, /Insufficient free space/);

  page.reply(response({ status: 'started' }, 202), response(list));
  await page.button('south', 'Start').onclick();
  assert.match(page.card('south').textContent, /South, Start: started/);
  assert.match(page.card('south').textContent, /Insufficient free space/);
  const feedback = page.card('south').children.find(child => child.className === 'feedback');
  const dismiss = feedback.children[1].children[0].children[0];
  assert.equal(dismiss.attributes.get('aria-label'), 'Dismiss South, Start message');
  dismiss.onclick();
  assert.doesNotMatch(page.card('south').textContent, /Insufficient free space/);
  page.done();
});

test('reg_n17_malformed_success_retries_without_erasing_cards', async () => {
  const page = harness();
  page.reply(
    response([server('north', 'North')]),
    response({ not: 'a server list' }),
    response([null]),
    response([server('north', 'New North', 'toString')]),
  );
  await page.connect();
  await page.fire(5000);
  assert.match(page.dom.note.textContent, /unreadable server list/);
  assert.deepEqual(page.card('north').children.slice(0, 3).map(el => el.textContent), ['North', 'Stopped', '0 online']);
  const button = page.button('north', 'Start');
  assert.equal(button.getAttribute('aria-disabled'), 'true');
  await button.onclick();
  assert.equal(page.calls.filter(call => call.options.method === 'POST').length, 0);
  assert.deepEqual(page.delays(), [10000]);

  await page.fire(10000);
  assert.deepEqual(page.delays(), [20000]);
  await page.fire(20000);
  assert.match(page.card('north').textContent, /New North/);
  assert.equal(page.dom.note.textContent, '');
  assert.deepEqual(page.delays(), [5000]);
  page.done();
});

test('a_timed_out_status_read_keeps_the_cards_and_restarts_the_backoff_once', async () => {
  const page = harness();
  const list = [server('north', 'North')];
  page.reply(response(list), ({ signal }) => new Promise((_, reject) => {
    signal.addEventListener('abort', () => reject(new Error('aborted')));
  }), response(list));
  await page.connect();
  const active = page.fire(5000);
  await Promise.all([page.load(), page.load()]);
  assert.equal(page.calls.length, 2, 'immediate refreshes do not launch a second read');
  await page.fire(10000); // The read's deadline, before a backoff timer exists.
  await active;
  assert.match(page.dom.note.textContent, /Could not reach.*Check that the server PC is on and Ark Server Hub is open there/);
  assert.equal(page.button('north', 'Start').getAttribute('aria-disabled'), 'true');
  assert.deepEqual(page.delays(), [10000]);
  await page.fire(10000);
  assert.equal(page.button('north', 'Start').getAttribute('aria-disabled'), 'false');
  assert.deepEqual(page.delays(), [5000]);
  page.done();
});

test('reg_net23_the_page_draws_and_acts_in_a_browser_without_object_hasown', async () => {
  const page = harness();
  vm.runInContext('delete Object.hasOwn', page.page);
  const list = [server('north', 'North', 'Running')];
  page.reply(response(list), response({ status: 'completed', response: 'Server killed' }), response(list));
  await page.connect();
  assert.deepEqual(page.card('north').children.slice(0, 3).map(el => el.textContent), ['North', 'Running', '0 online']);
  await page.button('north', 'Force stop').onclick();
  assert.match(page.card('north').textContent, /North, Force stop: Server killed/);
  page.done();
});

test('reg_perf07_a_hidden_tab_stops_polling_and_loads_once_when_shown', async () => {
  const page = harness();
  const resumed = deferred();
  page.reply(response([server('north', 'North')]), resumed.promise);
  await page.connect();
  page.document.hidden = true;
  page.listeners.visibilitychange();
  assert.deepEqual(page.delays(), [], 'no poll is booked while hidden');
  assert.equal(page.calls.length, 1);
  page.document.hidden = false;
  await page.listeners.visibilitychange();
  const start = page.button('north', 'Start');
  assert.equal(start.getAttribute('aria-disabled'), 'true');
  await start.onclick();
  assert.equal(page.calls.length, 2, 'one load and no action on a stale snapshot');
  resumed.resolve(response([server('north', 'North')]));
  await pause();
  assert.equal(start.getAttribute('aria-disabled'), 'false');
  assert.deepEqual(page.delays(), [5000]);
  page.done();
});

test('reg_ux10_the_question_names_the_apps_countdown_and_the_page_asks_for_it', async () => {
  const page = harness();
  const asked = [];
  page.page.confirm = text => { asked.push(text); return true; };
  const list = [server('north', 'North', 'Running')];
  page.reply(response(list), response({ manualCountdownMinutes: 5 }), response({ status: 'started' }, 202), response(list));
  await page.connect();
  await page.button('north', 'Restart').onclick();
  await pause();
  assert.match(asked[0], /a 5-minute countdown/);
  const post = page.calls.find(call => call.options.method === 'POST');
  assert.deepEqual(JSON.parse(post.options.body), { minutes: 5, confirmManualCountdown: true });
  // A countdown that is under way can be called off, and one that isn't has no such button.
  page.reply(response([{ ...server('north', 'North', 'Stopping'), countdownSeconds: 90 }]));
  await page.fire(5000);
  assert.ok(page.button('north', 'Cancel countdown'));
  assert.match(page.card('north').textContent, /Stopping in 1:30/);
  page.reply(response([server('north', 'North', 'Stopping')]));
  await page.fire(5000);
  assert.equal(page.button('north', 'Cancel countdown'), undefined);
  page.done();
});

const roster = { players: [{ id: 'p1', profileName: 'Rex' }] };
const kickResult = { status: 'completed', id: 'north', playerId: 'p1', action: 'kick', response: '', responseComplete: true };
const running = [{ ...server('north', 'North', 'Running'), playerCount: 1 }];

test('manual countdown is rechecked on every action and login, even after a late previous response', async () => {
  const page = harness();
  const asked = [];
  page.page.confirm = text => { asked.push(text); return true; };
  page.reply(response(running));
  await page.connect();
  const send = async minutes => {
    page.reply(response({ manualCountdownMinutes: minutes }), response({ status: 'started' }, 202), response(running));
    await page.button('north', 'Restart').onclick();
    await pause();
  };
  await send(0);
  const slow = deferred();
  page.reply(slow.promise);
  const old = page.button('north', 'Stop').onclick();
  const { signal } = page.calls.at(-1).options;
  await page.button('north', 'Stop').onclick();
  page.reply(response(running));
  await page.connect();
  assert.ok(signal.aborted);
  await send(15);
  slow.resolve(response({ manualCountdownMinutes: 0 }));
  await old;
  await send(5);
  assert.match(asked[0], /now, without a countdown/);
  assert.match(asked[1], /15-minute countdown/);
  assert.match(asked[2], /5-minute countdown/);
  assert.equal(asked.length, 3);
  assert.deepEqual(page.calls.filter(c => c.options.method === 'POST').map(c => JSON.parse(c.options.body).minutes), [0, 15, 5]);
  page.done();
});

test('a missing policy, a changed state or a refused session cannot confirm an unsafe stop', async () => {
  const page = harness();
  page.page.confirm = () => assert.fail('no question until the countdown is known');
  page.reply(response(running));
  await page.connect();
  for (const answer of [response({ restartCountdownMinutes: 15 }), response({}, 503)]) {
    page.reply(answer);
    await page.button('north', 'Stop').onclick();
    assert.match(page.card('north').textContent, /No command was sent/);
  }
  const slow = deferred();
  page.reply(slow.promise, response([server('north')]));
  const stale = page.button('north', 'Stop').onclick();
  await page.load();
  slow.resolve(response({ manualCountdownMinutes: 5 }));
  await stale;
  page.reply(response(running), response({}, 401));
  await page.load();
  await page.button('north', 'Stop').onclick();
  assert.equal(page.cardinality(), 0);
  assert.ok(page.calls.every(c => c.options.method !== 'POST'));
  page.done();
});

async function openRoster(page) {
  page.reply(response(running), response(roster));
  await page.connect();
  const players = page.card('north').children.find(c => c.className === 'players');
  players.open = true;
  await players.ontoggle();
  return players;
}
const kickButton = players => players.children[1].children[0].children[0];

test('switching tabs keeps roster focus without allowing a kick until players are verified', async () => {
  const page = harness();
  const players = await openRoster(page);
  const kick = kickButton(players);
  kick.focus();
  const fresh = deferred();
  page.reply(response(running), fresh.promise);
  page.document.hidden = true;
  page.listeners.visibilitychange();
  assert.equal(kickButton(players), kick);
  assert.equal(kick.getAttribute('aria-disabled'), 'true');
  page.document.hidden = false;
  page.listeners.visibilitychange();
  await pause();
  assert.equal(kick.getAttribute('aria-disabled'), 'true', 'a matching player count alone is insufficient');
  await kick.onclick();
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 0);
  fresh.resolve(response(roster));
  await pause();
  assert.equal(kickButton(players), kick);
  assert.equal(page.document.activeElement, kick);
  assert.equal(kick.getAttribute('aria-disabled'), 'false');
  page.done();
});

test('recovery cannot re-enable a stale player before a matching roster arrives', async () => {
  const page = harness();
  const players = await openRoster(page);
  const kick = kickButton(players);
  const read = deferred();
  page.reply(response({}, 503), response(running), read.promise);
  await page.load();
  await page.load();
  await kick.onclick();
  assert.equal(players.children[1].children.length, 0);
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 0);
  read.resolve(response({ ...roster, id: 'south' }));
  await pause();
  assert.match(players.textContent, /Cannot refresh players/);
  page.reply(response(running), response({ ...roster, id: 'north' }));
  await page.load();
  await pause();
  assert.match(players.textContent, /Rex/);
  page.done();
});

test('expanded rosters handle same-count swaps, older responses, retry and collapse', async () => {
  const page = harness();
  const players = await openRoster(page);
  const bob = { id: 'p2', profileName: 'Bob' };
  page.reply(response(running), response({ players: [bob] }));
  await page.fire(5000);
  await pause();
  assert.match(players.textContent, /Bob/);
  assert.doesNotMatch(players.textContent, /Rex/);
  const slow = deferred();
  page.reply(response(running), slow.promise);
  await page.load();
  const two = [{ ...running[0], playerCount: 2 }];
  page.reply(response(two), response({ players: [bob, { id: 'p3', profileName: 'Carol' }] }));
  await page.load();
  slow.resolve(response(roster));
  await pause();
  assert.match(players.textContent, /Bob.*Carol/);
  page.reply(response(running), response({players: [null]}), response(running), response(roster));
  await page.load();
  await pause();
  assert.match(players.textContent, /Trying again/);
  await page.load();
  await pause();
  assert.match(players.textContent, /Rex/);
  const closing = deferred();
  page.reply(response(running), closing.promise);
  await page.load();
  players.open = false;
  await players.ontoggle();
  assert.ok(page.calls.at(-1).options.signal.aborted);
  closing.resolve(response(roster));
  await pause();
  assert.equal(players.children[1].children.length, 0);
  page.reply(response(running));
  await page.load();
  page.done();
});

test('a kick is single-flight across roster replacement and its console reply must match', async () => {
  const page = harness();
  const players = await openRoster(page);
  const slow = deferred();
  page.reply(slow.promise);
  const pending = kickButton(players).onclick();
  await kickButton(players).onclick();
  page.reply(response(running), response({ players: [{ id: 'p1', profileName: 'Rex2' }] }));
  await page.load();
  await pause();
  assert.equal(kickButton(players).getAttribute('aria-disabled'), 'true');
  await kickButton(players).onclick();
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length, 1);
  page.reply(response(roster));
  slow.resolve(response({ ...kickResult, responseComplete: false, responseWarning: 'The console reply may be incomplete' }));
  await pending;
  assert.match(page.card('north').textContent, /may be incomplete/);
  for (const reply of [response({}), response({ ...kickResult, playerId: 'other' }), {ok: true, json: async () => { throw Error(); }}]) {
    assert.equal(kickButton(players).getAttribute('aria-disabled'), 'false');
    page.reply(reply, response(roster));
    await kickButton(players).onclick();
    assert.match(page.card('north').textContent, /outcome is unknown/);
  }
  page.reply(({ signal }) => new Promise((_, reject) => signal.addEventListener('abort', () => reject(Error()))), response(roster));
  const timeout = kickButton(players).onclick();
  await page.fire(15000);
  await timeout;
  assert.match(page.card('north').textContent, /Timed out.*unknown/);
  page.reply(response({}, 401));
  await kickButton(players).onclick();
  assert.equal(page.cardinality(), 0);
  page.done();
});

test('an old kick cannot sign out a new session or unlock its pending kick', async () => {
  const page = harness();
  const first = await openRoster(page);
  const old = deferred();
  page.reply(old.promise);
  const stale = kickButton(first).onclick();
  const second = await openRoster(page);
  const active = deferred();
  page.reply(active.promise);
  const current = kickButton(second).onclick();
  old.resolve(response({}, 401));
  await stale;
  assert.equal(page.cardinality(), 1);
  assert.equal(kickButton(second).getAttribute('aria-disabled'), 'true');
  page.reply(response(roster));
  active.resolve(response(kickResult));
  await current;
  assert.equal(kickButton(second).getAttribute('aria-disabled'), 'false');
  page.done();
});

test('a card puts what went wrong first, and a cause about the update stands in for it', async () => {
  const page = harness();
  const base = { ...server('north', 'North'), updateAvailable: true };
  for (const [attention, words, update] of [
    ['Crashed', 'Crashed · Update available', 'true'],
    ['Update waits for ArkAPI', 'Update waits for ArkAPI', 'false'],
    [null, 'Update available', 'true'],
  ]) {
    page.reply(response([{ ...base, attention }]));
    if (page.calls.length) await page.fire(5000);
    else await page.connect();
    const row = page.card('north').children.find(el => el.className === 'state');
    const info = row.children.find(el => el.className === 'info');
    assert.equal(info.textContent, words);
    assert.equal(info.getAttribute('data-alert'), 'true');
    assert.equal(info.getAttribute('data-update'), update);
  }
  page.done();
});

test('a server that is down says what happened, how long ago and what to do next', async () => {
  const text = "<b>North</b> didn't start. The game closed 40 seconds after it was started.";
  const down = (detail, state = 'Stopped') => ({
    ...server('north', 'North', state), attention: "Didn't start",
    attentionDetail: { level: 'problem', text, secondsAgo: 725, next: 'start', ...detail },
  });
  const lines = page => {
    const why = page.card('north').children.find(el => el.className === 'why');
    return why.hidden ? [] : why.children.filter(el => !el.hidden).map(el => el.textContent);
  };
  const retry = 'Choose Start to try again. If it stops again, its log on the server PC shows why.';
  for (const [detail, state, access, expected] of [
    [{}, 'Stopped', 'control', [text, '12m ago', retry]],
    [{ secondsAgo: 20 }, 'Stopped', 'control', [text, 'Just now', retry]],
    [{}, 'Stopped', 'watch', [text, '12m ago', 'Start it again on the server PC, where its log shows why it stopped.']],
    // It is on its way up already.
    [{}, 'Starting', 'control', [text, '12m ago']],
    [{ secondsAgo: null, next: 'log' }, 'Stopped', 'control', [text, 'Its log on the server PC shows why.']],
    [{ secondsAgo: null, next: null }, 'Running', 'control', [text]],
  ]) {
    const page = harness();
    page.reply(response([down(detail, state)], 200, { 'X-Hub-Access': access }));
    await page.connect();
    assert.deepEqual(lines(page), expected);
    // The same words once the server is opened.
    page.button('north', 'Open').onclick();
    assert.deepEqual(lines(page), expected);
    assert.equal(page.calls.length, 1, 'nothing more is asked for');
    page.done();
  }
  const page = harness();
  page.reply(response([down()]), response([{ ...down(), attentionDetail: null }]), response([server('north', 'North')]));
  await page.connect();
  await page.fire(5000);
  assert.deepEqual(lines(page), []);
  assert.match(page.card('north').textContent, /Didn't start/, 'the short words are left');
  await page.fire(5000);
  assert.deepEqual(lines(page), []);
  page.done();
});

test('Needs attention is offered only while a server has a problem', async () => {
  const page = harness();
  const bad = { attention: 'Crashed', attentionDetail: { level: 'problem', text: 'B crashed at 02:14 and is stopped.', secondsAgo: 5, next: 'start' } };
  const fine = [server('a'), server('c'), server('d'),
    { ...server('e'), attention: 'Update waits for ArkAPI', attentionDetail: { level: 'advice', text: 'Later.', secondsAgo: null, next: null } }];
  page.reply(response(fine), response([...fine, { ...server('b'), ...bad }]), response([...fine, server('b')]));
  await page.connect();
  const button = page.dom.views.children.find(el => el.textContent === 'Needs attention');
  assert.equal(button.hidden, true, 'advice is not a problem');
  await page.fire(5000);
  assert.equal(button.hidden, false);
  button.onclick();
  assert.deepEqual(['a', 'b', 'e'].map(id => page.card(id).hidden), [true, false, true]);
  await page.fire(5000);
  assert.equal(button.hidden, false, 'it stays while it is chosen');
  assert.match(page.dom.matches.textContent, /Select All/);
  page.dom.views.children[0].onclick();
  assert.equal(button.hidden, true);
  page.done();
});

test('reg_ux11_a_card_shows_what_needs_attention_and_can_kick_a_player', async () => {
  const page = harness();
  const asked = [];
  page.page.confirm = text => { asked.push(text); return true; };
  page.reply(response([{ ...server('north', 'North', 'Running'), playerCount: 1, updateAvailable: true, uptimeSeconds: 3700 }]));
  await page.connect();
  const text = page.card('north').textContent;
  assert.match(text, /Update available/);
  assert.match(text, /Up 1h 1m/);
  assert.match(text, /Players \(1\)/);
  const players = page.card('north').children.find(child => child.className === 'players');
  players.open = true;
  page.reply(response({ players: [{ id: 'p1', profileName: 'Rex' }] }));
  await players.ontoggle();
  const kick = players.children[1].children[0].children[0];
  assert.equal(kick.getAttribute('aria-label'), 'Kick Rex');
  page.reply(response(kickResult), response({ players: [] }));
  await kick.onclick();
  assert.match(asked[0], /Kick Rex/);
  assert.ok(page.calls.some(call => call.url === '/api/v1/servers/north/players/p1/kick' && call.options.method === 'POST'));
  assert.match(page.card('north').textContent, /Kick Rex: sent/);
  page.done();
});

test('reg_net27_a_refused_login_clears_the_cards_and_says_why', async () => {
  const lockout = { error: 'too many wrong passwords, try again later' };
  for (const [status, words, body] of [[401, /Wrong password/, {}], [403, /turned off/, {}], [429, /Too many wrong passwords/, lockout], [429, /Too many wrong passwords/, {}]]) {
    const page = harness();
    page.reply(response([server('north', 'North', 'Running')]), response(body, status, { 'Retry-After': '900' }));
    await page.connect();
    assert.equal(page.cardinality(), 1, 'there is a card to clear');
    await page.fire(5000);
    assert.match(page.dom.note.textContent, words, String(status));
    assert.equal(page.cardinality(), 0);
    assert.deepEqual(page.delays(), [], 'no polling after a refusal');
    page.done();
  }
});

test('reg_pool01_a_busy_app_keeps_the_password_and_polls_again_after_its_retry_after', async () => {
  const page = harness();
  const busy = { error: 'too_many_requests', message: 'Too many concurrent connections. Try again shortly.' };
  page.reply(response([server('north', 'North', 'Running')]), response(busy, 429, { 'Retry-After': '20' }));
  await page.connect('secret');
  await page.fire(5000);
  assert.match(page.dom.note.textContent, /busy/);
  assert.doesNotMatch(page.dom.note.textContent, /wrong password/i);
  assert.equal(page.cardinality(), 1, 'the cards stay, marked out of date');
  assert.equal(page.button('north', 'Stop').getAttribute('aria-disabled'), 'true');
  assert.deepEqual(page.delays(), [20000], 'polling goes on, no sooner than the app asked');
  page.reply(response([server('north', 'North', 'Running')]));
  await page.fire(20000);
  assert.equal(page.calls.at(-1).options.headers.Authorization, 'Bearer secret', 'the password was kept');
  assert.equal(page.dom.note.textContent, '');
  assert.equal(page.button('north', 'Stop').getAttribute('aria-disabled'), 'false');
  // An action the busy app turned away says so, and the next poll still runs with the password.
  page.reply(response({ manualCountdownMinutes: 0 }), response(busy, 429, { 'Retry-After': '5' }), response([server('north', 'North', 'Running')]));
  await page.button('north', 'Stop').onclick();
  await pause();
  assert.match(page.card('north').textContent, /Too many concurrent connections/);
  assert.equal(page.calls.at(-1).options.headers.Authorization, 'Bearer secret');
  assert.equal(page.cardinality(), 1);
  page.done();
});

test('reg_net27_a_cancelled_confirm_sends_nothing', async () => {
  const page = harness();
  page.page.confirm = () => false;
  page.reply(response([server('north', 'North', 'Running')]));
  await page.connect();
  await page.button('north', 'Force stop').onclick();
  assert.equal(page.calls.filter(call => call.options.method === 'POST').length, 0);
  assert.equal(page.button('north', 'Force stop').getAttribute('aria-disabled'), 'false');
  page.page.confirm = () => true;
  page.reply(response({ status: 'killed' }), response([server('north', 'North')]));
  await page.button('north', 'Force stop').onclick();
  assert.deepEqual(page.calls.filter(call => call.options.method === 'POST').map(call => call.url.split('/').pop()), ['kill'], 'the same button sends once it is agreed to');
  page.done();
});

test('reg_pri304_a_success_line_says_when_it_was_true', async () => {
  const page = harness();
  page.reply(response([server('north', 'North')]), response({ status: 'started' }, 202), response([server('north', 'North', 'Running')]));
  await page.connect();
  await page.button('north', 'Start').onclick();
  assert.match(page.card('north').textContent, /North, Start: started \(\d{1,2}[:.]\d{2}/);
  page.done();
});

test('reg_f2_a_running_server_updates_with_its_own_warning_and_says_who_restarts_with_it', async () => {
  const page = harness();
  const asked = [];
  page.page.confirm = text => { asked.push(text); return true; };
  const list = [server('north', 'North', 'Running')];
  // No countdown is read or sent: the app warns for the longest update warning of the servers it restarts.
  page.reply(response(list), response({ status: 'started', accepted: true, minutes: 9, restart: true, alsoRestarting: ['South'] }, 202), response(list));
  await page.connect();
  const controls = page.card('north').children.find(child => child.className === 'actions');
  assert.deepEqual(controls.children.map(b => b.textContent), ['Restart', 'Stop', 'Open', '⋯']);
  assert.equal(page.button('north', 'Update').parentNode.hidden, true);
  page.button('north', 'Open').onclick();
  assert.equal(page.button('north', 'Update').parentNode.hidden, false);
  assert.equal(page.button('north', 'Force stop').parentNode.hidden, false);
  await page.button('north', 'Update').onclick();
  await pause();
  assert.equal(asked[0], 'North\n\nUpdate and restart this server? The Hub uses your update countdown, saves the world and installs the update. All running servers that share this installation will also restart.');
  const post = page.calls.find(call => call.options.method === 'POST');
  assert.equal(post.url, '/api/v1/servers/north/update');
  assert.equal(post.options.body, '{}');
  assert.ok(!page.calls.some(call => call.url === '/api/v1/status'), 'the restart countdown is not asked for');
  assert.match(page.card('north').textContent, /North, Update: players are warned for 9 minutes, then it saves, stops, updates and starts again; South restarts with it \(/);
  page.done();
});

test('reg_f2_kick_buttons_turned_off_for_a_watch_only_key_say_why', async () => {
  const page = harness();
  const refusal = { error: 'watch_only', message: 'This access key is Watch only.', fields: [] };
  const list = [{ ...server('north', 'North', 'Running'), playerCount: 1 }];
  page.reply(response(list));
  await page.connect();
  const players = page.card('north').children.find(child => child.className === 'players');
  players.open = true;
  page.reply(response({ players: [{ id: 'p1', profileName: 'Rex' }] }));
  await players.ontoggle();
  const kick = players.children[1].children[0].children[0];
  page.reply(response({ manualCountdownMinutes: 0 }), response(refusal, 403), response(list), response(roster));
  await page.button('north', 'Stop').onclick();
  await pause();
  assert.equal(kick.getAttribute('aria-disabled'), 'true');
  assert.equal(kick.title, refusal.message);
  assert.equal(kick.getAttribute('aria-describedby'), 'note');
  page.done();
});

test('queued maps show their place and recover actions when the queue clears', async () => {
  const page = harness();
  const north = server('north', 'North');
  const south = server('south', 'South', 'Running');
  page.reply(response([{ ...north, queuedAction: 'start', queuePosition: 2, startWaitReason: 'Waiting for memory' }, { ...south, queuedAction: 'restart' }]));
  await page.connect();
  assert.match(page.card('north').textContent, /Queued #2/);
  assert.doesNotMatch(page.card('north').textContent, /Stopped/);
  assert.equal(page.dom['queue-note'].textContent, '2 waiting · Waiting for memory');
  assert.match(page.card('south').textContent, /Waiting to restart/);
  assert.equal(page.button('north', 'Start'), undefined);
  assert.equal(page.button('south', 'Restart'), undefined);
  assert.ok(page.button('south', 'Stop'));
  const stop = page.button('south', 'Stop');
  stop.focus();
  page.reply(response([{ ...north, name: 'North'.repeat(50), queuedAction: 'start', queuePosition: 1 }, { ...south, queuedAction: 'restart' }]));
  await page.fire(5000);
  assert.match(page.card('north').textContent, /Queued #1/);
  assert.match(page.dom['queue-note'].textContent, /First in queue: North/);
  assert.equal(page.page.document.activeElement, stop);
  page.reply(response([north, { ...south, state: 'Stopping', countdownSeconds: 30, queuedAction: 'restart' }]));
  await page.fire(5000);
  assert.ok(page.button('north', 'Start'));
  assert.ok(page.button('south', 'Cancel countdown'));
  assert.doesNotMatch(page.card('north').textContent, /Queued/);
  assert.equal(page.dom['queue-note'].hidden, true);
  page.done();
});

test('reg_f2_a_stopped_server_updates_without_a_question_or_a_countdown', async () => {
  const page = harness();
  const asked = [];
  page.page.confirm = text => { asked.push(text); return true; };
  const list = [server('north', 'North')];
  page.reply(response(list), response({ status: 'queued', accepted: true }, 202), response(list));
  await page.connect();
  await page.button('north', 'Update').onclick();
  await pause();
  assert.deepEqual(asked, []);
  assert.deepEqual(JSON.parse(page.calls.find(call => call.options.method === 'POST').options.body), { requireStopped: true });
  assert.match(page.card('north').textContent, /North, Update: is waiting for another job to finish/);
  // Busy states offer no update.
  for (const state of ['Starting', 'Stopping', 'Updating']) {
    page.reply(response([server('north', 'North', state)]));
    await page.fire(5000);
    assert.equal(page.button('north', 'Update'), undefined, state);
  }
  page.done();
});

test('reg_f2_a_watch_only_refusal_turns_the_actions_off_and_says_why', async () => {
  const page = harness();
  const refusal = { error: 'watch_only', message: 'This access key is Watch only. A Control key is needed to change servers.', fields: [] };
  const list = [server('north', 'North', 'Running'), server('south', 'South')];
  page.reply(response(list), response({ manualCountdownMinutes: 0 }), response(refusal, 403), response(list));
  await page.connect();
  await page.button('north', 'Stop').onclick();
  await pause();
  assert.equal(page.dom.note.textContent, refusal.message);
  const off = () => {
    for (const [id, action] of [['north', 'Stop'], ['north', 'Update'], ['south', 'Start'], ['south', 'Update']]) {
      const b = page.button(id, action);
      assert.equal(b.getAttribute('aria-disabled'), 'true', `${id} ${action}`);
      assert.equal(b.title, refusal.message);
      assert.equal(b.getAttribute('aria-describedby'), 'note');
    }
  };
  off();
  // The notice stays across polls, and a press sends nothing.
  page.reply(response(list));
  await page.fire(5000);
  assert.equal(page.dom.note.textContent, refusal.message);
  off();
  const posts = () => page.calls.filter(call => call.options.method === 'POST').length;
  const sent = posts();
  await page.button('south', 'Start').onclick();
  assert.equal(posts(), sent);
  // Connecting again, with another key, starts afresh.
  page.reply(response(list));
  await page.connect('control key');
  assert.equal(page.dom.note.textContent, '');
  assert.equal(page.button('north', 'Stop').getAttribute('aria-disabled'), 'false');
  // A refusal for the old key that comes back after a new login turns nothing off.
  const late = deferred();
  page.reply(() => late.promise, response(list));
  const pressed = page.button('south', 'Start').onclick();
  await pause();
  await page.connect('another control key');
  late.resolve(response(refusal, 403));
  await pressed;
  assert.equal(page.dom.note.textContent, '');
  assert.equal(page.button('north', 'Stop').getAttribute('aria-disabled'), 'false');
  page.done();
});

// The page's History section, with SVG made as plain elements and a chart 1000 pixels wide.
const historyOf = (page, id) => {
  page.document.createElementNS = (_, tag) => page.document.createElement(tag);
  return page.card(id).children.find(child => child.tagName === 'details' && child.className === 'history');
};
const history = (points, range = '1h') => ({
  id: 'north', range, from: 1000, to: 4600, stepSeconds: 60, samples: points.length,
  points: points.map(([at, players]) => ({ at, players, cpu: 12.5, memory: 4 * 1024 ** 3 })),
  peak: { players: Math.max(0, ...points.map(([, players]) => players)), cpu: points.length ? 12.5 : 0, memory: points.length ? 4 * 1024 ** 3 : 0 },
  average: { players: 2, cpu: points.length ? 12.5 : 0, memory: points.length ? 4 * 1024 ** 3 : 0 },
  latest: points.length ? { players: points.at(-1)[1], cpu: 12.5, memory: 4 * 1024 ** 3 } : null,
});
const open = async box => {
  box.open = true;
  box.ontoggle();
  await pause();
};

test('single start refuses stale approval and never changes the hold', async () => {
  const page = harness();
  const startup = {id:'north', changes:[], readyMods:[{id:123}], nextMods:[], emptyModRisk:true, holdEmptyMods:true, emptyStartRevision:'1234567890abcdef'};
  const review = {profileId:'north', hostId:'test-host', emptyStartRevision:startup.emptyStartRevision};
  page.reply(response([server('north')]), response(startup), response({...review, emptyStartRevision:'old'}), response(review), response({}));
  await page.connect();
  const box = page.card('north').children.find(c => c.tagName === 'details' && c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children[0].onclick();
  const output = box.children[2];
  const once = output.children[0].children.find(c => c.textContent === 'Start once without active mods');
  await once.onclick();
  assert.match(output.textContent, /reviewed launch changed/);
  assert.ok(page.calls.every(c => c.options.method !== 'POST'));
  await once.onclick();
  await once.onclick();
  const writes = page.calls.filter(c => c.options.method === 'POST');
  assert.equal(writes.length, 1);
  assert.equal(writes[0].url, '/api/host/1/profiles/north/start');
  assert.deepEqual(JSON.parse(writes[0].options.body), {hostId:'test-host', requestId:'2a'.repeat(16), emptyStartRevision:startup.emptyStartRevision});
  assert.match(output.textContent, /hold stays enabled/);
});

test('startup warns by default and enabling the hold needs a fresh revision on the same host profile', async () => {
  const page = harness();
  const startup = {id:'north', changes:[], readyMods:[{id:123}], nextMods:[], emptyModRisk:true, holdEmptyMods:false};
  const mods = {profileId:'north', hostId:'test-host', revision:'revision-1', holdEmptyMods:false};
  page.reply(response([server('north')]), response(startup), response({}, 403),
    response({...mods, holdEmptyMods:true}), response(mods), response({}), response({...startup, holdEmptyMods:true}));
  await page.connect();
  const box = page.card('north').children.find(c => c.tagName === 'details' && c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children[0].onclick();
  const output = box.children[2];
  assert.match(output.textContent, /Warning.*No active mods/);
  const hold = output.children[0].children.at(-1);
  await hold.onclick();
  assert.match(output.textContent, /additional host permissions/);
  await hold.onclick();
  assert.match(output.textContent, /Settings changed/);
  assert.ok(page.calls.every(c => c.options.method !== 'POST'));
  await hold.onclick();
  const writes = page.calls.filter(c => c.options.method === 'POST');
  assert.equal(writes.length, 1);
  assert.equal(writes[0].url, '/api/host/1/profiles/north/mods/update');
  assert.deepEqual(JSON.parse(writes[0].options.body), {hostId:'test-host', requestId:'2a'.repeat(16),
    baseRevision:'revision-1', holdEmptyMods:true});
  assert.match(output.textContent, /Empty-list hold enabled/);
  await hold.onclick();
  assert.equal(page.calls.length, 7, 'a replaced control cannot issue another request');
});

test('comparison uses the reviewed target revision, excludes secrets and never forces a stale change', async () => {
  const page = harness();
  const game = id => ({id, lines:['[/Script/ShooterGame.ShooterGameMode]', 'ServerPassword=private',
    'EggHatchSpeedMultiplier=' + (id === 'north' ? '5' : '2'), '[ServerSettings]', 'DisallowedScale=49']});
  page.reply(response([server('north'),server('south')]), response({id:'north'}), response({id:'south'}),
    response(game('north')), response(game('south')), response({id:'north', lines:[]}), response({id:'south', lines:[]}),
    response({hostId:'host', profileId:'south', file:{revision:'a'.repeat(64),content:game('south').lines.join('\n')}}),
    response({},409));
  await page.connect();
  const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children[1].onclick();
  const output = box.children[2], root = output.children[0];
  root.children[0].value = 'south';
  await root.children[1].onclick();
  const review = root.children[2].children[0].children.at(-1);
  assert.doesNotMatch(output.textContent, /private|ServerPassword|disallowedscale/i);
  await review.children[0].onclick();
  assert.match(review.textContent, /2 → 5/);
  assert.ok(page.calls.every(c => c.options.method !== 'POST'));
  await review.children.at(-1).onclick();
  const write = page.calls.at(-1);
  assert.equal(write.url, '/api/host/1/profiles/south/ini');
  const body = JSON.parse(write.options.body);
  assert.equal(body.baseRevision,'a'.repeat(64));
  assert.equal(body.force, undefined);
  assert.deepEqual(body.edits,[{key:'EggHatchSpeedMultiplier',section:'/Script/ShooterGame.ShooterGameMode',value:'5'}]);
  assert.match(output.textContent,/refused|changed/);
});

test('sharing a comparison is explicit, scoped, and never retries a competing revision', async () => {
  const page = harness();
  const game = id => ({id, lines:['[/Script/ShooterGame.ShooterGameMode]', 'ServerPassword=private',
    'EggHatchSpeedMultiplier=' + (id === 'north' ? '5' : '2')]});
  page.reply(response([server('north'),server('south')]), response({id:'north',nextMods:[]}), response({id:'south',nextMods:[{id:42}]}),
    response(game('north')), response(game('south')), response({id:'north', lines:[]}), response({id:'south', lines:[]}),
    response({hostId:'host', profileId:'north', revision:'a'.repeat(64), version:1, writable:true, standard:null,
      members:['north','south'],catalogue:[[0,'/script/shootergame.shootergamemode','egghatchspeedmultiplier','float']],settingExceptions:[],modExceptions:[]}), response({},409));
  await page.connect();
  const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children[1].onclick();
  const output = box.children[2], root = output.children[0];
  root.children[0].value = 'south';
  await root.children[1].onclick();
  const shared = root.children[2].children[0].children[0];
  await shared.children[0].onclick();
  const choose = shared.children.find(b => b.textContent.startsWith('Share accepted difference · egghatch'));
  await choose.onclick();
  const approval = shared.children.at(-1);
  await approval.children[1].onclick();
  assert.equal(approval.children.length,0);
  assert.ok(page.calls.every(c => c.options.method !== 'POST'));
  await choose.onclick();
  await approval.children.at(-1).onclick();
  const writes=page.calls.filter(c => c.options.method === 'POST');
  assert.equal(writes.length,1);
  assert.equal(writes[0].url,'/api/host/1/profiles/north/standard');
  const sent = JSON.parse(writes[0].options.body);
  assert.equal(sent.baseRevision,'a'.repeat(64));
  assert.equal(sent.action,'acceptSetting');
  assert.deepEqual(sent.exception,{reference:'north',target:'south',key:{file:0,section:'/script/shootergame.shootergamemode',
    name:'egghatchspeedmultiplier'},values:[['5'],['2']]});
  assert.doesNotMatch(writes[0].options.body,/private|ServerPassword/);
  assert.match(output.textContent,/changed/);
  assert.equal(shared.contains(choose),false);
  await choose.onclick();
  assert.equal(page.calls.filter(c => c.options.method === 'POST').length,1);
});

test('shared reviews use the host catalogue, operator rights and the stored direction of each exception', async () => {
  for (const action of ['publish','forgetSetting','read','outside']) {
    const page = harness();
    const key = {file:1,section:'serversettings',name:'serverpve'};
    const exception = {reference:'south',target:'north',key,values:[['False'],['True']]};
    const headers = {'X-Hub-Access':'watch','X-Hub-Standard':'read'};
    page.reply(response([server('north'),server('south')],200,headers),
      response({id:'north',nextMods:[]}), response({id:'south',nextMods:[]}),
      response({id:'north',lines:[]}),response({id:'south',lines:[]}),
      response({id:'north',lines:['[ServerSettings]','ServerPVE=1','CustomModMultiplier=7']}),
      response({id:'south',lines:['[ServerSettings]',action==='forgetSetting'?'ServerPVE=1':'ServerPVE=0']}),
      response({hostId:'host',profileId:'north',revision:'c'.repeat(64),version:3,writable:action!=='read',
        members:action==='outside'?['north']:['north','south'],catalogue:[[1,'serversettings','serverpve','bool']],
        standard:null,settingExceptions:[exception],modExceptions:[]}),
      response({hostId:'host',profileId:'north',version:4},202));
    await page.connect();
    const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
    await open(box);
    await box.children[1].children[1].onclick();
    const root = box.children[2].children[0];
    root.children[0].value='south';
    await root.children[1].onclick();
    const shared = root.children[2].children[0].children[0];
    await shared.children[0].onclick();
    if (action==='read' || action==='outside') {
      assert.match(shared.textContent, action==='outside'?/same cluster folder/:/Accepted difference.*True → False/);
      assert.doesNotMatch(shared.textContent,/Publish reference|Reopen shared/);
      assert.equal(page.calls.some(c=>c.options.method==='POST'),false);
      continue;
    }
    if (action==='forgetSetting') assert.match(shared.textContent,/values changed/);
    await shared.children.find(b=>b.textContent.startsWith(action==='publish'?'Publish reference':'Reopen shared')).onclick();
    await shared.children.at(-1).children.at(-1).onclick();
    const sent = JSON.parse(page.calls.find(c=>c.options.method==='POST').options.body);
    assert.equal(sent.action,action);
    if (action==='publish') assert.deepEqual(sent.standard,{fields:[[key,'True']],mods:[]});
    else assert.deepEqual(sent.exception,exception);
    assert.match(shared.textContent,/version 4 saved/);
  }
});

test('mod comparison binds both reviewed revisions, skips ambiguous rates and respects read-only access', async () => {
  for (const access of ['watch', 'control']) {
    const page = harness();
    const game = id => ({id, lines:['[/Script/ShooterGame.ShooterGameMode]', 'EggHatchSpeedMultiplier=4','egghatchspeedmultiplier=hidden']});
    const preview = {preview:true, targetProfileId:'south',sourceProfileId:'north',sourceRevision:'before',
      targetRevision:'target',copyRevision:'pair',wouldChange:true,added:[{id:77,passive:true}],
      kept:[],removed:[{id:99,disabled:true}],skipped:[]};
    page.reply(response([server('north'),server('south')],200,{'X-Hub-Access':access}),
      response({id:'north', nextMods:[{id:77}]}), response({id:'south',nextMods:[{id:99}]}),
      response(game('north')),response({id:'south',lines:[]}),response({id:'north',lines:[]}),response({id:'south',lines:[]}),
      response({hostId:'host',profileId:'north',revision:'before'}),response(preview),response({},409));
    await page.connect();
    const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
    await open(box);
    await box.children[1].children[1].onclick();
    const output = box.children[2], root = output.children[0];
    root.children[0].value = 'south';
    await root.children[1].onclick();
    assert.match(output.textContent,/Repeated or unsupported/);
    assert.doesNotMatch(output.textContent,/hidden/);
    if (access === 'watch') {
      assert.doesNotMatch(output.textContent,/Review replace|Review merge/);
      continue;
    }
    const panel = root.children[2].children[0].children.find(c => c.textContent.includes('Review replace'));
    await panel.children[1].onclick();
    assert.match(panel.textContent,/77 passive/);
    assert.match(panel.textContent,/99 disabled/);
    const options = {hostId:'host',targetProfileId:'south',replace:true,includeDisabled:true,includePassive:true,includeDev:true};
    assert.deepEqual(JSON.parse(page.calls.at(-1).options.body),{...options,preview:true});
    await panel.children.at(-1).onclick();
    assert.equal(page.calls.at(-1).url,'/api/host/1/profiles/north/mods/copy');
    assert.deepEqual(JSON.parse(page.calls.at(-1).options.body),{...options,requestId:'2a'.repeat(16),baseRevision:'target',copyRevision:'pair'});
    assert.match(output.textContent,/Settings changed/);
  }
});

async function breedingTrial() {
  const page = harness();
  const keys = ['EggHatchSpeedMultiplier','BabyMatureSpeedMultiplier','BabyCuddleIntervalMultiplier','BabyImprintAmountMultiplier'];
  const saved = {kind:'saved',rates:[1,1,1,1],rows:[]};
  const data = {id:'north',keys,selection:15,queued:false,species:['Rex','Giga','Argent','Wolf','Dodo','Raptor','Spino','Thylacoleo'].map(name => ({name})),
    limiting:'Wolf',snapshot:123,scenarios:[saved,{kind:'trial',rates:[1,1,1,1],rows:[]}]};
  const file = {name:'Game.ini',waitingForNextStart:false,content:'[/Script/ShooterGame.ShooterGameMode]\n' + keys.map(k => k+'=1').join('\n'),revision:'b'.repeat(64)};
  const trial = {...data,scenarios:[saved,{...saved,kind:'next'},{kind:'trial',rates:[5,1,1,1],changedRates:[0],rows:[]}]};
  const host = {hostId:'host',profileId:'north',file};
  page.reply(response([server('north')]),response(data),response(trial));
  await page.connect();
  const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children.find(b => b.textContent === 'Breeding').onclick();
  await pause();
  const panel = box.children[2].children[0].children[0];
  const form = panel.children[1], field = form.children[1].children[0].children[0];
  field.value = '5';
  field.oninput();
  form.onsubmit({preventDefault() {}});
  await pause();
  const review = panel.children[3].children.at(-1).children.at(-1);
  return {page,review,field,host,trial,output:box.children[2]};
}

test('breeding changes require a reviewed trial and invalidate when a rate changes', async () => {
  const {page,review,field,host,trial} = await breedingTrial();
  page.reply(response(host),response({...trial,snapshot:456}));
  await review.children[0].onclick();
  assert.match(review.textContent,/EggHatchSpeedMultiplier.*1 → 5/);
  assert.doesNotMatch(review.textContent,/BabyMatureSpeedMultiplier/);
  const apply = review.children.at(-1);
  field.value = '6';
  field.oninput();
  await apply.onclick();
  assert.equal(page.calls.length,5);
  assert.ok(page.calls.every(c => c.options.method !== 'POST'));
});

test('breeding review rejects queued files, single-player tuning and changes outside the edit', async () => {
  for (const change of ['queue','singleplayer','growth','duplicate','override','cr-only']) {
    const {page,review,host,trial,output} = await breedingTrial();
    const file = {...host.file};
    if (change === 'queue') file.waitingForNextStart = true;
    if (change === 'singleplayer') file.content += '\nbUseSingleplayerSettings=True';
    if (change === 'cr-only') file.content = file.content.replaceAll('\n','\r') + '\rbUseSingleplayerSettings=True';
    if (change === 'growth') file.content = file.content.replace('BabyMatureSpeedMultiplier=1','BabyMatureSpeedMultiplier=9');
    if (change === 'duplicate') file.content += '\nBabyImprintAmountMultiplier=1';
    page.reply(response({...host,file}),change === 'override' ? response({error:'GameUserSettings.ini override'},400) : response(trial));
    await review.children[0].onclick();
    assert.match(output.textContent,/Reload saved rates and compare again/,change);
    assert.doesNotMatch(review.textContent,/Apply reviewed changes/,change);
    assert.ok(page.calls.every(c => c.options.method !== 'POST'),change);
  }
});

test('breeding approval rechecks the full preview and writes only a still-current trial', async () => {
  for (const change of ['queue','saved','live','override','unchanged']) {
    const {page,review,host,trial,output} = await breedingTrial();
    const fresh = {...trial,snapshot:789,scenarios:[...trial.scenarios]};
    if (change === 'queue') fresh.queued = true;
    if (change === 'saved') fresh.scenarios[0] = {...fresh.scenarios[0],rates:[1,1,1,2]};
    if (change === 'live') fresh.scenarios.push({kind:'live',rates:[1,2,1,1],rows:[]});
    page.reply(response(host),response(trial),response(host),
      change === 'override' ? response({error:'GameUserSettings.ini override'},400) : response(fresh),response({}));
    await review.children[0].onclick();
    assert.match(review.textContent,/Apply reviewed changes/);
    await review.children.at(-1).onclick();
    assert.equal(page.calls[4].url,page.calls[2].url);
    assert.equal(page.calls[6].url,page.calls[2].url);
    const posts = page.calls.filter(c => c.options.method === 'POST');
    if (change !== 'unchanged') {
      assert.equal(posts.length,0,change);
      assert.match(output.textContent,/Reload saved rates and compare again/,change);
    } else {
      assert.equal(posts.length,1);
      assert.deepEqual(JSON.parse(posts[0].options.body).edits,
        [{section:'/Script/ShooterGame.ShooterGameMode',key:'EggHatchSpeedMultiplier',value:'5'}]);
    }
  }
});

test('ZIP download streams only ordered receipts and aborts on stale, cancelled or incomplete transfers', async () => {
  const hash = bytes => createHash('sha256').update(bytes).digest('hex');
  for (const mode of ['pass', 'cancel', 'stale', 'wrong host', 'checksum', 'truncated', 'denied', 'exists', 'timeout']) {
    const page = harness();
    const hostId='host', profileId='north', fileName='world.zip', sizeBytes=4;
    const first='123.'+'a'.repeat(64), second='124.'+'b'.repeat(64);
    const row={fileName,sizeBytes,owner:'this_server',ownerEndpoint:profileId,verified:true,incomplete:false,downloadTicket:first};
    const chunk=(ticket, offset, data, nextTicket)=>({hostId,profileId,fileName,sizeBytes,offset,nextTicket,data,
      ticketDigest:hash(JSON.stringify(ticket)),sha256:hash(Buffer.from(data,'hex'))});
    const a=chunk(first,0,'504b',second), b=chunk(second,2,'0304',null);
    if (mode==='wrong host') b.hostId='other';
    if (mode==='checksum') b.sha256='0'.repeat(64);
    if (mode==='truncated') a.nextTicket=null;
    let closed=false, aborted=false;
    const received=[];
    const pending=deferred();
    page.page.window.crypto=webcrypto;
    page.page.window.showSaveFilePicker=async()=>({
      getFile:async()=>({size:mode==='exists'?10:0}),
      createWritable:async()=>({write:async bytes=>received.push(...bytes),close:async()=>{closed=true;},abort:async()=>{aborted=true;}})
    });
    page.reply(response([server(profileId)],200,{'X-Hub-Backup-Download':'yes','X-Hub-Access':'watch'}),
      response({hostId,profileId,backupGrants:{download:mode!=='denied'},backups:[row]}));
    await page.connect();
    const box=page.card(profileId).children.find(c=>c.children[0]?.textContent==='Server tools');
    await open(box);
    const button=box.children[1].children.find(c=>c.textContent==='Download backup');
    assert.equal(button.hidden,false);
    await button.onclick();
    const [status,select,save,cancel]=box.children[2].children[0].children;
    if (mode==='denied') { assert.equal(select,undefined); page.done(); continue; }
    select.value='0';
    select.onchange();
    if (mode!=='exists') page.reply(()=>pending.promise);
    if (['pass','wrong host','checksum'].includes(mode)) page.reply(response(b));
    const done=save.onclick();
    await pause();
    if (mode==='stale') { box.open=false; box.ontoggle(); }
    if (mode==='cancel') cancel.onclick();
    pending.resolve(mode==='timeout' ? Promise.reject(Object.assign(Error('deadline'), {name:'AbortError'})) : response(a));
    await done;
    if (mode==='timeout') assert.match(status.textContent,/interrupted/);
    assert.equal(closed,mode==='pass',mode+' '+status.textContent);
    assert.equal(aborted,!['pass','exists'].includes(mode),mode);
    if (mode==='pass') assert.deepEqual(received,[80,75,3,4]);
    page.done();
  }
});

test('host backup tests reject stale jobs, changed selections and partial checks and support cancellation', async () => {
  const name = 'TheIsland_WP_01.01.2026_12.00.00_Manual.zip';
  for (const mode of ['pass', 'wrong job', 'changed', 'partial', 'cancel', 'left']) {
    const page = harness();
    const started = {id:'north', jobId:'0123456789abcdef', status:'started', verified:false, message:'Starting'};
    const finished = {...started, status:'completed', verified:true, files:2, checkedFiles:2, totalFiles:2, message:'Passed'};
    if (mode === 'wrong job') finished.jobId = 'ffffffffffffffff';
    if (mode === 'partial') finished.checkedFiles = 1;
    if (mode === 'cancel') Object.assign(finished, {status:'cancelled', verified:false, message:'Cancelled'});
    const final = deferred();
    page.reply(response([server('north')]), response([{owner:'this_server', fileName:name}]),
      response(started), () => final.promise);
    await page.connect();
    const root = page.dom.home;
    root.isConnected = true;
    await vm.runInContext('showRecovery("north", document.getElementById("home"))', page.page);
    const [, label, run, , status, cancel] = root.children;
    const select = label.children[0];
    select.value = name;
    select.onchange();
    const done = run.onclick();
    await pause();
    if (mode === 'cancel') cancel.onclick();
    if (mode === 'left') {
      root.isConnected = false;
      final.resolve(response({...started, status:'cancelling'}));
      await page.fire(1000);
      await done;
      assert.ok(page.calls.at(-1).url.endsWith('/test?cancel=' + started.jobId));
      page.done();
      continue;
    }
    if (mode === 'wrong job') page.reply(response({...started, status:'cancelled'}));
    await page.fire(1000);
    await pause();
    assert.ok(page.calls.at(-1).url.endsWith('/' + name + '/test?' + (mode === 'cancel' ? 'cancel=' : 'job=') + started.jobId));
    if (mode === 'changed') select.value = 'other.zip';
    final.resolve(response(finished));
    await done;
    if (mode === 'pass') assert.match(status.textContent, /Checked 2 files.*Passed/);
    else if (mode === 'cancel') assert.equal(status.textContent, 'Cancelled');
    else assert.match(status.textContent, /did not match|incomplete/);
    page.done();
  }
});

test('player search discards earlier sightings if another host answers or access is lost', async () => {
  for (const last of [response({hostId:'other',profileId:'south',players:[]}), response({},403)]) {
    const page = harness();
    page.reply(response([server('north'),server('south')]),
      response({hostId:'host',profileId:'north',players:[{name:'Alice',id:'a'.repeat(32)}]}),last);
    await page.connect();
    const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
    await open(box);
    await box.children[1].children[2].onclick();
    const root = box.children[2].children[0];
    root.children[0].value = 'alice';
    await root.children[1].onclick();
    assert.match(root.textContent,/changed/);
    assert.doesNotMatch(root.textContent,/Alice|Check and restore|Showing/);
  }
});

test('player search groups exact IDs, keeps names separate and sends only logical IDs for investigation', async () => {
  const page = harness();
  const eos = 'a'.repeat(32), other = 'b'.repeat(32);
  const profile = {profileId:'north',hostId:'host'};
  page.reply(response([server('north','North','Running')]),
    response({...profile,players:[{name:'Alex',id:eos},{name:'Alex',id:other}]}),
    response({...profile,players:[{name:'Alias',id:eos.toUpperCase()}],state:'running',partial:true}),
    response({hostId:'host',eosId:eos,profilesChecked:1,archivesInspected:1,
      readiness:{blockers:[{title:'Still running',detail:'Stop North before recovery'}]},timeline:[]}));
  await page.connect();
  const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children[2].onclick();
  const root = box.children[2].children[0];
  root.children[0].value = 'alex';
  await root.children[1].onclick();
  assert.match(root.textContent,/Showing 1 to 2 of 2.*not fully known on 1 server/);
  const [online,unknown] = root.children[2].children[0].children[1].children;
  assert.match(online.textContent, /Not known if online.*Alias.*Player list incomplete/);
  assert.doesNotMatch(online.textContent, /Online/);
  assert.match(unknown.textContent, /Not known if online/);
  await online.children.find(c => c.tagName === 'button').onclick();
  assert.equal(page.calls.at(-1).url, '/api/host/1/players/investigate');
  assert.deepEqual(JSON.parse(page.calls.at(-1).options.body), {hostId:'host',eosId:eos,scope:'all',sourceProfileId:'north'});
  assert.match(online.textContent,/Still running.*Stop North/);
});

test('guided survivor restoration requires the exact host review and explicit approval', async () => {
  for (const mismatch of [false,true]) {
    const page = harness(), eos = 'a'.repeat(32);
    const copy = {source:'world_backup',profileId:'north',map:'Island',entryName:eos+'.arkprofile',
      archiveName:'island.zip',profileCrc32:'1234abcd',recoveryRevision:'f'.repeat(64)};
    const targets = {...copy,file:copy.entryName,ownerEndpoint:'north',backupFileName:copy.archiveName,
      matchedFiles:[copy.entryName],scope:'survivor',replacesProfile:false,allowOtherOwner:false};
    if (mismatch) targets.matchedFiles.push(eos+'.profilebak');
    page.reply(response([server('north','North','Stopped')]),
      response({hostId:'host',profileId:'north',players:[{name:'Alex',id:eos}]}),
      response({hostId:'host',eosId:eos,profilesChecked:1,archivesInspected:1,
        readiness:{blocked:false,blockers:[]},candidates:[copy],timeline:[]}),
      response({hostId:'host',plan:{host:'host',id:'approved',operation:'backup_restore',targets,warnings:[]}}));
    await page.connect();
    const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
    await open(box);
    await box.children[1].children[2].onclick();
    const root = box.children[2].children[0];
    root.children[0].value = 'alex';
    await root.children[1].onclick();
    const row = root.children[2].children[0].children[1].children[0];
    const find = (node,label) => node.tagName === 'button' && node.textContent === label ? node :
      node.children.map(child => find(child,label)).find(Boolean);
    await find(row,'Check and restore').onclick();
    await find(row,'Review and restore').onclick();
    assert.deepEqual(JSON.parse(page.calls.at(-1).options.body), {hostId:'host',scope:'survivor',file:copy.entryName,
      backupFileName:copy.archiveName,recoveryRevision:copy.recoveryRevision});
    const approve = find(row,'Restore this player');
    if (mismatch) { assert.equal(approve,undefined); page.done(); continue; }
    page.page.confirm = () => false;
    await approve.onclick();
    assert.ok(page.calls.at(-1).url.endsWith('/restore/preview'));
    page.page.confirm = () => true;
    page.reply(response({hostId:'host',jobId:'job-1'},202),
      response({hostId:'host',job:{id:'job-1',hostId:'host',state:'succeeded'}}),
      response({hostId:'host',eosId:eos,profilesChecked:1,archivesInspected:1,
        readiness:{blocked:false,blockers:[]},candidates:[copy],timeline:[]}));
    await approve.onclick();
    assert.ok(page.calls.at(-3).url.endsWith('/restore/execute'));
    assert.equal(JSON.parse(page.calls.at(-3).options.body).planId,'approved');
    assert.ok(page.calls.at(-2).url.endsWith('/jobs/job-1'));
    assert.ok(page.calls.at(-1).url.endsWith('/players/investigate'));
    assert.match(row.textContent,/The player was restored.*check the player in game/);
    assert.equal(find(row,'Review and restore'),undefined);
    page.done();
  }
});

test('survivor transfer filters use logical IDs, discard superseded results and flag uncertain archives', async () => {
  const page = harness(), eos = 'c'.repeat(32), slow = deferred();
  const report = {hostId:'host',eosId:eos,profilesChecked:2,archivesInspected:1,readiness:{blocked:true,blockers:[]},
    unreadableArchives:1,uncertainLeads:[{archiveName:'old.zip',reason:'Unknown owner'}],timeline:[]};
  page.reply(response([server('north','North'),server('south','South')]),
    response({hostId:'host',profileId:'north',players:[{name:'Alex',id:eos}]}),
    response({hostId:'host',profileId:'south',players:[]}),slow.promise,response(report));
  await page.connect();
  const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
  await open(box);
  await box.children[1].children[2].onclick();
  const root = box.children[2].children[0];
  root.children[0].value = 'alex';
  await root.children[1].onclick();
  const row = root.children[2].children[0].children[1].children[0];
  const options = row.children.find(c => c.tagName === 'details');
  await open(options);
  const [source,destination,incident,cluster] = options.children.slice(1).map(label => label.children[0]);
  source.value = '';
  destination.value = 'south';
  incident.value = '2026-12-19T12:15';
  cluster.checked = true;
  const find = row.children.find(c => c.tagName === 'button');
  const pending = find.onclick();
  assert.deepEqual(JSON.parse(page.calls.at(-1).options.body),{hostId:'host',eosId:eos,scope:'cluster',
    destinationProfileId:'south',incidentTimeUtc:new Date(incident.value).toISOString()});
  incident.value = '';
  incident.oninput();
  slow.resolve(response(report));
  await pending;
  assert.doesNotMatch(row.textContent,/old.zip|Checking saves/);
  await find.onclick();
  assert.match(row.textContent,/incomplete.*Not ready to restore.*Unverified leads.*old.zip.*Unknown owner/);
});

test('history cancels superseded reads, rejects mismatched ranges and expires with the session', async () => {
  const page = harness();
  const slow = deferred(), old = deferred();
  page.reply(response(running), slow.promise, response(history([[1000, 2]], '1h')));
  await page.connect();
  const box = historyOf(page, 'north');
  await open(box);
  box.buttons[1].onclick();
  assert.equal(page.calls[1].options.signal.aborted, true);
  slow.resolve(response({}, 401));
  await pause();
  assert.match(box.state.textContent, /couldn't be read/);
  page.reply(old.promise, response(running));
  box.buttons[2].onclick();
  await page.connect('second');
  assert.equal(page.calls[3].options.signal.aborted, true);
  old.resolve(response({}, 401));
  await pause();
  assert.deepEqual(page.delays(), [5000]);
  page.reply(response({}, 401));
  await open(historyOf(page, 'north'));
  assert.equal(page.cardinality(), 0);
  assert.deepEqual(page.delays(), []);
  page.done();
});

test('reg_f5_history_draws_three_charts_for_the_chosen_range_and_says_the_value_under_the_pointer', async () => {
  const page = harness();
  page.reply(response([server('north', 'North', 'Running')]));
  await page.connect();
  const box = historyOf(page, 'north');
  assert.equal(box.children[0].textContent, 'History');
  const ranges = box.children[1];
  assert.equal(ranges.getAttribute('aria-label'), 'Time range');
  assert.deepEqual(ranges.children.map(b => [b.textContent, b.getAttribute('aria-pressed')]),
    [['1 hour', 'true'], ['24 hours', 'false'], ['7 days', 'false'], ['30 days', 'false']]);
  assert.deepEqual(page.delays(), [5000], 'nothing is read until it is opened');

  const slow = deferred();
  page.reply(() => slow.promise);
  const opened = open(box);
  assert.equal(box.children[2].textContent, 'Reading the history…');
  slow.resolve(response(history([[1000, 1], [1060, 3], [3000, 2]])));
  await opened;
  await pause();
  assert.equal(page.calls.at(-1).url, '/api/v1/servers/north/history?range=1h&events=1');
  assert.equal(page.calls.at(-1).options.headers.Authorization, 'Bearer test password');
  assert.equal(box.children[2].textContent, '');
  const charts = box.children[3].children;
  assert.deepEqual(charts.map(chart => chart.children[0].textContent), ['Playersonline at once', 'CPUpercent of all cores', 'Memoryin RAM']);
  const svg = charts[0].children[1].children[1];
  assert.equal(svg.getAttribute('role'), 'img');
  assert.equal(svg.getAttribute('aria-label'), 'Players over the last 1 hour: Latest 2, peak 3, average 2');
  assert.deepEqual(charts[0].children[1].children[0].children.map(label => label.textContent), ['4', '0'], 'the scale reaches above the peak');
  assert.equal(charts[2].children[3].textContent, 'Latest 4.0 GB, peak 4.0 GB, average 4.0 GB');
  const times = charts[0].children[2].children.map(time => time.textContent);
  assert.equal(times.length, 3, 'a start, a middle and now');
  assert.equal(times[2], 'Now');
  assert.match(svg.children[0].getAttribute('d'), /^M\S+ \S+h0L\S+ \S+M/, 'the line breaks where no samples came');
  svg.getBoundingClientRect = () => ({ left: 0, width: 1000 });
  svg.onpointermove({ clientX: 0 });
  assert.match(charts[0].children[3].textContent, /: 1$/, 'the value under the pointer');
  svg.onpointerleave();
  assert.equal(charts[0].children[3].textContent, 'Latest 2, peak 3, average 2');
  assert.ok(page.delays().includes(60000), 'read again in a minute while open');

  page.reply(response(history([], '30d')));
  ranges.children[3].onclick();
  assert.equal(box.children[2].textContent, 'Reading the history…', 'a new range says it is loading');
  await pause();
  await pause();
  assert.equal(page.calls.at(-1).url, '/api/v1/servers/north/history?range=30d&events=1');
  assert.deepEqual(ranges.children.map(b => b.getAttribute('aria-pressed')), ['false', 'false', 'false', 'true']);
  assert.equal(box.children[2].textContent, 'No history yet for the last 30 days. It builds up while the server runs.');
  assert.equal(box.children[3].children.length, 0);
  page.done();
});

test('reg_f5_history_says_a_failed_read_tries_again_and_drops_an_answer_nobody_waits_for', async () => {
  const page = harness();
  page.reply(response([server('north', 'North', 'Running')]));
  await page.connect();
  const box = historyOf(page, 'north');
  page.reply(response({ error: 'history_unavailable' }, 503));
  await open(box);
  await pause();
  assert.equal(box.children[2].textContent, 'The history couldn\'t be read. Trying again in a minute.');
  page.reply(response({ ...history([[1000, 1]]), points: [{ at: 'soon', players: 1, cpu: 1, memory: 1 }] }));
  await page.fire(60000);
  await pause();
  assert.match(box.children[2].textContent, /couldn't be read/, 'an unreadable reply is a failure too');
  page.reply(response(history([[1000, 1]])));
  await page.fire(60000);
  await pause();
  assert.equal(box.children[3].children.length, 3, 'and it comes back by itself');

  // Closed while a read is out: its answer is dropped and nothing more is read.
  const slow = deferred();
  page.reply(() => slow.promise);
  const read = page.fire(60000);
  box.open = false;
  slow.resolve(response(history([], '1h')));
  await read;
  await pause();
  assert.equal(box.children[3].children.length, 3, 'the closed section kept what it had');
  assert.ok(!page.delays().includes(60000), 'and reads no more');
  page.done();
});

test('reg_f5_history_closed_and_opened_again_draws_only_the_newest_answer', async () => {
  const page = harness();
  page.reply(response([server('north', 'North', 'Running')]));
  await page.connect();
  const box = historyOf(page, 'north');
  const first = deferred(), second = deferred();
  page.reply(() => first.promise, () => second.promise);
  box.open = true;
  box.ontoggle();
  box.open = false;
  box.ontoggle();
  box.open = true;
  box.ontoggle();
  second.resolve(response(history([[1000, 7]])));
  await pause();
  await pause();
  assert.match(box.children[3].children[0].children[3].textContent, /^Latest 7,/);
  first.resolve(response(history([[1000, 1]])));
  await pause();
  await pause();
  assert.match(box.children[3].children[0].children[3].textContent, /^Latest 7,/, 'the older answer is dropped');
  assert.equal(page.delays().filter(delay => delay === 60000).length, 1, 'one refresh, from the newest read');
  page.done();
});

test('reg_f2_a_watch_only_key_keeps_the_history_usable_while_actions_stay_off', async () => {
  const page = harness();
  const refusal = { error: 'watch_only', message: 'This access key is Watch only.', fields: [] };
  const list = [server('north', 'North', 'Running')];
  page.reply(response(list), response({ manualCountdownMinutes: 0 }), response(refusal, 403), response(list));
  await page.connect();
  await page.button('north', 'Stop').onclick();
  await pause();
  assert.equal(page.dom.note.textContent, refusal.message);
  assert.equal(page.button('north', 'Stop').getAttribute('aria-disabled'), 'true');
  const box = historyOf(page, 'north');
  assert.ok(box.buttons.every(b => b.getAttribute('aria-disabled') === null && !b.title), 'the ranges stay on');
  page.reply(response(history([[1000, 1]])));
  await open(box);
  assert.equal(page.calls.at(-1).url, '/api/v1/servers/north/history?range=1h&events=1');
  page.reply(response(history([[1000, 1]], '24h')));
  box.buttons[1].onclick();
  await pause();
  assert.equal(page.calls.at(-1).url, '/api/v1/servers/north/history?range=24h&events=1');
  assert.equal(box.buttons[1].getAttribute('aria-pressed'), 'true');
  assert.equal(page.button('north', 'Update').getAttribute('aria-disabled'), 'true', 'actions stay off');
  page.done();
});

test('reg_vis_login_centers_note_separates_and_back_button_does_not_wrap', () => {
  assert.match(html, /main:has\(#login:not\(\[hidden\]\)\)\s*\{[^}]*margin:\s*72px auto 0;/);
  assert.match(html, /#login:not\(\[hidden\]\)\s*~\s*#note\s*\{[^}]*margin-top:\s*12px;/);
  assert.match(html, /#back\s*\{[^}]*white-space:\s*nowrap;[^}]*flex:\s*none;/);
});

async function openCommunityGuide(page, payload) {
  let blobSeq = 0;
  const blobs = new Map();
  const copied = [];
  const downloads = [];
  const revoked = [];
  const baseCreate = page.document.createElement;
  page.document.createElement = tag => {
    const el = baseCreate(tag);
    if (tag === 'a') {
      el.click = () => downloads.push({ href: el.href, download: el.download, ...blobs.get(el.href) });
    }
    return el;
  };
  page.page.navigator = { clipboard: { writeText: async text => { copied.push(text); } } };
  page.page.Blob = class {
    constructor(parts, opts) {
      this.text = parts.join('');
      this.type = opts?.type || '';
    }
  };
  page.page.URL = {
    createObjectURL: blob => {
      const url = 'blob:guide-' + (++blobSeq);
      blobs.set(url, { text: blob.text, type: blob.type });
      return url;
    },
    revokeObjectURL: url => { revoked.push(url); },
  };
  page.reply(response([server('north', 'North', 'Running')]), response(payload));
  await page.connect();
  const box = page.card('north').children.find(c => c.children[0]?.textContent === 'Server tools');
  await open(box);
  const trigger = box.children[1].children.find(b => b.textContent === 'Calendar and guide');
  await trigger.onclick();
  await pause();
  const panel = box.children[2].children[0].children[0];
  const [, status, content] = panel.children;
  const heading = content.children.findIndex(c => c.tagName === 'h3' && c.textContent === 'Community guide');
  const choices = content.children[heading + 2];
  const formats = content.children[heading + 3];
  const preview = content.children[heading + 4];
  const review = content.children[heading + 5];
  const approved = review.children[0];
  const actions = content.children[heading + 6];
  const notice = content.children[heading + 7];
  const toggleField = label => {
    const item = choices.children.find(c => c.textContent.trim().startsWith(label));
    assert.ok(item, `missing field ${label}`);
    const boxEl = item.children[0];
    assert.equal(boxEl.disabled, false, `field ${label} should be enabled`);
    boxEl.checked = !boxEl.checked;
    boxEl.onchange();
    return boxEl;
  };
  const chooseFormat = label => {
    const b = formats.children.find(c => c.textContent === label);
    assert.ok(b, `missing format ${label}`);
    b.onclick();
    return b;
  };
  const approve = () => {
    approved.checked = true;
    approved.onchange();
  };
  const action = label => actions.children.find(c => c.textContent === label);
  return { box, panel, status, content, choices, formats, preview, approved, actions, notice,
    copied, downloads, revoked, toggleField, chooseFormat, approve, action };
}

test('community guide previews exact Markdown, Discord and standalone HTML and exports locally only', async () => {
  const page = harness();
  const base = {
    id: 'north',
    hostTime: '2026-12-19 23:55 +10:00',
    map: 'TheIsland_WP',
    rates: [{ label: 'XP', value: 2.5 }, { label: 'Harvest', value: 3 }],
    events: [{ event: 'Winter Wonderland', from: '2026-12-19', until: '2027-01-05' }],
    mods: ['1234'],
    calendar: [{ at: '2026-12-20 02:00 +10:00', action: 'Temporary override expires' }],
    partial: false,
  };
  const guide = await openCommunityGuide(page, base);
  assert.equal(guide.preview.textContent, 'Select at least one field.');
  assert.equal(guide.approved.disabled, true);

  for (const label of ['Map', 'Delivered rates', 'Yearly events', 'Public mod links']) guide.toggleField(label);
  assert.equal(guide.approved.disabled, false);
  assert.equal(guide.action('Copy Markdown').disabled, true);
  assert.equal(guide.action('Save Markdown').disabled, true);
  assert.match(guide.preview.textContent, /Next planned live settings change at 2026\\-12\\-20 02\\:00 \\\+10\\:00/);

  guide.approve();
  const expectedMd = guide.preview.textContent;
  page.reply(response({ ...base, hostTime: '2026-12-19 23:56 +10:00' }), response(base));
  await guide.action('Copy Markdown').onclick();
  assert.equal(guide.copied.at(-1), expectedMd);
  await guide.action('Save Markdown').onclick();
  assert.equal(guide.downloads.at(-1).download, 'asa-community-guide.md');
  assert.equal(guide.downloads.at(-1).text, expectedMd);

  guide.chooseFormat('Discord');
  assert.equal(guide.approved.checked, false, 'switching format invalidates approval');
  assert.equal(guide.action('Copy Discord 1/1').disabled, true);
  guide.approve();
  const expectedDiscord = guide.preview.textContent;
  page.reply(response(base));
  await guide.action('Copy Discord 1/1').onclick();
  assert.equal(guide.copied.at(-1), expectedDiscord);

  guide.chooseFormat('Standalone HTML');
  assert.equal(guide.approved.checked, false, 'switching to HTML invalidates approval');
  const expectedHtml = guide.preview.textContent;
  assert.match(expectedHtml, /^<!doctype html>/);
  assert.match(expectedHtml, /default-src 'none'; base-uri 'none'; form-action 'none'/);
  assert.match(expectedHtml, /<p>Map · TheIsland_WP<\/p>/);
  assert.match(expectedHtml, /<a rel="noreferrer" href="https:\/\/www\.curseforge\.com\/projects\/1234">Mod 1234<\/a>/);
  guide.approve();
  page.reply(response(base));
  await guide.action('Save HTML').onclick();
  assert.equal(guide.downloads.at(-1).download, 'asa-community-guide.html');
  assert.equal(guide.downloads.at(-1).text, expectedHtml);
  assert.ok(page.calls.every(c => (c.options.method || 'GET') === 'GET'), 'export never posts automatically');
  page.done();
});

test('community guide neutralizes hostile markup, mentions, invalid fields and ignores extra secret fields', async () => {
  const page = harness();
  const hostile = {
    id: 'north',
    hostTime: '2026-12-19 12:00 +10:00',
    map: 'TheIsland_WP <img src=x onerror=alert(1)> @everyone',
    rates: [
      { label: 'XP @here *bold*', value: 2.5 },
      { label: 'Negative', value: -4 },
      { label: 'Missing', value: null },
    ],
    events: [{
      event: '<script>alert("x")</script> <@123> <@&456> <#789> "quoted" \'single\'',
      from: '2026-12-31',
      until: '2027-01-05',
    }],
    mods: ['1234', 'bad<script>', '0', '-5', '1234 @everyone'],
    calendar: [],
    partial: false,
    rconPassword: 'SecretRconValue',
    serverPassword: 'SecretJoinPassword',
    webhookUrl: 'https://discord.com/api/webhooks/99/secret',
  };
  const guide = await openCommunityGuide(page, hostile);
  for (const label of ['Map', 'Delivered rates', 'Yearly events', 'Public mod links']) guide.toggleField(label);
  guide.approve();
  page.reply(response(hostile));
  await guide.action('Copy Markdown').onclick();
  const md = guide.copied.at(-1);

  guide.chooseFormat('Discord');
  guide.approve();
  page.reply(response(hostile));
  await guide.action('Copy Discord 1/1').onclick();
  const discord = guide.copied.at(-1);

  guide.chooseFormat('Standalone HTML');
  guide.approve();
  page.reply(response(hostile));
  await guide.action('Save HTML').onclick();
  const htmlOut = guide.downloads.at(-1).text;

  for (const text of [md, discord]) {
    // An escaped \<img is visible text. An even number of backslashes
    // before the opening bracket would allow the tag through.
    assert.doesNotMatch(text, /(?:^|[^\\])(?:\\\\)*<(?:img|script)/i);
    for (const raw of ['@everyone', '@here', '<@123>', '<@&456>', '<#789>']) {
      assert.ok(!text.includes(raw), `unescaped ${raw} in Markdown/Discord`);
    }
  }
  for (const text of [md, discord, htmlOut]) {
    for (const leaked of ['SecretRconValue', 'SecretJoinPassword', 'webhooks/99', 'bad<script>', 'Negative', 'Missing']) {
      assert.ok(!text.includes(leaked), `unexpected ${leaked} in output`);
    }
    assert.ok(text.includes('https://www.curseforge.com/projects/1234'));
  }
  assert.ok(!htmlOut.includes('<img') && !htmlOut.includes('<script'));
  assert.ok(htmlOut.includes('&lt;img') && htmlOut.includes('&lt;script'));
  assert.ok(htmlOut.includes('&quot;quoted&quot;') && htmlOut.includes('&#39;single&#39;'));
  assert.ok(!htmlOut.includes('\u200b'), 'HTML should not contain Markdown zero-width mention spacers');
  page.done();
});

test('community guide Discord chunks stay within 2000 UTF-16 units without splitting escapes, mentions or emoji', async () => {
  const page = harness();
  const hasLoneSurrogate = text => {
    for (let i = 0; i < text.length; i++) {
      const code = text.charCodeAt(i);
      if (code >= 0xd800 && code <= 0xdbff) {
        const next = text.charCodeAt(i + 1);
        if (!(next >= 0xdc00 && next <= 0xdfff)) return true;
        i++;
      } else if (code >= 0xdc00 && code <= 0xdfff) return true;
    }
    return false;
  };
  const longData = {
    id: 'north',
    hostTime: '2026-12-19 12:00 +10:00',
    map: 'TheIsland_WP',
    rates: [],
    events: [
      { event: 'a'.repeat(1999) + '# Heading', from: '2026-12-19', until: '2026-12-20' },
      { event: 'b'.repeat(1999) + '@everyone', from: '2026-12-19', until: '2026-12-20' },
      { event: '🦖'.repeat(1001), from: '2026-12-19', until: '2026-12-20' },
    ],
    mods: ['1001', '1002'],
    calendar: [],
    partial: false,
  };
  const guide = await openCommunityGuide(page, longData);
  guide.toggleField('Yearly events');
  guide.toggleField('Public mod links');
  guide.chooseFormat('Discord');
  guide.approve();
  const buttons = [...guide.actions.children];
  assert.ok(buttons.length >= 6, `expected chunked Discord parts, got ${buttons.length}`);
  for (let i = 0; i < buttons.length; i++) {
    assert.equal(buttons[i].textContent, `Copy Discord ${i + 1}/${buttons.length}`);
    page.reply(response(longData));
    await buttons[i].onclick();
  }
  assert.equal(guide.copied.length, buttons.length);
  for (const chunk of guide.copied) {
    assert.ok(chunk.length > 0 && chunk.length <= 2000, `chunk length ${chunk.length}`);
    assert.equal(hasLoneSurrogate(chunk), false, 'chunk split a UTF-16 surrogate pair');
    assert.equal(chunk.endsWith('\\'), false, 'chunk split a Markdown backslash escape');
    assert.equal(chunk.endsWith('@'), false, 'chunk split a Discord mention neutralizer');
    assert.equal(chunk.includes('@everyone'), false, 'chunk contains raw @everyone');
    assert.equal(chunk.startsWith('# '), false, 'chunk starts with unescaped heading');
  }
  page.done();
});

test('community guide invalidates stale approvals across overnight changes, overrides, drift, access loss and detach', async () => {
  const base = {
    id: 'north',
    hostTime: '2026-12-19 23:55 +10:00',
    map: 'TheIsland_WP',
    rates: [{ label: 'XP', value: 4 }],
    events: [{ event: 'Winter Wonderland', from: '2026-12-19', until: '2027-01-05' }],
    mods: ['1234'],
    calendar: [{ at: '2026-12-20 02:00 +10:00', action: 'Temporary override expires' }],
    partial: false,
  };
  const cases = [
    ['overnight', response({ ...base, hostTime: '2026-12-20 00:01 +10:00' }), /Guide data changed/],
    ['offset', response({ ...base, hostTime: '2026-12-19 23:55 +11:00' }), /Guide data changed/],
    ['override', response({ ...base, calendar: [] }), /Guide data changed/],
    ['rates', response({ ...base, rates: [{ label: 'XP', value: 2 }] }), /Guide data changed/],
    ['restricted', response({ error: 'permission_required' }, 403), /Unable to verify access/],
    ['wrong-id', response({ ...base, id: 'south' }), /Unable to verify access/],
    ['signout', response({}, 401), null],
  ];
  for (const [name, freshReply, pattern] of cases) {
    const page = harness();
    const guide = await openCommunityGuide(page, base);
    guide.toggleField('Map');
    guide.approve();
    assert.equal(guide.approved.checked, true, name);
    guide.toggleField('Delivered rates');
    assert.equal(guide.approved.checked, false, `changing selection must clear approval (${name})`);
    guide.approve();
    page.reply(freshReply);
    await guide.action('Copy Markdown').onclick();
    assert.equal(guide.copied.length, 0, `stale export must not copy (${name})`);
    if (pattern) {
      assert.equal(guide.approved.checked, false, name);
      assert.equal(guide.content.children.length, 0, name);
      assert.match(guide.status.textContent, pattern, name);
    } else {
      assert.equal(page.dom.login.hidden, false, '401 must sign out');
    }
    page.done();
  }

  // Closing the tools panel while recheck is in flight cancels export.
  const page = harness();
  const guide = await openCommunityGuide(page, base);
  guide.toggleField('Map');
  guide.approve();
  const inflight = deferred();
  page.reply(() => inflight.promise);
  const clicking = guide.action('Copy Markdown').onclick();
  guide.box.open = false;
  guide.box.ontoggle();
  inflight.resolve(response(base));
  await clicking;
  assert.equal(guide.copied.length, 0, 'detached panel must not copy after late reply');
  page.done();
});
