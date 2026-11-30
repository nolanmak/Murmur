// Share by email (#372 D2-D9, D17, D18): the composer, the share history
// line, and the summary-freshness poll that lets a Talk session's
// save_summary show up without a reload.
//
// Everything here is built with createElement/textContent: summaries,
// names and subjects are untrusted text and never reach innerHTML.
(function () {
  'use strict';

  const POLL_MS = 5000;
  const SUGGEST_DEBOUNCE_MS = 300;

  const ERRORS = {
    mail_not_configured: 'Set up the mail account below first.',
    bad_token: 'Something went wrong preparing this email. Close it and try again.',
    invalid_recipient: 'One of the addresses is not a plain email address.',
    too_many_recipients: 'At most 50 people per email.',
    no_recipients: 'Add at least one person.',
    body_too_large: 'The body is too long (256 KB max).',
    attachments_too_large: 'The attachments are too large.',
    attachment_unavailable: 'An attachment you picked is not available for this meeting.',
    empty_subject: 'Add a subject.',
    not_found: 'That meeting no longer exists.',
    token_reused: 'Close this email and start again.',
    release_enabled_use_release_settings: 'Release is on: change the mail account in Release settings.',
    settings_unreadable: 'The saved mail settings could not be read.',
    store_unavailable: 'The library is busy. Try again.',
  };

  const STATE_TEXT = {
    sending: 'Sending…',
    sent: 'Sent',
    failed: 'Not sent',
    unknown: 'May or may not have been sent. Check Gmail Sent before sending again.',
  };

  function el(tag, text, cls) {
    const n = document.createElement(tag);
    if (text != null) n.textContent = String(text);
    if (cls) n.className = cls;
    return n;
  }

  function button(label, onClick, cls) {
    const b = el('button', label, cls || 'copy');
    b.type = 'button';
    b.addEventListener('click', onClick);
    return b;
  }

  function errorText(e) {
    const code = e && e.code ? String(e.code) : '';
    if (ERRORS[code]) return ERRORS[code];
    if (code.startsWith('gws_unavailable')) return 'Google login problem (' + code + '). Run gws auth login for the mail account.';
    if (code) return 'Not sent (' + code + ').';
    return 'Something went wrong.';
  }

  function uuid() {
    if (globalThis.crypto && crypto.randomUUID) return crypto.randomUUID();
    const b = new Uint8Array(16);
    crypto.getRandomValues(b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    const h = Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
    return h.slice(0, 8) + '-' + h.slice(8, 12) + '-' + h.slice(12, 16) + '-' + h.slice(16, 20) + '-' + h.slice(20);
  }

  // "Name <a@b.co>" or a bare address → the bare address, lowercased.
  function bare(raw) {
    const s = String(raw || '').trim();
    const m = s.match(/<([^<>]+)>\s*$/);
    return (m ? m[1] : s).trim().toLowerCase();
  }

  // Split typed or pasted text into entries: commas, semicolons and newlines
  // always separate; spaces separate only bare addresses, so
  // "Ana Ruiz <ana@x.co>" stays one entry.
  function entries(text) {
    return String(text || '')
      .split(/[,;\n]+/)
      .flatMap((part) => (part.includes('<') ? [part] : part.split(/\s+/)))
      .map((s) => s.trim())
      .filter(Boolean);
  }

  // Whether the summary settings already send meetings to the provider a
  // Talk client uses (#372 R-B2). Reads the engine actually in force as well
  // as the newer `policy` field: older settings carry only `cli_kind`.
  const TALK_PROVIDERS = {
    claude: { policies: ['anthropic', 'claude_cli'], engines: ['anthropic', 'claude-cli'] },
    codex: { policies: ['codex_cli'], engines: ['codex-cli'] },
  };
  function talkUsesProvider(body, client) {
    const p = TALK_PROVIDERS[client];
    if (!p || !body) return false;
    const policy = (body.settings && body.settings.policy) || '';
    const engine = (body.status && body.status.engine) || '';
    return p.policies.includes(policy) || p.engines.includes(engine);
  }

  function post(api, path, body) {
    return api(path, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
    });
  }

  // ---------------------------------------------------------------- composer

  function compose(meetingId, host, api, onDone) {
    const base = '/api/meetings/' + encodeURIComponent(meetingId);
    const root = el('section', null, 'share-composer');
    root.setAttribute('aria-label', 'Email this meeting');
    host.appendChild(root);
    root.appendChild(el('h3', 'Email this meeting'));
    const status = el('p', 'Loading…', 'meta');
    status.setAttribute('role', 'status');
    root.appendChild(status);

    let token = uuid();
    let draft = null;
    let loadedSummaryId = null;
    let busy = false;
    let pollTimer = null;
    const chips = [];

    function close() {
      if (pollTimer) clearInterval(pollTimer);
      root.remove();
      if (onDone) onDone();
    }

    api(base + '/share/draft').then(build, (e) => {
      if (e && e.code === 'mail_not_configured') return mailAccountForm();
      status.textContent = errorText(e);
      root.appendChild(button('Close', close));
    });

    function mailAccountForm() {
      status.textContent = 'Share sends through your own Google login with the gws CLI. Point it at a gws profile.';
      const dir = el('input');
      dir.placeholder = 'gws profile directory (GOOGLE_WORKSPACE_CLI_CONFIG_DIR)';
      const bin = el('input');
      bin.placeholder = 'gws binary (optional)';
      [dir, bin].forEach((i) => { i.type = 'text'; i.className = 'share-input'; root.appendChild(i); });
      root.appendChild(button('Save mail account', async () => {
        try {
          await post(api, '/api/settings/mail-account', { gws_profile_dir: dir.value, gws_binary: bin.value });
          root.remove();
          compose(meetingId, host, api, onDone);
        } catch (e) {
          status.textContent = errorText(e);
        }
      }));
      root.appendChild(button('Cancel', close));
    }

    function build(d) {
      draft = d;
      loadedSummaryId = d.summary_id || null;
      status.textContent = 'From ' + d.sender;

      // Recipients.
      const toRow = el('div', null, 'share-to');
      const chipBox = el('div', null, 'share-chips');
      const input = el('input');
      input.type = 'text';
      input.className = 'share-input';
      input.placeholder = 'Add people (name or email)';
      input.setAttribute('aria-label', 'Recipients');
      input.setAttribute('autocomplete', 'off');
      const list = el('ul', null, 'share-suggestions');
      list.hidden = true;
      toRow.append(chipBox, input, list);
      root.appendChild(toRow);

      function renderChips() {
        chipBox.replaceChildren(...chips.map((c, i) => {
          const chip = el('span', c.name ? c.name + ' <' + c.address + '>' : c.address, 'share-chip');
          chip.title = c.address;
          const x = button('×', () => { chips.splice(i, 1); renderChips(); }, 'share-chip-x');
          x.setAttribute('aria-label', 'Remove ' + c.address);
          chip.appendChild(x);
          return chip;
        }));
        sendBtn.textContent = chips.length ? 'Send to ' + chips.length + (chips.length === 1 ? ' person' : ' people') : 'Send';
      }

      function addChip(address, name) {
        const a = bare(address);
        if (!a || chips.some((c) => c.address === a)) return;
        chips.push({ address: a, name: name || null });
        renderChips();
      }

      let seq = 0;
      let timer = null;
      async function suggest() {
        const q = input.value.trim();
        const mine = ++seq;
        try {
          const r = await api(base + '/contacts/suggest?q=' + encodeURIComponent(q));
          if (mine !== seq) return; // a newer request owns the list
          list.replaceChildren(...r.items
            .filter((s) => !chips.some((c) => c.address === s.address))
            .map((s) => {
              const li = el('li');
              const b = button((s.name ? s.name + ' · ' : '') + s.address, () => {
                addChip(s.address, s.name);
                input.value = '';
                list.hidden = true;
                input.focus();
              }, 'share-suggestion');
              b.appendChild(el('span', s.source === 'shared' ? 'emailed before' : s.source === 'invitee' ? 'invited' : 'contact', 'share-source'));
              li.appendChild(b);
              return li;
            }));
          list.hidden = !list.firstChild;
          scopeNote.hidden = r.google_error !== 'contacts_scope_missing';
        } catch (_) {
          if (mine === seq) list.hidden = true;
        }
      }
      input.addEventListener('input', () => {
        clearTimeout(timer);
        timer = setTimeout(suggest, SUGGEST_DEBOUNCE_MS);
      });
      input.addEventListener('focus', () => { if (!input.value) suggest(); });
      input.addEventListener('keydown', (ev) => {
        if ((ev.key === 'Enter' || ev.key === ',' || ev.key === 'Tab') && input.value.trim()) {
          if (ev.key !== 'Tab') ev.preventDefault();
          entries(input.value).forEach((a) => addChip(a));
          input.value = '';
          list.hidden = true;
        } else if (ev.key === 'Backspace' && !input.value && chips.length) {
          chips.pop();
          renderChips();
        } else if (ev.key === 'Escape') {
          list.hidden = true;
        }
      });
      input.addEventListener('paste', (ev) => {
        const text = (ev.clipboardData || window.clipboardData).getData('text');
        if (/[,;\n]/.test(text) || /<.+@.+>/.test(text)) {
          ev.preventDefault();
          entries(text).forEach((a) => addChip(a));
        }
      });

      const scopeNote = el('p', 'Contact suggestions need Google contacts access: run gws auth login for the mail account with the contacts.other.readonly scope.', 'meta share-note');
      scopeNote.hidden = true;
      root.appendChild(scopeNote);

      if (d.invitees && d.invitees.length) {
        root.appendChild(button('Add all invitees (' + d.invitees.length + ')', () => {
          d.invitees.forEach((p) => addChip(p.address, p.name));
        }));
      } else if (d.invitees_error) {
        root.appendChild(el('p', d.invitees_error === 'calendar_unavailable' ? 'Calendar not readable, so no invitees to suggest.' : 'No calendar invite matched this meeting.', 'meta'));
      }

      // What goes in.
      const opts = el('fieldset', null, 'share-include');
      opts.appendChild(el('legend', 'Include'));
      function toggle(label, on, enabled) {
        const lab = el('label');
        const cb = el('input');
        cb.type = 'checkbox';
        cb.checked = on && enabled;
        cb.disabled = !enabled;
        lab.append(cb, ' ' + label);
        opts.appendChild(lab);
        return cb;
      }
      const incSummary = toggle('Summary in body', true, !!d.summary_body);
      const incTranscript = toggle('Transcript file', true, d.transcript_available);
      const incNotes = d.has_notes ? toggle('Notes file', false, true) : null;
      root.appendChild(opts);

      const subject = el('input');
      subject.type = 'text';
      subject.className = 'share-input';
      subject.value = d.subject;
      subject.setAttribute('aria-label', 'Subject');
      subject.maxLength = 150;
      root.appendChild(subject);

      const body = el('textarea', null, 'share-body');
      body.setAttribute('aria-label', 'Body');
      body.rows = 14;
      body.value = incSummary.checked ? d.summary_body || '' : '';
      root.appendChild(body);
      let pristine = true;
      body.addEventListener('input', () => { pristine = false; });

      incSummary.addEventListener('change', () => {
        if (incSummary.checked) {
          if (!body.value.trim() || pristine) { body.value = draft.summary_body || ''; pristine = true; }
        } else if (!pristine && body.value.trim() && !window.confirm('Clear your edits to the body?')) {
          incSummary.checked = true;
        } else {
          body.value = '';
          pristine = true;
        }
      });

      const changed = el('p', null, 'meta share-note share-changed');
      changed.hidden = true;
      changed.appendChild(document.createTextNode('The summary changed. '));
      changed.appendChild(button('Reload from summary', reloadSummary));
      root.appendChild(changed);

      async function reloadSummary() {
        try {
          const fresh = await api(base + '/share/draft');
          draft = fresh;
          loadedSummaryId = fresh.summary_id || null;
          body.value = fresh.summary_body || '';
          incSummary.checked = !!fresh.summary_body;
          incSummary.disabled = !fresh.summary_body;
          pristine = true;
          changed.hidden = true;
        } catch (e) {
          status.textContent = errorText(e);
        }
      }

      // D18: watch for a new summary from any writer, Talk included.
      pollTimer = setInterval(async () => {
        if (document.hidden || !root.isConnected) return;
        try {
          const cur = await api(base + '/summary/current');
          if ((cur.summary_id || null) !== loadedSummaryId) changed.hidden = false;
        } catch (_) { /* transient; next tick */ }
      }, POLL_MS);

      // Sending.
      const confirmBox = el('div', null, 'share-confirm');
      confirmBox.hidden = true;
      const actions = el('p', null, 'actions');
      const sendBtn = button('Send', onSend, 'copy share-send');
      const cancelBtn = button('Cancel', close);
      actions.append(sendBtn, cancelBtn);
      root.append(confirmBox, actions);
      renderChips();

      function payload(dryRun) {
        return {
          client_token: token,
          to: chips.map((c) => c.address),
          subject: subject.value,
          body: body.value,
          include: {
            summary: incSummary.checked,
            transcript: incTranscript.checked,
            notes: incNotes ? incNotes.checked : false,
          },
          summary_id: incSummary.checked ? loadedSummaryId : null,
          dry_run: dryRun,
        };
      }

      function setBusy(on) {
        busy = on;
        sendBtn.disabled = on;
        cancelBtn.disabled = on;
        confirmBox.querySelectorAll('button').forEach((b) => { b.disabled = on; });
      }

      async function onSend() {
        if (busy) return;
        if (!chips.length) { status.textContent = ERRORS.no_recipients; return; }
        setBusy(true);
        let check;
        try {
          check = await post(api, base + '/share', payload(true));
        } catch (e) {
          setBusy(false);
          status.textContent = errorText(e);
          if (e && e.code === 'invalid_recipient' && e.index != null && chipBox.children[e.index]) {
            chipBox.children[e.index].classList.add('share-chip-bad');
          }
          return;
        }
        setBusy(false);
        const flagged = new Set([...check.new, ...check.external]);
        if (!flagged.size) return reallySend();
        confirmBox.replaceChildren();
        confirmBox.appendChild(el('p', 'Check before sending:'));
        const ul = el('ul');
        [...flagged].sort((a, b) => a - b).forEach((i) => {
          const why = [check.new.includes(i) ? 'never emailed from here' : null, check.external.includes(i) ? 'outside your domain' : null].filter(Boolean).join(', ');
          ul.appendChild(el('li', check.to[i] + ' (' + why + ')'));
        });
        confirmBox.appendChild(ul);
        confirmBox.appendChild(button('Yes, send', reallySend, 'copy share-send'));
        confirmBox.appendChild(button('Go back', () => { confirmBox.hidden = true; sendBtn.hidden = false; }));
        confirmBox.hidden = false;
        sendBtn.hidden = true; // one send button at a time
      }

      async function reallySend() {
        if (busy) return;
        setBusy(true);
        status.textContent = 'Sending…';
        let r;
        try {
          r = await post(api, base + '/share', payload(false));
        } catch (e) {
          if (e && e.status === 409) {
            // A double click: the first request owns the outcome.
            status.textContent = 'Already sending this email.';
            return;
          }
          setBusy(false);
          status.textContent = errorText(e);
          return;
        }
        if (r.state === 'sent') {
          if (typeof say === 'function') say('Sent to ' + chips.length + (chips.length === 1 ? ' person.' : ' people.'));
          close();
        } else if (r.state === 'failed') {
          token = uuid(); // a fresh send, not a replay
          setBusy(false);
          confirmBox.hidden = true;
          sendBtn.hidden = false;
          status.textContent = 'Not sent (' + (r.error_code || 'error') + '). Your email is still here; try again.';
        } else {
          sendBtn.disabled = true;
          sendBtn.hidden = false;
          cancelBtn.disabled = false;
          confirmBox.hidden = true;
          status.textContent = STATE_TEXT.unknown;
          actions.insertBefore(button('Copy body', () => navigator.clipboard && navigator.clipboard.writeText(body.value)), cancelBtn);
        }
      }
      input.focus();
    }
    return root;
  }

  // ------------------------------------------------------------ history line

  async function history(meetingId, parent, api) {
    let rows;
    try {
      rows = await api('/api/meetings/' + encodeURIComponent(meetingId) + '/shares');
    } catch (_) {
      return null;
    }
    if (!rows.length) return null;
    const box = el('details', null, 'share-history');
    box.appendChild(el('summary', 'Emailed ' + rows.length + (rows.length === 1 ? ' time' : ' times')));
    const ul = el('ul');
    rows.forEach((r) => {
      const when = new Date(r.created_ms).toLocaleString();
      const text = when + ' · ' + (STATE_TEXT[r.state] || r.state) + (r.error_code && r.state !== 'unknown' ? ' (' + r.error_code + ')' : '') + ' · ' + r.subject + ' → ' + r.recipients.join(', ');
      ul.appendChild(el('li', text));
    });
    box.appendChild(ul);
    parent.appendChild(box);
    return box;
  }

  // ------------------------------------------------- summary freshness (D18)

  let watching = null;
  function watch(meetingId, api, onChange) {
    stopWatching();
    let last;
    const base = '/api/meetings/' + encodeURIComponent(meetingId) + '/summary/current';
    api(base).then((c) => { last = c.summary_id || null; }, () => {});
    const timer = setInterval(async () => {
      if (document.hidden) return;
      try {
        const c = await api(base);
        const id = c.summary_id || null;
        if (last !== undefined && id !== last) {
          last = id;
          // An open composer shows its own banner instead of a redraw that
          // would discard what is being typed.
          if (!document.querySelector('.share-composer')) onChange(meetingId);
        }
      } catch (_) { /* transient */ }
    }, POLL_MS);
    watching = { meetingId, timer };
  }
  function stopWatching() {
    if (watching) clearInterval(watching.timer);
    watching = null;
  }

  globalThis.FOTWShare = { compose, history, watch, stopWatching, bare, entries, talkUsesProvider };
})();
