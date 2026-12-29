#[cfg(any(target_os = "linux", test))]
mod auth;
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
    // std::env::args would panic and display an invalid argument verbatim.
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        println!(
            "{}",
            serde_json::json!({"ok":false,"error":{"code":"invalid_arguments"}})
        );
        return ExitCode::FAILURE;
    };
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
        println!("mossctl auth --help  |  owner, offline pairing and local read-only sessions");
        println!("mossctl auth drill --help  |  local synthetic update rehearsal, no deployment");
        println!("Experimental SSH device forced command: mossctl device-ssh (no arguments)");
        return ExitCode::SUCCESS;
    }
    if args == ["auth", "drill", "--help"] || args == ["auth", "drill", "help"] {
        print!("{}", include_str!("auth/drill/help.txt"));
        return ExitCode::SUCCESS;
    }
    if args == ["auth", "--help"] || args == ["auth", "help"] || args == ["auth"] {
        print!("{}", include_str!("auth/help.txt"));
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    match linux::run(&args) {
        Ok(true) => return ExitCode::SUCCESS,
        Ok(false) => {}
        Err(e) => eprintln!("mossctl: {e}"),
    }
    #[cfg(not(target_os = "linux"))]
    if args.first().is_some_and(|a| a == "auth") {
        println!(
            "{}",
            serde_json::json!({"ok":false,"error":{"code":"linux_required"}})
        );
    } else {
        eprintln!("The local management socket requires Linux.");
    }
    ExitCode::FAILURE
}
