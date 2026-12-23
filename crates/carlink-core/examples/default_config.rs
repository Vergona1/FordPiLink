//! Prints the reference configuration (all defaults) as TOML.
//!
//! `cargo run -p carlink-core --example default_config > deploy/carlink.example.toml`

use std::io::Write;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let text = carlink_core::Config::default().to_toml_string()?;
    let mut out = std::io::stdout().lock();
    out.write_all(
        b"# carlink reference configuration: every key with its default value.\n\
          # Install as /etc/carlink/carlink.toml and keep only the keys you change.\n\
          # Keys that default to \"unset\" are not listed; see docs/ARCHITECTURE.md.\n\
          # Secrets never go in this file: *_file keys name files under\n\
          # /etc/carlink/secrets (mode 0600) or systemd credentials.\n\n",
    )?;
    out.write_all(text.as_bytes())?;
    Ok(())
}
