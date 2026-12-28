// Sharing drafts stay in memory across meeting navigation until saved. Nothing
// here sends a message. The configured GitHub worker can sync saved briefs.
const sharingEditors = new Map();

// Unsaved content stays available across navigation, but a cached editor must
// not keep its old DOM (or a clean document's full excerpts) alive.
function trimSharingEditor(id, editor) {
  if (editor.render || editor.dirty || editor.busy) return;
  editor.document = null; editor.markdown = ""; editor.loaded = false;
  editor.excluded.clear(); editor.message = "Loading document…";
  if (!(editor.purpose || editor.audience || editor.incorrectName || editor.correctName
      || editor.optionsOpen || editor.reviewOpen || editor.includeTranscript === false)) {
    if (sharingEditors.get(id) === editor) sharingEditors.delete(id);
  }
}
function releaseSharingDocument() {
  for (const [id, editor] of sharingEditors) {
    editor.render = null; editor.dropOffer = null;
    trimSharingEditor(id, editor);
  }
}

function sharingTime(ms) {
  return new Intl.DateTimeFormat("en-US", {
    timeZone: "America/New_York", year: "numeric", month: "short", day: "numeric",
    hour: "numeric", minute: "2-digit", second: "2-digit", timeZoneName: "short",
  }).format(new Date(ms));
}
function sharingOffset(ms) {
  const seconds = Math.floor(ms / 1000);
  return [Math.floor(seconds / 3600), Math.floor(seconds / 60) % 60, seconds % 60]
    .map(n => String(n).padStart(2, "0")).join(":");
}
function sharingTranscriptOffset(doc, offsetMs) {
  // Legacy drafts with no origin remain explicitly capture-relative until
  // the server can hydrate them from the full authoritative transcript.
  return sharingOffset(offsetMs - (doc.speech_origin_ms ?? 0));
}
function sharingTimeBasis(doc) {
  return doc.speech_origin_ms === null || doc.speech_origin_ms === undefined
    ? "Time since recording started" : "Time since first speech";
}
function sharingEscaped(value) {
  return String(value).replace(/[\\`*_{}\[\]<>#!|]/g, "\\$&");
}
function sharingSelection(editor) {
  return editor.document.excerpts.filter(e => !editor.excluded.has(e.index));
}
function sharingCorrectedSource(doc, value) {
  const rules = doc.name_corrections || [];
  if (!rules.length) return value;
  const byName = new Map(rules.filter(r => r.from).map(r => [r.from, r.to]));
  const escaped = Array.from(byName.keys()).sort((a,b) => b.length-a.length)
    .map(name => name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  if (!escaped.length) return value;
  const pattern = new RegExp("(?<![\\p{L}\\p{N}])(?:" + escaped.join("|") + ")(?![\\p{L}\\p{N}])", "gu");
  return value.replace(pattern, name => "[" + byName.get(name) + "]");
}
function sharingMarkdown(editor) {
  const doc = editor.document;
  let md = editor.markdown.trim() + "\n\nMeeting: " + sharingTime(doc.started_at_ms) + "\n";
  if (!editor.includeTranscript) return md;
  if (doc.name_corrections?.length) md += "\nUser-confirmed name corrections appear in brackets. The original transcript is unchanged.\n";
  md += "\n## Selected meeting transcript\n\nSharing edition; omissions are marked. Source wording is preserved. Speaker labels may be incomplete.\n";
  md += "\n" + sharingTimeBasis(doc) + ".\n";
  let next = 0;
  for (const e of sharingSelection(editor)) {
    if (e.index > next) md += "\n[Conversation omitted from sharing copy.]\n";
    md += "\n> [" + sharingTranscriptOffset(doc, e.offset_ms) + " | " + sharingTime(e.at_ms) + "] "
      + sharingEscaped(e.speaker) + ": " + sharingEscaped(sharingCorrectedSource(doc, e.text)).replace(/\n/g, "\n> ") + "\n";
    next = e.index + 1;
  }
  if (next < doc.source_segments) md += "\n[Remaining conversation omitted from sharing copy.]\n";
  return md;
}
function sharingFilename(doc, meetingTitle) {
  // The meeting title is the one shared name — prefer it so a download matches
  // the library menu and the detail header, even for a draft generated before a
  // rename. Fall back to the document's own title, which for an untitled
  // meeting is the model-inferred one.
  const name = (meetingTitle && meetingTitle.trim()) || doc.title || "";
  return (name.replace(/[^\p{L}\p{N} _-]/gu, "").trim().slice(0, 100) || "Meeting document");
}
function downloadSharingDocument(editor) {
  const filename = sharingFilename(editor.document, editor.meetingTitle) + ".md";
  const url = URL.createObjectURL(new Blob([sharingMarkdown(editor)], {type: "text/markdown;charset=utf-8"}));
  const a = document.createElement("a");
  a.href = url; a.download = filename;
  try {
    document.body.appendChild(a); a.click();
  } finally {
    a.remove(); setTimeout(() => URL.revokeObjectURL(url), 30000);
  }
  return filename;
}
function sharingPreview(editor, root) {
  clear(root);
  renderMarkdown(editor.markdown, root, 0);
  root.appendChild(text("p", "Meeting: " + sharingTime(editor.document.started_at_ms), "document-date"));
  if (!editor.includeTranscript) return;
  if (editor.document.name_corrections?.length) root.appendChild(text("p", "User-confirmed name corrections appear in brackets. The original transcript is unchanged.", "meta"));
  const section = document.createElement("section");
  section.className = "document-transcript";
  section.appendChild(text("h2", "Selected meeting transcript"));
  section.appendChild(text("p", "Sharing edition; omissions are marked. Source wording is preserved. Speaker labels may be incomplete.", "document-date"));
  section.appendChild(text("p", sharingTimeBasis(editor.document), "meta"));
  let next = 0;
  for (const e of sharingSelection(editor)) {
    if (e.index > next) section.appendChild(text("p", "[Conversation omitted from sharing copy.]", "document-omission"));
    const row = document.createElement("div");
    row.className = "document-excerpt";
    row.appendChild(text("p", sharingTranscriptOffset(editor.document, e.offset_ms) + " | " + sharingTime(e.at_ms) + " · " + e.speaker, "document-stamp"));
    row.appendChild(text("p", sharingCorrectedSource(editor.document, e.text)));
    section.appendChild(row);
    next = e.index + 1;
  }
  if (next < editor.document.source_segments) section.appendChild(text("p", "[Remaining conversation omitted from sharing copy.]", "document-omission"));
  root.appendChild(section);
}
function printSharingDocument(editor) {
  let root = document.getElementById("sharing-print");
  if (root) root.remove();
  root = document.createElement("article");
  root.id = "sharing-print";
  sharingPreview(editor, root);
  document.body.appendChild(root);
  const oldTitle = document.title;
  document.title = sharingFilename(editor.document, editor.meetingTitle);
  const cleanup = () => { root.remove(); document.title = oldTitle; };
  window.addEventListener("afterprint", cleanup, { once: true });
  window.print();
}
// "M:SS" since `sinceMs`.
function sharingElapsed(sinceMs) {
  const secs = Math.max(0, Math.floor((Date.now() - sinceMs) / 1000));
  return Math.floor(secs / 60) + ":" + String(secs % 60).padStart(2, "0");
}
// Rough minutes for the summary plus document of a meeting this long: about a
// minute of overhead and 2.5 s per meeting minute (a 54-minute call took 186 s).
function sharingEstimateMinutes(durationMs) {
  const minutes = (durationMs || 0) / 60000;
  return Math.max(1, Math.round((60 + 2.5 * minutes) / 60));
}
// What a new draft should cost, at list prices, before it is asked for.
function sharingPriceText(offer) {
  if (!offer.cost_micros) return "The cost of this document could not be estimated. It is billed to your Anthropic key.";
  const most = offer.max_cost_micros ? " (at most " + dollars(offer.max_cost_micros) + ")" : "";
  return "This will use about " + offer.input_tokens.toLocaleString("en-US") + " tokens and cost about "
    + dollars(offer.cost_micros) + most + " on your Anthropic key.";
}
async function sharingRequest(id, body) {
  const result = await api("/api/meetings/" + encodeURIComponent(id) + "/document", {
    method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  });
  if (result.error) throw new Error(result.error);
  return result;
}
function mountSharingDocument(detail, host) {
  releaseSharingDocument();
  if (detail.meeting.state !== "ready") return;
  const id = detail.meeting.id;
  let editor = sharingEditors.get(id);
  if (!editor) {
    editor = { document: null, markdown: "", revision: 0, purpose: "", audience: "",
      busy: false, loaded: false, dirty: false, automatic: true, includeTranscript: true,
      excluded: new Set(), message: "Loading document…" };
    sharingEditors.set(id, editor);
  }
  // Refreshed on every mount, not just creation: after a rename the detail pane
  // re-mounts with the new meeting title, and the download/print name reads it.
  editor.meetingTitle = detail.meeting.title || "";
  editor.durationMs = detail.meeting.duration_ms || 0;
  const panel = document.createElement("section");
  panel.className = "sharing-panel";
  host.appendChild(panel);
  editor.render = render;

  function accept(state) {
    editor.document = state.document; editor.revision = state.revision;
    editor.automatic = state.automatic; editor.loaded = true;
    editor.billed = Boolean(state.billed);
    editor.markdown = state.document ? state.document.markdown : "";
    editor.excluded = new Set(); editor.dirty = false;
    // The background pass is still writing this meeting's summary and
    // automatic draft (#372 follow-up): wait for it instead of a second call.
    editor.preparingSince = !state.document && state.preparing_since_ms ? state.preparing_since_ms : null;
    if (state.document && editor.waitingToDownload) {
      editor.waitingToDownload = false;
      startDownload();
    }
    if (!state.document && !editor.preparingSince) editor.waitingToDownload = false;
    if (editor.preparingSince) tick();
  }
  // One timer at a time: repaints the elapsed clock every second, and while
  // the automatic draft is being written, checks every 3 s whether it landed.
  function tick() {
    if (editor.ticking) return;
    editor.ticking = true;
    setTimeout(async () => {
      editor.ticking = false;
      if (!editor.preparingSince && !editor.busy) return;
      editor.ticks = (editor.ticks || 0) + 1;
      if (editor.preparingSince && !editor.busy && editor.ticks % 3 === 0) {
        try { accept(await sharingRequest(id, {action: "load"})); } catch (_) { /* next tick */ }
      }
      editor.render?.();
      if (editor.preparingSince || editor.busy) tick();
    }, 1000);
  }
  async function run(body, label, download = false) {
    if (editor.busy) return;
    editor.busy = true; editor.downloading = download; editor.message = label;
    editor.busySince = Date.now(); tick(); editor.render?.();
    try {
      const state = await sharingRequest(id, body);
      if (body.action === "configure") editor.automatic = state.automatic;
      else accept(state);
      editor.message = body.action === "configure" ? "Preference saved." : "";
      if (download) startDownload();
      if (body.action === "correct_name" && typeof currentDetail !== "undefined"
          && currentDetail?.meeting.id === id && typeof openMeeting === "function") {
        await openMeeting(id);
      }
    } catch (e) { editor.message = e.message === "request failed" ? "Could not load or save the document. Check the connection and retry." : e.message; }
    editor.busy = false; editor.downloading = false; editor.render?.();
    trimSharingEditor(id, editor);
  }
  const generate = () => {
    editor.offer = null;
    return run({action: "generate", purpose: editor.purpose, audience: editor.audience, revision: editor.revision},
      "Creating your document… It will download when ready.", true);
  };
  // Ask what a new draft would cost and offer it at that price.
  async function priceDraft() {
    if (editor.busy) return;
    editor.busy = true; editor.message = "Checking what this will cost…"; editor.render?.();
    try {
      const {estimate} = await sharingRequest(id, {action: "estimate", purpose: editor.purpose,
        audience: editor.audience, revision: editor.revision});
      // The engine in use is not billed by the token after all.
      if (!estimate) { editor.busy = false; return generate(); }
      editor.offer = estimate;
    } catch (_) { editor.offer = {}; }
    editor.message = sharingPriceText(editor.offer);
    editor.busy = false; editor.render?.();
    trimSharingEditor(id, editor);
  }
  function button(label, handler, disabled = false) {
    const b = text("button", label); b.type = "button"; b.disabled = disabled;
    b.addEventListener("click", handler); return b;
  }
  function field(label, key, placeholder, max) {
    const l = text("label", label, "document-field");
    const input = document.createElement("input"); input.value = editor[key] || ""; input.placeholder = placeholder;
    input.maxLength = max; input.disabled = editor.busy;
    input.addEventListener("input", () => { editor[key] = input.value; editor.dropOffer?.(); }); l.appendChild(input); return l;
  }
  function checkbox(label, checked, handler) {
    const l = document.createElement("label"); l.className = "document-check";
    const c = document.createElement("input"); c.type = "checkbox"; c.checked = checked; c.disabled = editor.busy;
    c.addEventListener("change", () => handler(c.checked)); l.append(c, document.createTextNode(label)); return l;
  }
  function startDownload() {
    try {
      const filename = downloadSharingDocument(editor);
      editor.message = "Download started: " + filename;
    } catch (_) {
      editor.message = "Your draft is saved, but the download could not start. Click Download .md to retry.";
    }
  }
  function statusText() {
    const estimate = "usually about " + sharingEstimateMinutes(editor.durationMs) + " min";
    if (!editor.document && editor.preparingSince && !editor.busy) {
      return "Writing this meeting's summary and document now: " + sharingElapsed(editor.preparingSince)
        + " so far (" + estimate + "). " + (editor.waitingToDownload
          ? "It will download as soon as it's ready."
          : "Click Download when ready to get it the moment it lands.");
    }
    if (editor.busy && editor.busySince && editor.message.startsWith("Creating")) {
      return "Creating your document: " + sharingElapsed(editor.busySince) + " so far (" + estimate
        + "). It will download when ready.";
    }
    return editor.message;
  }
  function render() {
    if (!panel.isConnected) return;
    clear(panel);
    panel.appendChild(text("h3", "Meeting document"));
    panel.appendChild(text("p", "Create a document from this meeting and download it automatically. Your browser saves the file to its download folder.", "meta"));
    if (typeof githubSettings !== "undefined" && githubSettings?.enabled && githubSettings.mode === "auto") {
      panel.appendChild(text("p", "Saved briefs and summaries sync automatically to " + githubSettings.repo + ".", "meta"));
    }
    const actions = document.createElement("div"); actions.className = "document-actions";
    // Billed by the token: say what it costs, and spend nothing until asked again.
    const create = () => editor.billed ? priceDraft() : generate();
    const primary = button("", () => {
      if (!editor.document && editor.preparingSince) {
        editor.waitingToDownload = true; editor.render?.(); return;
      }
      if (!editor.document) return create();
      if (editor.dirty) return run({action: "save", revision: editor.revision, markdown: editor.markdown,
        excluded_indices: Array.from(editor.excluded)}, "Saving your changes…", true);
      startDownload(); editor.render?.();
    });
    // The spinner is CSS on the button itself, so the label stays the button's whole text.
    primary.className = editor.busy && editor.downloading ? "document-primary is-busy" : "document-primary";
    const updatePrimary = () => {
      primary.textContent = !editor.document && editor.preparingSince ? "Download when ready"
        : !editor.document ? "Create & download .md"
        : editor.dirty ? "Save & download .md" : "Download .md";
      primary.disabled = editor.busy || !editor.loaded || (editor.dirty && !editor.markdown.trim())
        || Boolean(editor.waitingToDownload && !editor.document);
    };
    updatePrimary();
    const paintActions = () => {
      clear(actions);
      if (editor.offer && !editor.busy && !editor.dirty) {
        const cost = editor.offer.cost_micros;
        const confirm = button(cost ? "Create for about " + dollars(cost) : "Create anyway", generate);
        confirm.className = "document-primary";
        actions.append(confirm, button("Cancel", () => editor.dropOffer()));
      } else actions.appendChild(primary);
      if (editor.document) actions.appendChild(button("Print / PDF", () => printSharingDocument(editor), editor.busy));
      if (!editor.loaded && !editor.busy) actions.appendChild(button("Retry", () => run({action: "load"}, "Loading document…"), editor.busy));
    };
    paintActions();
    panel.appendChild(actions);
    const status = document.createElement("p"); status.className = editor.busy ? "document-status is-busy" : "document-status";
    status.setAttribute("role", "status");
    if (editor.busy) {
      const spinner = document.createElement("span"); spinner.className = "document-spinner";
      spinner.setAttribute("aria-hidden", "true"); status.appendChild(spinner);
    }
    status.appendChild(document.createTextNode(statusText())); panel.appendChild(status);
    // The price was for other wishes, or a new draft would now replace an edit.
    // Only the buttons are redrawn, so whoever is typing keeps their place.
    editor.dropOffer = () => {
      if (!editor.offer) return;
      editor.offer = null; editor.message = "";
      status.textContent = ""; paintActions();
    };

    const options = document.createElement("details"); options.className = "document-options";
    options.open = Boolean(editor.optionsOpen);
    options.addEventListener("toggle", () => { editor.optionsOpen = options.open; });
    options.appendChild(text("summary", "Customize"));
    const preferences = document.createElement("div"); preferences.className = "document-preferences";
    preferences.append(field("Meeting purpose", "purpose", "Figure it out from the meeting", 2000),
      field("Who is it for?", "audience", "E.g. videographer or client", 500));
    options.appendChild(preferences);
    options.appendChild(checkbox("Include the selected transcript", editor.includeTranscript, value => {
      editor.includeTranscript = value;
      if (editor.document) sharingPreview(editor, preview);
    }));
    options.appendChild(checkbox("Prepare drafts automatically after meetings", editor.automatic,
      automatic => run({action: "configure", automatic}, "Saving preference…")));
    options.appendChild(text("p", "Background drafts stay in the app. Downloads start when you click Create or Download.", "meta"));
    const regenerate = editor.document ? button("Create new draft & download .md", create, editor.busy || editor.dirty) : null;
    const moreActions = document.createElement("div"); moreActions.className = "document-actions";
    if (regenerate) moreActions.appendChild(regenerate);
    moreActions.appendChild(button("Reload saved draft", () => run({action: "load"}, "Loading document…"), editor.busy || editor.dirty));
    options.appendChild(moreActions);
    panel.appendChild(options);
    if (!editor.document) return;

    const review = document.createElement("details"); review.className = "document-edit";
    review.open = Boolean(editor.reviewOpen);
    review.addEventListener("toggle", () => { editor.reviewOpen = review.open; });
    review.appendChild(text("summary", "Review or edit"));
    const names = document.createElement("div"); names.className = "document-preferences";
    names.append(field("Name as transcribed", "incorrectName", "Incorrect spelling", 100),
      field("Correct name", "correctName", "Verified spelling", 100));
    const correctName = button("Remember name correction", () => run({action: "correct_name",
      revision: editor.revision, incorrect_name: editor.incorrectName || "", correct_name: editor.correctName || ""},
      "Saving name correction…"), editor.busy || editor.dirty);
    review.append(names, correctName);
    review.appendChild(text("p", "Applies to this meeting’s summary, document, and future regeneration. Original audio and transcript stay intact.", "meta"));
    for (const rule of editor.document.name_corrections || []) {
      review.appendChild(text("p", rule.from + " → " + rule.to, "meta"));
    }
    if (editor.document.review_notes.length) {
      const notes = document.createElement("div"); notes.className = "document-review";
      notes.appendChild(text("strong", "Details to check before sharing"));
      const list = document.createElement("ul");
      for (const note of editor.document.review_notes) list.appendChild(text("li", note));
      notes.appendChild(list); review.appendChild(notes);
    }
    const area = document.createElement("textarea"); area.value = editor.markdown;
    area.maxLength = 100000; area.disabled = editor.busy; area.setAttribute("aria-label", "Document text (Markdown)");
    const dirtyLabel = text("p", editor.dirty ? "Unsaved changes. Save & download when you’re ready." : "", "meta");
    const markDirty = () => {
      editor.dirty = true; editor.dropOffer?.(); dirtyLabel.textContent = "Unsaved changes. Save & download when you’re ready.";
      updatePrimary(); if (regenerate) regenerate.disabled = true;
      correctName.disabled = true;
      sharingPreview(editor, preview);
    };
    area.addEventListener("input", () => { editor.markdown = area.value; markDirty(); });
    review.append(area, dirtyLabel);
    const selection = document.createElement("details"); selection.className = "document-selection";
    const selectionTitle = text("summary", "Selected transcript · " + sharingSelection(editor).length + " excerpts");
    selection.appendChild(selectionTitle);
    selection.appendChild(text("p", "Uncheck anything you don’t want in the file. The original meeting stays intact.", "meta"));
    for (const e of editor.document.excerpts) {
      selection.appendChild(checkbox(sharingTranscriptOffset(editor.document, e.offset_ms) + " | " + sharingTime(e.at_ms) + " · " + e.text, !editor.excluded.has(e.index), keep => {
        if (keep) editor.excluded.delete(e.index); else editor.excluded.add(e.index);
        selectionTitle.textContent = "Selected transcript · " + sharingSelection(editor).length + " excerpts";
        markDirty();
      }));
    }
    review.appendChild(selection); panel.appendChild(review);
    panel.appendChild(text("p", "For: " + editor.document.audience, "meta"));
    const preview = document.createElement("article"); preview.className = "sharing-preview";
    sharingPreview(editor, preview); panel.appendChild(preview);
  }
  render();
  if (!editor.dirty && !editor.busy) run({action: "load"}, "Loading document…");
  // A meeting-ready event may have replaced this panel while generation ran.
  // The closure uses editor.render, so results land in the current panel.
}
