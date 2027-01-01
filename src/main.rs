#![forbid(unsafe_code)]

use clap::{CommandFactory, FromArgMatches, parser::ValueSource};
use waykvmviewer::{
    application::{Application, SelectionConfig},
    cli::{
        AppLayoutArg, AudioArg, CaptureArg, CaptureModeArg, Cli, GpuArg, HidArg, HidBaudArg,
        HidProtocolArg, MenuKeyArg, MetadataArg, MetadataProtocolArg, OcrLanguagesArg, PipelineArg,
        ScalerArg, ScalerBaudArg, ScalerProtocolArg, format_app_layout_help, format_gpu_help,
        format_pipeline_help, format_supported_hid_protocols, format_supported_menu_keys,
        format_supported_metadata_protocols, format_supported_scaler_protocols,
    },
    gpu::HardwareSelection,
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
    let matches = Cli::command().get_matches();
    let mut cli = Cli::from_arg_matches(&matches)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let audio_explicit = matches.value_source("audio") == Some(ValueSource::CommandLine);
    cli.apply_follow();
    if cli.list {
        print!("{}", Application::list_devices(cli.all)?);
        return Ok(());
    }
    if matches!(&cli.audio, AudioArg::List) {
        print!("{}", waykvmviewer::audio::list_sources()?);
        return Ok(());
    }
    let app_layout = match &cli.app_layout {
        AppLayoutArg::Help => {
            print!("{}", format_app_layout_help());
            return Ok(());
        }
        AppLayoutArg::List => {
            print!("{}", Application::list_app_layouts()?);
            return Ok(());
        }
        choice => choice.clone(),
    };
    let ocr_languages = match &cli.ocr_languages {
        OcrLanguagesArg::List => {
            print!("{}", Application::list_ocr_languages());
            return Ok(());
        }
        OcrLanguagesArg::Auto => waykvmviewer::ocr::LanguageSelection::Auto,
        OcrLanguagesArg::Codes(codes) => {
            Application::validate_ocr_languages(codes)?;
            waykvmviewer::ocr::LanguageSelection::Fixed(codes.clone())
        }
    };
    let pipeline = match &cli.pipeline {
        PipelineArg::List => {
            print!("{}", format_pipeline_help());
            return Ok(());
        }
        PipelineArg::Order(order) => order.clone(),
    };
    let gpu = match &cli.gpu {
        GpuArg::List => {
            print!("{}", Application::list_gpus()?);
            return Ok(());
        }
        GpuArg::Help => {
            print!("{}", format_gpu_help());
            return Ok(());
        }
        GpuArg::Auto => HardwareSelection::Auto,
        GpuArg::Selected(selector) => HardwareSelection::Selected(selector.clone()),
    };
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
    )
    .try_init()
    .map_err(std::io::Error::other)?;

    log::debug!("Parsed CLI options: {cli:?}");

    let (capture, metadata, hid, scaler, audio) =
        match (cli.capture, cli.metadata, cli.hid, cli.scaler, cli.audio) {
            (CaptureArg::List, _, _, _, _)
            | (_, MetadataArg::List, _, _, _)
            | (_, _, HidArg::List, _, _)
            | (_, _, _, ScalerArg::List, _) => {
                print!("{}", Application::list_devices(true)?);
                return Ok(());
            }
            (
                CaptureArg::Spec(capture),
                MetadataArg::Spec(metadata),
                HidArg::Spec(hid),
                ScalerArg::Spec(scaler),
                AudioArg::Spec(audio),
            ) => (capture, metadata, hid, scaler, audio),
            // --audio list is handled above.
            (_, _, _, _, AudioArg::List) => {
                return Err(std::io::Error::other("audio list was not handled"));
            }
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

    let no_wait = cli.no_wait;
    let screenshot_dir = cli.screenshot_dir;
    let selection = SelectionConfig {
        capture,
        metadata,
        metadata_protocol,
        hid,
        hid_protocol,
        hid_baud_rate,
        scaler,
        scaler_protocol,
        scaler_baud_rate,
        audio,
        audio_explicit,
    };
    let application = Application::new(
        menu_key,
        app_layout,
        capture_modes,
        selection,
        pipeline,
        gpu,
        no_wait,
    )
    .with_screenshot_dir(screenshot_dir)
    .with_ocr_languages(ocr_languages);
    application.run()
}
