mod accounts;
mod admin;
mod args;
mod backup;
mod builder;
mod index;
mod menu;
mod ops;
mod pack;
mod serve;
mod verify;

use anyhow::Result;
use args::Command;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let json_errors = arguments.iter().any(|argument| argument == "--json");
    match run(arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if json_errors {
                println!("{}", error_json(&error));
            } else {
                eprintln!("error: {error:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: Vec<String>) -> Result<()> {
    // Select the isolated listener before project dispatch or V1 key lookup.
    if arguments.first().is_some_and(|cmd| cmd == "serve")
        && arguments[1..].iter().any(|arg| arg == serve::guest::FLAG)
    {
        return serve::guest::run(&arguments[1..]);
    }
    if let Some((cmd, rest)) = arguments.split_first()
        && (matches!(
            cmd.as_str(),
            "init"
                | "backup"
                | "publish"
                | "verify"
                | "status"
                | "doctor"
                | "account"
                | "invite"
                | "dashboard"
                | "diagnose"
                | "announcement"
                | "mods"
                | "panel"
        ) || (cmd == "serve" && rest.iter().any(|a| a == "--dir")))
    {
        if rest.iter().any(|a| a == "--help" || a == "-h") {
            print!("{}", args::help());
            return Ok(());
        }
        return ops::run(cmd, rest.to_vec());
    }
    match args::parse(arguments)? {
        Command::Build(options) => builder::build(&options),
        Command::Pack(options) => pack::build(&options),
        Command::Inspect(root, json) => builder::inspect(&root, json),
        Command::Serve(options) => serve::serve(&options),
        Command::Menu(options) => menu::run(&options.dir),
        Command::Help => {
            print!("{}", args::help());
            Ok(())
        }
        Command::Version => {
            println!("mossbridge-server {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

fn error_json(error: &anyhow::Error) -> String {
    serde_json::json!({
        "ok": false,
        "error": {
            "code": "cli_error",
            "message": format!("{error:#}"),
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::error_json;

    #[test]
    fn json_errors_have_a_stable_envelope() {
        let error = anyhow::anyhow!("manifest not found");
        let value: serde_json::Value = serde_json::from_str(&error_json(&error)).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "cli_error");
        assert_eq!(value["error"]["message"], "manifest not found");
    }
}
