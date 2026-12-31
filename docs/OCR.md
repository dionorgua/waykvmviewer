# OCR language packs

OCR uses the `tesseract` command-line program and its language data
(`*.traineddata`). waykvmviewer does not download language data or access the
network for OCR; it only runs the local Tesseract binary on the selected image.

## Installing Tesseract and languages

Install Tesseract and the language packs you need on the host. For example:

```sh
# Debian / Ubuntu
sudo apt install tesseract-ocr tesseract-ocr-eng tesseract-ocr-ukr

# Install every packaged language
sudo apt install tesseract-ocr-all
```

Other distributions provide the Tesseract engine and traineddata packages under
their own names. Custom language files can be placed in the tessdata directory
that Tesseract searches; `tesseract --list-langs` prints the active directory
and language list.

Flatpak sandboxes do not see host `/usr/bin/tesseract` or host language packs.
A Flatpak build must bundle the Tesseract binary, its libraries, and the desired
`*.traineddata` files.

Language discovery and OCR run with bounded timeouts and output limits; the
interactive control path performs discovery asynchronously. Only one in-memory
image capture (Copy as image or OCR) is active at a time.

Check what waykvmviewer sees:

```sh
waykvmviewer --ocr-languages list
```

`--ocr-languages help` prints the same catalog and hint.

## Language selection

`--ocr-languages` accepts:

```text
auto
LANG[+LANG...]
list
help
```

- `auto` is the default and leaves all languages deselected initially; the user
  chooses languages in the OCR dialog. Non-language models such as `osd` and
  `equ` are excluded from the catalog, and configured Wayland XKB layouts still
  determine catalog filtering and order.
- Explicit codes are Tesseract traineddata names such as `eng+ukr` and preselect
  those available languages. Mapped codes are accepted even when their data is
  currently unavailable; unavailable entries are displayed read-only and
  excluded from recognition. If an explicit selection leaves no available
  language, OCR reports the unavailable code(s) clearly. Codes returned by
  `tesseract --list-langs` that have no built-in mapping are also accepted.
  Completely unknown codes are rejected by CLI validation.
- `list` and `help` print the shared catalog in up to three sections:
  1. `Wayland layouts:` — languages present in configured Wayland layouts
     (including unavailable entries);
  2. `Tesseract languages:` — mapped languages installed in Tesseract but not
     in the layouts;
  3. `Other installed Tesseract languages:` — unmapped languages installed in
     Tesseract.
  Empty sections are omitted, and mapping-table entries that are neither in a
  layout nor installed are hidden. Codes in the first column are the accepted
  values.

Ordering is shared by `--ocr-languages list|help` and the UI language
checklist: mapped languages matching configured Wayland layouts
come first in Wayland layout order; remaining mapped languages follow in
Tesseract `--list-langs` order; installed languages without a mapping follow in
Tesseract order. Mapped languages that are neither in a layout nor installed are
omitted from the shared catalog.

## Using OCR from the UI

After selecting an area with Capture → Save area screenshot, choose
`Copy text (OCR)` in the Area menu. The OCR language menu shows mapped languages
and any other installed Tesseract languages:

- Languages start unchecked on first open. Check or uncheck available languages
  with their displayed keys; multiple languages can be selected. The dialog
  remembers the selection for the current session when reopened.
- Unavailable mapped languages are shown read-only as `unavailable`.
- `N` / `P` move between menu pages when needed.
- `H` opens this document in the default browser; it does not add language
  packs automatically.
- `Enter` recognizes the selected area and copies the recognized UTF-8 plain
  text to the host clipboard. `Esc` returns to the Area menu.

OCR runs asynchronously with a bounded timeout and is cancelled if playback
stops, fails, or the application closes. Recognized text is copied using the
Wayland clipboard as `text/plain;charset=utf-8` with `UTF8_STRING` and
`text/plain` fallbacks. Only plain text is produced; coordinates are not used.
