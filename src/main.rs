#![forbid(unsafe_code)]

use waykvmviewer::application::Application;

fn main() -> std::io::Result<()> {
    let application = Application;
    application.run()
}
