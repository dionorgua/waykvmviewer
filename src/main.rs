#![forbid(unsafe_code)]

use clap::Parser;
use waykvmviewer::{
    application::Application,
    cli::{
        CaptureArg, CaptureModeArg, Cli, MenuKeyArg, MetadataArg, MetadataProtocolArg,
        format_supported_menu_keys, format_supported_metadata_protocols,
    },
};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> std::io::Result<()> {
    let cli = Cli::parse();
    if cli.list_devices {
        print!("{}", Application::list_devices(cli.all)?);
        return Ok(());
    }

    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
    )
    .try_init()
    .map_err(std::io::Error::other)?;

    log::debug!("Parsed CLI options: {cli:?}");

    let (capture, metadata) = match (cli.capture, cli.metadata) {
        (CaptureArg::List, _) | (_, MetadataArg::List) => {
            print!("{}", Application::list_devices(true)?);
            return Ok(());
        }
        (CaptureArg::Spec(capture), MetadataArg::Spec(metadata)) => (capture, metadata),
    };
    let menu_key = match cli.menu_key {
        MenuKeyArg::List => {
            print!("{}", format_supported_menu_keys());
            return Ok(());
        }
        MenuKeyArg::Key(key) => key,
    };

    let metadata_protocol = match cli.metadata_protocol {
        MetadataProtocolArg::List => {
            print!("{}", format_supported_metadata_protocols());
            return Ok(());
        }
        MetadataProtocolArg::Auto => None,
        MetadataProtocolArg::Fixed(protocol) => Some(protocol),
    };

    let capture_modes = match cli.capture_mode {
        CaptureModeArg::List => {
            print!("{}", Application::list_capture_modes(&capture)?);
            return Ok(());
        }
        CaptureModeArg::Rules(rules) => rules,
    };

    let application = Application::new(
        menu_key,
        capture_modes,
        capture,
        metadata,
        metadata_protocol,
    );
    application.run()
}
