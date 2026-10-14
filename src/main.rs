#![forbid(unsafe_code)]

use waykvmviewer::application::Application;

fn main() -> std::io::Result<()> {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
    )
    .try_init()
    .map_err(std::io::Error::other)?;

    let application = Application;
    application.run()
}
