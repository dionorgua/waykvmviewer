# Implementation roadmap

Remaining work and deferred features. Completed features are documented in the
respective reference documents.

## Deferred work

- Screenshots.
- SD-card routing control from the viewer.
- Power saving and display-off behavior.

## Automatic source-aware capture-mode selection

Extend selection beyond explicit `--capture-mode` rules.

On MS2130S, capturing a 1080p120 source at 60 fps is visibly blurred by the device's 120→60 conversion matching the source rate with MJPEG 1080p120 avoids it.

Another strategy is to capture at 1920x1080 by default, but match the target mode for larger resolutions (for example, capture 4K60 when the target outputs 4K60).

Maybe automatic switch. Or hotkey to readjust capture mode
