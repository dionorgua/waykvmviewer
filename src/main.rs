#![forbid(unsafe_code)]

use clap::Parser;
use waykvmviewer::{
    application::{Application, SelectionConfig},
    cli::{
        CaptureArg, CaptureModeArg, Cli, HidArg, HidBaudArg, HidProtocolArg, MenuKeyArg,
        MetadataArg, MetadataProtocolArg, ScalerArg, ScalerBaudArg, ScalerProtocolArg,
        format_supported_hid_protocols, format_supported_menu_keys,
        format_supported_metadata_protocols, format_supported_scaler_protocols,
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
    let mut cli = Cli::parse();
    cli.apply_follow();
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

    let (capture, metadata, hid, scaler) = match (cli.capture, cli.metadata, cli.hid, cli.scaler) {
        (CaptureArg::List, _, _, _)
        | (_, MetadataArg::List, _, _)
        | (_, _, HidArg::List, _)
        | (_, _, _, ScalerArg::List) => {
            print!("{}", Application::list_devices(true)?);
            return Ok(());
        }
        (
            CaptureArg::Spec(capture),
            MetadataArg::Spec(metadata),
            HidArg::Spec(hid),
            ScalerArg::Spec(scaler),
        ) => (capture, metadata, hid, scaler),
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

    let hid_protocol = match cli.hid_protocol {
        HidProtocolArg::List => {
            print!("{}", format_supported_hid_protocols());
            return Ok(());
        }
        HidProtocolArg::Auto => None,
        HidProtocolArg::Fixed(protocol) => Some(protocol),
    };

    let hid_baud_rate = match cli.hid_baudrate {
        HidBaudArg::Auto => None,
        HidBaudArg::Value(baud) => Some(baud),
    };

    let scaler_protocol = match cli.scaler_protocol {
        ScalerProtocolArg::List => {
            print!("{}", format_supported_scaler_protocols());
            return Ok(());
        }
        ScalerProtocolArg::Auto => None,
        ScalerProtocolArg::Fixed(protocol) => Some(protocol),
    };

    let scaler_baud_rate = match cli.scaler_baudrate {
        ScalerBaudArg::Auto => None,
        ScalerBaudArg::Value(baud) => Some(baud),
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
        SelectionConfig {
            capture,
            metadata,
            metadata_protocol,
            hid,
            hid_protocol,
            hid_baud_rate,
            scaler,
            scaler_protocol,
            scaler_baud_rate,
        },
    );
    application.run()
}
