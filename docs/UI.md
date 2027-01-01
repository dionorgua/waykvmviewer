# User interface

Scroll Lock is the private shortcut prefix when it is the first key pressed.
If another key is already held, Scroll Lock is ordinary TARGET input for that
press/release. Keys in a private gesture stay local until all are released.

## Shortcut map

The prefix is `ScrollLock` by default. `--menu-key` changes it. Keys below are
logical labels. Local shortcut matching and the OSD key display follow the
session app layout selected by `--app-layout` (default `auto`); the menu labels
themselves stay logical. A single-character `--menu-key` is resolved through that
layout and must be usable without modifiers. Prompt text refers to the prefix as
the Menu key. Shortcut matching accepts equivalent layout-inferred modifiers
(for example either Shift for a digit that requires Shift), while explicitly
named modifiers such as `LShift` stay sided.

```text
Menu Key (ScrollLock by default)
├── Tap menu key             Toggle ABS/REL mode
└── Hold menu key            Controls
    ├── F                    Fullscreen
    ├── V                    Paste text
    │   ├── 1..9, 0, A..V    Choose target layout
    │   └── 1..4             Choose replacement marker, if needed
    ├── LeftShift + V        Paste serial number
    ├── I                    Information
    │   └── H                Open permissions help
    ├── C                    Capture
    │   ├── S                Save screenshot
    │   └── A                Save area screenshot
    ├── Z                    Zoom
    │   ├── =                Zoom in
    │   ├── -                Zoom out
    │   ├── Left/Right       Scroll view horizontally
    │   ├── Up/Down          Scroll view vertically
    │   ├── F                Fit
    │   └── T                Toggle fit / last zoom
    ├── O                    Options
    │   ├── S                Scale
    │   │   ├── A            Auto
    │   │   ├── 1            16:9
    │   │   ├── 2            4:3
    │   │   ├── 3            16:10
    │   │   ├── 4            5:4
    │   │   └── S            Scale to aspect
    │   ├── M                Mouse
    │   │   ├── A            Auto speed
    │   │   ├── 1..9         Sensitivity, 50..300%
    │   │   ├── C            Show local mouse cursor
    │   │   ├── J            Mouse jiggler
    │   │   └── W            Win98 absolute HID fix
    │   ├── O                Always show OSD
    │   ├── D                Show OSD details
    │   ├── Z                Suspend input
    │   └── P                Pause/resume audio
    ├── R                    Reset
    │   ├── V                Reset video
    │   ├── H                Reset HID
    │   ├── A                Reset audio
    │   └── S                Reset scaler, when connected
    └── Esc                  Send next key/chord as-is
```

While a persistent menu is open, its keys work without the prefix. `Esc` closes
a persistent menu. During paste, `Esc` or the prefix cancels. The layout choice
section lists only the layouts and replacement modes that are available.
Commas in shortcuts below separate menu steps: `Scroll Lock + O, M, J` means
open Options, release the opening chord, press and release `M` to open Mouse,
then press `J` to toggle Mouse jiggler.

- Hold Scroll Lock for the configured hold delay: show the main action menu.
  Release it to hide it.
- Tap Scroll Lock: select the other absolute/relative input mode immediately on
  release, with no double-press recognition or delay.
- Scroll Lock + Esc (or Esc while the main menu is held): consume the local chord
  and close the menu. Once all its keys are released, show “Next key/chord goes to
  target” for the configured passthrough window. The next gesture's presses and
  releases bypass local shortcuts until every key is up, even if the window expires
  meanwhile. The escape is then consumed; if no key is pressed, it simply expires.
- Esc while a persistent submenu is visible: close the submenu.
  This never arms passthrough or causes an input-mode change.
- Scroll Lock + F: toggle fullscreen. An action closes the current menu and
  cancels the pending hold/tap; releasing Scroll Lock does not also change modes.
- Scroll Lock + C, S: save one PNG screenshot of the latest captured frame to
  `--screenshot-dir` (current directory by default). The action does not change
  the playback pipeline. The OSD reports the saved filename or the failure.
  Screenshots support NV12, YUYV/YUY2, and MJPEG capture modes; MJPEG frames are
  decoded before PNG encoding. Existing files are not overwritten. The PNG
  follows the current Scale settings: Scale to aspect resamples the frame to the
  displayed aspect (for example 1920×1080 shown as 4:3 becomes 1440×1080), while
  Preserve capture aspect keeps the capture dimensions and embedded bars. Aspect
  changes in the same input batch apply before the screenshot geometry is
  resolved.
- Scroll Lock + C, A: select a rectangular area of the displayed video. The
  selector uses a crosshair cursor and an OSD hint while no rectangle is being
  drawn. Drag to draw a rectangle; pressing outside replaces the current
  rectangle immediately, and a plain click outside clears it. Reopening the
  selector for the same area workflow restores its last confirmed rectangle for
  the current session, stored in normalized coordinates and not persisted across
  restarts; future area workflows such as activity/silence monitors will keep
  independent remembered rectangles. Inside the
  rectangle the cursor shows move and dragging moves the rectangle without
  resizing. Corner and edge handles resize the rectangle with the mouse and
  show the corresponding resize cursor; hovering or dragging a handle highlights
  it in amber. Dragging inside uses a 3 logical-pixel movement threshold so
  small pointer jitter does not start a move or break double-click confirmation;
  moving clears the pending double-click. Double-click inside the rectangle or
  press Enter to confirm; on an
  empty selector, Enter or Tab first creates the centered 50% × 50% default
  rectangle (Enter again confirms it), and a restored rectangle can be confirmed
  directly with Enter. Escape cancels. Keyboard-only selection uses
  arrows or physical H/J/K/L; when no rectangle exists, the first direction key
  also creates a centered 50% × 50% rectangle in top-left mode. Tab cycles the active
  handle through top-left, bottom-right, and whole-rectangle move; Shift+Tab
  cycles in reverse; the active
  corner is highlighted in amber (the border turns amber in Move mode). Steps
  are Shift = 1, plain = 5, Ctrl = 30, and Ctrl+Shift = 150 target pixels, with
  local key repeat after a 350 ms initial delay at 40 ms intervals;
  moving follows the selected handle and clamps to the target bounds with a 4 px
  minimum. The single-line OSD readout shows target/capture pixel coordinates for
  both mouse and keyboard, for example `(160, 120) 320x240  TL` (`TL`, `BR`, or
  `Move`), independent of display scaling; `O` hides/shows that selector OSD
  line. After confirmation the selected area stays visible and an Area menu
  opens: `S` saves it as a cropped PNG in `--screenshot-dir`, `I` copies the
  cropped PNG image to the host clipboard, and `T` opens OCR languages for
  `Copy text (OCR)`. Escape in the Area menu returns to the rectangle selector
  with the same rectangle and active handle; Escape in the OCR language menu
  returns to the Area menu first. Escape in the selector itself cancels and
  restores the previous input mode. Selection temporarily uses absolute mouse
  mode and restores the previous input mode afterward. The crop
  follows the current Scale aspect correction and resolution policy, so
  selecting the whole image matches a normal screenshot. The OCR language menu
  shows mapped languages and other installed Tesseract languages; available
  entries are checkboxes toggled by their displayed keys and start unchecked on
  first open, with the selection remembered when the dialog is reopened for the
  session. Unavailable mapped entries are read-only, `N`/`P` page through long
  lists when present, `H` opens
  docs/OCR.md in the browser without closing the menu, and `Enter` recognizes
  the selected area and copies recognized plain text to the host clipboard. The
  menu stays open after validation errors; a successful OCR request closes it.
  OCR uses `--ocr-languages` and runs asynchronously with a bounded timeout and
  cancellation when playback stops or fails. Only one in-memory image capture
  (Copy as image or OCR) is active at a time; overlapping requests are rejected
  with `Image capture busy`.
- Scroll Lock + O: open Options. It stays open after releasing the prefix.
  `S` opens Scale, `M` opens Mouse, `O` toggles always-visible status OSD,
  `D` toggles the OSD detail line, `Z` toggles Suspend input, and `P` pauses or
  resumes audio playback. Checkbox changes keep Options open and update their
  checkmarks. Escape or Scroll Lock closes the menu without changing input mode.
- Scroll Lock + O, O: toggle always-visible status OSD.
- Scroll Lock + O, D: toggle the OSD detail line.
- Scroll Lock + O, Z: toggle Suspend input. Its menu checkbox shows whether input
  forwarding is suspended.
- Scroll Lock + O, M, J: toggle Mouse jiggler, independently of Suspend input.
- Scroll Lock + O, P: pause or resume audio playback. Its menu checkbox shows
  whether audio is paused. The entry is always visible; with audio disabled it
  does nothing.
- Scroll Lock + Left Shift + V: Paste serial number. Requires a
  single line containing only ASCII letters, digits, ordinary spaces and `-`.
  Spaces and hyphens are removed, preserving letter case; empty results or any
  other characters show an error. Line breaks (including a trailing newline),
  tabs, nonbreaking spaces and Unicode dashes are rejected. Valid input uses the
  same layout and replacement confirmation flow, paste pacing, progress and
  cancellation as ordinary paste. No serial-number or card checksum/length
  validation is applied.
- Scroll Lock + V: Paste text. Read the host clipboard and open a persistent menu.
  If enabled layouts can type the whole text, only those layouts are listed;
  otherwise choose how unsupported characters are substituted (`_`, `*`, decimal
  `(?12345?)`, or `<U+XXXX>`) before choosing a layout. Layout choices show how
  many distinct characters they cannot type. Make sure TARGET uses the chosen
  layout, then select its displayed key to confirm; Escape or Scroll Lock cancels.
  The menu appears even for one matching layout. Confirmation types the saved
  clipboard/keymap snapshot; dismissal or menu replacement discards it. Empty
  text, or text that no available layout or replacement marker can represent,
  shows a message instead. Clipboard contents are not logged.
  Clipboard reads are bounded to 64 KiB and three seconds; focus loss or a keymap
  change cancels an in-progress read. Only UTF-8 plain text is read.

- Scroll Lock + I: open Information. It stays open after releasing the prefix,
  remains visible when another application takes focus, and remains pinned until
  Escape or Scroll Lock closes it without changing input mode. The panel lists
  each configured backend in
  capture, metadata, HID, audio, scaler order with one title line containing its
  `CONN`, `OK`, `N/C`, `PERM`, `BUSY`, or `FAIL` state, backend label, backend-provided
  model name (falling back to the discovery name), device path, and USB ID. Audio
  omits the PipeWire node path from the title. Each backend has a fixed number of
  text lines below the title: normal information when available, or the backend
  diagnostic when problematic. Empty slots remain allocated so rows do not jump.
  The scaler is listed last and reserves four lines: input, output, a `Status`
  line only while non-fatal control queries are failing, and a `Mapping` line
  only while mapping is unavailable. Unused warning slots stay blank, so the
  panel height is constant while no notes are shown, and the last blank slot
  normally separates the rows from the footer. When no scaler row is present,
  one blank line still separates the footer. Audio state uses one line.
  Shared notes may be appended below the rows for permission denial, missing
  devices, busy devices, and a capture link below the preferred USB rate. The
  permission note points to `docs/PERMISSIONS.md`. The footer always includes
  `H to open permissions help` inline with the closing hint; `H` opens the full
  GitHub URL in the default browser through `xdg-open` without closing the
  panel, and a launch failure shows an OSD message. Notes
  wrap to a narrow column and are retained while a backend is connecting, so a
  retry does not flash the note away. The notes block is conditional and resizes
  the panel; it replaces the trailing spacing with one blank line on each side.
  Only the title line is colored: green when OK, red for any problem or while
  `CONN` marks an opening or starting owner, yellow for an attention condition,
  and gray for paused audio. `CONN` does not open the panel. While a backend
  reports `CONN`, its previous diagnostic stays visible, so reconnect retries do
  not change the panel height. Detail lines remain normal text. Disabled roles
  are omitted. Optional roles that resolved to none stay omitted for the session;
  selected roles that disconnect report their loss and can reconnect.
  Attention conditions are: capture active without recent frames, capture linked
  below its preferred USB rate, metadata signal absent, HID waiting for target
  enumeration, scaler seeing no signal, scaler control queries failing while the
  connection remains usable, and scaler mapping unavailable. Capture shows the
  negotiated capture resolution, nominal frame rate, encoding, USB link speed,
  and pipeline; when the link is slower than the device's preferred rate, the
  USB field also names the expected generation (for example,
  `480 Mbit/s (expects USB 3)`). Video metadata shows the
  resolution, vertical frequency, and pixel clock reported by the capture dongle;
  this is the dongle's source timing, not the scaler input path used by the OSD.
  Scaler shows input and output and uses its connected model or a pinned USB-ID
  name (`DSC 301 HD`, `DSC 301 HD (FT232)`); audio shows playback state without
  the node name; HID shows target state. `N/C`
  comes from discovery no longer finding the endpoint; I/O failures
  are shown as `FAIL` unless they are permission or busy errors. Missing or
  permission-denied devices open the panel automatically; dismissing a problem
  keeps it closed until that backend recovers to `OK`, a different backend
  becomes problematic, or it is opened manually.
- Scroll Lock + O, S: open Scale. It stays open after releasing the prefix and
  after adjustments. `A` selects Auto, `1` selects 16:9, `2` selects 4:3,
  `3` selects 16:10, `4` selects 5:4, and `S` toggles Scale to aspect. Escape or
  Scroll Lock closes it without changing input mode.
- Scroll Lock + O, M: open Mouse. It stays open after releasing the prefix
  and after adjustments. `A` toggles Auto speed; `1`–`9` select 50, 67, 75, 80,
  100, 125, 150, 200, or 300 percent sensitivity, with 100 percent selected
  initially; `C` toggles Show local mouse cursor (off by default); `J` toggles
  Mouse jiggler (off by default); `W` toggles Win98 absolute HID fix (off by
  default). Escape or Scroll Lock closes it without changing input mode.
- Scroll Lock + Z: open Zoom. It stays open after releasing the prefix and
  after adjustments, and shows the current zoom percentage. Zoom steps through
  fixed levels: 100, 125, 150, 200, 250, 300, 350, 400, 600, and 800 percent.
  Scroll actions move the view by 25% of the currently visible width or height
  with plain arrows, 50% with Ctrl, and 100% with Ctrl+Shift, clamping inside
  the frame. Holding `=`, `-`, or a scroll arrow repeats the action after a
  350 ms delay at 40 ms intervals while preserving any Ctrl/Ctrl+Shift step;
  releases, focus loss, overflow, and menu closure stop the repeat. `F` returns
  to Fit, and `T` toggles between Fit and the last non-fit zoom/pan view. Escape
  or Scroll Lock closes the submenu.
  While Zoom is visible, the mouse wheel scrolls the view, Ctrl+wheel steps
  through the zoom levels around the pointer position while keeping the frame
  point under the pointer in place as far as frame bounds allow, and
  left-button dragging pans the view in both axes.
  Those pointer events are consumed locally instead of forwarded to TARGET, and
  the local mouse cursor is shown while the Zoom panel is open. Outside Zoom,
  pointer forwarding is unchanged. Zoom is presentation-only: capture,
  screenshots, OCR, and future recording continue to use the complete frame,
  and no scrollbars are displayed. Absolute input and region selection map
  through the visible view; press/scroll hit testing and drags use the visible
  target-area intersection, while accepted releases remain possible outside
  it. The Scale outline and local cursor visibility follow the same clipped
  view. Relative mouse motion is scaled by the zoom factor so the same local
  movement tracks the magnified image. The view is session-local, survives
  window resize and playback reconnect, and does not change on focus loss or
  input-mode changes.
- Scroll Lock + R: open Reset. It stays open after releasing the prefix.
  `V` resets video capture by stopping playback and requesting one fresh start on
  the current capture path after teardown, with the stall/corruption restart
  budgets cleared. Metadata and scaler connections are unchanged. `H` resets the
  HID controller with one firmware reboot followed by a fresh open; an uncertain
  reboot is not retried. `A` stops the audio pipeline and requests one fresh
  start with a clean retry budget, clearing a prior pause; it fails with a
  notification when audio is disabled or its source is unavailable. `S` resets
  the scaler by closing and reopening its serial connection. Reset Scaler is
  shown only while the scaler is connected. Each reset shows a start
  notification; failures to start or complete the reset also show a failure
  notification. Escape or Scroll Lock closes the submenu.

Scale defaults to Auto with Scale to aspect enabled. Auto uses the latest usable
source aspect, falling back to capture aspect before any usable metadata. With a
communicating scaler, Auto also uses its known target mapping. Any explicit aspect
bypasses scaler mapping, including retained mapping after serial failure.
With known scaler mapping in Auto, Scale to aspect enabled corrects the image to
the source aspect using that mapping. Disabling it preserves the scaler's output
aspect (capture aspect if output timing is unknown), including intentional image
stretching and placement. Both states keep the same mouse mapping and active-area
outline; the checkbox changes presentation only.
Without automatic scaler mapping, scaling enabled treats the whole captured frame
as the desktop and corrects its aspect. Scaling disabled preserves capture aspect
and maps ABS input to the largest centered area of the chosen content aspect,
for embedded bars. Changes apply immediately and survive focus loss and reconnects
within the running application.
For an aspect-preserving external scaler, this assumes its output and capture
have the same aspect. Windows/GPU letterboxing requires selecting the inner
desktop's aspect manually and disabling scaling.

Mouse shows `Auto speed` with the calculated percentage, or separate
`x`/`y` percentages when they differ. Auto speed remains visible when auto is off.
Auto normalizes relative motion by the displayed target area and target
resolution; unavailable geometry falls back to 100 percent. The selected
sensitivity multiplies the auto result. The Mouse panel stays open
while its settings are adjusted.

While Scale is open, a cyan outline shows the active source area that accepts
absolute mouse input, clipped to the displayed video. With a communicating scaler,
it excludes source pixels hidden by overscan and follows XIMG placement. Drags
clamp to this area; accepted button releases still work outside it. Auto shows its
detected ratio beside its name whenever available, including while a manual
preset is selected. The reduced ratios 8:5 and 9:5 are displayed as 16:10 and
18:10 respectively; 18:10 has no manual preset.
When a scaler is selected, a compact section below the settings starts with its
model name and a colon. Information rows have a two-space indent and vertically
aligned colons. Resolution shows one size when source and output match, or source
→ output when they differ. Overscan shows the remaining source rectangle only
when a crop applies; Content shows the image rectangle only when placement differs
from the full output. The panel omits the closing-key hint and separate mapping,
output-size, and mouse-area rows; the cyan outline shows the active mouse area.
Overscan coordinates are relative to the original source; Content coordinates
are relative to scaler output. Sizes and signed positions are rounded to the
nearest pixel for display. Default rectangles are compared at that same pixel
precision to avoid rows caused by floating-point noise. Content is shown before
output clipping, preserving offscreen placement. These details use existing
observations and add no scaler queries. Their visibility depends on scaler
geometry, so changing viewer aspect settings does not add or remove rows.
Retained details keep the dimensions from the same complete observation. Scaler
details are hidden in direct-capture setups or before geometry is available.
Normalized ABS area values are logged at debug level when resolved geometry
changes. The overlay is input-transparent and also works over the no-video
background when geometry is available.

Paste converts LF, CRLF, and standalone CR line endings into Enter key presses.
CRLF produces one Enter and counts once in progress. Line endings work in every
layout. Text can use direct keys, canonical two-step dead-key compositions, and
a small cross-OS-safe set of dead-key + Space spacing accents. Characters a
layout cannot type can be replaced explicitly with a chosen marker. Compose
sequences, IMEs, and other control characters, including Tab, remain unsupported.

While pasting, the OSD stays visible with a progress bar and character count.
Esc or Scroll Lock stops further planned input at the next character boundary.
The current character may already consist of several key events, for example a
dead-key composition, so it is allowed to finish before input is neutralized. A
confirmed paste continues across keyboard focus loss and return. Focus loss still
releases native capture and returns to absolute mode, but does not release
paste-owned keys/modifiers or change paste pacing.
Esc/Scroll Lock cancellation is available only while the viewer receives keyboard
input; there are no global cancellation hotkeys while it is unfocused.
Input overflow and HID failure still abort; reconnect never resumes a paste.
Other keyboard and mouse input received by the viewer is consumed
and the jiggler pauses. Keys held at completion/cancellation remain local until
released, so cancelling cannot open a menu or toggle input mode. Existing native
capture is retained except on the usual focus-loss or capture-fallback paths.

Generated key events are separated by a hardcoded 20 ms after the preceding
serialized HID status barrier completes. Only one generated key event can await
such a barrier. Progress counts characters whose reports have completed at the
controller; a multi-event dead-key character counts once. It does not establish
consumption by the target application. Completion and cancellation show a normal
timed OSD notification and then follow the usual visibility setting. When lossy
substitutions were used, completion also reports how many occurrences were
replaced and which marker was used. Paste ignores lock LEDs and assumes the
target uses the chosen layout with Caps Lock off. An explicit paste remains
available while user-input suspension is enabled; its setting is preserved.

Information reuses the message panel and refreshes while open. It reports each
configured backend with its state, model or discovery name, endpoint, and USB ID;
the capture link speed, pipeline, and Hardware details; dongle-reported metadata
timing; HID target state; audio state without the PipeWire node; and scaler
input/output with its warning rows. Capture format describes the capture
configuration, independently of HDMI source timing and measured FPS. A selected
path does not prove frame presentation or zero-copy import.

The Video capture row always reserves four printed lines: title, capture mode,
USB/pipeline, and a non-empty GPU detail line. Hardware shows the accelerator API
and memory path before the selected decode GPU name, for example
`VA-API:copy  GPU: ...` for a system-memory copy path or `VA-API:DMA-BUF  GPU:
...` for a DMA-BUF path. Offload and Software show the resolved compositor GPU
as `Offload:DMA-BUF  GPU: ...` and `Software:copy  GPU: ...`. Unavailable states
show the resolved compositor GPU, or `GPU: unknown` when it is unresolved. The
GPU slot stays visible when a capture diagnostic occupies the other detail
lines. The GPU name is the discovered raw name truncated to a fixed character
budget with an ellipsis; no vendor or model-name rewriting is applied. VA-API
is currently the only Hardware backend shown. Endpoints that are opening, missing, or failing
are reported by state (`CONN`, `N/C`, `PERM`, `BUSY`, or `FAIL`) instead of an
unavailable marker. Reconnection updates the selected endpoint after its new
connection is submitted. Shared note text below the rows explains permission
fixes, missing or busy devices, and a slower USB link. The footer always offers
`H` to open the permissions guide in the default browser without dismissing
Information.

Startup discovery uses the same viewer window and menu surface only when the
initial discovery cannot start the viewer. It hides the video-problem overlay
and OSD, rescans every second, and shows one row per configured role with its
CLI selector and up to three detected devices, or `(none detected)` without
long diagnostic prose. While capture is unresolved, the audio row lists audio
sources tied to any detected capture USB ID; an explicit `--audio` selector
lists only that source. Found required roles are `OK` green; multiple matches
are `AMBIGUOUS` red and other failures are `FAIL` red; `OFF`, `SKIP`, and `WAIT`
are gray. Optional `auto-or-none` roles
may remain `SKIP`; dependency-blocked roles show `WAIT`. Once a result becomes
valid it must remain unchanged for two seconds before the viewer starts. Only
Esc or closing the window interacts with the panel. The footer names the
device-selection CLI options and `Press Esc to quit`. `--no-wait` exits with the
normal CLI error instead of showing the panel. Discovery only enumerates
devices; it does not open them or start playback.

Each menu is an action list with a name, an unordered physical-key set, and an
action for each entry. The prefix is implicit and not part of the key set.
Matching is exact on a fresh press, independent of press order. Left and right
keys remain distinct, and releases do not activate actions. The empty key set
is the tap binding, displayed as `Tap` in the menu.

Toggle entries display `[x]` when enabled and `[ ]` when disabled, with ordinary
actions leaving that column blank. The Always show OSD entry reflects its
persistent setting in Options, independently of temporary OSD visibility.
Checkbox changes keep Options open; its checkmarks follow the current settings.
Separator items add a blank row between groups, with no key, checkbox, or action.
They are ignored by shortcut matching, including the tap binding.

Application logic can also show any action menu persistently. Persistent menus
accept their shortcuts without Scroll Lock. Scroll Lock or Escape closes them;
that Scroll Lock press cannot also start a new gesture. Options checkbox changes,
Zoom adjustments, and Information's permissions-help action keep the current
menu open. Other
actions hide it before executing, so a submenu-opening action can replace it
with a persistent menu. Releasing the prefix does not close the new submenu.

Panels can include multiline text above their actions. A panel with no actions
serves as a message box. Dismissal never selects an action and consumes the
remaining local chord.

Focus loss or input overflow cancels pending gestures. Focus loss closes the
held main menu because its keys are assumed released, but persistent panels stay
visible. Region selection and its Area/OCR menus also stay visible on focus loss;
local key repeat, held modifiers, and in-progress pointer drags are interrupted,
and the selected rectangle is kept until focus returns or Escape cancels it.
Input overflow still closes every menu and cancels the selector. Focus loss
returns to absolute mode; regaining focus does not restore relative mode.

The current implementation renders menus, handles fullscreen and input-mode
selection, and forwards focused keyboard input when HID is ready. Absolute mouse
motion, left/middle/right buttons, and vertical scrolling require ready HID and
absolute mode, independently of keyboard focus and visible menus. Keyboard focus
loss releases all held input once; fresh pointer events continue to be forwarded.
New presses and scrolling must be inside both the displayed video rectangle and
its ABS mouse area. Drags clamp to their visible intersection; upstream cropping
does not expand the visible portion to the full target ABS range. Releases are
preserved outside the area or when layout is unavailable. Leaving the content,
losing focus, or switching mode releases accepted buttons without transferring
them to relative input. OSD coordinates describe the submitted
position in source pixels, not
feedback from TARGET. Missing pixel dimensions hide those coordinates without
disabling normalized ABS mapping.

Relative mode requests pointer lock and keyboard shortcut inhibition together.
Mode selection and local capture are independent of HID readiness, including
when HID is disabled or waiting for TARGET enumeration. While activation is
pending, the notification says “Requesting relative input capture”; “Input Mode:
relative” is shown only after capture is confirmed. Input is discarded while HID
is unavailable; recovery accepts only fresh input in the selected mode.
Both must be confirmed before capture is active and keyboard modifier delay is
disabled. Scroll Lock actions still run through application shortcut handling,
including the tap that returns to absolute mode. Unsupported capture, revocation,
focus loss, or an activation timeout returns to absolute mode and releases
both grabs. Regaining focus does not recapture automatically. In absolute mode,
the local cursor is hidden only inside the active target area when video is
available, unless Show local mouse cursor is enabled. It reappears over unused
window space and scaler/embedded bars, using the same full/visible intersection
as absolute input and the cyan Scale outline. During confirmed relative capture,
hiding is independent of the frozen absolute pointer position. Menus and OSD do
not change this visibility policy. The cursor remains visible while a video
problem overlay is shown, and over client-side window decorations, including
resize borders. Visibility follows geometry and window changes even when the
pointer is stationary. The option survives connection recovery for the current
application session.

While capture is active, accelerated relative motion, left/middle/right buttons,
and vertical scrolling are forwarded through the relative mouse interface.
Motion is normalized by the displayed target area and target resolution, then
multiplied by the selected sensitivity. Menus and OSD do not block forwarding.
Changing modes releases accepted buttons on their original interface; fresh
input after the change does not restore previous holds. Queued relative events
from an old capture cannot affect a later grab.

UI owns the Wayland user window, decorations, status/hotkey overlays, and input
capture. Player owns GStreamer playback and internal frame stall/restore detection.
UI applies the video rectangle selected by application layout logic through the
output adapter; it does not monitor frames independently.

Application control refreshes controller-reported TARGET enumeration once a second
while the HID controller is connected. The same query obtains TARGET keyboard
LEDs: CAPS, NUM, and SCR are white when off and green when on. Unsupported,
unavailable, or unknown LED status is gray. Changes reveal the OSD. These
indicators use the target's reported state, including Scroll Lock; local shortcut
gestures do not toggle them. HOST reflects controller communication
independently. TARGET detection remains subject to the firmware flag limitations
described in [HID.md](HID.md#getinfo). With HID explicitly disabled, HOST and
TARGET show the red unavailable state, keyboard LED status is unavailable, and
no HID recovery is attempted. Local menus and shortcuts still work, and the
local mouse cursor remains visible.

The right-hand status group starts with ABS/REL, followed by CAPS, NUM, and SCR.
ABS is white and REL is green when input is available. The mode is gray while
HID is unavailable or relative capture is awaiting confirmation.

While input is suspended, a connected TARGET is gray and returns to its
connection-health color on resume. A disconnected TARGET remains red, taking
priority over suspension. Suspension follows normal OSD visibility rules;
“Input suspended” and “Input resumed” use the normal timed notification line. HOST continues
showing connection health.

Suspension requests neutral keyboard and mouse state and discards delayed keys,
then blocks fresh user input without closing connections or native capture.
Already committed input remains ordered before neutralization. Local shortcuts,
menus, and controller status queries continue working. Resume accepts fresh input
without replaying events discarded while suspended. Automatic movement is
independent of user-input suspension and uses the same HID readiness checks and
serialized output path. Suspension persists across device recovery.

The mouse jiggler defaults to off. When enabled, a green `[JIGGLE]` appears before
ABS/REL, and its menu entry is checked. Enabling/disabling uses the
normal timed notification; it does not force OSD visibility.

After 30 seconds without keyboard or pointer activity received by the application,
the jiggler sends one unit of relative horizontal movement, alternating direction
on successive ticks. It uses the relative HID interface in either input mode,
without changing native capture or requiring a known absolute position. Target
acceleration and screen edges can prevent an exact return to the original pixel.
Held keys or forwarded mouse buttons pause movement. HID unavailability also
pauses it; resuming starts a full interval, without replaying missed movements.
It can run while user input is muted, the window is unfocused, a menu is open,
or video is unavailable. Its enabled setting survives HID recovery. Activity on
the target outside this application is not observable by this idle timer.

The AUDIO indicator is hidden when audio is disabled (`none`, or
`auto-or-none` with no match). It is red when the selected source is missing or
playback failed, yellow while waiting for buffers, gray while paused, and green
while buffers arrive; green does not imply audible sound. Pause and the source
selection rules are described in [AUDIO.md](AUDIO.md).

The USB indicator describes only the UVC capture device's negotiated link.
It is hidden at or above the capture backend's preferred rate, and also when no
preferred rate is known (for example, a non-KVM UVC device). It is yellow below
the preferred rate and red when the capture device is missing. Discovery
refreshes this status independently of playback, so a detected USB 2 device
stays yellow while its playback path is unavailable. USB indicator changes
reveal the OSD like other indicator changes.

A known link below the device's preferred speed opens Information, replacing any
other menu, and adds a note naming the recommended USB connection and the
preferred and detected link rates. Playback continues while the panel is open.
Repeated discovery and playback retries do not reopen it. Confirmed device
absence or a sufficient link rearms the warning for a subsequent slower
connection; unknown speed does not. A sufficient link removes the note the next
time the panel is rendered but does not close the panel.

HOST HID failures use the shared recovery scan alongside capture and metadata.
The controller reopens through its existing worker using the newly discovered
device path. Initialization precedes fresh input, with previous input discarded;
the selected input mode and local capture are retained. A disconnected TARGET
alone does not reopen the HOST connection.

Initial capture setup displays “Waiting for capture device”. Once capture caps
are verified and playback has been requested, waiting for the first frame uses
the same UI rules as ongoing playback: missing frames show “No video frames”,
and available source timing remains visible. A confirmed signal absence keeps
the separate “No video signal” message.

Capture startup and configuration failures keep the application running and use
the shared recovery scanner to retry with freshly queried capabilities. The
overlay reflects the latest retry result:

- “Waiting for capture device” while no capture endpoint is present.
- “No matching capture mode” when a capture endpoint is present but no advertised
  mode matches the configured rules.
- “Video playback failed” when a mode was selected but playback failed.

HID remains usable while capture is unavailable.

The bottom OSD is initially visible and hides after its configured timeout.
The optional detail line (FPS, pixel clock, mouse, and keyboard) defaults to hidden.
For now, `WAYKVMVIEWER="osd,details"` initializes both options to enabled. Either
comma-separated flag can be used alone: `osd` keeps the OSD visible and `details`
shows its detail line. Their menu toggles remain independent.
The detail line includes measured FPS: good buffers arriving at the video sink,
not the HDMI source refresh rate or compositor presentation rate. This value is
sampled at most four times per second and does not reveal a hidden OSD. A stopped
stream loses its previous measurement; before measurement the field shows dashes.
Changes to implemented indicators reveal it for the same duration. Menus and
full-screen video messages keep it visible, and the always-visible setting
prevents automatic hiding. Explicit notifications also reveal it and occupy the
first, centered line for the configured duration; notifications expire independently
even while a menu, video message, or always-visible setting keeps the other rows
displayed. The passthrough prompt instead follows its armed state and clears
immediately when used, expired, or cancelled. The OSD remains available over the
shared no-video background.

While playback remains configured but no recent frames arrive, the overlay shows
“No video frames”. This is independent of whether automatic playback recovery is
active, waiting, or paused. Only a confirmed signal absence shows “No video
signal”.

The explicit HID restart is available from the Reset submenu as described above.

## Communicating scaler

When one supported scaler is selected at startup, its input supplies TARGET
resolution/refresh and source signal status. The MS2130S metadata channel remains
active to describe the scaler-to-KVM video link. Capture format and mode selection
are unchanged. A scaler connected later is not added until restart.

The resolution/refresh display keeps its existing appearance, using scaler input
timing. Scaler name, input label, and connection suffixes are not added to it.
The SCALER indicator sits between HOST and TARGET, preserving the other LEDs'
order. It includes the selected input, for example `[SCALER:HDMI]`,
`[SCALER:RGB]` for the shared RGB/component connector, or `[SCALER:VIDEO]`.
While disconnected, connecting, or before an input is known, it shows `[SCALER]`,
even if a previous input is retained. This indicator uses its natural width,
without padding or truncation, since input changes are infrequent.
Input changes reveal the OSD without extra queries.
The detail line omits pixel clock in scaler mode; direct capture keeps it.
The indicator is green when communication is validated, yellow when a status query
reports an error, and red while opening or when its expected control connection
is unavailable. Normal notification-driven refreshes keep it green while source
observations are invalidated and reread. Only changes to the displayed label or
colour reveal the OSD. Repeated failed reconnects between opening and disconnected
keep the same red `[SCALER]` and neither reveal nor extend OSD visibility.
Recovery and new failures still reveal it. LED health is independent of
source-data freshness; stale source absence is not asserted as a current fact.
No scaler indicator appears for the direct-capture setup.

If the scaler reports no source, the viewer overlays No video signal even if the
scaler keeps generating its own no-signal image. If output frames stop, retain the
existing stale-frame/overlay behavior. If the source is present at the scaler but
KVM reports no input signal, the message says No video signal from scaler.
This identifies the affected side, not a proven unplugged cable.
Capture-specific failures otherwise use the overlays described above.

Scaler serial failure does not stop working playback or HID. Keep the last usable
source timing and geometry, and retry the same backend through shared recovery.
Until any source timing is obtained, the TARGET timing field is unavailable;
scaler output timing must not be shown as TARGET timing. Signal absence is a
normal status, not a reason to reconnect USB.

In Auto, known scaler geometry is shared by presentation, the Scale outline, and
absolute mouse mapping; capture resizing preserves the normalized mapping.
Source dimensions, output dimensions, and mouse mapping are retained together
from one complete observation. During a partial refresh, Auto continues using
that snapshot until a replacement is complete, even if the OSD and Information
already have newer source timing. Explicit aspect overrides and setups without
usable scaler geometry continue using the latest available source dimensions.
The display aspect is independent of that mouse mapping: disabling Scale to aspect
uses the cached output aspect without undoing source stretching. Output aspect
stays with its matching retained geometry through serial failure.
Cropped rectangles may extend outside the frame. Unresolved mappings use the
existing Scale controls as best effort, retaining any last usable mapping.
Explicit 16:9, 4:3, 5:4, or 16:10 treats the scaler as noncommunicating:
Scale to aspect resizes the whole capture, while disabling it only adjusts the
centered ABS area.
Returning to Auto resumes automatic scaler mapping. These overrides affect viewer
geometry without changing reported source timing or signal presence.
The DSC driver combines XIMG placement with per-side overscan and reports separate
full-desktop and visible-image rectangles. The active area is their intersection
with the capture frame, shared by absolute input and the Scale outline. Arbitrary
vendor settings and cursor alignment still need runtime verification.

Information shows the scaler model and control endpoint in its title, then input
name with TARGET timing, output timing, and the reserved warning rows for failed
status queries and unavailable mapping. Output timing is the selected setting,
not a measured signal; the display omits the configured qualifier.
Input switching and scaler-setting writes are not implemented.
