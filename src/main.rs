#![forbid(unsafe_code)]

use clap::Parser;
use waykvmviewer::{
    application::Application,
    cli::{CaptureModeArg, Cli, MenuKeyArg, format_supported_menu_keys},
};

fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
    if cli.list_devices {
        print!("{}", Application::list_devices(cli.all)?);
        return Ok(());
    }
    let menu_key = match cli.menu_key {
        MenuKeyArg::List => {
            print!("{}", format_supported_menu_keys());
            return Ok(());
        }
        MenuKeyArg::Key(key) => key,
    };

    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
    )
    .try_init()
    .map_err(std::io::Error::other)?;

    log::debug!("Parsed CLI options: {cli:?}");

    let capture_modes = match cli.capture_mode {
        CaptureModeArg::List => {
            print!("{}", Application::list_capture_modes(&cli.capture)?);
            return Ok(());
        }
        CaptureModeArg::Rules(rules) => rules,
    };

    let application = Application::new(menu_key, capture_modes, cli.capture);
    application.run()
}
