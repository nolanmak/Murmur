const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
// Only the pure functions are called, so the page behind them can be nothing.
const nothing = new Proxy(function () {}, {get: (_, k) => (k === Symbol.toPrimitive ? () => '' : nothing), set: () => true, apply: () => nothing, construct: () => nothing});
const ctx = vm.createContext({document: nothing, window: {location: {search: ''}}, localStorage: {getItem: () => null}, URLSearchParams, Date, Intl, Set, Map, setInterval() {}, clearInterval() {}, setTimeout() {}, clearTimeout() {}, fetch: nothing, WebSocket: nothing});
vm.runInContext(fs.readFileSync(path.join(__dirname, '../../ui/app.js'), 'utf8'), ctx);

test('money reads as money at any size and never as free when it was not', () => {
  for (const [micros, shown] of [[186000, '$0.19'], [8400000, '$8.40'], [1234567890, '$1,234.57'], [4000, 'under $0.01'], [1, 'under $0.01']]) {
    assert.equal(ctx.dollars(micros), shown);
  }
});

test('a meeting shows its cost only when a paid engine recorded one', () => {
  assert.equal(ctx.summaryCostLine({cost_micros: 186000}),
    'Cost: about $0.19 at Anthropic list prices, for this meeting’s title, document and every version of its summary.');
  // Subscriptions, on-device models and summaries from before costs were kept.
  for (const detail of [{}, {cost_micros: null}, {cost_micros: 0}]) {
    assert.equal(ctx.summaryCostLine(detail), null);
  }
});

test('the monthly total is set beside a flat-rate plan', () => {
  const line = ctx.monthlySpendLine({engine: 'anthropic', month_cost_micros: 8400000});
  assert.match(line, /^About \$8\.40 this month \(UTC\)/);
  assert.match(line, /A flat-rate meeting app is about \$14 a month/);
  assert.match(line, /Your Anthropic bill is the exact figure/);
  assert.match(ctx.monthlySpendLine({engine: 'anthropic', month_cost_micros: 0}), /^Nothing spent this month/);
  // Spent earlier in the month, before switching to a subscription.
  assert.match(ctx.monthlySpendLine({engine: 'claude-cli', month_cost_micros: 100000}), /^About \$0\.10/);
  for (const engine of ['claude-cli', 'codex-cli', 'local-installed', 'off', 'none']) {
    assert.equal(ctx.monthlySpendLine({engine, month_cost_micros: 0}), null, engine);
  }
});
