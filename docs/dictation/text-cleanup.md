# Optional text cleanup

Cleanup is off by default and independent of speech transcription. Raw text and
local snippets need no language model. Explicitly enabled cleanup sends only the
winning utterance text, its whitespace tokens and selected language to your
configured compatible provider. It never receives clipboard/screen contents or
unspoken vocabulary/snippets. Provider handling and charges follow that provider's
policy. A loopback proxy can forward text to a hosted model.

## Configure and opt in

Use the app bundle's `Contents/MacOS/murmur` executable, the Linux binary, or
your developer binary:

```sh
murmur cleanup configure https://provider.example/v1/chat/completions YOUR_MODEL MURMUR_CLEANUP_API_KEY
murmur cleanup status
murmur cleanup on
murmur cleanup off
```

Replace the example endpoint and model with your chosen provider. Set the named
credential variable in the app's process environment or existing configured `.env`
file (`FOTW_ENV_FILE`, beside the app bundle, or developer working directory).
Supply a **variable name**, never a key value, to the CLI. Cleanup has no Keychain
fallback. Configuring a destination leaves cleanup off; enabling it is a separate
choice. The Text cleanup menu displays the model/destination and toggles the
reviewed configuration. If another process changes it, review the refreshed menu
before enabling. On Linux the CLI configures cleanup for the desktop review and
copy flow. A missing key keeps raw text; it never opens an authentication
prompt or changes ASR settings.

Settings are separate credential-free `cleanup.json` and `network-policy.json`
files under `~/Library/Application Support/Murmur`. Saves are validated and atomic;
cooperating writers use nonblocking locks. Cleanup's default additional deadline is
1500 ms, configurable from 100–5000 ms in the versioned settings. This includes
credential-file lookup and native client preparation. One service owns that work
through actual cleanup; timeout returns raw text without cancelling dictation or
starting a second blocked initializer. Cancel, timeout and dropping the request
also prevent late preparation from sending text. Failed saves
retain the prior file. Unknown/malformed cleanup configuration keeps raw text.
Invalid network policy blocks dictation before capture or credential resolution.

## Offline-all

Choose the native **Offline-all: local speech, no cleanup** control, or:

```sh
murmur privacy offline-all
murmur privacy configured
```

Offline-all uses the configured local speech engine for capture and bypasses
cleanup entirely, including loopback proxies. Set up the local engine before
selecting this policy. Restoring configured providers restores any prior cleanup
opt-in. CLI changes apply to the next attempt. Cancel an active attempt before
changing its network policy.

## Editing and delivery

The provider proposes a strict version-1 edit plan, not replacement prose. The app
renders from original source tokens. It accepts English `um`/`uh`/`erm` removals,
conservative single-token corrections with `sorry`, `correction` or `I mean`, and
list/paragraph breaks. Arbitrary clause deletion, reordering, generated words,
negation deletion, unsupported languages for deletion, quotations and literal
material fall back to raw text. Empty/invalid plans, refusals, tool calls,
truncated/oversized responses, network errors and deadlines retain raw text.
The editor keeps existing indentation, line breaks and unusual spacing by
rejecting edits that would normalize them. Sentence-ending punctuation blocks
a proposed correction across a sentence boundary.
Locally configured recognition hints are protected from deletion without being
sent to the cleanup provider. Corrections and punctuation outside these
conservative rules remain unchanged. Unquoted words that resemble fillers and
ambiguous correction cues still require review of the delivered text.

Exact deliberate snippet cues expand locally and bypass cleanup. Microphone Stop
and cleanup must succeed before optional text processing. Escape/cancellation,
generation fencing and the original-field/window checks still govern delivery.
Local multiline formatting is retained for **Copy Last Transcript**, without an
automatic paste or Enter key. Remote cleanup retains raw text when formatting
would violate its existing single-line/printable paste policy.

## Corpus and evidence

`tests/fixtures/cleanup/v1.json` is synthetic, versioned golden/adversarial data.
Run its validator and timing report without any provider or credential access:

```sh
cargo run --locked --example cleanup_eval
```

For a separately opted-in provider, an explicit `--provider` run evaluates that
configured model on the same synthetic corpus. It reports golden matches, raw
fallbacks and cleanup-stage elapsed time without logging transcript content.
`raw_baseline_matches` scores the unchanged transcript against the same expected
delivery as `delivered_matches`. Provider availability is reported separately,
so a safe fallback can match the expected delivery without counting as model
evidence. Exact golden matches measure these fixtures only. Real-model meaning
preservation and total release-to-paste latency remain open release gates.
Cleanup stays off by default.

| Requirement | Automated evidence |
| --- | --- |
| Independent opt-in, explicit destination, Offline-all and local snippets | [Settings and privacy tests](../../crates/murmur/tests/cleanup_http.rs) and [fake adapter tests](../../crates/murmur/tests/cleanup.rs) |
| Fillers, corrections, list formatting and adversarial dictation | [Version 1 corpus](../../crates/murmur/tests/fixtures/cleanup/v1.json) and [corpus report](../../crates/murmur/examples/cleanup_eval.rs) |
| Raw fallback, bounded preparation and utterance-only requests | [Fake timeout and failure tests](../../crates/murmur/tests/cleanup.rs), [preparation ownership tests](../../crates/murmur/tests/cleanup_ownership.rs) and [synthetic HTTP tests](../../crates/murmur/tests/cleanup_transport.rs) |
| Escape, changed field and newer attempt | [Cancellation and completion tests](../../crates/murmur/tests/cleanup_completion.rs) and [Linux desktop review tests](../../crates/murmur/src/platform/linux.rs) |

The red run of `cargo test --offline --locked -p murmur --test cleanup` showed
that a late response could remove a filler after the deadline and an edit could
flatten a technical transcript. The same tests pass with an absolute deadline
and conservative layout validation. The corpus also covers an apology in the next
sentence, where deleting the preceding name would change the message.
The offline validator matched all 18 expected deliveries. The unchanged
baseline matched 14 of 18.

For native acceptance, use the same synthetic recordings and ASR configuration
with cleanup off and on. Record release-to-winning-ASR-text, cleanup-stage
duration and release-to-field insertion separately. On Linux record
release-to-review and time to the manual paste separately. Compare field text
to the expected output and unchanged baseline, reviewing names, numbers,
negation and technical tokens. Repeat with a missing model or unavailable
network, Escape during cleanup, a focus change and a new attempt. Verify raw
fallback, no stale insertion, and no hosted requests with Offline-all enabled.
Record cold and warm sample counts and median and p95 latencies before
considering a default change. Native microphone, clipboard, focus, IME,
RustDesk and real-provider results remain unverified here. Local cleanup is
future adapter work.

Actual tests first exposed calls while disabled/offline, unbounded waiting,
late-success cancellation, missing edit validation, credential access under
Offline-all, premature snippet expansion, a contracted-negation deletion, a vocabulary name
removed as a filler and an unbounded credential initializer. The
regression suites cover source-preserving edits, HTTP privacy/failure behavior,
configuration persistence, generation/focus changes and owned AppKit menu actions.
The AppKit fixture has no Shell, event tap, microphone, credential, clipboard or
foreground-window capability. It checks real native menu state/action routing;
it does not establish physical typing, IME or app compatibility.

Protocol references: [Chat Completions request and response](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)
and [structured outputs](https://developers.openai.com/api/docs/guides/structured-outputs?api-mode=chat).
Compatible providers must support the requested strict JSON schema. Redirects,
ambient proxies and plaintext remote endpoints are refused; no fallback protocol
silently weakens validation. `store: false` and a completion-token cap accompany
requests, and the response is bounded to 64 KiB.
