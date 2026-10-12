#![forbid(unsafe_code)]

fn main() -> std::io::Result<()> {
    let devices = waykvmviewer::discovery::discover()?;
    for device in devices {
        println!("{device:#?}");
    }
    Ok(())
}
