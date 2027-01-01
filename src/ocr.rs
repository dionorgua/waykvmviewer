//! OCR language catalog, availability discovery, and Tesseract CLI helpers.
//!
//! The catalog is shared by `--ocr-languages list|help` and the UI language
//! checklist so ordering and availability are identical.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::{self, Read, Write},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const OCR_LANGUAGES_URL: &str =
    "https://github.com/dionorgua/waykvmviewer/blob/main/docs/OCR.md";
const TESSERACT: &str = "tesseract";
const PROCESS_POLL: Duration = Duration::from_millis(25);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const DISCOVERY_STDOUT_LIMIT: usize = 64 * 1024;
const DISCOVERY_STDERR_LIMIT: usize = 8 * 1024;

/// Tesseract traineddata names with human-readable labels.
static MAPPED_LANGUAGES: &[(&str, &str)] = &[
    ("eng", "English"),
    ("fra", "French"),
    ("deu", "German"),
    ("spa", "Spanish"),
    ("ita", "Italian"),
    ("por", "Portuguese"),
    ("nld", "Dutch"),
    ("pol", "Polish"),
    ("rus", "Russian"),
    ("jpn", "Japanese"),
    ("chi_sim", "Chinese (Simplified)"),
    ("chi_tra", "Chinese (Traditional)"),
    ("kor", "Korean"),
    ("ara", "Arabic"),
    ("hin", "Hindi"),
    ("ukr", "Ukrainian"),
    ("afr", "Afrikaans"),
    ("amh", "Amharic"),
    ("asm", "Assamese"),
    ("aze", "Azerbaijani"),
    ("aze_cyrl", "Azerbaijani (Cyrillic)"),
    ("bel", "Belarusian"),
    ("ben", "Bengali"),
    ("bod", "Tibetan"),
    ("bos", "Bosnian"),
    ("bre", "Breton"),
    ("bul", "Bulgarian"),
    ("cat", "Catalan"),
    ("ceb", "Cebuano"),
    ("ces", "Czech"),
    ("chi_sim_vert", "Chinese (Simplified, vertical)"),
    ("chi_tra_vert", "Chinese (Traditional, vertical)"),
    ("chr", "Cherokee"),
    ("cos", "Corsican"),
    ("cym", "Welsh"),
    ("dan", "Danish"),
    ("deu_latf", "German (Fraktur)"),
    ("div", "Divehi"),
    ("dzo", "Dzongkha"),
    ("ell", "Greek"),
    ("enm", "Middle English"),
    ("epo", "Esperanto"),
    ("est", "Estonian"),
    ("eus", "Basque"),
    ("fao", "Faroese"),
    ("fas", "Persian"),
    ("fil", "Filipino"),
    ("fin", "Finnish"),
    ("frk", "Old Frankish"),
    ("frm", "Middle French"),
    ("fry", "Western Frisian"),
    ("gla", "Scottish Gaelic"),
    ("gle", "Irish"),
    ("glg", "Galician"),
    ("grc", "Ancient Greek"),
    ("guj", "Gujarati"),
    ("hat", "Haitian Creole"),
    ("heb", "Hebrew"),
    ("hrv", "Croatian"),
    ("hun", "Hungarian"),
    ("hye", "Armenian"),
    ("iku", "Inuktitut"),
    ("ind", "Indonesian"),
    ("isl", "Icelandic"),
    ("ita_old", "Italian (old)"),
    ("jav", "Javanese"),
    ("jpn_vert", "Japanese (vertical)"),
    ("kan", "Kannada"),
    ("kat", "Georgian"),
    ("kat_old", "Georgian (old)"),
    ("kaz", "Kazakh"),
    ("khm", "Khmer"),
    ("kir", "Kyrgyz"),
    ("kmr", "Kurdish (Kurmanji)"),
    ("kor_vert", "Korean (vertical)"),
    ("lao", "Lao"),
    ("lat", "Latin"),
    ("lav", "Latvian"),
    ("lit", "Lithuanian"),
    ("ltz", "Luxembourgish"),
    ("mal", "Malayalam"),
    ("mar", "Marathi"),
    ("mkd", "Macedonian"),
    ("mlt", "Maltese"),
    ("mon", "Mongolian"),
    ("mri", "Maori"),
    ("msa", "Malay"),
    ("mya", "Burmese"),
    ("nep", "Nepali"),
    ("nor", "Norwegian"),
    ("oci", "Occitan"),
    ("ori", "Oriya"),
    ("pan", "Punjabi"),
    ("pus", "Pashto"),
    ("que", "Quechua"),
    ("ron", "Romanian"),
    ("san", "Sanskrit"),
    ("sin", "Sinhala"),
    ("slk", "Slovak"),
    ("slv", "Slovenian"),
    ("snd", "Sindhi"),
    ("spa_old", "Spanish (old)"),
    ("sqi", "Albanian"),
    ("srp", "Serbian (Cyrillic)"),
    ("srp_latn", "Serbian (Latin)"),
    ("sun", "Sundanese"),
    ("swa", "Swahili"),
    ("swe", "Swedish"),
    ("syr", "Syriac"),
    ("tam", "Tamil"),
    ("tat", "Tatar"),
    ("tel", "Telugu"),
    ("tgk", "Tajik"),
    ("tha", "Thai"),
    ("tir", "Tigrinya"),
    ("ton", "Tongan"),
    ("tur", "Turkish"),
    ("uig", "Uyghur"),
    ("urd", "Urdu"),
    ("uzb", "Uzbek"),
    ("uzb_cyrl", "Uzbek (Cyrillic)"),
    ("vie", "Vietnamese"),
    ("yid", "Yiddish"),
    ("yor", "Yoruba"),
];

/// Common XKB layout/group aliases that are not just the English language name.
static XKB_LAYOUT_ALIASES: &[(&str, &str)] = &[
    ("us", "eng"),
    ("gb", "eng"),
    ("ua", "ukr"),
    ("ru", "rus"),
    ("de", "deu"),
    ("fr", "fra"),
    ("es", "spa"),
    ("it", "ita"),
    ("pt", "por"),
    ("br", "por"),
    ("nl", "nld"),
    ("pl", "pol"),
    ("jp", "jpn"),
    ("cn", "chi_sim"),
    ("tw", "chi_tra"),
    ("hk", "chi_tra"),
    ("kr", "kor"),
    ("ara", "ara"),
    ("ir", "fas"),
    ("il", "heb"),
    ("gr", "ell"),
    ("cz", "ces"),
    ("sk", "slk"),
    ("se", "swe"),
    ("no", "nor"),
    ("dk", "dan"),
    ("fi", "fin"),
    ("hu", "hun"),
    ("ro", "ron"),
    ("bg", "bul"),
    ("hr", "hrv"),
    ("rs", "srp"),
    ("si", "slv"),
    ("lt", "lit"),
    ("lv", "lav"),
    ("ee", "est"),
    ("by", "bel"),
    ("kz", "kaz"),
    ("th", "tha"),
    ("vn", "vie"),
    ("id", "ind"),
    ("bd", "ben"),
    ("pk", "urd"),
    ("tr", "tur"),
    ("ge", "kat"),
    ("am", "hye"),
    ("az", "aze"),
    ("uz", "uzb"),
    ("kg", "kir"),
    ("tj", "tgk"),
    ("mn", "mon"),
    ("mm", "mya"),
    ("kh", "khm"),
    ("la", "lao"),
    ("lk", "sin"),
    ("np", "nep"),
    ("et", "amh"),
    ("ng", "yor"),
    ("za", "afr"),
];

/// CLI OCR language selection mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageSelection {
    Auto,
    Fixed(Vec<String>),
}

/// One selectable OCR language in shared display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    /// Tesseract language code, exactly the value accepted by `--ocr-languages`.
    pub code: String,
    /// Human-readable name for mapped languages.
    pub name: Option<&'static str>,
    /// Whether this code is in our built-in mapping table.
    pub mapped: bool,
    /// Whether the code is present in `tesseract --list-langs`.
    pub available: bool,
    /// Whether this mapped language matched a configured Wayland XKB layout.
    pub in_layout: bool,
}

impl CatalogEntry {
    pub fn display_name(&self) -> &str {
        self.name.unwrap_or(&self.code)
    }
}

/// Shared language catalog. Mapped languages matching Wayland layouts come
/// first in Wayland order (including unavailable ones); remaining mapped
/// languages follow in Tesseract order; installed languages outside the mapping
/// table follow in Tesseract order. Mapped-only entries that are neither in a
/// layout nor installed are omitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    entries: Vec<CatalogEntry>,
    tesseract_error: Option<String>,
}

impl Catalog {
    pub fn build(layouts: &[String], installed: Result<Vec<String>, String>) -> Self {
        let (installed, tesseract_error) = match installed {
            Ok(installed) => (installed, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let installed_set: HashSet<&str> = installed.iter().map(String::as_str).collect();
        let installed_order: HashMap<&str, usize> = installed
            .iter()
            .enumerate()
            .map(|(index, code)| (code.as_str(), index))
            .collect();
        let mapped_set: HashSet<&str> = MAPPED_LANGUAGES.iter().map(|(code, _)| *code).collect();

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut layout_codes = Vec::new();
        for layout in layouts {
            if let Some(code) = resolve_layout(layout)
                && mapped_set.contains(code)
                && seen.insert(code.to_owned())
            {
                layout_codes.push(code.to_owned());
            }
        }
        for code in &layout_codes {
            if let Some((_, name)) = MAPPED_LANGUAGES.iter().find(|(entry, _)| entry == code) {
                entries.push(mapped_entry(code, name, &installed_set, true));
            }
        }

        // Only mapped languages present in configured layouts or installed in
        // Tesseract belong in the shared catalog; other mapping-table entries
        // are implementation hints, not user-facing choices.
        let mut available_remaining: Vec<(&str, &str)> = MAPPED_LANGUAGES
            .iter()
            .copied()
            .filter(|(code, _)| !seen.contains(*code) && installed_order.contains_key(*code))
            .collect();
        available_remaining.sort_by_key(|(code, _)| installed_order[code]);
        for (code, name) in available_remaining {
            entries.push(mapped_entry(code, name, &installed_set, false));
        }

        for code in &installed {
            if !mapped_set.contains(code.as_str()) {
                entries.push(CatalogEntry {
                    code: code.clone(),
                    name: None,
                    mapped: false,
                    available: true,
                    in_layout: false,
                });
            }
        }

        Self {
            entries,
            tesseract_error,
        }
    }

    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }

    pub fn find(&self, code: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.code == code)
    }

    pub fn tesseract_error(&self) -> Option<&str> {
        self.tesseract_error.as_deref()
    }

    /// Format the shared catalog for `--ocr-languages list` and `help`.
    pub fn format_listing(&self) -> String {
        let in_layout: Vec<&CatalogEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.mapped && entry.in_layout)
            .collect();
        let installed_mapped: Vec<&CatalogEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.mapped && !entry.in_layout && entry.available)
            .collect();
        let other: Vec<&CatalogEntry> = self
            .entries
            .iter()
            .filter(|entry| !entry.mapped && entry.available)
            .collect();
        let mut output = String::new();
        let width = self
            .entries
            .iter()
            .map(|entry| entry.code.chars().count())
            .max()
            .unwrap_or(4)
            .max(4);
        let mut emit = |title: &str, entries: &[&CatalogEntry], status: bool| {
            if entries.is_empty() {
                return;
            }
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(title);
            output.push('\n');
            for entry in entries {
                if status {
                    let availability = if entry.available {
                        "available"
                    } else {
                        "unavailable"
                    };
                    output.push_str(&format!(
                        "  {:<width$}  {:<32}  {availability}\n",
                        entry.code,
                        entry.display_name(),
                    ));
                } else {
                    output.push_str(&format!(
                        "  {:<width$}  {}\n",
                        entry.code,
                        entry.display_name(),
                    ));
                }
            }
        };
        emit("Wayland layouts:", &in_layout, true);
        emit("Tesseract languages:", &installed_mapped, true);
        emit("Other installed Tesseract languages:", &other, false);
        if let Some(error) = &self.tesseract_error {
            output.push_str(&format!("\nTesseract unavailable: {error}\n"));
        }
        output.push_str("\nAdd more languages through Tesseract packages or see\n");
        output.push_str(OCR_LANGUAGES_URL);
        output.push('\n');
        output
    }
}

fn mapped_entry(
    code: &str,
    name: &'static str,
    installed: &HashSet<&str>,
    in_layout: bool,
) -> CatalogEntry {
    CatalogEntry {
        code: code.to_owned(),
        name: Some(name),
        mapped: true,
        available: installed.contains(code),
        in_layout,
    }
}

/// Resolve a Wayland XKB group name or layout alias to a mapped language code.
pub fn resolve_layout(name: &str) -> Option<&'static str> {
    let normalized = normalize_layout(name);
    if normalized.is_empty() {
        return None;
    }
    if let Some((_, code)) = XKB_LAYOUT_ALIASES
        .iter()
        .find(|(alias, _)| *alias == normalized)
    {
        return Some(code);
    }
    let base = normalized
        .split_once('(')
        .map_or(normalized.as_str(), |(base, _)| base.trim());
    for candidate in [normalized.as_str(), base] {
        if candidate.is_empty() {
            continue;
        }
        if let Some((code, _)) = MAPPED_LANGUAGES
            .iter()
            .find(|(_, display)| normalize_layout(display) == candidate)
        {
            return Some(code);
        }
        if let Some((_, code)) = XKB_LAYOUT_ALIASES
            .iter()
            .find(|(alias, _)| *alias == candidate)
        {
            return Some(code);
        }
    }
    None
}

fn normalize_layout(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shared bounded subprocess output used by OCR and language discovery.
#[derive(Debug)]
pub(crate) struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum BoundedProcessError {
    Cancelled,
    TimedOut(Duration),
    Io(String),
    OutputTooLarge { stream: &'static str, limit: usize },
}

impl fmt::Display for BoundedProcessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("process cancelled"),
            Self::TimedOut(timeout) => {
                write!(
                    formatter,
                    "process timed out after {}s",
                    timeout.as_secs_f32()
                )
            }
            Self::Io(message) => formatter.write_str(message),
            Self::OutputTooLarge { stream, limit } => {
                write!(formatter, "{stream} exceeds {limit} bytes")
            }
        }
    }
}

/// Run a child process with piped stdio, bounded captured output, timeout, and
/// optional cancellation. Blocking stdin submission and output reads happen on
/// helper threads so cancellation/timeout can always kill and reap the child.
pub(crate) fn run_bounded_command(
    mut command: Command,
    stdin_bytes: Option<Vec<u8>>,
    stdout_limit: usize,
    stderr_limit: usize,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<BoundedOutput, BoundedProcessError> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(BoundedProcessError::Cancelled);
    }
    let program = command.get_program().to_string_lossy().into_owned();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| BoundedProcessError::Io(format!("cannot start `{program}`: {error}")))?;
    let stdin = child.stdin.take();
    let stdin_writer = stdin_bytes.map(|bytes| {
        thread::spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&bytes);
            }
        })
    });
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = thread::spawn(move || read_bounded(stdout, stdout_limit, "stdout"));
    let stderr_reader = thread::spawn(move || read_bounded(stderr, stderr_limit, "stderr"));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            cleanup_process(&mut child, stdin_writer, stdout_reader, stderr_reader);
            return Err(BoundedProcessError::Cancelled);
        }
        if Instant::now() >= deadline {
            cleanup_process(&mut child, stdin_writer, stdout_reader, stderr_reader);
            return Err(BoundedProcessError::TimedOut(timeout));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(PROCESS_POLL),
            Err(error) => {
                cleanup_process(&mut child, stdin_writer, stdout_reader, stderr_reader);
                return Err(BoundedProcessError::Io(format!(
                    "cannot wait for `{program}`: {error}"
                )));
            }
        }
    };
    if let Some(writer) = stdin_writer {
        let _ = writer.join();
    }
    let stdout = join_reader(stdout_reader)?;
    let stderr = join_reader(stderr_reader)?;
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
    })
}

fn cleanup_process(
    child: &mut Child,
    stdin_writer: Option<JoinHandle<()>>,
    stdout_reader: JoinHandle<Result<Vec<u8>, BoundedProcessError>>,
    stderr_reader: JoinHandle<Result<Vec<u8>, BoundedProcessError>>,
) {
    let _ = child.kill();
    let _ = child.wait();
    if let Some(writer) = stdin_writer {
        let _ = writer.join();
    }
    let _ = stdout_reader.join();
    let _ = stderr_reader.join();
}

fn read_bounded(
    reader: Option<impl Read>,
    limit: usize,
    stream: &'static str,
) -> Result<Vec<u8>, BoundedProcessError> {
    let Some(mut reader) = reader else {
        return Ok(Vec::new());
    };
    let mut bytes = Vec::new();
    let mut too_large = false;
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if bytes.len().saturating_add(count) > limit {
                    too_large = true;
                } else {
                    bytes.extend_from_slice(&buffer[..count]);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(BoundedProcessError::Io(format!(
                    "cannot read {stream}: {error}"
                )));
            }
        }
    }
    if too_large {
        Err(BoundedProcessError::OutputTooLarge { stream, limit })
    } else {
        Ok(bytes)
    }
}

fn join_reader(
    handle: JoinHandle<Result<Vec<u8>, BoundedProcessError>>,
) -> Result<Vec<u8>, BoundedProcessError> {
    handle
        .join()
        .map_err(|_| BoundedProcessError::Io("process output reader stopped".into()))?
}

/// Query Tesseract for installed languages, preserving its output order and
/// filtering non-language models.
pub fn discover_installed_languages() -> Result<Vec<String>, String> {
    discover_installed_languages_cancellable(None)
}

pub(crate) fn discover_installed_languages_cancellable(
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, String> {
    let mut command = Command::new(TESSERACT);
    command.arg("--list-langs");
    let output = run_bounded_command(
        command,
        None,
        DISCOVERY_STDOUT_LIMIT,
        DISCOVERY_STDERR_LIMIT,
        DISCOVERY_TIMEOUT,
        cancel,
    )
    .map_err(|error| format!("`tesseract --list-langs` failed: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            format!("`tesseract --list-langs` failed with {}", output.status)
        } else {
            format!("`tesseract --list-langs` failed: {message}")
        });
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| "`tesseract --list-langs` output is not valid UTF-8".to_owned())?;
    Ok(parse_list_langs(&stdout))
}

pub fn parse_list_langs(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("List of available languages")
                && !line.contains('/')
                && !matches!(*line, "osd" | "equ")
        })
        .map(str::to_owned)
        .collect()
}

/// Validate explicit `--ocr-languages eng+ukr` codes. Mapped codes are accepted
/// even when unavailable; unknown codes require an installed Tesseract match.
pub fn validate_codes(codes: &[String]) -> Result<(), String> {
    let installed = discover_installed_languages().unwrap_or_default();
    for code in codes {
        if !is_allowed_code(code, &installed) {
            return Err(format!(
                "Unknown OCR language `{code}`. Run `waykvmviewer --ocr-languages list` to see available codes."
            ));
        }
    }
    Ok(())
}

fn is_allowed_code(code: &str, installed: &[String]) -> bool {
    MAPPED_LANGUAGES.iter().any(|(known, _)| *known == code)
        || installed.iter().any(|known| known == code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(catalog: &Catalog) -> Vec<(&str, bool, bool)> {
        catalog
            .entries()
            .iter()
            .map(|entry| (entry.code.as_str(), entry.mapped, entry.available))
            .collect()
    }

    #[test]
    fn wayland_layout_order_precedes_remaining_mapped_and_other_languages() {
        let installed = vec![
            "zzz_custom".to_owned(),
            "eng".to_owned(),
            "ukr".to_owned(),
            "pol".to_owned(),
        ];
        let layouts = vec![
            "Polish".to_owned(),
            "English (US)".to_owned(),
            "Ukrainian".to_owned(),
        ];
        let catalog = Catalog::build(&layouts, Ok(installed));
        let listed = names(&catalog);
        let position = |code| {
            listed
                .iter()
                .position(|(candidate, _, _)| *candidate == code)
                .unwrap()
        };
        assert!(position("pol") < position("eng"));
        assert!(position("eng") < position("ukr"));
        assert!(position("ukr") < position("zzz_custom"));
        assert_eq!(listed.last().unwrap().0, "zzz_custom");
        assert!(catalog.find("afr").is_none());
        assert!(catalog.find("fra").is_none());
        assert!(
            catalog
                .find("zzz_custom")
                .is_some_and(|entry| !entry.mapped && entry.available)
        );
    }

    #[test]
    fn filters_non_language_models_and_preserves_tesseract_order() {
        let output =
            "List of available languages in \"/usr/share/tessdata/\" (4):\neng\nequ\nosd\nukr\n";
        assert_eq!(parse_list_langs(output), vec!["eng", "ukr"]);
    }

    #[test]
    fn listing_hides_unrelated_mapped_languages_and_keeps_layout_unavailable() {
        let catalog = Catalog::build(&["Ukrainian".into()], Ok(vec!["eng".into(), "zzz".into()]));
        let listing = catalog.format_listing();
        assert!(!listing.contains("Mapped"));
        assert!(listing.contains("Wayland layouts:"));
        assert!(listing.contains("Tesseract languages:"));
        assert!(listing.contains("Other installed Tesseract languages:"));
        let layout_start = listing.find("Wayland layouts:").unwrap();
        let installed_start = listing.find("Tesseract languages:").unwrap();
        let other_start = listing
            .find("Other installed Tesseract languages:")
            .unwrap();
        assert!(layout_start < installed_start && installed_start < other_start);
        assert!(listing[layout_start..installed_start].contains("ukr"));
        assert!(listing[layout_start..installed_start].contains("unavailable"));
        assert!(listing[installed_start..other_start].contains("eng"));
        assert!(listing[other_start..].contains("zzz"));
        assert!(!listing.contains("fra"));
        assert!(listing.contains(OCR_LANGUAGES_URL));
        assert!(listing.contains("Add more languages"));
        assert!(!listing.contains("osd"));
    }

    #[test]
    fn listing_omits_empty_categories() {
        let catalog = Catalog::build(&[], Ok(vec!["eng".into()]));
        let listing = catalog.format_listing();
        assert!(!listing.contains("Wayland layouts:"));
        assert!(listing.contains("Tesseract languages:"));
        assert!(!listing.contains("Other installed Tesseract languages:"));
        assert!(!listing.contains("(none)"));
        let layout_only = Catalog::build(&["Ukrainian".into()], Ok(Vec::new()));
        let listing = layout_only.format_listing();
        assert!(listing.contains("Wayland layouts:"));
        assert!(!listing.contains("Tesseract languages:"));
        assert!(!listing.contains("Other installed Tesseract languages:"));
    }

    #[test]
    fn layout_aliases_map_common_xkb_names() {
        assert_eq!(resolve_layout("English (US)"), Some("eng"));
        assert_eq!(resolve_layout("us"), Some("eng"));
        assert_eq!(resolve_layout("Ukrainian (legacy)"), Some("ukr"));
        assert_eq!(resolve_layout("Chinese (Simplified)"), Some("chi_sim"));
        assert_eq!(resolve_layout("Chinese (Traditional)"), Some("chi_tra"));
        assert_eq!(resolve_layout("ua"), Some("ukr"));
        assert_eq!(resolve_layout("Unknown layout"), None);
    }

    #[test]
    fn bounded_reader_rejects_oversized_output() {
        assert_eq!(
            read_bounded(Some(std::io::Cursor::new(b"hello")), 10, "stdout").unwrap(),
            b"hello"
        );
        assert!(matches!(
            read_bounded(Some(std::io::Cursor::new(b"hello")), 4, "stdout"),
            Err(BoundedProcessError::OutputTooLarge {
                stream: "stdout",
                limit: 4
            })
        ));
    }

    #[test]
    fn cancelled_process_returns_without_blocking() {
        let cancel = AtomicBool::new(true);
        let mut command = Command::new("sh");
        command.arg("-c").arg("exec sleep 5");
        let started = Instant::now();
        let error = run_bounded_command(
            command,
            Some(vec![0; 4 << 20]),
            1024,
            1024,
            Duration::from_secs(5),
            Some(&cancel),
        )
        .unwrap_err();
        assert!(matches!(error, BoundedProcessError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn timeout_covers_blocked_stdin_submission() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exec sleep 5");
        let started = Instant::now();
        let error = run_bounded_command(
            command,
            Some(vec![0; 4 << 20]),
            1024,
            1024,
            Duration::from_millis(100),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, BoundedProcessError::TimedOut(_)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn mapped_codes_are_allowed_even_without_tesseract_output() {
        assert!(is_allowed_code("ukr", &[]));
        assert!(is_allowed_code("zzz", &["zzz".into()]));
        assert!(!is_allowed_code("nope", &["eng".into()]));
    }
}
