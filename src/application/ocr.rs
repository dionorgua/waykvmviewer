//! OCR language selection and cancellable Tesseract worker.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem, MenuTone},
    shortcut::AppKey,
};
use crate::{
    ocr::{self, Catalog, LanguageSelection},
    text_input::MAX_TEXT_BYTES,
};
use std::{
    collections::BTreeSet,
    process::Command as ProcessCommand,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const OCR_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_STDERR_BYTES: usize = 8 * 1024;
const OCR_PAGE_SIZE: usize = 29;

/// Keys assigned to available languages on one language-menu page. `H`, `N`,
/// and `P` stay reserved for help and paging.
const OCR_CHOICES: &[AppKey] = &[
    AppKey::Digit1,
    AppKey::Digit2,
    AppKey::Digit3,
    AppKey::Digit4,
    AppKey::Digit5,
    AppKey::Digit6,
    AppKey::Digit7,
    AppKey::Digit8,
    AppKey::Digit9,
    AppKey::Digit0,
    AppKey::A,
    AppKey::B,
    AppKey::C,
    AppKey::D,
    AppKey::E,
    AppKey::F,
    AppKey::G,
    AppKey::I,
    AppKey::J,
    AppKey::K,
    AppKey::L,
    AppKey::M,
    AppKey::O,
    AppKey::Q,
    AppKey::R,
    AppKey::S,
    AppKey::T,
    AppKey::U,
    AppKey::V,
];

pub(super) struct Control {
    config: LanguageSelection,
    layouts: Vec<String>,
    installed: Option<Result<Vec<String>, String>>,
    discovery: Option<Worker<Result<Vec<String>, String>>>,
    catalog: Catalog,
    selected: BTreeSet<String>,
    selection_touched: bool,
    page: usize,
    task: Option<Worker<Result<String, String>>>,
}

impl Control {
    pub(super) fn new(config: LanguageSelection) -> Self {
        Self {
            config,
            layouts: Vec::new(),
            installed: None,
            discovery: None,
            catalog: Catalog::build(&[], Ok(Vec::new())),
            selected: BTreeSet::new(),
            selection_touched: false,
            page: 0,
            task: None,
        }
    }

    pub(super) fn set_layouts(&mut self, layouts: Vec<String>, wake: impl Fn() + Send + 'static) {
        if self.layouts != layouts {
            self.layouts = layouts;
            self.rebuild_catalog();
        }
        if self.installed.is_none() && self.discovery.is_none() {
            self.start_discovery(wake);
        }
    }

    #[cfg(test)]
    pub(super) fn install_catalog_for_test(&mut self, catalog: Catalog) {
        self.catalog = catalog;
        self.selected.clear();
        self.selection_touched = false;
        self.page = 0;
        self.refresh_selection();
    }

    pub(super) fn open_menu(&mut self, wake: impl Fn() + Send + 'static) -> Arc<ActionMenu> {
        let retry = self.installed.is_none() || matches!(self.installed, Some(Err(_)));
        if retry && self.discovery.is_none() {
            self.start_discovery(wake);
        }
        self.page = 0;
        self.build_menu()
    }

    pub(super) fn menu(&self) -> Arc<ActionMenu> {
        self.build_menu()
    }

    pub(super) fn poll_discovery(&mut self) -> bool {
        let Some(worker) = self.discovery.as_mut() else {
            return false;
        };
        let Some(result) = worker.poll() else {
            return false;
        };
        self.discovery = None;
        self.installed = Some(match result {
            Ok(result) => result,
            Err(()) => Err("OCR language discovery worker stopped".into()),
        });
        self.rebuild_catalog();
        true
    }

    fn start_discovery(&mut self, wake: impl Fn() + Send + 'static) {
        if self.discovery.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        match thread::Builder::new()
            .name("ocr-discovery".into())
            .spawn(move || {
                let result = ocr::discover_installed_languages_cancellable(Some(&worker_cancel));
                let _ = sender.send(result);
                wake();
            }) {
            Ok(join) => {
                self.discovery = Some(Worker {
                    result: receiver,
                    cancel,
                    join: Some(join),
                });
            }
            Err(error) => {
                log::warn!("Cannot start OCR language discovery: {error}");
                self.installed = Some(Err(format!("cannot start OCR language discovery: {error}")));
                self.rebuild_catalog();
            }
        }
    }

    fn rebuild_catalog(&mut self) {
        let installed = match &self.installed {
            Some(result) => result.clone(),
            None => Ok(Vec::new()),
        };
        self.catalog = Catalog::build(&self.layouts, installed);
        self.refresh_selection();
    }

    fn refresh_selection(&mut self) {
        let available: BTreeSet<String> = self
            .catalog
            .entries()
            .iter()
            .filter(|entry| entry.available)
            .map(|entry| entry.code.clone())
            .collect();
        if !self.selection_touched {
            let initial = match &self.config {
                LanguageSelection::Auto => Vec::new(),
                LanguageSelection::Fixed(codes) => codes.clone(),
            };
            self.selected = initial
                .into_iter()
                .filter(|code| available.contains(code))
                .collect();
        } else {
            self.selected.retain(|code| available.contains(code));
        }
    }

    pub(super) fn toggle(&mut self, code: &str) {
        if self.catalog.find(code).is_some_and(|entry| entry.available) {
            self.selection_touched = true;
            if !self.selected.remove(code) {
                self.selected.insert(code.to_owned());
            }
        }
    }

    pub(super) fn is_selected(&self, code: &str) -> bool {
        self.selected.contains(code)
    }

    pub(super) fn change_page(&mut self, forward: bool) -> Arc<ActionMenu> {
        let pages = self.catalog.entries().len().div_ceil(OCR_PAGE_SIZE).max(1);
        if forward {
            if self.page + 1 < pages {
                self.page += 1;
            }
        } else if self.page > 0 {
            self.page -= 1;
        }
        self.build_menu()
    }

    pub(super) fn selected_languages(&self) -> Result<Vec<String>, String> {
        if self.selected.is_empty() {
            if let Some(error) = self.catalog.tesseract_error() {
                return Err(format!("OCR unavailable: {error}"));
            }
            if let LanguageSelection::Fixed(codes) = &self.config {
                let unavailable: Vec<&str> = codes
                    .iter()
                    .filter(|code| self.catalog.find(code).is_none_or(|entry| !entry.available))
                    .map(String::as_str)
                    .collect();
                if !unavailable.is_empty() {
                    return Err(format!(
                        "OCR language unavailable: {}",
                        unavailable.join(", ")
                    ));
                }
            }
            return Err("Select at least one OCR language".into());
        }
        Ok(self
            .catalog
            .entries()
            .iter()
            .filter(|entry| entry.available && self.selected.contains(&entry.code))
            .map(|entry| entry.code.clone())
            .collect())
    }

    fn build_menu(&self) -> Arc<ActionMenu> {
        let entries = self.catalog.entries();
        let pages = entries.len().div_ceil(OCR_PAGE_SIZE).max(1);
        let page = self.page.min(pages - 1);
        let start = page * OCR_PAGE_SIZE;
        let end = (start + OCR_PAGE_SIZE).min(entries.len());
        let mut choices = OCR_CHOICES.iter().copied();
        let mut items = Vec::new();
        for entry in &entries[start..end] {
            let label = match entry.name {
                Some(name) => format!("{name} ({})", entry.code),
                None => entry.code.clone(),
            };
            if entry.available {
                let Some(key) = choices.next() else {
                    break;
                };
                items.push(MenuItem::Action(ActionBinding::new(
                    key,
                    label,
                    Action::Command(Command::ToggleOcrLanguage(entry.code.clone())),
                )));
            } else {
                items.push(MenuItem::TonedText {
                    text: format!("     {label} — unavailable"),
                    tone: MenuTone::Unavailable,
                });
            }
        }
        items.push(MenuItem::Separator);
        if pages > 1 {
            if page + 1 < pages {
                items.push(MenuItem::Action(ActionBinding::new(
                    AppKey::N,
                    "Next page",
                    Action::Command(Command::OcrNextPage),
                )));
            }
            if page > 0 {
                items.push(MenuItem::Action(ActionBinding::new(
                    AppKey::P,
                    "Previous page",
                    Action::Command(Command::OcrPreviousPage),
                )));
            }
        }
        items.push(MenuItem::Action(ActionBinding::new(
            AppKey::H,
            "Help: add language packs",
            Action::Command(Command::OpenOcrLanguagesHelp),
        )));
        items.push(MenuItem::Action(ActionBinding::new(
            AppKey::Enter,
            "Recognize and copy text",
            Action::Command(Command::ConfirmOcr),
        )));
        Arc::new(ActionMenu {
            title: if pages > 1 {
                format!("OCR languages ({}/{pages})", page + 1)
            } else {
                "OCR languages".into()
            },
            body: "Select one or more languages for recognition.".into(),
            items,
        })
    }

    pub(super) fn start_task(
        &mut self,
        bytes: Vec<u8>,
        languages: Vec<String>,
        wake: impl Fn() + Send + 'static,
    ) -> Result<(), String> {
        self.cancel();
        let task = spawn_task(bytes, languages, wake)?;
        self.task = Some(task);
        Ok(())
    }

    /// Poll for a finished OCR result. `None` means it is still running.
    pub(super) fn poll(&mut self) -> Option<Result<String, String>> {
        let result = self.task.as_mut()?.poll()?;
        self.task = None;
        Some(match result {
            Ok(result) => result,
            Err(()) => Err("OCR worker stopped".into()),
        })
    }

    pub(super) fn cancel(&mut self) {
        if let Some(mut task) = self.task.take() {
            task.cancel();
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Worker<T> {
    result: Receiver<T>,
    cancel: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl<T> Worker<T> {
    fn poll(&mut self) -> Option<Result<T, ()>> {
        match self.result.try_recv() {
            Ok(result) => {
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
                Some(Ok(result))
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
                Some(Err(()))
            }
        }
    }

    fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.cancel();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn spawn_task(
    bytes: Vec<u8>,
    languages: Vec<String>,
    wake: impl Fn() + Send + 'static,
) -> Result<Worker<Result<String, String>>, String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let join = thread::Builder::new()
        .name("ocr".into())
        .spawn(move || {
            let result = run_tesseract(bytes, &languages, &worker_cancel);
            let _ = sender.send(result);
            wake();
        })
        .map_err(|error| format!("Cannot start OCR worker: {error}"))?;
    Ok(Worker {
        result: receiver,
        cancel,
        join: Some(join),
    })
}

fn run_tesseract(
    bytes: Vec<u8>,
    languages: &[String],
    cancel: &AtomicBool,
) -> Result<String, String> {
    if languages.is_empty() {
        return Err("No OCR language selected".into());
    }
    let mut command = ProcessCommand::new("tesseract");
    command
        .arg("stdin")
        .arg("stdout")
        .arg("-l")
        .arg(languages.join("+"))
        .arg("--psm")
        .arg("6");
    let output = ocr::run_bounded_command(
        command,
        Some(bytes),
        MAX_TEXT_BYTES,
        MAX_STDERR_BYTES,
        OCR_TIMEOUT,
        Some(cancel),
    )
    .map_err(|error| match error {
        ocr::BoundedProcessError::Cancelled => "OCR cancelled".to_owned(),
        ocr::BoundedProcessError::TimedOut(_) => "OCR timed out".to_owned(),
        other => other.to_string(),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            format!("tesseract failed with {}", output.status)
        } else {
            format!("tesseract failed: {message}")
        });
    }
    let stdout =
        String::from_utf8(output.stdout).map_err(|_| "OCR output is not valid UTF-8".to_owned())?;
    Ok(stdout.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_pages_keep_help_and_enter_after_a_blank_separator() {
        let catalog = Catalog::build(
            &["English".into()],
            Ok((0..40)
                .map(|index| format!("lang{index:02}"))
                .chain(["eng".into()])
                .collect()),
        );
        let mut control = Control::new(LanguageSelection::Auto);
        control.layouts = vec!["English".into()];
        control.catalog = catalog;
        control.refresh_selection();
        let menu = control.build_menu();
        assert!(menu.title.starts_with("OCR languages (1/"));
        assert!(menu.items.iter().any(|item| {
            matches!(
                item,
                MenuItem::Action(binding)
                    if binding.shortcut == super::super::actions::Binding::key(AppKey::H)
                        && binding.name == "Help: add language packs"
            )
        }));
        assert!(menu.items.iter().any(|item| {
            matches!(
                item,
                MenuItem::Action(binding)
                    if binding.shortcut == super::super::actions::Binding::key(AppKey::Enter)
                        && binding.name == "Recognize and copy text"
            )
        }));
        let separator = menu
            .items
            .iter()
            .position(|item| matches!(item, MenuItem::Separator))
            .unwrap();
        let help = menu
            .items
            .iter()
            .position(|item| {
                matches!(
                    item,
                    MenuItem::Action(binding)
                        if binding.action == Action::Command(Command::OpenOcrLanguagesHelp)
                )
            })
            .unwrap();
        assert!(separator < help);
        let next = control.change_page(true);
        assert!(next.title.starts_with("OCR languages (2/"));
    }

    #[test]
    fn explicit_unavailable_language_is_reported_at_ocr_time() {
        let mut control = Control::new(LanguageSelection::Fixed(vec!["ukr".into()]));
        control.layouts = Vec::new();
        control.catalog = Catalog::build(&[], Ok(vec!["eng".into()]));
        control.refresh_selection();
        let error = control.selected_languages().unwrap_err();
        assert!(error.contains("unavailable") && error.contains("ukr"));
    }

    #[test]
    fn default_selection_is_empty_and_remembers_user_choices() {
        let catalog = Catalog::build(
            &["English".into(), "Ukrainian".into()],
            Ok(vec!["eng".into(), "ukr".into()]),
        );
        let mut control = Control::new(LanguageSelection::Auto);
        control.install_catalog_for_test(catalog);
        assert!(!control.is_selected("eng"));
        assert!(!control.is_selected("ukr"));
        control.toggle("eng");
        assert!(control.is_selected("eng"));
        // Opening the dialog again refreshes availability but keeps the choice.
        control.refresh_selection();
        assert!(control.is_selected("eng"));
        assert!(!control.is_selected("ukr"));
        control.toggle("ukr");
        control.refresh_selection();
        assert!(control.is_selected("eng"));
        assert!(control.is_selected("ukr"));
        control.toggle("eng");
        control.refresh_selection();
        assert!(!control.is_selected("eng"));
        assert!(control.is_selected("ukr"));
    }

    #[test]
    fn discovery_result_rebuilds_catalog_and_applies_fixed_selection() {
        let mut control = Control::new(LanguageSelection::Fixed(vec!["eng".into()]));
        let (sender, receiver) = mpsc::sync_channel(1);
        control.discovery = Some(Worker {
            result: receiver,
            cancel: Arc::new(AtomicBool::new(false)),
            join: None,
        });
        assert!(!control.poll_discovery());
        sender.send(Ok(vec!["eng".into(), "ukr".into()])).unwrap();
        assert!(control.poll_discovery());
        assert!(control.is_selected("eng"));
        assert!(!control.is_selected("ukr"));
        assert_eq!(control.selected_languages().unwrap(), vec!["eng"]);
    }

    #[test]
    fn polling_a_running_ocr_task_returns_none() {
        let mut control = Control::new(LanguageSelection::Auto);
        let (sender, receiver) = mpsc::sync_channel(1);
        control.task = Some(Worker {
            result: receiver,
            cancel: Arc::new(AtomicBool::new(false)),
            join: None,
        });
        assert_eq!(control.poll(), None);
        sender.send(Ok("text".into())).unwrap();
        assert_eq!(control.poll(), Some(Ok("text".into())));
        assert!(control.task.is_none());
    }
}
