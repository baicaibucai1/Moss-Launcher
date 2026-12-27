#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "linux", test))]
mod observe;
#[cfg(any(target_os = "linux", test))]
mod policy;

#[cfg(test)]
mod tests;

fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!(
            "mossctl {} (management protocol 1)",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }
    if args.is_empty() || args == ["--help"] {
        println!(
            "Moss Service | Linux read-only management\nmossctl init|configure|check < config.json\nmossctl agents list | agents grant USER INSTANCE TTL_SECONDS [--logs] | agents revoke ID\nmossctl console | jsonl | help | permissions | instance list\nmossctl status ID | logs ID [--last N] [--json]\nSSH forced command: mossctl agent"
        );
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    match linux::run(&args) {
        Ok(true) => return ExitCode::SUCCESS,
        Ok(false) => {}
        Err(e) => eprintln!("mossctl: {e}"),
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("The local management socket requires Linux.");
    ExitCode::FAILURE
}
