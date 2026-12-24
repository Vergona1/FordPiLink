//! Prints the reference configuration (all defaults) as TOML.
//!
//! `cargo run -p carlink-core --example default_config > deploy/carlink.example.toml`

use std::io::Write;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let text = carlink_core::Config::default().to_reference_file()?;
    std::io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}
