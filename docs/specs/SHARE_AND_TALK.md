# Share by email and Talk to this meeting

Status: **draft spec, audited once (rev 2)**, not built. Owner: Nolan.
Scoped 2026-11-28.

There are two features, and they fit together. On a meeting's page you can:

1. **Email this meeting.** Pick the people, choose what goes in, read the exact
   email, and click Send. Suggestions come from people you've emailed before
   through FlyOnTheWall, the meeting's invitees, and your Google contacts.
2. **Talk to this meeting.** Open a Claude Code or Codex CLI session in
   Terminal, already pointed at this meeting. It runs with your usual tools
   (your MCP servers, skills and plugins). You can discuss the meeting, do
   research, and have the agent rewrite the summary. The new summary is then
   what you email.

The loop that matters is **talk → steer the summary → email it**.

Constraints: KISS and TDD. Each build stage starts with failing tests (see
[Build order](#build-order)).

---

## Glossary

| Term | Meaning |
|---|---|
| **Share** | A manual email of one meeting, sent when you click Send. This spec adds it. |
| **Release** | The existing attendee release (#326, [ATTENDEE_RELEASE.md](../ATTENDEE_RELEASE.md)): automatic or approval-gated, model-reviewed, limited to calendar invitees in allowed domains. **Share and Release are unrelated features.** They share no state machine, table, ledger, preflight cache or settings. The one exception is the two mail-account fields (D3). Share reuses some of Release's code helpers under the rules in D16. |
| **Mail account** | The `gws` profile directory and binary that Share sends through. They are read from `release_settings.gws_profile_dir` and `gws_binary`. Share never reads Release's `allowed_domains` or `verified_sender`. |
| **Share sender** | The address `gws` reports for the mail account. Share looks it up with its own sender check (D3). This is not Release's stored `verified_sender`. |
| **Data root** | The directory holding `db.sqlite3`, which is the parent of the sessions directory: `default_session_root().parent()`, or for a non-default library `<sessions dir>.parent()`. It is **not** the sessions directory that `fotwd mcp [dir]` and `serve [dir]` take. |
| **Composer** | The Share dialog on the meeting page. |
| **Agent session** | A Claude Code or Codex CLI process in Terminal, started by Talk. |
| **Current summary** | The meeting's summary row with `is_current = 1`. Any writer can produce a new one: enrichment, name correction, manual `fotwd summarize`, or `save_summary`. A new version always becomes current. |
| **Workspace** | The one fixed directory agent sessions start in (D13). |

Open-thread ids in this spec are **Q1, Q2, …** so they don't collide with
`mail.rs`'s own "OT1".

---

## Decisions

### Share

**D1. Share is separate from Release.** Release's rules (calendar-only
recipients, allowed domains, model review, no manual entry) answer one
question: what may go out *without a human choosing*. In Share, a human picks
every address and reads the exact email before it goes, so Release's controls
don't apply. Release's own list of things it doesn't do ("send to anyone
outside the allowed domains, even manually"; "add recipients by any other
route, such as manual entry") stays true **of Release**.
*Why:* extending Release would mean rewriting its review, its ledger and its
domain rules. That is the opposite of KISS.

**D2. One confirmed send action sends one email.** No queue, no schedule, no
auto-send when the summary is ready, no send delay. The send action is the
**final** click: **Send** when D7 has nothing to confirm, otherwise **Yes,
send**. Only that click issues the real `POST`. From that click until a
response arrives, the composer disables both buttons.

**D3. Share sends through Release's transport, with its own sender check.**
- *Configured* means `release_settings.gws_profile_dir` is non-empty and
  `resolve_gws(gws_binary)` finds a binary. Otherwise the draft returns
  `mail_not_configured`. The composer then says "Set up the mail account in
  Settings → Mail account" and links to that panel (D17).
- *Sender check:* a new `share_sender(config)` in `release::mail` runs the
  existing `profile_argv()` / `classify_profile()` lookup. It applies **no**
  domain allowlist and **no** comparison with Release's `verified_sender`. It
  lowercases the address.
- *Cache:* Share keeps its own single-slot cache (not Release's `Preflight`
  instance). It is keyed on the `MailConfig` value and lives 10 minutes, the
  same TTL as `PREFLIGHT_TTL_MS`. Failures are not cached. A change to the
  profile or binary misses the key, so the check runs again.
- *When:* the draft route uses the cache. A real (non-dry-run) `POST /share`
  **always** re-runs the check, never trusting the cache, and refreshes the
  cache with the result. The address that fresh check returns is the one
  sent as `--from`.
- If Share's sender differs from Release's stored `verified_sender` (for
  example after re-auth as another account), Release pauses with
  `sender_changed` on its own, and Share sends as the new account. That is
  expected. The two don't coordinate.

**D4. You choose what each Share includes.**

| Control | Default | Effect |
|---|---|---|
| Summary in body | on | Fills the body with the current summary, run through Release's citation stripper (`release::summary::plain`, D16). Markdown is kept, citation markers are removed. |
| Transcript attachment | on, off and disabled when `transcript_available` is false | Attaches the **whole** primary transcript as `<YYYY-MM-DD>-<slug>.md`. It is rendered by Release's attachment renderer (D16) with `retained = 0..len`, so there are no omission markers. Release's `# Notes: <title>` header, `Meeting:` line and `[correction]` brackets are kept. Zero segments means `transcript_available` is false. |
| Notes attachment | off, hidden when `has_notes` is false | Attaches the meeting note's `body_md` verbatim (UTF-8, no header) as `<YYYY-MM-DD>-<slug>-notes.md`. `has_notes` means `note_document` revision > 0 and the trimmed `body_md` is not empty. |
| Subject | `Notes: <title> (<YYYY-MM-DD>)` | Editable. Control characters become spaces, capped at 150 characters. |
| Body | built from the toggles | **Editable free text.** Whatever is in the box at the final click is what goes out. Capped at 256 KiB (`body_too_large`). |

- *Title:* `<title>` is the meeting's stored title, or `Meeting` if empty. The
  same value feeds the subject, slug and attachment header. Date and time zone
  follow Release's renderer rules.
- *When content is read:* the body is built **once, when the composer opens**,
  and again only on **Reload from summary**. Toggling "Summary in body" off
  after editing asks before clearing your edits. The server builds the
  attachments **at send time**, from the stored transcript and note.
- *Summary changes while the composer is open:* the composer polls every 5 s
  (D18). When the current summary id changes from **any** writer, it shows
  "The summary changed. Reload from summary?" It never overwrites your edits
  by itself.
- *Size:* attachments total 20 MiB at most (`attachments_too_large`).

*Why:* you control what goes out. The agent session is how you change the
summary's content, so the composer needs no AI of its own.

**D5. Recipients: typed or picked, To only.**
- One field with chips and typeahead. Every recipient goes in `To:`. No Cc or
  Bcc in v1.
- **The server is the authority.** After lowercasing and trimming, an address
  must match
  `^[a-z0-9.!#$%&'*+/=?^_{|}~-]+@[a-z0-9-]+(\.[a-z0-9-]+)+$`.
- Duplicates are removed after lowercasing. Then 1–50 recipients are allowed.
- Pasting `Name <a@b.com>` into the field is stripped to the bare address in
  the composer.
- Display names are shown but never sent or stored. Only bare addresses reach
  `gws` and `recipients_json`.
- Errors reject the whole request:
  `{error:"invalid_recipient", index:n}` (an index, never the address),
  `{error:"too_many_recipients"}`, `{error:"no_recipients"}`.

**D6. Suggestions come from three sources, ranked.** The route is
`GET /api/meetings/{id}/contacts/suggest?q=`. It merges, in this order:

1. **Shared before.** Addresses in `share_recipients` (D8), most recent first.
2. **This meeting's invitees.** The draft looks these up live (D19) and caches
   them per meeting for 10 minutes. The suggest route reads that cache and
   never calls the calendar itself.
3. **Google contacts.** Two `gws` calls on the D3 mail account:
   - `gws otherContacts search --params '{"query":Q,"readMask":"names,emailAddresses","pageSize":10}'`
     (people Gmail auto-collected because you emailed or replied to them);
   - `gws people searchContacts --params '{"query":Q,"readMask":"names,emailAddresses","pageSize":10}'`
     (saved contacts).

   Each call has a 5 s limit and a process-group kill. When the draft opens,
   the daemon fires one empty-query **warm-up** per call in the background, as
   Google documents. The exact argv is confirmed in Q1.

Merging rules:
- A query matches a case-insensitive substring of the address or the name.
- Sources 1 and 2 are matched for any query, including an empty one.
- Source 3 runs only when the query has at least 2 characters. The client
  debounces typing by 300 ms and drops any response older than its latest
  request.
- Duplicates collapse by lowercase address. The entry keeps the highest
  source label and the **first non-empty name** from any source.
- Rank first, then cut to 10 items overall.
- Addresses failing D5 are dropped.

Errors: `google_error` is `contacts_scope_missing` when either call fails with
HTTP 403 and reason `insufficientPermissions` or
`ACCESS_TOKEN_SCOPE_INSUFFICIENT`. Any other failure gives
`contacts_unavailable`. The first error wins. Sources 1 and 2 are still
returned. For `contacts_scope_missing` the composer shows the exact command:
`GOOGLE_WORKSPACE_CLI_CONFIG_DIR=<profile dir> gws auth login --scopes <existing scopes>,https://www.googleapis.com/auth/contacts.other.readonly,https://www.googleapis.com/auth/contacts.readonly`.
It also warns that logging in as a different account will pause Release
(`sender_changed`).

**D7. Confirming a send (discipline, client-side).** On Send, the composer
calls `POST /share` with `dry_run:true`. The server returns
`{new:[indices], external:[indices]}`, sends nothing and writes no rows.
- **New** means not in `share_recipients`.
- **External** means the address's domain (after the last `@`) differs from
  the Share sender's domain.

If either list is non-empty, the composer lists those addresses and asks for
**Yes, send**. The server does **not** require the confirmation on the real
`POST`. The route sits behind the dashboard's ingress guard, and R-A1 accepts
that. **Add all invitees** counts as human-picked: the human clicks it and sees
the chips.

**D8. Share records.** There are two new tables in the encrypted library
(migration in stage 4):

- `meeting_shares` (deleted with its meeting by cascade):
  - `id TEXT PK`
  - `meeting_id TEXT NOT NULL REFERENCES meetings ON DELETE CASCADE`
  - `client_token TEXT NOT NULL UNIQUE`
  - `created_ms INTEGER NOT NULL`
  - `state TEXT NOT NULL CHECK (state IN ('sending','sent','failed','unknown'))`
  - `recipients_json TEXT NOT NULL`: a JSON array of lowercase bare addresses
  - `subject TEXT NOT NULL`
  - `included_json TEXT NOT NULL`: `{"summary":bool,"transcript":bool,"notes":bool}`. `summary` is the toggle state at send; `transcript` and `notes` are what was actually attached.
  - `summary_id TEXT NULL`: the id the composer last loaded, stored verbatim and never validated
  - `gmail_message_id TEXT NULL`: null on a `sent` row is valid
  - `error_code TEXT NULL`

  The body is not stored.
- `share_recipients`:
  - `address TEXT PK`, lowercase
  - `first_sent_ms INTEGER NOT NULL`
  - `last_sent_ms INTEGER NOT NULL`

  Upsert rule: `ON CONFLICT DO UPDATE SET last_sent_ms`; `first_sent_ms` is
  kept. Rows are written **only on `sent`**, so an `unknown` send's recipients
  stay "new". That is accepted, and the only cost is one extra confirmation.
  The table survives meeting deletion. Release never reads it.

Neither table is archived. The `export-all`/`import` table lists are
allowlists, so the new tables are excluded automatically. The schema guard
tests (`the_archive_covers_every_table_the_schema_has`, `roundtrip.rs`
`ALL_TABLES`, `every_column_of_every_table_appears_in_the_archive`) get an
explicit `NOT_ARCHIVED = ["meeting_shares","share_recipients"]` exemption.
They must **not** add the tables to the archive. One consequence: importing
into a fresh library loses "shared before" history.

**D9. At most once per confirmed send.**

The composer generates a `client_token` (UUIDv4) when it opens.
`POST /api/meetings/{id}/share` (not a dry run) runs on a blocking task and
holds the request until done (up to the 120 s `gws` limit):

0. Validate everything: token present and UUID-shaped, recipients (D5),
   subject, body size, requested attachments available
   (`attachment_unavailable`), sender check (D3). Any failure returns `400` or
   the sender code, and **no row is written**.
1. Insert the `meeting_shares` row as `sending`. If the token already exists
   **for this meeting**, return `409` with that row's body (same shape as
   `200`) and send nothing.
2. Write the attachments as mode 0600 files under
   `<data root>/share-tmp/<share id>/`. On failure: set `failed` /
   `attachment_write_failed`, delete the dir, and return.
3. Call `release::mail::send_share` (D16).
4. In **one transaction**, conditional on `state = 'sending'`, set the result:

   | Send result | State | Also |
   |---|---|---|
   | Success | `sent` | message id if present; upsert `share_recipients` |
   | `SpawnFailed` or `Refused` (4xx) | `failed` | store the code |
   | `Timeout` or `Other` (outcome unknown) | `unknown` | store the code |

   Then delete the temp dir. If the step-4 write itself fails, the row stays
   `sending`. The route logs `share: state write failed` and returns the send
   result anyway.

After `sent`, the composer **closes** and the history list refreshes. Any
later send opens a new composer with a new token, so a successful send's
token is never reused. After `failed`, the composer stays open, mints a new
token, keeps the body, and enables Send again. After `unknown`, it stays open
with Send disabled and offers **Copy body**.

*Startup sweep, daemon only:* at daemon start (never in `fotwd mcp` or any
other CLI), any `sending` row becomes `unknown` and **all** of
`<data root>/share-tmp/*` is deleted. There is no automatic retry, ever.

**D10. No content in logs (Share and Talk).** This follows the
[Release Privacy section](../ATTENDEE_RELEASE.md#privacy). Logs and API
**error** bodies carry only meeting and share ids, states and codes. They never
carry addresses, subjects, bodies, message ids, `gws` output, Talk command
lines or `osascript` output. Successful API responses (draft, suggest, history)
may carry addresses and subjects to the local UI.

**D17. Mail account settings panel.** There is a new route,
`POST /api/settings/mail-account {gws_profile_dir, gws_binary}`. It does a
read-modify-write of `release_settings` that changes **only** those two
fields. It never touches `enabled`, `allowed_domains`, `verified_sender` or
any other field.
- If Release is enabled, the save is refused with
  `release_enabled_use_release_settings`. Release's own save already handles
  that case, with its preflight.
- After a save, Share's sender cache misses (its key changed).
- UI: a small **Mail account** panel in Settings, shown above the Release
  section.

*Why:* Release's save does a full-replace and has side effects (it restamps
the cutoff and returns scheduled rows), so Share can't use it.

**D18. Summary freshness.** There is a new route,
`GET /api/meetings/{id}/summary/current` → `{summary_id, version}`, or
`{summary_id:null}`. While a meeting page is open **and** the tab is visible,
the UI polls it every 5 s. When the id changes, the page re-renders the
summary. An open composer shows D4's banner instead of touching the body. This
is how writes from the separate `fotwd mcp` process become visible, because
those writes emit no `meeting_ready` frame.

**D19. Invitees come from a live calendar lookup.** The draft calls
`calendar::lookup_confident` with the meeting's stored `calendar_source`,
`calendar_uid` and recording window (the strict rule Release uses). It has the
existing timeouts (about 2 s Apple, about 8 s with Composio) and is cached per
meeting for 10 minutes. It is filtered by a new domain-free helper:
- keep `kind == Person` with a non-empty address;
- drop `is_self` and **declined**;
- normalise with `normalize_address`;
- drop anything failing D5.

Google groups aren't marked as groups and get through. That is inherited from
Release R5.

On failure the draft returns `invitees:[]` plus
`invitees_error: "no_calendar_match" | "calendar_unavailable"`. Update the
`calendar::Attendee` doc comment, which currently says Release is its only
address reader. **Add all invitees** stops at 50 and says so.

### Talk

**D11. `fotwd mcp` gets one write tool, `save_summary`, only when started by
Talk.**
- *Advertised:* only when `fotwd mcp` is started with `--client`. Existing MCP
  clients (Claude Desktop, Cursor, …) that run plain `fotwd mcp` stay
  read-only. Update the `mcp.rs` module doc, which says "never writes", to
  match.
- *Input:* `save_summary({meeting_id, body_md})`.
- *Write:* `MeetingRepo::insert_summary`, unguarded on purpose. A human-steered
  write isn't generated output, so the settings/epoch fence doesn't apply. The
  fields:
  - `origin_device_id = "local"`
  - `provider = "agent-session"`
  - `model` = the `--client` value
  - `prompt_hash = ""` (intentionally empty)
  - `template_id`, `coverage` and the token/cost fields are `None`
  - `transcript_id` = the primary transcript id, or `None` if there isn't one
- *Returns:* `{summary_id, version}`.
- *Errors* (each returns `isError` with a fixed message):
  - empty body;
  - body over 262,144 bytes;
  - unknown meeting;
  - any store error, such as `SQLITE_BUSY` after the 5 s timeout.

  The agent may retry when you tell it to.
- *The steered summary sticks:* automatic writes (`insert_summary_if_setting`,
  used by enrichment and backfill) become a **no-op that logs
  `enrich: superseded by agent summary`** when, inside their transaction, the
  current summary's provider is `agent-session`. Explicit human actions
  (manual `fotwd summarize`, name corrections, regenerate in the UI) may still
  supersede it.
- *What is not there:* FlyOnTheWall's MCP server has no tool that sends email,
  edits transcripts, deletes anything or changes settings. `save_summary` is
  its only write, and it appends a version.

  This is structural **for FlyOnTheWall's tools only**. It does **not** limit
  the session's other tools. The same session has your shell (with `gws` on
  the same Google account), any Gmail MCP, and so on. See R-B1.

**D12. Talk launches Terminal with a fixed launcher, without splicing values
into the command.** The route is
`POST /api/meetings/{id}/talk {"client":"claude"|"codex"}`.

1. *Validate:*
   - `client` must be `claude` or `codex`, otherwise `400 bad_request`;
   - the id must match the strict UUID pattern
     `^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`,
     otherwise `400`;
   - the meeting must exist, otherwise `404 not_found`. All stored ids are
     UUIDv7 from `new_id()`;
   - `current_exe()` must sit inside an `.app` bundle's `Contents/MacOS/`,
     otherwise `409 not_bundled`. An unbundled binary would re-prompt the
     keychain from the MCP child;
   - `<fotwd>`, `<data root>` and `<sessions dir>` (which can sit outside the
     data root for a non-default library) must contain none of `'` `"` `\`
     or control characters, otherwise `400 unsupported_path`. This refusal is what lets
     the code below be plain single-quoting.
2. *Write the workspace* with `write_workspace()`. It is atomic (temp file then
   rename) and builds the JSON with `serde_json`:
   - `<ws>/flyonthewall.mcp.json` =
     `{"mcpServers":{"flyonthewall":{"command":"<fotwd>","args":["mcp","<sessions dir>","--client","claude-code"]}}}`.
     The sessions dir is passed **explicitly**, so the MCP process opens the
     daemon's own library.
   - `<ws>/talk.sh` (mode 0700), from a constant template. Its only variable
     parts are single-quoted `<fotwd>`, `<sessions dir>` and `<ws>`:

   ```sh
   #!/bin/sh
   # $1 = client (claude|codex), $2 = meeting id (validated by the daemon)
   cd '<ws>' || exit 1
   P="You are helping me with FlyOnTheWall meeting $2. First call the flyonthewall get_meeting tool with that id, then wait for my instructions. When I ask you to change the summary, show me the new text and call save_summary only after I say yes."
   case "$1" in
     claude) exec claude "$P" --mcp-config '<ws>/flyonthewall.mcp.json' ;;
     codex)  exec codex -c 'mcp_servers.flyonthewall.command="<fotwd>"' \
               -c 'mcp_servers.flyonthewall.args=["mcp","<sessions dir>","--client","codex"]' "$P" ;;
   esac
   ```

   The prompt is a constant with no backticks, `$` (other than `$2`), quotes or
   apostrophes. `$2` expands once inside double quotes and is never
   re-evaluated. The prompt comes **before** `--mcp-config`, because that
   option is variadic (`--mcp-config <configs...>`, checked against the
   installed `claude --help`). After `unsupported_path`, a path is safe inside
   both a shell single-quoted string and a TOML basic string.
   - On failure: `500 launch_failed`.
3. *Launch:* run `osascript` with a constant script that takes its values as
   **argv**, so nothing is spliced into AppleScript:

   ```applescript
   on run argv
     tell application "Terminal"
       activate
       do script (quoted form of (item 1 of argv)) & " " & (item 2 of argv) & " " & (item 3 of argv)
     end tell
   end run
   ```

   The argv is `<ws>/talk.sh`, the client and the meeting id. The client and
   the id are already validated to `[a-z0-9-]`.
   - `osascript` error -1743 (Automation denied) gives
     `500 automation_denied`. The UI then says "Allow FlyOnTheWall to control
     Terminal in System Settings → Privacy & Security → Automation."
   - Any other non-zero exit, or more than 10 s, gives `500 launch_failed`.
   - Success gives `200 {ok:true}`. That only means Terminal received the
     command. If `claude` or `codex` isn't installed, the terminal shows the
     shell's error. That is accepted, and the button tooltip says "Opens
     Terminal".
4. *Bundle changes:* add `NSAppleEventsUsageDescription` to
   `packaging/Info.plist`, and the
   `com.apple.security.automation.apple-events` entitlement to the signing
   entitlements.
5. *Map the route value to `--client`:* `claude` → `claude-code`,
   `codex` → `codex`. In `fotwd mcp`, `--client` is an allowlist
   (`claude-code` or `codex`, anything else becomes `unknown`).

**D13. The workspace is `<data root>/agent-workspace/`.** It is created on
first Talk and holds only `flyonthewall.mcp.json` and `talk.sh`, both
regenerated on every Talk. It **never holds meeting content.** Because it is
one fixed folder, Claude Code's "trust this folder?" prompt appears once, not
per meeting.

**D14. Your tools come along, and so do your permission settings.**
`--mcp-config` adds to Claude Code's user and project MCP config (never pass
`--strict-mcp-config`), and `codex -c` adds to `~/.codex/config.toml`. So your
MCP servers, skills and plugins work as they do in any session you start
yourself. FlyOnTheWall passes no permission-loosening flag and does not
tighten anything either. **The effective permission policy is yours.** If your
settings run in bypass mode or with `approval_policy = never`, no prompts
appear (see R-B1). If you already have a server named `flyonthewall`, which
entry wins is confirmed in Q3.

**D15. The MCP process opens the library directly.** Because D12 refuses
`not_bundled`, the spawned `fotwd mcp` is the same signed bundle binary as the
daemon, with the same keychain identity. Normally it reads `db:masterkey`
without a prompt. **After a `just dev-sign` rebuild**, the first open prompts
(see the project note). Codex's MCP startup timeout can expire before you
approve, and the server then shows as failed in the session. Fix: approve the
dialog, then restart the session.

SQLite WAL plus `busy_timeout = 5000` covers the concurrent write. Anything
past that becomes the D11 store-error `isError`.

**D16. Allowed changes to Release code.** These are additive and change no
behaviour; Release's existing tests must pass unchanged:
- `release::mail`:
  - Add a third send chokepoint, `send_share(runner, message)`, which mints its
    own `SendPermit`. Add it to the expected list in
    `send_one_and_send_notice_are_the_only_callers_of_mail_runner_send`.
  - Change `MailMessage.attachment: Option<&Path>` to
    `attachments: &[&Path]`, with one `-a` per path. Release always passes
    zero or one.
  - Add `share_sender()` (D3).
- `release::render`:
  - Expose `attachment()` and `slug()` as `pub(crate)`.
  - Add `pub(crate) fn transcript_attachment(segments, corrections, title, tz, started_at_ms)`
    that builds the input `render()` builds today. Release's `render()` calls
    it.
- `release::summary::plain` becomes `pub(crate)`.

Nothing else in Release changes: no state, settings semantics, routes or UI.
The one exception is the D17 panel placement.

---

## Non-goals

- Scheduled, delayed or automatic Share sends (D2).
- Cc, Bcc, HTML email, per-recipient content, reply threading.
- Cutting individual transcript segments in the composer. To send less, turn
  the attachment off or have the agent write the summary you want.
- Any AI inside the composer (D4).
- Any FlyOnTheWall MCP tool that sends, deletes, edits transcripts or changes
  settings (D11).
- An in-app chat UI. Talk is a terminal only.
- Terminals other than Terminal.app, and Linux or Windows launching
  (Deferrals).
- Changing Release beyond D16. Release never reads `share_recipients`.
- A server-side gate on D7's confirmation.

## Deferrals

| Deferral | Trigger | Carrying cost |
|---|---|---|
| Terminal choice (iTerm2, Ghostty) | Nolan asks | Small. `talk.sh` is terminal-neutral. Only the `osascript` runner trait gets a second implementation. |
| Neutral `mail_settings` key | Release is removed, or a **third** mail consumer appears | Medium. Release's `control.rs`, `worker.rs`, `release.js`, `release_archive_isolation.rs` and the D17 route switch keys, plus a copy migration. No backfill. |
| Linux/Windows Talk | The Windows port reaches the meeting page | Small. A second launcher trait implementation. |
| Cc/Bcc | Asked for | Medium. A column, the API, D5's cap, D7's confirmation, and `MailMessage`/`send_argv` (D16 again). Also decide whether a Bcc address enters `share_recipients`. |
| Paging in `get_meeting` | Q2 shows truncation | Small. Optional `offset`/`limit` arguments on a read tool. |

## Accepted risks

- **R-A1. Share sends raw, unreviewed content.** The full transcript and
  summary can go to any address you type. *Controls:* a human picks every
  address and sees the exact body. D7's extra click covers new and external
  addresses. The routes sit behind the ingress guard. *Ends:* never; this is
  the feature.
- **R-A2. Other processes running as you can read `gws` argv.** That includes
  the recipients, subject and body of sends, and the **typed contact queries**
  (D6). Inherited from Release R4, and it ends the same way.
- **R-B1. A transcript, title or note can prompt-inject the agent session,**
  and the session has your full tool set, including a shell that can run
  `gws` on the same Google account and any Gmail MCP. Injected text can also
  persist: it can land in a saved summary that later sessions read back.
  - *Enforced controls:* FlyOnTheWall's MCP has no send or destroy tool (D11);
    nothing untrusted goes into the shell or AppleScript (D12).
  - *Advisory controls:* the prompt asks the agent to confirm before
    `save_summary`; your agent's own permission prompts apply if you haven't
    turned them off (D14). Advisory controls fail exactly when an injection
    succeeds.
  - *Ends:* never fully. It's the same risk as pasting untrusted text into
    any agent.
- **R-B2. Talk ignores the summary policy.** Whatever the policy, including
  Off and Local-only, Talk sends meeting content to the chosen CLI's provider:
  Anthropic for Claude, OpenAI for Codex. *Control:* when the policy is Off or
  Local-only, or names a different provider, the Talk button asks once per
  click ("This sends the meeting to OpenAI. Continue?"). `save_summary` also
  bypasses `summary_guard`, on purpose: a human started the session.
- **R-B3. A saved summary is a model's text, and it becomes current at once.**
  It can then be emailed (only after you click), and it is **exported to
  GitHub automatically, with no click.** `github.rs` `ArtifactVersion` tracks
  `current_summary().id`, so a meeting that was already pushed is owed again,
  and each saved version produces a commit to your private archive repo.
  *Controls:* the advisory confirm before `save_summary`, and older versions
  kept as an **audit trail**. There is no restore button in v1.

---

## Interfaces

Every route is registered inside `routes()` in `fotw-web/src/server.rs`,
behind the ingress guard.

| Route | Request | Response |
|---|---|---|
| `GET /api/meetings/{id}/share/draft` | none | `{sender, title, subject, summary_id?, summary_body?, has_notes, transcript_available, invitees:[{address,name?}], invitees_error?}`, or `{error}` |
| `GET /api/meetings/{id}/contacts/suggest?q=` | none | `{items:[{address, name?, source:"shared"\|"invitee"\|"google"}], google_error?}`, at most 10 items |
| `POST /api/meetings/{id}/share` | `{client_token, to:[...], subject, body, include:{summary, transcript, notes}, summary_id?, dry_run?}` | dry run: `{new:[i], external:[i]}`. Real: `200`/`409` `{share_id, state, error_code?}`; `400` `{error, index?}` |
| `GET /api/meetings/{id}/shares` | none | newest first, no paging: `[{id, created_ms, state, subject, recipients:[...], error_code?}]` |
| `GET /api/meetings/{id}/summary/current` | none | `{summary_id, version}` or `{summary_id:null}` |
| `POST /api/settings/mail-account` | `{gws_profile_dir, gws_binary}` | `{ok:true}` or `{error}` |
| `POST /api/meetings/{id}/talk` | `{client:"claude"\|"codex"}` | `200 {ok:true}`, or one of the codes in D12 |

### Error codes (one vocabulary)

| Code | Where | UI text (gist) |
|---|---|---|
| `mail_not_configured` | draft, share | Set up the mail account (link to D17 panel) |
| `PreflightError::code()` verbatim, e.g. `gws_unavailable:exit_auth` | draft, share | Google login problem; run `gws auth login` |
| `invalid_recipient` + `index` / `too_many_recipients` / `no_recipients` | share 400 | Highlight chip *n* / max 50 / add someone |
| `body_too_large`, `attachments_too_large`, `attachment_unavailable` | share 400 | Self-explanatory |
| `attachment_write_failed` | share row | Couldn't prepare attachment; nothing sent |
| `MailError::code()` (`spawn_failed`, `refused_http_4xx`, `timeout`, …) | share row | `failed`: not sent, try again. `unknown`: check Gmail Sent |
| `contacts_scope_missing`, `contacts_unavailable` | suggest `google_error` | Command from D6 / "Contact suggestions unavailable" |
| `no_calendar_match`, `calendar_unavailable` | draft `invitees_error` | No invitees found / calendar not readable |
| `release_enabled_use_release_settings` | mail-account | Change it in Release settings |
| `bad_request`, `not_found`, `not_bundled`, `unsupported_path`, `launch_failed`, `automation_denied` | talk | As in D12 |

### Share states in the UI

| State | Text |
|---|---|
| `sending` | Sending… |
| `sent` | Sent to N people |
| `failed` | Not sent (code). You can try again. |
| `unknown` | May or may not have been sent. Check Gmail Sent before sending again. |

### MCP and CLI

`fotwd mcp [dir] [--client <claude-code|codex>]`. `mcp_command` calls
`positionals(args, &["--client"])` and reads the value with `flag_value`.
`save_summary` is advertised only when `--client` is present. With it,
`tools_list` has 4 tools; without it, the existing 3.

---

## Build order

Every stage starts with its failing tests. A stage is done when its exit is
met, `just ci` is green, and any manual exit is recorded in the PR.

1. **MCP `save_summary` and sticky steering** (`mcp.rs`, `main.rs`,
   `repo.rs`). Tests:
   - `mcp --client codex` opens the default root; `mcp /dir --client codex`
     opens `/dir`;
   - an unknown `--client` value is stored as `unknown`;
   - without `--client` there are 3 tools, with it 4;
   - the new version becomes current and the old one is kept but no longer
     current;
   - unknown meeting, empty body and a body over 262,144 bytes each give
     `isError`;
   - `transcript_id` is `None` with no primary;
   - **race:** an `insert_summary_if_setting` that starts before
     `save_summary` and commits after it is a no-op when the current summary
     is `agent-session`;
   - manual `insert_summary` still supersedes.

   *Manual exit:* a `claude` session with the mcp.json saves a version.
2. **Talk** (`talk.rs`: `write_workspace`, the `talk.sh` template, a launcher
   trait with an `osascript` implementation, the route, plist and
   entitlement). Tests:
   - validation codes for a bad client, a bad id, an unknown meeting,
     `not_bundled`, and `unsupported_path` (for each of `'` `"` `\` and a
     control character);
   - the generated `talk.sh` and mcp.json match golden files for a path with
     spaces;
   - the prompt constant contains no `` ` `` `'` `"` `\`, and no `$` other
     than `$2`;
   - the route maps `claude` to `claude-code`;
   - the launcher receives exactly 3 argv items;
   - `-1743` maps to `automation_denied`.

   *Manual exit:* Talk opens Terminal, Claude starts with the prompt, and the
   agent calls `get_meeting` and `save_summary`. Repeat with Codex. Record Q2
   and Q3.
3. **Share content** (pure, plus the D16 render and summary changes). Tests:
   - subject default, cap, control characters, title fallback and date;
   - the transcript attachment equals Release's renderer output with
     `retained = 0..len`;
   - `has_notes` rules;
   - citations are stripped from the body;
   - Release's own render tests pass unchanged.
4. **Share send, mail account and draft** (migration, D16 mail changes, D3
   sender check, D17, the draft, share and history routes, the sweep, and
   D18). Tests over fake runners:
   - the happy path ends `sent` and upserts `share_recipients` in the same
     transaction;
   - a duplicate token for the same meeting gives `409` and zero sends;
   - validation failures write no row;
   - each `MailError` lands in the right state (`failed` vs `unknown`);
   - an attachment write failure gives `attachment_write_failed`;
   - the sweep turns `sending` into `unknown` and empties `share-tmp/`, and
     never runs from `fotwd mcp`;
   - D5 validation for every rejected class, dedupe before the 50 cap, and an
     index in the error;
   - temp files are 0600, and two attachments produce two `-a` arguments;
   - the dry run returns `new`/`external` and writes nothing;
   - the D17 save leaves every other Release field unchanged, and is refused
     while Release is enabled;
   - the sender cache misses after a profile change;
   - deleting a meeting cascades its shares and leaves `share_recipients`;
   - the archive guard exemptions hold, and `export-all` contains neither
     table;
   - no address, subject, message id or `gws` output appears in any journal
     line;
   - `summary/current` changes after `save_summary`;
   - the Release mail and send-scan tests pass with `send_share` added.
5. **Suggestions and invitees.** Step 0 (Q1): record the real
   `gws otherContacts search` / `gws people searchContacts` argv, the response
   field names and the warm-up behaviour, the way `mail.rs` OT1 did. Then the
   tests:
   - ranking is shared > invitee > google;
   - dedupe keeps the first non-empty name;
   - cut to 10 after ranking;
   - a query under 2 characters makes no `gws` call, apart from the warm-up at
     draft open;
   - a 403 with an insufficient-scope reason gives `contacts_scope_missing`;
     anything else gives `contacts_unavailable`;
   - the 5 s timeout kills the process group;
   - the invitee filter (Person only, not self, not declined, valid address);
   - `invitees_error` mapping;
   - Add-all is capped at 50.
6. **UI and docs** (`ui/share.js`, Talk buttons, the Mail account panel, the
   D18 poll, the R-B2 confirm; README Privacy). Manual QA:
   - compose, suggest, Add all invitees;
   - each include toggle;
   - edit the body, save from Talk, see the banner, reload;
   - the confirmation for a new address and for an external one;
   - the `contacts_scope_missing` banner;
   - a double click sends once;
   - the history row, and the `failed` retry with the body kept.

   Docs: README "Privacy → What leaves your machine" gets Share (email to any
   typed address, transcript included) and Talk (content goes to Anthropic or
   OpenAI per session, whatever the summary policy). Replace the existing
   "only if you point an agent at `fotwd mcp`" bullet.

---

## Open threads

| # | Question | Blocks | Owner / trigger |
|---|---|---|---|
| **Q1** ⚑ | The exact `gws` argv and response fields for both People calls. Does the warm-up make results appear? Which scopes does Nolan's profile have? If source 3 is unusable, ship without it, because sources 1 and 2 stand alone. | D6 source 3, stage 5 | Stage 5, step 0, against the real profile, with Nolan running the login |
| Q2 | Does Claude Code's MCP output limit truncate `get_meeting` for a 90-minute meeting? If so, add paging (Deferrals). | Talk quality on long meetings | Stage 2 manual exit |
| Q3 | If the user already has an MCP server named `flyonthewall`, does `--mcp-config` / `codex -c` override it or lose to it? Does Codex prompt in a non-git workspace? | D14, D15 | Stage 2 manual exit. If the user's entry wins, rename ours `flyonthewall-talk`. |

⚑ = load-bearing. Closed by this revision: Release preflight coupling (D3),
the settings save (D17), GitHub export of steered summaries (yes, R-B3), and
enrichment overwriting the agent summary (refused, D11).
