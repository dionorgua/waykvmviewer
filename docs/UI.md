# User interface

Scroll Lock is the private shortcut prefix when it is the first key pressed.
If another key is already held, Scroll Lock is ordinary TARGET input for that
press/release. Keys in a private gesture stay local until all are released.

- Hold Scroll Lock for the configured hold delay: show the main action menu.
  Release it to hide it.
- Tap Scroll Lock: select the other absolute/relative input mode immediately on
  release, with no double-press recognition or delay.
- Scroll Lock + Esc, while no menu is visible: consume the local chord. Once all
  its keys are released, show “Next key/chord goes to target” for the configured
  passthrough window. The next gesture's presses and releases bypass local
  shortcuts until every key is up, even if the window expires meanwhile.
  The escape is then consumed; if no key is pressed, it simply expires.
- Esc while a menu is visible: close the menu, whether or not Scroll Lock is held.
  This never arms passthrough or causes an input-mode change.
- Scroll Lock + F: toggle fullscreen. An action closes the current menu and
  cancels the pending hold/tap; releasing Scroll Lock does not also change modes.
- Scroll Lock + O: toggle always-visible status OSD.
- Scroll Lock + D: toggle the OSD detail line.
- Scroll Lock + Z: toggle Suspend input. Its menu checkbox shows whether input
  forwarding is suspended.
- Scroll Lock + J: toggle Mouse jiggler, independently of Suspend input.
- Scroll Lock + C: toggle Show local mouse cursor (off by default).
- Scroll Lock + Left Shift + V: Paste serial number. Requires a
  single line containing only ASCII letters, digits, ordinary spaces and `-`.
  Spaces and hyphens are removed, preserving letter case; empty results or any
  other characters show an error. Line breaks (including a trailing newline),
  tabs, nonbreaking spaces and Unicode dashes are rejected. Valid input uses the
  same layout confirmation menu, paste pacing, progress and cancellation as
  ordinary paste. No serial-number or card checksum/length validation is applied.
- Scroll Lock + V: Paste text. Read the host clipboard and open a persistent menu
  containing only layouts that can represent the whole text. Make sure TARGET
  uses the chosen layout, then select its displayed key to confirm; Escape or
  Scroll Lock cancels. The menu appears even for one matching layout. Confirmation
  types the saved clipboard/keymap snapshot; dismissal or menu replacement
  discards it. Empty or unsupported text shows a message instead of layout choices.
  Clipboard contents are not logged.
  Clipboard reads are bounded to 16 KiB and three seconds; focus loss or a keymap
  change cancels an in-progress read. Only UTF-8 plain text is read.

- Scroll Lock + I: open Information. It stays open after releasing the prefix;
  Escape or Scroll Lock closes it without changing input mode.
- Scroll Lock + S: open Scale. It stays open after releasing the prefix and after
  adjustments. `A` selects Auto, `1` selects 16:9, `2` selects 4:3, and `S` toggles
  Scale to aspect. Escape or Scroll Lock closes it without changing input mode.

Scale defaults to Auto with Scale to aspect enabled. Auto uses the latest usable
HDMI input aspect, falling back to capture aspect before any usable metadata.
Scaling enabled treats the whole frame as the desktop and corrects its aspect.
Scaling disabled preserves capture aspect and maps ABS input to the largest
centered area of the chosen content aspect, for embedded bars. Changes apply
immediately and survive focus loss and reconnects within the running application.
For an aspect-preserving external scaler, this assumes its output and capture
have the same aspect. Windows/GPU letterboxing requires selecting the inner
desktop's aspect manually and disabling scaling.

While Scale is open, a cyan outline shows the ABS area, clipped to
the displayed video. When selected, Auto shows its resolved ratio beside its name.
Normalized ABS area values are logged at debug level when resolved geometry
changes. The overlay is input-transparent and also works over the no-video
background when geometry is available.

Paste converts LF, CRLF, and standalone CR line endings into Enter key presses.
CRLF produces one Enter and counts once in progress. Line endings work in every
layout; other characters still have to fit one selected layout. Other control
characters, including Tab, remain unsupported.

While pasting, the OSD stays visible with a progress bar and character count.
Esc or Scroll Lock stops further planned input and requests neutral input after
any event already in flight. A confirmed paste continues across keyboard focus
loss and return. Focus loss still releases native capture and returns to absolute
mode, but does not release paste-owned keys/modifiers or change paste pacing.
Esc/Scroll Lock cancellation is available only while the viewer receives keyboard
input; there are no global cancellation hotkeys while it is unfocused.
Input overflow and HID failure still abort; reconnect never resumes a paste.
Other keyboard and mouse input received by the viewer is consumed
and the jiggler pauses. Keys held at completion/cancellation remain local until
released, so cancelling cannot open a menu or toggle input mode. Existing native
capture is retained except on the usual focus/HID-loss paths.

Generated key events are separated by a hardcoded 20 ms after the preceding
serialized HID status barrier completes. Only one generated key event can await
such a barrier. Progress counts characters whose reports have completed at the
controller; it does not establish consumption by the target application. Completion
and cancellation show a normal timed OSD notification and then follow the usual
visibility setting. Paste ignores lock LEDs and assumes the target uses the chosen
layout with Caps Lock off. An explicit paste remains available while user-input
suspension is enabled; its setting is preserved.

Information reuses the message panel and refreshes while open. It shows the
selected capture, metadata, and HID device nodes with USB IDs; the capture USB
link speed in Mbit/s or Gbit/s (Unknown when unavailable); the prepared
capture resolution, nominal frame rate, and encoding; and the selected pipeline
path (Offload, Hardware, or Software). Capture format describes the capture
configuration, independently of HDMI source timing and measured FPS. A selected
path does not prove frame presentation or zero-copy import. Unavailable
endpoints retain their last selected path with an unavailable marker; capture
format and pipeline show Unavailable when playback is inactive or failed.
Reconnection updates the selected endpoint after its new connection is submitted.

Each menu is an action list with a name, an unordered physical-key set, and an
action for each entry. The prefix is implicit and not part of the key set.
Matching is exact on a fresh press, independent of press order. Left and right
keys remain distinct, and releases do not activate actions. The empty key set
is the tap binding, displayed as `Tap` in the menu.

Toggle entries display `[x]` when enabled and `[ ]` when disabled, with ordinary
actions leaving that column blank. The Always show OSD entry reflects its
persistent setting in Controls, independently of temporary OSD visibility. Selecting it uses the normal shortcut and closes the menu as before.
Separator items add a blank row between groups, with no key, checkbox, or action.
They are ignored by shortcut matching, including the tap binding.

Application logic can also show any action menu persistently. Persistent menus
accept their shortcuts without Scroll Lock. Scroll Lock or Escape closes them;
that Scroll Lock press cannot also start a new gesture. An action hides the
current menu before executing, so a submenu-opening action can replace it with
a persistent menu. Releasing the prefix does not close the new submenu.

Panels can include multiline text above their actions. A panel with no actions
serves as a message box, using the same dismissal and focus rules as a menu.
Dismissal never selects an action and consumes the remaining local chord.

Focus loss or input overflow cancels pending gestures and closes the menu. Focus
loss returns to absolute mode; regaining focus does not restore relative mode.

The current implementation renders menus, handles fullscreen and input-mode
selection, and forwards focused keyboard input when HID is ready. Absolute mouse
motion, left/middle/right buttons, and vertical scrolling require ready HID,
absolute mode, and no visible menu, independently of keyboard focus. Keyboard focus
loss releases all held input once; fresh pointer events continue to be forwarded.
New presses and scrolling must be inside both the displayed video rectangle and
its ABS mouse area. Drags clamp to their visible intersection; upstream cropping
does not expand the visible portion to the full target ABS range. Releases are
preserved outside the area or when layout is unavailable. Leaving the content,
losing focus, opening a menu, or switching mode releases accepted buttons without
transferring them to relative input. OSD coordinates describe the submitted
position in source pixels, not
feedback from TARGET. Missing pixel dimensions hide those coordinates without
disabling normalized ABS mapping.

Relative mode requests pointer lock and keyboard shortcut inhibition together.
Both must be confirmed before capture is active and keyboard modifier delay is
disabled. Scroll Lock actions still run through application shortcut handling,
including the tap that returns to absolute mode. Unsupported capture, revocation,
focus loss, HID loss, or an activation timeout returns to absolute mode and releases
both grabs. Regaining focus does not recapture automatically. The local cursor
is hidden over content whenever video is available, including menus and OSD,
unless Show local mouse cursor is enabled. This applies in both input modes.
It remains visible while showing “No video signal” or “Waiting for capture
device”, and over client-side window decorations, including resize borders.
Visibility updates even when the pointer is stationary. The option survives
connection recovery for the current application session.

While capture is active and no menu is visible, unaccelerated relative motion,
left/middle/right buttons, and vertical scrolling are forwarded through the
relative mouse interface. Relative movement is independent of window size, video
geometry, and the frozen local pointer position. Opening a menu or changing modes
releases accepted buttons on their original interface. Closing a menu accepts
fresh mouse input without restoring previous holds. Queued relative events from
an old capture cannot affect a later grab.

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
described in [HID.md](HID.md#getinfo).

The right-hand status group starts with ABS/REL, followed by CAPS, NUM, and SCR.
ABS is white and REL is green when input is available. The mode is gray while
HID is unavailable or relative capture is awaiting confirmation.

While input is suspended, a yellow `[MUTE]` appears immediately before ABS/REL;
it has no reserved space when forwarding is enabled. Suspension follows normal
OSD visibility rules; “Input suspended” and “Input resumed” use the normal timed
notification line. HOST and TARGET continue showing connection health.

Suspension requests neutral keyboard and mouse state and discards delayed keys,
then blocks fresh user input without closing connections or native capture.
Already committed input remains ordered before neutralization. Local shortcuts,
menus, and controller status queries continue working. Resume accepts fresh input
without replaying events discarded while suspended. Automatic movement is
independent of user-input suspension and uses the same HID readiness checks and
serialized output path. Suspension persists across device recovery.

The mouse jiggler defaults to off. When enabled, a green `[JIGGLE]` appears before
`[MUTE]` or ABS/REL, and its menu entry is checked. Enabling/disabling uses the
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

The USB indicator describes only the UVC capture device's negotiated link.
It is green at or above the capture backend's preferred rate and yellow below it
(currently 5 Gbit/s for MS2130S). A missing device or unknown rate is red; a frontend
without USB information uses gray. Discovery refreshes this status independently
of playback, so a detected USB 2 device stays yellow while its playback path is
unavailable. USB indicator changes reveal the OSD like other indicator changes.

A known link below the device's preferred speed also opens a message box naming
the recommended USB connection and the preferred and detected link rates.
Scroll Lock dismisses it without changing input mode; Escape also closes it.
Playback continues while the panel is open. Repeated discovery and playback
retries do not reopen it. Confirmed device absence or a sufficient link rearms
the warning for a subsequent slower connection; unknown speed does not.
A sufficient link also dismisses this warning automatically, without closing a
different menu that has since replaced it.

HOST HID failures use the shared recovery scan alongside capture and metadata.
The controller reopens through its existing worker using the newly discovered
device path. Initialization precedes fresh input, with previous input discarded;
relative capture is not restored automatically. A disconnected TARGET alone does
not reopen the HOST connection.

Initial capture setup displays “Waiting for capture device”. Once capture caps
are verified and playback has been requested, waiting for the first frame uses
the same UI rules as ongoing playback: missing frames show “No video signal”,
and available source timing remains visible. Actual capture failures use
“Waiting for capture device”.

Capture startup and configuration failures keep the application running and use
the shared recovery scanner to retry with freshly queried capabilities. This
includes currently unsupported playback paths, such as MJPEG. While capture is
unavailable, “Waiting for capture device” stays visible and HID remains usable.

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

The fallback image wording and behavior will be reevaluated during UI work.
Consider showing a “stuck” status OSD briefly before replacing stalled video with
“No video” if recovery takes too long. The delay and behavior are undecided. 

A possible HID-restart shortcut is tracked in [ROADMAP.md](ROADMAP.md).
