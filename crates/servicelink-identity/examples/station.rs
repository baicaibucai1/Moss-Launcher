//! Local operator provisioning only. Never included in the desktop binary.
#[cfg(windows)]
fn main() -> Result<(), servicelink_identity::Error> {
    use servicelink_identity::{Error, station};
    use std::io::{self, IsTerminal, Read, Write};
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    if io::stdin().is_terminal() || io::stdout().is_terminal() {
        return Err(Error::Invalid);
    }
    io::stdin()
        .take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Invalid)?;
    if bytes.len() > 8192 {
        return Err(Error::Invalid);
    }
    let mode = std::env::args().nth(1);
    match mode.as_deref() {
        Some("create" | "resume") => {
            let proof = station::enroll(
                serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?,
                mode.as_deref() == Some("create"),
            )?;
            io::stdout().write_all(&proof).map_err(|_| Error::Storage)
        }
        Some("provision") => {
            let public =
                station::provision(serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?)?;
            io::stdout()
                .write_all(public.as_bytes())
                .map_err(|_| Error::Storage)
        }
        _ => Err(Error::Invalid),
    }
}
#[cfg(not(windows))]
fn main() {}
