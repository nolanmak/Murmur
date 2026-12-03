# System audio exclusion backend

The native backend now translates Unix PIDs to Core Audio process object IDs
before building a global-except tap. It preserves exact bundle identifiers on
macOS 26 and enables process restoration. Unsupported selectors, unresolved
process IDs and invalid bundle identifiers fail rather than silently selecting
the whole mix. Below macOS 26, bundle-based exclusions are explicitly refused;
PID exclusions remain supported after native translation.

Recording settings provide independent opt-in Spotify and Brave exclusions.
The daemon and recording CLI use the saved choice for the next recording.
The settings panel reports when the saved app or helper metadata cannot be
resolved. Start checks the policy again and refuses capture if it cannot build
the filtered tap. Brave exclusion covers all Brave audio, including meetings.

Acceptance in #215 remains open. Complete helper coverage, late starts/restarts
and actual waveform exclusion need a signed-app capture test. The descriptor
property tests and synthetic audio matrix exercise configuration and downstream
handling.

Regression-first tests reproduced five failures in the original behavior;
all six planner tests now pass. Full audio tests and strict all-target audio
Clippy pass on macOS 26.4. An owned native descriptor test verifies that exact
bundle IDs and process restoration reach AppKit/Core Audio's description object
without creating a tap, opening a device or invoking a capture permission.

Native contracts: Apple documents `processes` as AudioObjectIDs (not PIDs),
`bundleIDs` as exact process bundle IDs and `processRestoreEnabled` as retaining
process identities across exit/restart. The latter two are macOS 26 APIs.
See [CATapDescription](https://developer.apple.com/documentation/coreaudio/catapdescription).

Murmur captures microphone audio only. Excluding system applications cannot
remove music that physically reaches the microphone; headphones avoid that
path. This backend change does not change Murmur capture.


## Signed-app qualification

Use headphones or digital isolation, an installed signed FlyOnTheWall build,
and authorized test audio. Record the macOS version and build, FlyOnTheWall
version, Spotify/Brave/Chrome versions, and output device for each run.

| Saved policy | Expected system-track sources |
| --- | --- |
| Both off | Spotify, Brave, Chrome |
| Spotify only | Brave, Chrome |
| Brave only | Spotify, Chrome |
| Both on | Chrome |

Use distinct spoken phrases or tones for each source and a separate microphone
phrase. In every row, confirm that playback remains audible, the mic track
retains the mic phrase, and recording indicators and Stop/finalization work.
Listen to the saved system and mic tracks separately and inspect the transcript
for the source phrases. Repeat filtered runs with the selected apps closed at
Start, playback started after Start, apps quit and relaunched, browser audio
helpers replaced, and the output switched or audio rebuilt after sleep/wake.
Record the observed result for each case, including any affected-source error.
On an older OS, verify that a saved filtered choice refuses Start and that
explicitly saving both toggles off permits the full mix.

Native playback qualification is pending. The minimum API version is verified
from the macOS SDK declarations. Actual routing across supported OS versions,
app updates that change helper identifiers, and helper churn still require
the signed-app runs above.
