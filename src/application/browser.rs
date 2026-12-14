//! Opens URLs in the desktop browser without blocking control.

use std::{
    io,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
};

/// Opens `url` with the desktop URL handler and reaps it in the background.
pub(super) fn open_url(url: &str) -> io::Result<()> {
    log::info!("Opening URL in browser: {url}");
    launch(browser_command("xdg-open", url))
}

fn browser_command(program: &str, url: &str) -> Command {
    let mut command = Command::new(program);
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn launch(mut command: Command) -> io::Result<()> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("browser-launcher".into())
        .spawn(move || match command.spawn() {
            Ok(mut child) => {
                let _ = sender.send(Ok(()));
                match child.wait() {
                    Ok(status) if !status.success() => {
                        log::warn!("Browser launcher exited with {status}");
                    }
                    Ok(_) => {}
                    Err(error) => log::warn!("Cannot wait for browser launcher: {error}"),
                }
            }
            Err(error) => {
                let _ = sender.send(Err(error));
            }
        })?;
    receiver
        .recv()
        .map_err(|_| io::Error::other("Browser launcher thread stopped"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_command_passes_the_url_as_a_single_argument() {
        let command = browser_command("xdg-open", "https://example.com/permissions");
        assert_eq!(command.get_program(), "xdg-open");
        assert_eq!(
            command
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["https://example.com/permissions"]
        );
    }

    #[test]
    fn missing_launcher_returns_spawn_error() {
        let command = browser_command("waykvmviewer-missing-browser-test", "https://example.com");
        let error = launch(command).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn successful_launcher_returns_without_waiting_for_the_browser() {
        assert!(launch(browser_command("/bin/true", "https://example.com")).is_ok());
    }
}
