# User interface

Scroll Lock is the single key reserved for the application; it is not forwarded
to TARGET. Other keys remain available for normal input outside local shortcuts.

- Tap Scroll Lock: switch between absolute and relative input modes. Returning
  to absolute releases both keyboard and mouse grabs.
- Press and hold Scroll Lock: show a popup menu and a tiny status OSD.
- Scroll Lock + another key: execute a local shortcut.
- Show the tiny status OSD automatically whenever application status or settings
  change.
- Use one shared “No video” image whenever video playback is unavailable.
  The menu, OSD, and usable input remain available over that image.

UI owns the Wayland user window, decorations, status/hotkey overlays, and input
capture. Player owns GStreamer playback and internal frame stall/restore detection.
UI applies the video rectangle selected by application layout logic through the
output adapter; it does not monitor frames independently.

A hold or shortcut must not also toggle the input mode when Scroll Lock is
released. Focus loss cancels the gesture and returns to absolute mode, which is
the default; regaining focus does not restore relative mode automatically.

Shortcut bindings, hold delay, OSD duration, and popup dismissal behavior remain
to be decided.

While the popup is shown, keyboard input is handled locally and is not forwarded
to TARGET. Preserve releases for keys already forwarded before the popup opened.
The current candidate is a hotkey list rather than an interactive menu, allowing
mouse forwarding to continue. Final popup form, mouse behavior, and whether
relative capture remains active are still to be decided during UI work.

The fallback image wording and behavior will be reevaluated during UI work.
Consider showing a “stuck” status OSD briefly before replacing stalled video with
“No video” if recovery takes too long. The delay and behavior are undecided. 

A possible HID-restart shortcut is tracked in [ROADMAP.md](ROADMAP.md).
