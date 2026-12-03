# Browser focus before recording

Murmur prewarms the focused app’s Accessibility tree while idle by requesting
AXManualAccessibility and AXEnhancedUserInterface. At dictation start, it
requires a focused local field with writable selected text. If the browser or
Electron app has yet to expose the field, click into the input and start a new
attempt. This avoids authorizing a field that appears after the start.

At completion, Murmur compares the retained app, field and observed window with
the current Accessibility focus before writing. The [signed-app matrix](local-paste.md)
tracks browser support, including whether an acknowledged write appears in the
field and survives subsequent editing. Browser address bars and web content
editors can expose different Accessibility capabilities.
