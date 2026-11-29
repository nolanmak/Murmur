// Share by email composer (#372 D2-D9, D18).
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');

function rig(answers) {
  class Node {
    constructor(tag) {
      this.tagName = tag; this.children = []; this.listeners = {}; this.hidden = false; this.disabled = false;
      this.textContent = ''; this.value = ''; this.checked = false; this.attrs = {}; this.parentNode = null;
      this.classList = { add: (c) => { this.className = (this.className || '') + ' ' + c; } };
    }
    get isConnected() { for (let x = this; x; x = x.parentNode) if (x.tagName === 'body') return true; return false; }
    get firstChild() { return this.children[0] || null; }
    appendChild(n) { if (typeof n === 'string') { const t = new Node('#text'); t.textContent = n; n = t; } n.parentNode = this; this.children.push(n); return n; }
    append(...ns) { ns.forEach((n) => this.appendChild(n)); }
    insertBefore(n, ref) { n.parentNode = this; const i = this.children.indexOf(ref); this.children.splice(i < 0 ? this.children.length : i, 0, n); return n; }
    replaceChildren(...ns) { this.children = []; ns.forEach((n) => this.appendChild(n)); }
    remove() { if (this.parentNode) { this.parentNode.children = this.parentNode.children.filter((c) => c !== this); this.parentNode = null; } }
    setAttribute(k, v) { this.attrs[k] = v; }
    addEventListener(k, fn) { (this.listeners[k] ||= []).push(fn); }
    fire(k, ev) { return Promise.all((this.listeners[k] || []).map((fn) => fn(ev || {}))); }
    async click() { if (!this.disabled) return this.fire('click'); }
    focus() { this.focused = true; }
    querySelectorAll(sel) { const tag = sel; const out = []; const walk = (n) => { n.children.forEach((c) => { if (c.tagName === tag) out.push(c); walk(c); }); }; walk(this); return out; }
  }
  const body = new Node('body');
  const requests = [];
  const intervals = [];
  let confirmAnswer = true;
  const ctx = vm.createContext({
    document: {
      createElement: (t) => new Node(t),
      createTextNode: (t) => { const n = new Node('#text'); n.textContent = t; return n; },
      hidden: false,
      querySelector: () => null,
    },
    window: { confirm: () => confirmAnswer },
    crypto: { randomUUID: (() => { let i = 0; return () => '00000000-0000-4000-8000-' + String(++i).padStart(12, '0'); })() },
    setTimeout: (fn) => { fn(); return 1; },
    clearTimeout: () => {},
    setInterval: (fn) => { intervals.push(fn); return intervals.length; },
    clearInterval: () => {},
    navigator: {},
    Date,
  });
  ctx.say = (m) => { ctx.said = m; };
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../../ui/share.js'), 'utf8'), ctx);
  const api = async (url, options) => {
    const req = { url, method: options?.method || 'GET', body: options?.body ? JSON.parse(options.body) : undefined };
    requests.push(req);
    const a = answers(req);
    if (a instanceof Error) throw a;
    return JSON.parse(JSON.stringify(a));
  };
  const all = (n = body) => [n, ...n.children.flatMap((c) => all(c))];
  const visible = (n) => { for (let x = n; x; x = x.parentNode) if (x.hidden) return false; return true; };
  const button = (label) => all().find((n) => n.tagName === 'button' && visible(n) && n.textContent.startsWith(label));
  const text = () => all().filter(visible).map((x) => x.textContent).join(' | ');
  const flush = () => new Promise((r) => setImmediate(r));
  return { ctx, body, requests, intervals, api, all, button, text, flush, setConfirm: (v) => { confirmAnswer = v; } };
}

const DRAFT = {
  sender: 'me@ship.ai', title: 'Sync', subject: 'Notes: Sync (2026-11-28)',
  summary_id: 's1', summary_body: '## Summary\n- Ship it', has_notes: false, transcript_available: true,
  invitees: [{ address: 'ana@ship.ai', name: 'Ana' }, { address: 'guest@gmail.com' }],
};

function err(status, code, index) { const e = new Error('request failed'); e.status = status; e.code = code; if (index !== undefined) e.index = index; return e; }

async function open(answers) {
  const r = rig(answers);
  r.ctx.FOTWShare.compose('m1', r.body, r.api, () => { r.closed = true; });
  await r.flush();
  return r;
}

test('the composer fills the body from the summary and adds invitees in one click', async () => {
  const r = await open((q) => (q.url.endsWith('/share/draft') ? DRAFT : {}));
  assert.match(r.text(), /From me@ship\.ai/);
  const body = r.all().find((n) => n.tagName === 'textarea');
  assert.equal(body.value, '## Summary\n- Ship it');
  await r.button('Add all invitees (2)').click();
  assert.ok(r.button('Send to 2 people'));
});

test('new or external recipients need a second click, and only that click sends', async () => {
  const r = await open((q) => {
    if (q.url.endsWith('/share/draft')) return DRAFT;
    if (q.body && q.body.dry_run) return { to: ['ana@ship.ai', 'guest@gmail.com'], new: [1], external: [1] };
    if (q.url.endsWith('/share')) return { share_id: 'x', state: 'sent' };
    return {};
  });
  await r.button('Add all invitees').click();
  await r.button('Send to 2 people').click();
  await r.flush();
  assert.equal(r.requests.filter((q) => q.url.endsWith('/share') && !q.body.dry_run).length, 0, 'nothing sent yet');
  assert.match(r.text(), /guest@gmail\.com \(never emailed from here, outside your domain\)/);
  await r.button('Yes, send').click();
  await r.flush();
  const sends = r.requests.filter((q) => q.url.endsWith('/share') && !q.body.dry_run);
  assert.equal(sends.length, 1);
  assert.deepEqual(sends[0].body.to, ['ana@ship.ai', 'guest@gmail.com']);
  assert.deepEqual(sends[0].body.include, { summary: true, transcript: true, notes: false });
  assert.equal(sends[0].body.summary_id, 's1');
  assert.equal(sends[0].body.client_token, sends[0].body.client_token.toLowerCase());
  assert.ok(r.closed, 'a sent email closes the composer');
  assert.equal(r.ctx.said, 'Sent to 2 people.');
});

test('a failed send keeps the email and uses a fresh token next time', async () => {
  let n = 0;
  const r = await open((q) => {
    if (q.url.endsWith('/share/draft')) return DRAFT;
    if (q.body && q.body.dry_run) return { to: ['ana@ship.ai'], new: [], external: [] };
    if (q.url.endsWith('/share')) { n += 1; return n === 1 ? { share_id: 'a', state: 'failed', error_code: 'refused_http_400' } : { share_id: 'b', state: 'sent' }; }
    return {};
  });
  const input = r.all().find((x) => x.tagName === 'input' && x.attrs['aria-label'] === 'Recipients');
  input.value = 'Ana <ANA@ship.ai>';
  await input.fire('keydown', { key: 'Enter', preventDefault() {} });
  await r.button('Send to 1 person').click();
  await r.flush();
  assert.match(r.text(), /Not sent \(refused_http_400\)/);
  assert.ok(!r.closed);
  await r.button('Send to 1 person').click();
  await r.flush();
  const tokens = r.requests.filter((q) => q.url.endsWith('/share') && !q.body.dry_run).map((q) => q.body.client_token);
  assert.equal(tokens.length, 2);
  assert.notEqual(tokens[0], tokens[1]);
  assert.deepEqual(r.requests.find((q) => q.body && !q.body.dry_run).body.to, ['ana@ship.ai'], 'pasted name stripped to the address');
});

test('an unknown outcome disables Send and offers to copy the body', async () => {
  const r = await open((q) => {
    if (q.url.endsWith('/share/draft')) return DRAFT;
    if (q.body && q.body.dry_run) return { to: ['ana@ship.ai'], new: [], external: [] };
    if (q.url.endsWith('/share')) return { share_id: 'a', state: 'unknown', error_code: 'timeout' };
    return {};
  });
  await r.button('Add all invitees').click();
  await r.button('Send to 2 people').click();
  await r.flush();
  assert.match(r.text(), /May or may not have been sent/);
  assert.ok(r.button('Send').disabled);
  assert.ok(r.button('Copy body'));
});

test('a new summary shows a reload banner instead of overwriting edits', async () => {
  let current = 's1';
  const r = await open((q) => {
    if (q.url.endsWith('/share/draft')) return current === 's1' ? DRAFT : { ...DRAFT, summary_id: 's2', summary_body: 'Steered' };
    if (q.url.endsWith('/summary/current')) return { summary_id: current, version: 2 };
    return {};
  });
  const body = r.all().find((n) => n.tagName === 'textarea');
  body.value = 'my edits';
  await body.fire('input');
  current = 's2';
  await r.intervals[0]();
  assert.equal(body.value, 'my edits');
  assert.match(r.text(), /The summary changed/);
  await r.button('Reload from summary').click();
  await r.flush();
  assert.equal(body.value, 'Steered');
});

test('a bad address points at its chip', async () => {
  const r = await open((q) => {
    if (q.url.endsWith('/share/draft')) return DRAFT;
    if (q.body && q.body.dry_run) return err(400, 'invalid_recipient', 0);
    return {};
  });
  const input = r.all().find((x) => x.tagName === 'input' && x.attrs['aria-label'] === 'Recipients');
  input.value = 'not-an-address';
  await input.fire('keydown', { key: 'Enter', preventDefault() {} });
  await r.button('Send to 1 person').click();
  await r.flush();
  assert.match(r.text(), /not a plain email address/);
  assert.match(r.all().find((n) => (n.className || '').includes('share-chip ') || n.className === 'share-chip share-chip-bad').className, /share-chip-bad/);
});

test('no mail account shows the setup form', async () => {
  const r = await open((q) => (q.url.endsWith('/share/draft') ? err(409, 'mail_not_configured') : { ok: true }));
  assert.match(r.text(), /Point it at a gws profile/);
  assert.ok(r.button('Save mail account'));
});

test('typed entries split on separators but keep "Name <address>" whole', () => {
  const r = rig(() => ({}));
  assert.deepEqual(
    [...r.ctx.FOTWShare.entries('Ana Ruiz <ana@x.co>, bo@x.co cy@x.co;\nDee <d@x.co>')],
    ['Ana Ruiz <ana@x.co>', 'bo@x.co', 'cy@x.co', 'Dee <d@x.co>'],
  );
  assert.equal(r.ctx.FOTWShare.bare('Ana Ruiz <ANA@x.co>'), 'ana@x.co');
});

test('Talk recognises a provider from the engine as well as the newer policy field', () => {
  const r = rig(() => ({}));
  const t = r.ctx.FOTWShare.talkUsesProvider;
  // The older settings shape: no `policy`, the engine named in status.
  assert.equal(t({ settings: { cli_enabled: true, cli_kind: 'claude' }, status: { engine: 'claude-cli' } }, 'claude'), true);
  assert.equal(t({ settings: { policy: 'anthropic' }, status: {} }, 'claude'), true);
  assert.equal(t({ settings: { policy: 'codex_cli' }, status: { engine: 'codex-cli' } }, 'codex'), true);
  assert.equal(t({ settings: { cli_kind: 'claude' }, status: { engine: 'claude-cli' } }, 'codex'), false);
  assert.equal(t({ settings: { policy: 'off' }, status: { engine: null } }, 'claude'), false);
  assert.equal(t(null, 'claude'), false);
});

test('the main Send button hides while the second confirmation is showing', async () => {
  const r = await open((q) => {
    if (q.url.endsWith('/share/draft')) return DRAFT;
    if (q.body && q.body.dry_run) return { to: ['guest@gmail.com'], new: [0], external: [0] };
    return {};
  });
  const input = r.all().find((x) => x.tagName === 'input' && x.attrs['aria-label'] === 'Recipients');
  input.value = 'guest@gmail.com';
  await input.fire('keydown', { key: 'Enter', preventDefault() {} });
  await r.button('Send to 1 person').click();
  await r.flush();
  assert.ok(r.button('Yes, send'));
  assert.equal(r.button('Send to 1 person'), undefined, 'one send button at a time');
  await r.button('Go back').click();
  assert.ok(r.button('Send to 1 person'));
});
