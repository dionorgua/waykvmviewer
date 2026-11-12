#![forbid(unsafe_code)]

use clap::Parser;
use waykvmviewer::{
    application::Application,
    cli::{Cli, MenuKeyArg, format_supported_menu_keys},
};

fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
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

    let application = Application::new(menu_key);
    application.run()
}
