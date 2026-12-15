# FlyOnTheWall is now Murmur

The meeting recorder FlyOnTheWall and the dictation app Murmur are one app,
named **Murmur**. You install one thing. This note says what changes for an
existing install and what you have to update by hand.

## What changed

| | Before | Now |
|---|---|---|
| App bundle | `FlyOnTheWall.app` | `Murmur.app` |
| Local build | `packaging/build/FlyOnTheWall.app` | `packaging/build/Murmur.app` |
| Name in System Settings, the menu bar and the dashboard | FlyOnTheWall | Murmur |
| Dictation | the separate Murmur app | **Dictation** in Murmur's menu-bar menu |
| `murmur` command line | inside the old Murmur app | `Murmur.app/Contents/MacOS/murmur` |

## What did not change

The app's identity is the same, so nothing has to be migrated:

- Bundle identifier `com.flyonthewall.fotw` and the executable `fotwd`.
- The meeting library and its folder,
  `~/Library/Application Support/com.flyonthewall.fotw/`.
- The keychain service `com.flyonthewall.fotw`, including the library's
  master key and your API keys. Opening the library should raise no new
  keychain prompt.
- Dictation's own files in `~/Library/Application Support/Murmur/` (settings,
  vocabulary, models).
- Command names (`fotwd`, `fotw`, `murmur`), environment variables
  (`FOTW_*`, `MURMUR_*`) and `fotwd.log`.
- Your local signing certificate. A Mac set up before the rename keeps
  "FlyOnTheWall Dev"; only a new setup creates "Murmur Dev", so no permission
  has to be granted again.
- Your templates folder: `~/.flyonthewall/templates` stays in use where it
  exists. A new install uses `~/.murmur/templates`.

## Permissions

macOS ties the Microphone, System Audio Recording, Accessibility and Input
Monitoring grants to the app's signing identity, which is unchanged, so they
are expected to carry over to `Murmur.app`. **This has not been verified on a
real upgrade yet.** If recording or dictation stops working after the rename,
open System Settings → Privacy & Security and switch Murmur on again in the
pane that is missing it.

If you used the old Murmur dictation app, System Settings lists two "Murmur"
rows under Accessibility and Input Monitoring until you delete the old app.
Keep the one that belongs to the new `Murmur.app`. The Dictation menu shows
"The old Murmur app can be deleted" with a "Show in Finder" item while the
old one is still on disk. Murmur never deletes it for you.

## Dictation

- On a Mac where the old Murmur app was used, dictation starts **on**. The new
  app removes the old app's login item, and waits until the old app is quit
  before taking over the hotkey: choose **Dictation → Quit old Murmur**.
- Everywhere else dictation starts **off**, and no new permission is requested
  until you turn it on under **Dictation**.
- Murmur does not start at login by itself. The old app's "Open at login" is
  gone; add `Murmur.app` to System Settings → General → Login Items if you
  want that.
- `murmur run` on macOS no longer starts anything. It prints "Dictation runs
  inside the app. Open it instead."

## What you have to update by hand

Anything that launches the app or its tools **by path** breaks until you
change `FlyOnTheWall.app` to `Murmur.app` in it:

- Shell aliases such as
  `alias fotwd=".../FlyOnTheWall.app/Contents/MacOS/fotwd"`.
- Your own LaunchAgents or login scripts that open the old bundle.
- MCP client configuration that names
  `.../FlyOnTheWall.app/Contents/MacOS/fotwd mcp`.
- A `~/.local/bin/murmur` that is a regular file or a symlink to somewhere
  other than the old Murmur app. A symlink into the old Murmur app is
  repointed for you when the new app starts.

These correct themselves: Talk's MCP config, which is rewritten on every Talk
(the meeting MCP server is now called `murmur-meetings`), and the commands in
the README and `just run`. An agent config you wrote by hand that names the
server `flyonthewall` keeps working: tool names come from your entry, not
from the server.

After building the new bundle you can delete the old
`packaging/build/FlyOnTheWall.app`. Quit it first if it is still running.
