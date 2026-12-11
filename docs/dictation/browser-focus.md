# Browser focus before recording

Murmur requests Accessibility exposure from the focused app while idle and
before reading focus. Local capture requires a supported field at preflight.
If a browser is still building its Accessibility tree, focus the intended field
and retry once it is available. Preflight does not wait for a different field to
become eligible.

Completion rechecks the captured app, window and element. Browser controls need
to expose writable selected text, and browser compatibility is pending the
[signed-app matrix](local-paste.md). RustDesk uses a separate delivery route.
