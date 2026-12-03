// Run with PLAYWRIGHT_MODULE and CHROMIUM_EXECUTABLE pointing to local installs.
// Arguments are the screenshot directory and the optional baseline Git revision.
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const [output, baseline] = process.argv.slice(2);
const ui = path.resolve(__dirname, '../../ui');
const origin = 'http://127.0.0.1:8737';
const date = Date.UTC(2026, 10, 18, 16);
const meetings = [
  ['planning', 'Roadmap and release planning'],
  ['design', 'Design review'],
  ['research', 'Customer research debrief'],
  ['retro', 'November retrospective'],
].map(([id, title], index) => ({
  id, title, started_at_ms: date - index * 86400000, duration_ms: (34 - index * 5) * 60000, state: 'ready',
}));
const note = { revision: 1, anchors: [], body_md: 'Bring the revised checklist to Thursday’s review.\n\nConfirm the rollout owner before the pilot.' };
const segments = [
  'Let’s keep the first rollout to the pilot team and review their feedback on Thursday.',
  'I’ll update the checklist and make sure support has the draft by Wednesday.',
  'Good. We can widen the rollout once the accessibility pass is complete.',
].map((text, idx) => ({ idx, text, channel: idx === 1 ? 'mic' : 'system', start_ms: idx * 8000, end_ms: idx * 8000 + 4000 }));

async function capture(mode, width, revision) {
  const args = ['--disable-background-networking', '--no-proxy-server'];
  if (process.env.CHROMIUM_SINGLE_PROCESS) args.push('--single-process');
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_EXECUTABLE, args });
  const context = await browser.newContext({ colorScheme: mode, viewport: { width, height: 1000 } });
  try {
    const page = await context.newPage();
    let recording = false;
    let copied = '';
    const errors = [];
    page.on('pageerror', error => errors.push(error.stack));
    await page.addInitScript(() => {
      localStorage.setItem('fotw.token', 'synthetic-fixture');
    });
    await page.exposeFunction('recordCopy', value => { copied = value; });
    await page.addInitScript(() => {
      Object.defineProperty(navigator, 'clipboard', { value: {
        write: async items => window.recordCopy(await (await items[0].getType('text/plain')).text()),
        writeText: async value => window.recordCopy(value),
      } });
    });
    // Fulfill every request in process. The origin is never contacted.
    await page.routeWebSocket('**/*', socket => {
      if (!socket.url().startsWith('ws://127.0.0.1:8737/api/stream?')) socket.close();
    });
    await page.route('**/*', async route => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) return route.abort();
      const name = url.pathname;
      if (name === '/' || name.startsWith('/assets/')) {
        const file = name === '/' ? 'index.html' : path.basename(name);
        const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml' };
        const body = revision
          ? execFileSync('git', ['show', `${revision}:crates/fotw-web/ui/${file}`], { cwd: ui })
          : fs.readFileSync(path.join(ui, file));
        return route.fulfill({ contentType: types[path.extname(file)], body });
      }
      const live = { state: 'recording', session_id: 'live-b', started_at_ms: Date.now() - 90000,
        capture_health: { system: { state: 'healthy' }, mic: { state: 'healthy' } } };
      let json;
      if (name === '/api/ws-ticket') json = { ticket: 'synthetic-fixture' };
      if (name.endsWith('/document')) {
        const { action } = route.request().postDataJSON();
        json = { document: action === 'load' ? null : {
          title: meetings[0].title, markdown: 'Pilot rollout checklist', started_at_ms: date,
          excerpts: [], review_notes: [], audience: "Pilot team", source_segments: 0,
        }, revision: action === 'load' ? 0 : 1, automatic: false };
      }
      if (name === '/api/meetings') json = { meetings };
      if (name === '/api/search') json = { hits: meetings.filter(m => m.title.toLowerCase().includes(url.searchParams.get('q').toLowerCase()))
        .map(m => ({ meeting_id: m.id, meeting_title: m.title, source: 'title', snippet: m.title })) };
      const meeting = meetings.find(m => name === '/api/meetings/' + m.id);
      if (meeting) json = {
        meeting, segments,
        summary_md: '## Decisions\n\nThe pilot team will receive the first rollout. A wider release follows the accessibility review.\n\n## Next steps\n\n- Update the rollout checklist by Wednesday.\n- Review pilot feedback on Thursday.',
      };
      if (name === '/api/meetings/planning/notes' || name === '/api/meetings/design/notes') json = note;
      if (name === '/api/recording/status') json = recording ? live : { state: 'idle' };
      if (name === '/api/recording/start') { recording = true; json = live; }
      if (name === '/api/recording/stop') { recording = false; json = { state: 'finishing', session_id: 'live-b', elapsed_ms: 90000 }; }
      return json ? route.fulfill({ json }) : route.fulfill({ status: 404, json: {} });
    });
    await page.goto(origin);
    const row = page.getByRole('button', { name: /Roadmap and release planning/ });
    await row.focus();
    await page.keyboard.press('Tab');
    await page.keyboard.press('Shift+Tab');
    assert.equal(await row.evaluate(el => el.matches(':focus-visible')), true);
    await page.keyboard.press('Enter');
    await page.getByRole('heading', { name: meetings[0].title }).waitFor();
    await page.getByText('Saved', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Start' }).waitFor();
    await page.evaluate(() => {
      document.activeElement.blur();
      document.scrollingElement.scrollTop = 0;
    });
    await page.screenshot({ path: path.join(output, `${revision ? 'before' : 'after'}-${mode}-${width}.png`) });
    assert.deepEqual(errors, []);
    if (revision) return;

    // A 390px window at 200% zoom has 195 CSS pixels available for reflow.
    // Resize to that effective width without relying on native browser chrome.
    if (width === 390) await page.setViewportSize({ width: 195, height: 500 });
    const search = page.getByRole('searchbox');
    await search.fill('design');
    await page.getByRole('button', { name: /Design review/ }).waitFor();
    await row.waitFor({ state: 'detached' });
    await search.fill('no results');
    await page.getByText('No matches.', { exact: true }).waitFor();
    await search.clear();
    await row.waitFor();
    assert.equal(await row.getAttribute('aria-current'), 'true');
    await page.getByRole('button', { name: 'Copy transcript', exact: true }).click();
    await page.waitForFunction(() => document.getElementById('status').textContent.includes('Copied'));
    assert.match(copied, /pilot team/);
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('button', { name: 'Create & download .md', exact: true }).click(),
    ]);
    assert.equal(download.suggestedFilename(), meetings[0].title + '.md');
    assert.match(fs.readFileSync(await download.path(), 'utf8'), /Pilot rollout checklist/);

    await page.locator('#consent').check();
    await page.getByRole('button', { name: 'Start', exact: true }).press('Enter');
    await page.getByRole('heading', { name: 'Recording', exact: true }).waitFor();
    await row.press('Enter');
    await page.getByRole('heading', { name: meetings[0].title }).waitFor();
    const back = page.getByRole('button', { name: 'Return to recording' });
    await page.evaluate(() => appendDeltas([{
      meeting_id: 'live-b', idx: 1, start_ms: 1000, end_ms: 1500,
      is_final: true, channel: 'mic', text: 'Live fixture line',
    }]));
    assert.doesNotMatch(await page.locator('#segments').innerText(), /Live fixture line/);
    await back.press('Enter');
    await page.getByRole('heading', { name: 'Recording', exact: true }).waitFor();
    assert.match(await page.locator('#segments').innerText(), /Live fixture line/);
    await page.getByRole('button', { name: 'Stop', exact: true }).press('Enter');
    await page.getByRole('button', { name: 'Start', exact: true }).waitFor();
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
}

(async () => {
  fs.mkdirSync(output, { recursive: true });
  for (const mode of ['light', 'dark']) {
    for (const width of [390, 768, 1440]) {
      if (baseline) await capture(mode, width, baseline);
      await capture(mode, width);
      console.log(mode, width, 'passed');
    }
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
