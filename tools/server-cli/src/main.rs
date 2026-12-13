mod accounts;
mod args;
mod builder;
mod pack;
mod serve;

use anyhow::Result;
use args::Command;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let json_errors = arguments
        .first()
        .is_some_and(|command| command == "inspect")
        && arguments.iter().any(|argument| argument == "--json");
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
    match args::parse(arguments)? {
        Command::Build(options) => builder::build(&options),
        Command::Pack(options) => pack::build(&options),
        Command::Inspect(root, json) => builder::inspect(&root, json),
        Command::Serve(options) => serve::serve(&options),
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
