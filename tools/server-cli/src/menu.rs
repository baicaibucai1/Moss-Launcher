use crate::ops;
use anyhow::{Result, anyhow, bail};
use std::io::{BufRead, Write};
use std::path::Path;

const DEFAULT_INVITE_HOURS: u64 = 24;
const MIN_INVITE_HOURS: u64 = 1;
const MAX_INVITE_HOURS: u64 = 8760;

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuAction {
    Exit,
    Help,
    Operation(OperationInput),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OperationInput {
    Dashboard,
    Mods,
    Panel,
    Init { server: Option<String> },
    Publish,
    Verify,
    Doctor,
    Status { addr: Option<String> },
    Serve,
    AccountList,
    AccountDisable { account_id: Option<String> },
    AccountEnable { account_id: Option<String> },
    InviteList,
    InviteCreate { hours: Option<u64> },
    InviteRevoke { invitation_id: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Operation {
    Dashboard,
    Mods,
    Panel,
    Init { server: String },
    Publish,
    Verify,
    Doctor,
    Status { addr: Option<String> },
    Serve,
    AccountList,
    AccountDisable { account_id: String },
    AccountEnable { account_id: String },
    InviteList,
    InviteCreate { hours: u64 },
    InviteRevoke { invitation_id: String },
}

enum ResolveOutcome {
    Operation(Operation),
    Cancelled,
    Eof,
}

enum Prompted {
    Value(String),
    Empty,
    Eof,
}

enum Confirmation {
    Confirmed,
    Cancelled,
    Eof,
}

pub fn run(dir: &Path) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    let mut execute = |operation: &Operation| {
        let (command, arguments) = operation_args(dir, operation);
        ops::run(command, arguments)
    };
    run_with_io(dir, &mut input, &mut output, &mut execute)
}

fn run_with_io<R, W, F>(dir: &Path, input: &mut R, output: &mut W, execute: &mut F) -> Result<()>
where
    R: BufRead,
    W: Write,
    F: FnMut(&Operation) -> Result<()>,
{
    print_menu(output, dir)?;

    loop {
        write!(output, "\n请选择操作 [0-15/?]：")?;
        output.flush()?;
        let Some(line) = read_line(input)? else {
            print_eof(output)?;
            return Ok(());
        };

        let action = match parse_input(&line) {
            Ok(Some(action)) => action,
            Ok(None) => continue,
            Err(error) => {
                writeln!(output, "输入无效：{error}")?;
                writeln!(output, "已返回主菜单。")?;
                continue;
            }
        };

        match action {
            MenuAction::Exit => {
                writeln!(output, "已退出管理菜单。")?;
                output.flush()?;
                return Ok(());
            }
            MenuAction::Help => {
                print_help(output)?;
                continue;
            }
            MenuAction::Operation(input_operation) => {
                let operation = match resolve_operation(input_operation, input, output)? {
                    ResolveOutcome::Operation(operation) => operation,
                    ResolveOutcome::Cancelled => {
                        writeln!(output, "未输入内容，已取消操作并返回主菜单。")?;
                        continue;
                    }
                    ResolveOutcome::Eof => {
                        print_eof(output)?;
                        return Ok(());
                    }
                };

                if let Some(prompt) = confirmation_prompt(dir, &operation) {
                    match prompt_confirmation(input, output, &prompt)? {
                        Confirmation::Confirmed => {}
                        Confirmation::Cancelled => {
                            writeln!(output, "已取消，返回主菜单。")?;
                            continue;
                        }
                        Confirmation::Eof => {
                            print_eof(output)?;
                            return Ok(());
                        }
                    }
                }

                match execute(&operation) {
                    Ok(()) => writeln!(output, "操作完成，已返回主菜单。")?,
                    Err(error) => {
                        writeln!(output, "操作失败：{error:#}")?;
                        writeln!(output, "已返回主菜单。")?;
                    }
                }
            }
        }
    }
}

fn read_line<R: BufRead>(input: &mut R) -> Result<Option<String>> {
    let mut line = String::new();
    match input.read_line(&mut line)? {
        0 => Ok(None),
        _ => Ok(Some(line)),
    }
}

fn prompt_value<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    prompt: &str,
) -> Result<Prompted> {
    write!(output, "{prompt}")?;
    output.flush()?;
    let Some(line) = read_line(input)? else {
        return Ok(Prompted::Eof);
    };
    let value = line.trim();
    if value.is_empty() {
        Ok(Prompted::Empty)
    } else {
        Ok(Prompted::Value(value.to_owned()))
    }
}

fn resolve_operation<R, W>(
    input_operation: OperationInput,
    input: &mut R,
    output: &mut W,
) -> Result<ResolveOutcome>
where
    R: BufRead,
    W: Write,
{
    let operation = match input_operation {
        OperationInput::Dashboard => Operation::Dashboard,
        OperationInput::Mods => Operation::Mods,
        OperationInput::Panel => Operation::Panel,
        OperationInput::Init {
            server: Some(server),
        } => Operation::Init { server },
        OperationInput::Init { server: None } => {
            match prompt_value(input, output, "请输入服务器地址（主机:端口）：")? {
                Prompted::Value(server) => Operation::Init { server },
                Prompted::Empty => return Ok(ResolveOutcome::Cancelled),
                Prompted::Eof => return Ok(ResolveOutcome::Eof),
            }
        }
        OperationInput::Publish => Operation::Publish,
        OperationInput::Verify => Operation::Verify,
        OperationInput::Doctor => Operation::Doctor,
        OperationInput::Status { addr } => Operation::Status { addr },
        OperationInput::Serve => Operation::Serve,
        OperationInput::AccountList => Operation::AccountList,
        OperationInput::AccountDisable {
            account_id: Some(account_id),
        } => Operation::AccountDisable { account_id },
        OperationInput::AccountDisable { account_id: None } => {
            match prompt_value(input, output, "请输入账户 ID：")? {
                Prompted::Value(account_id) => Operation::AccountDisable { account_id },
                Prompted::Empty => return Ok(ResolveOutcome::Cancelled),
                Prompted::Eof => return Ok(ResolveOutcome::Eof),
            }
        }
        OperationInput::AccountEnable {
            account_id: Some(account_id),
        } => Operation::AccountEnable { account_id },
        OperationInput::AccountEnable { account_id: None } => {
            match prompt_value(input, output, "请输入账户 ID：")? {
                Prompted::Value(account_id) => Operation::AccountEnable { account_id },
                Prompted::Empty => return Ok(ResolveOutcome::Cancelled),
                Prompted::Eof => return Ok(ResolveOutcome::Eof),
            }
        }
        OperationInput::InviteList => Operation::InviteList,
        OperationInput::InviteCreate { hours } => Operation::InviteCreate {
            hours: hours.unwrap_or(DEFAULT_INVITE_HOURS),
        },
        OperationInput::InviteRevoke {
            invitation_id: Some(invitation_id),
        } => Operation::InviteRevoke { invitation_id },
        OperationInput::InviteRevoke {
            invitation_id: None,
        } => match prompt_value(input, output, "请输入邀请 ID：")? {
            Prompted::Value(invitation_id) => Operation::InviteRevoke { invitation_id },
            Prompted::Empty => return Ok(ResolveOutcome::Cancelled),
            Prompted::Eof => return Ok(ResolveOutcome::Eof),
        },
    };
    Ok(ResolveOutcome::Operation(operation))
}

fn prompt_confirmation<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    prompt: &str,
) -> Result<Confirmation> {
    write!(output, "{prompt} [y/N] ")?;
    output.flush()?;
    let Some(line) = read_line(input)? else {
        return Ok(Confirmation::Eof);
    };
    if parse_confirmation(&line) {
        Ok(Confirmation::Confirmed)
    } else {
        Ok(Confirmation::Cancelled)
    }
}

fn parse_confirmation(input: &str) -> bool {
    matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn parse_input(line: &str) -> Result<Option<MenuAction>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Some(action) = parse_numbered_choice(trimmed) {
        return Ok(Some(action));
    }

    let parts = trimmed.split_whitespace().collect::<Vec<_>>();
    let command = parts[0].to_ascii_lowercase();
    let action = match command.as_str() {
        "dashboard" | "panel" => {
            ensure_no_args(&parts, &command)?;
            MenuAction::Operation(if command == "dashboard" {
                OperationInput::Dashboard
            } else {
                OperationInput::Panel
            })
        }
        "mods" if parts.as_slice() == ["mods", "list"] => {
            MenuAction::Operation(OperationInput::Mods)
        }
        "q" | "quit" | "exit" | "退出" => {
            ensure_no_args(&parts, &command)?;
            MenuAction::Exit
        }
        "?" | "h" | "help" | "菜单" | "帮助" => {
            ensure_no_args(&parts, &command)?;
            MenuAction::Help
        }
        "init" => MenuAction::Operation(OperationInput::Init {
            server: optional_single_arg(&parts, "init")?,
        }),
        "publish" => {
            ensure_no_args(&parts, "publish")?;
            MenuAction::Operation(OperationInput::Publish)
        }
        "verify" => {
            ensure_no_args(&parts, "verify")?;
            MenuAction::Operation(OperationInput::Verify)
        }
        "doctor" => {
            ensure_no_args(&parts, "doctor")?;
            MenuAction::Operation(OperationInput::Doctor)
        }
        "status" => parse_status(&parts)?,
        "serve" => {
            ensure_no_args(&parts, "serve")?;
            MenuAction::Operation(OperationInput::Serve)
        }
        "account" => parse_account(&parts)?,
        "invite" => parse_invite(&parts)?,
        other => bail!("未知命令 {other:?}，输入 ? 查看帮助"),
    };
    Ok(Some(action))
}

fn parse_numbered_choice(input: &str) -> Option<MenuAction> {
    let operation = |operation| Some(MenuAction::Operation(operation));
    match input {
        "0" => Some(MenuAction::Exit),
        "1" => operation(OperationInput::Init { server: None }),
        "2" => operation(OperationInput::Publish),
        "3" => operation(OperationInput::Verify),
        "4" => operation(OperationInput::Doctor),
        "5" => operation(OperationInput::Status { addr: None }),
        "6" => operation(OperationInput::Serve),
        "7" => operation(OperationInput::AccountList),
        "8" => operation(OperationInput::AccountDisable { account_id: None }),
        "9" => operation(OperationInput::AccountEnable { account_id: None }),
        "10" => operation(OperationInput::InviteCreate { hours: None }),
        "11" => operation(OperationInput::InviteList),
        "12" => operation(OperationInput::InviteRevoke {
            invitation_id: None,
        }),
        "13" => operation(OperationInput::Dashboard),
        "14" => operation(OperationInput::Mods),
        "15" => operation(OperationInput::Panel),
        "?" => Some(MenuAction::Help),
        _ => None,
    }
}

fn parse_status(parts: &[&str]) -> Result<MenuAction> {
    match &parts[1..] {
        [] => Ok(MenuAction::Operation(OperationInput::Status { addr: None })),
        ["--addr", addr] => Ok(MenuAction::Operation(OperationInput::Status {
            addr: Some((*addr).to_owned()),
        })),
        ["--addr"] => bail!("status --addr 需要 IP:端口"),
        _ => bail!("status 用法：status [--addr IP:端口]"),
    }
}

fn parse_account(parts: &[&str]) -> Result<MenuAction> {
    let Some(action) = parts.get(1).map(|value| value.to_ascii_lowercase()) else {
        bail!("account 需要 list、enable 或 disable");
    };
    let operation = match action.as_str() {
        "list" => {
            ensure_exact(parts, 2, "account list")?;
            OperationInput::AccountList
        }
        "disable" => OperationInput::AccountDisable {
            account_id: optional_id(parts, "account disable", "账户 ID")?,
        },
        "enable" => OperationInput::AccountEnable {
            account_id: optional_id(parts, "account enable", "账户 ID")?,
        },
        _ => bail!("account 需要 list、enable 或 disable"),
    };
    Ok(MenuAction::Operation(operation))
}

fn parse_invite(parts: &[&str]) -> Result<MenuAction> {
    let Some(action) = parts.get(1).map(|value| value.to_ascii_lowercase()) else {
        bail!("invite 需要 list、create 或 revoke");
    };
    let operation = match action.as_str() {
        "list" => {
            ensure_exact(parts, 2, "invite list")?;
            OperationInput::InviteList
        }
        "create" => OperationInput::InviteCreate {
            hours: parse_invite_hours(&parts[2..])?,
        },
        "revoke" => OperationInput::InviteRevoke {
            invitation_id: optional_id(parts, "invite revoke", "邀请 ID")?,
        },
        _ => bail!("invite 需要 list、create 或 revoke"),
    };
    Ok(MenuAction::Operation(operation))
}

fn parse_invite_hours(arguments: &[&str]) -> Result<Option<u64>> {
    let raw = match arguments {
        [] => return Ok(None),
        ["--hours"] => bail!("invite create --hours 需要整数小时数"),
        ["--hours", raw] | [raw] => *raw,
        _ => bail!("invite create 用法：invite create [小时数 | --hours 小时数]"),
    };
    let hours = raw
        .parse::<u64>()
        .map_err(|_| anyhow!("邀请小时数必须是整数：{raw:?}"))?;
    if !(MIN_INVITE_HOURS..=MAX_INVITE_HOURS).contains(&hours) {
        bail!("邀请小时数必须在 {MIN_INVITE_HOURS} 到 {MAX_INVITE_HOURS} 之间");
    }
    Ok(Some(hours))
}

fn optional_single_arg(parts: &[&str], command: &str) -> Result<Option<String>> {
    match &parts[1..] {
        [] => Ok(None),
        [value] => Ok(Some((*value).to_owned())),
        _ => bail!("{command} 仅接受一个参数"),
    }
}

fn optional_id(parts: &[&str], command: &str, label: &str) -> Result<Option<String>> {
    match &parts[2..] {
        [] => Ok(None),
        [value] => Ok(Some((*value).to_owned())),
        _ => bail!("{command} 仅接受一个{label}"),
    }
}

fn ensure_no_args(parts: &[&str], command: &str) -> Result<()> {
    ensure_exact(parts, 1, command)
}

fn ensure_exact(parts: &[&str], expected: usize, command: &str) -> Result<()> {
    if parts.len() != expected {
        bail!("{command} 不接受额外参数");
    }
    Ok(())
}

fn confirmation_prompt(dir: &Path, operation: &Operation) -> Option<String> {
    match operation {
        Operation::Init { .. } => Some(format!("将在 {} 初始化项目。确认继续？", dir.display())),
        Operation::Publish => Some(format!(
            "发布将写入或更新 {} 中的清单和托管文件。确认发布？",
            dir.join("public").display()
        )),
        Operation::AccountDisable { account_id } => Some(format!(
            "确认停用账户 {account_id}？停用后该账户将无法认证。"
        )),
        Operation::AccountEnable { account_id } => Some(format!("确认启用账户 {account_id}？")),
        Operation::InviteCreate { hours } => {
            Some(format!("确认创建有效期为 {hours} 小时的注册邀请？"))
        }
        Operation::InviteRevoke { invitation_id } => {
            Some(format!("确认撤销注册邀请 {invitation_id}？"))
        }
        Operation::Serve => {
            Some("确认在当前菜单中启动更新服务？服务运行期间菜单将暂停。".to_owned())
        }
        Operation::Panel => Some("确认启动仅本机可访问的 Web 面板？运行期间菜单会暂停。".into()),
        Operation::Dashboard
        | Operation::Mods
        | Operation::Verify
        | Operation::Doctor
        | Operation::Status { .. }
        | Operation::AccountList
        | Operation::InviteList => None,
    }
}

fn operation_args(dir: &Path, operation: &Operation) -> (&'static str, Vec<String>) {
    let dir = dir.to_string_lossy().into_owned();
    let dir_args = || vec!["--dir".to_owned(), dir.clone()];
    match operation {
        Operation::Init { server } => {
            let mut arguments = vec!["--server".to_owned(), server.clone()];
            arguments.extend(dir_args());
            ("init", arguments)
        }
        Operation::Publish => ("publish", dir_args()),
        Operation::Verify => ("verify", dir_args()),
        Operation::Dashboard => ("dashboard", dir_args()),
        Operation::Panel => ("panel", dir_args()),
        Operation::Mods => {
            let mut args = vec!["list".to_string()];
            args.extend(dir_args());
            ("mods", args)
        }
        Operation::Doctor => ("doctor", dir_args()),
        Operation::Status { addr: Some(addr) } => {
            ("status", vec!["--addr".to_owned(), addr.clone()])
        }
        Operation::Status { addr: None } => ("status", dir_args()),
        Operation::Serve => ("serve", dir_args()),
        Operation::AccountList => {
            let mut arguments = vec!["list".to_owned()];
            arguments.extend(dir_args());
            ("account", arguments)
        }
        Operation::AccountDisable { account_id } => {
            let mut arguments = vec!["disable".to_owned(), account_id.clone()];
            arguments.extend(dir_args());
            ("account", arguments)
        }
        Operation::AccountEnable { account_id } => {
            let mut arguments = vec!["enable".to_owned(), account_id.clone()];
            arguments.extend(dir_args());
            ("account", arguments)
        }
        Operation::InviteList => {
            let mut arguments = vec!["list".to_owned()];
            arguments.extend(dir_args());
            ("invite", arguments)
        }
        Operation::InviteCreate { hours } => {
            let mut arguments = vec!["create".to_owned(), "--hours".to_owned(), hours.to_string()];
            arguments.extend(dir_args());
            ("invite", arguments)
        }
        Operation::InviteRevoke { invitation_id } => {
            let mut arguments = vec!["revoke".to_owned(), invitation_id.clone()];
            arguments.extend(dir_args());
            ("invite", arguments)
        }
    }
}

fn print_menu(output: &mut impl Write, dir: &Path) -> Result<()> {
    writeln!(output, "Moss 服务端项目管理菜单")?;
    writeln!(output, "项目目录：{}", dir.display())?;
    writeln!(output)?;
    writeln!(output, "发布与维护：")?;
    writeln!(output, "  1) 初始化项目 (init)")?;
    writeln!(output, "  2) 发布更新 (publish)")?;
    writeln!(output, "  3) 验证发布清单 (verify)")?;
    writeln!(output, "  4) 运行诊断 (doctor)")?;
    writeln!(output, "  5) 检查更新服务状态 (status)")?;
    writeln!(output, "  6) 启动更新服务 (serve)")?;
    writeln!(output)?;
    writeln!(output, "账户与邀请：")?;
    writeln!(output, "  7) 列出账户 (account list)")?;
    writeln!(output, "  8) 停用账户 (account disable <账户ID>)")?;
    writeln!(output, "  9) 启用账户 (account enable <账户ID>)")?;
    writeln!(output, " 10) 创建注册邀请 (invite create [小时]，默认 24)")?;
    writeln!(output, " 11) 列出注册邀请 (invite list)")?;
    writeln!(output, " 12) 撤销注册邀请 (invite revoke <邀请ID>)")?;
    writeln!(output, " 13) 查看运行概览与公告 (dashboard)")?;
    writeln!(output, " 14) 查看服务端模组和历史版本 (mods list)")?;
    writeln!(output, " 15) 启动本机 Web 管理面板 (panel)")?;
    writeln!(output)?;
    writeln!(output, "  0) 退出")?;
    writeln!(output, "  ?) 查看帮助")?;
    writeln!(output)?;
    writeln!(
        output,
        "可直接输入命令，例如 init mc.example.com:35383、status --addr 127.0.0.1:35384、invite create 48。"
    )?;
    Ok(())
}

fn print_help(output: &mut impl Write) -> Result<()> {
    writeln!(output)?;
    writeln!(output, "菜单输入说明：")?;
    writeln!(output, "- 输入编号执行对应操作，或输入菜单中括号内的命令。")?;
    writeln!(
        output,
        "- init 未带服务器地址、账户操作未带 ID、撤销邀请未带 ID 时会继续提示输入。"
    )?;
    writeln!(
        output,
        "- init、publish、账户启停、邀请创建/撤销和启动服务前必须输入 y 或 yes 确认，其他输入会取消并返回菜单。"
    )?;
    writeln!(
        output,
        "- 操作失败或输入无效时会显示原因并返回菜单。输入 0、q、quit、exit 或 退出 可退出。"
    )?;
    writeln!(
        output,
        "- 标准输入结束（EOF）时会安全退出，不执行后续操作。"
    )?;
    Ok(())
}

fn print_eof(output: &mut impl Write) -> Result<()> {
    writeln!(output, "\n输入已结束（EOF），安全退出管理菜单。")?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Confirmation, MenuAction, Operation, OperationInput, ResolveOutcome, confirmation_prompt,
        operation_args, parse_confirmation, parse_input, resolve_operation, run_with_io,
    };
    use anyhow::{Result, anyhow};
    use std::io::Cursor;
    use std::path::Path;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_numbered_menu_choices() {
        assert_eq!(
            parse_input("1").unwrap(),
            Some(MenuAction::Operation(OperationInput::Init { server: None }))
        );
        assert_eq!(
            parse_input(" 2 ").unwrap(),
            Some(MenuAction::Operation(OperationInput::Publish))
        );
        assert_eq!(
            parse_input("10").unwrap(),
            Some(MenuAction::Operation(OperationInput::InviteCreate {
                hours: None
            }))
        );
        assert_eq!(parse_input("0").unwrap(), Some(MenuAction::Exit));
        assert_eq!(parse_input("?").unwrap(), Some(MenuAction::Help));
        assert_eq!(parse_input("   ").unwrap(), None);
    }

    #[test]
    fn parses_text_commands_and_arguments() {
        assert_eq!(
            parse_input("init mc.example.com:35383").unwrap(),
            Some(MenuAction::Operation(OperationInput::Init {
                server: Some("mc.example.com:35383".to_owned())
            }))
        );
        assert_eq!(
            parse_input("status --addr 127.0.0.1:35384").unwrap(),
            Some(MenuAction::Operation(OperationInput::Status {
                addr: Some("127.0.0.1:35384".to_owned())
            }))
        );
        assert_eq!(
            parse_input("ACCOUNT LIST").unwrap(),
            Some(MenuAction::Operation(OperationInput::AccountList))
        );
        assert_eq!(
            parse_input("account disable acct-123").unwrap(),
            Some(MenuAction::Operation(OperationInput::AccountDisable {
                account_id: Some("acct-123".to_owned())
            }))
        );
        assert_eq!(
            parse_input("invite create 48").unwrap(),
            Some(MenuAction::Operation(OperationInput::InviteCreate {
                hours: Some(48)
            }))
        );
        assert_eq!(
            parse_input("invite create --hours 72").unwrap(),
            Some(MenuAction::Operation(OperationInput::InviteCreate {
                hours: Some(72)
            }))
        );
        assert_eq!(
            parse_input("invite revoke inv-1").unwrap(),
            Some(MenuAction::Operation(OperationInput::InviteRevoke {
                invitation_id: Some("inv-1".to_owned())
            }))
        );
        assert_eq!(parse_input("退出").unwrap(), Some(MenuAction::Exit));
        assert_eq!(parse_input("帮助").unwrap(), Some(MenuAction::Help));
    }

    #[test]
    fn rejects_invalid_commands_and_invite_hours() {
        for input in [
            "2 extra",
            "reboot",
            "account",
            "account overload",
            "account disable a b",
            "invite",
            "invite create abc",
            "invite create 0",
            "invite create 8761",
            "invite create --hours",
            "status --addr",
            "status --addr 127.0.0.1:35384 extra",
            "init a b",
            "quit now",
        ] {
            assert!(parse_input(input).is_err(), "input should fail: {input}");
        }
    }

    #[test]
    fn requires_explicit_confirmation() {
        for input in ["y", "Y", "yes", " YES \n"] {
            assert!(parse_confirmation(input), "input should confirm: {input:?}");
        }
        for input in ["", "n", "no", "yep", "确认", "1"] {
            assert!(
                !parse_confirmation(input),
                "input should not confirm: {input:?}"
            );
        }
    }

    #[test]
    fn maps_actions_to_existing_ops_commands() {
        let dir = Path::new("realm");
        let cases = [
            (
                Operation::Init {
                    server: "mc.example.com:35383".to_owned(),
                },
                "init",
                strings(&["--server", "mc.example.com:35383", "--dir", "realm"]),
            ),
            (Operation::Publish, "publish", strings(&["--dir", "realm"])),
            (Operation::Verify, "verify", strings(&["--dir", "realm"])),
            (Operation::Doctor, "doctor", strings(&["--dir", "realm"])),
            (
                Operation::Status { addr: None },
                "status",
                strings(&["--dir", "realm"]),
            ),
            (
                Operation::Status {
                    addr: Some("127.0.0.1:35384".to_owned()),
                },
                "status",
                strings(&["--addr", "127.0.0.1:35384"]),
            ),
            (Operation::Serve, "serve", strings(&["--dir", "realm"])),
            (
                Operation::AccountList,
                "account",
                strings(&["list", "--dir", "realm"]),
            ),
            (
                Operation::AccountDisable {
                    account_id: "acct-1".to_owned(),
                },
                "account",
                strings(&["disable", "acct-1", "--dir", "realm"]),
            ),
            (
                Operation::AccountEnable {
                    account_id: "acct-2".to_owned(),
                },
                "account",
                strings(&["enable", "acct-2", "--dir", "realm"]),
            ),
            (
                Operation::InviteList,
                "invite",
                strings(&["list", "--dir", "realm"]),
            ),
            (
                Operation::InviteCreate { hours: 48 },
                "invite",
                strings(&["create", "--hours", "48", "--dir", "realm"]),
            ),
            (
                Operation::InviteRevoke {
                    invitation_id: "inv-1".to_owned(),
                },
                "invite",
                strings(&["revoke", "inv-1", "--dir", "realm"]),
            ),
        ];

        for (operation, expected_command, expected_args) in cases {
            let (command, arguments) = operation_args(dir, &operation);
            assert_eq!(command, expected_command, "{operation:?}");
            assert_eq!(arguments, expected_args, "{operation:?}");
        }
    }

    #[test]
    fn sensitive_actions_have_confirmation_prompts() {
        let dir = Path::new("realm");
        for operation in [
            Operation::Init {
                server: "mc.example.com".to_owned(),
            },
            Operation::Publish,
            Operation::Serve,
            Operation::AccountDisable {
                account_id: "acct-1".to_owned(),
            },
            Operation::AccountEnable {
                account_id: "acct-1".to_owned(),
            },
            Operation::InviteCreate { hours: 24 },
            Operation::InviteRevoke {
                invitation_id: "inv-1".to_owned(),
            },
        ] {
            assert!(
                confirmation_prompt(dir, &operation).is_some(),
                "{operation:?}"
            );
        }
        for operation in [
            Operation::Verify,
            Operation::Doctor,
            Operation::Status { addr: None },
            Operation::AccountList,
            Operation::InviteList,
        ] {
            assert!(
                confirmation_prompt(dir, &operation).is_none(),
                "{operation:?}"
            );
        }
    }

    #[test]
    fn resolves_missing_required_values_or_cancels_on_empty_input() {
        let mut input = Cursor::new(b"mc.example.com:35383\n".to_vec());
        let mut output = Vec::new();
        let outcome = resolve_operation(
            OperationInput::Init { server: None },
            &mut input,
            &mut output,
        )
        .unwrap();
        assert!(matches!(
            outcome,
            ResolveOutcome::Operation(Operation::Init { ref server })
                if server == "mc.example.com:35383"
        ));

        let mut input = Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();
        let outcome = resolve_operation(
            OperationInput::AccountDisable { account_id: None },
            &mut input,
            &mut output,
        )
        .unwrap();
        assert!(matches!(outcome, ResolveOutcome::Cancelled));
    }

    #[test]
    fn eof_exits_safely_without_running_actions() {
        let mut input = Cursor::new(Vec::new());
        let mut output = Vec::new();
        let mut executed = Vec::new();
        let mut execute = |operation: &Operation| -> Result<()> {
            executed.push(operation.clone());
            Ok(())
        };

        run_with_io(Path::new("realm"), &mut input, &mut output, &mut execute).unwrap();

        assert!(executed.is_empty());
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Moss 服务端项目管理菜单"));
        assert!(text.contains("EOF"));
        assert!(text.contains("安全退出"));
    }

    #[test]
    fn confirmations_gate_sensitive_actions() {
        let mut input = Cursor::new(b"8\nacct-1\nn\n8\nacct-2\nyes\n3\n0\n".to_vec());
        let mut output = Vec::new();
        let mut executed = Vec::new();
        let mut execute = |operation: &Operation| -> Result<()> {
            executed.push(operation.clone());
            Ok(())
        };

        run_with_io(Path::new("realm"), &mut input, &mut output, &mut execute).unwrap();

        assert_eq!(
            executed,
            vec![
                Operation::AccountDisable {
                    account_id: "acct-2".to_owned()
                },
                Operation::Verify,
            ]
        );
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("已取消，返回主菜单"));
        assert!(text.contains("操作完成，已返回主菜单"));
    }

    #[test]
    fn operation_errors_and_invalid_input_return_to_menu() {
        let mut input = Cursor::new(b"not-a-command\n3\n4\n0\n".to_vec());
        let mut output = Vec::new();
        let mut executed = Vec::new();
        let mut execute = |operation: &Operation| -> Result<()> {
            executed.push(operation.clone());
            if *operation == Operation::Verify {
                Err(anyhow!("verify failed"))
            } else {
                Ok(())
            }
        };

        run_with_io(Path::new("realm"), &mut input, &mut output, &mut execute).unwrap();

        assert_eq!(executed, vec![Operation::Verify, Operation::Doctor]);
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("输入无效"));
        assert!(text.contains("操作失败：verify failed"));
        assert!(text.contains("已返回主菜单"));
    }

    #[test]
    fn eof_at_confirmation_exits_safely() {
        let mut input = Cursor::new(b"1\nmc.example.com:35383\n".to_vec());
        let mut output = Vec::new();
        let mut executed = Vec::new();
        let mut execute = |operation: &Operation| -> Result<()> {
            executed.push(operation.clone());
            Ok(())
        };

        run_with_io(Path::new("realm"), &mut input, &mut output, &mut execute).unwrap();

        assert!(executed.is_empty());
        assert!(String::from_utf8(output).unwrap().contains("EOF"));
    }

    #[test]
    fn confirmation_outcome_distinguishes_eof_from_cancel() {
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        let outcome = super::prompt_confirmation(&mut input, &mut output, "确认？").unwrap();
        assert!(matches!(outcome, Confirmation::Cancelled));

        let mut input = Cursor::new(b"yes\n".to_vec());
        let mut output = Vec::new();
        let outcome = super::prompt_confirmation(&mut input, &mut output, "确认？").unwrap();
        assert!(matches!(outcome, Confirmation::Confirmed));

        let mut input = Cursor::new(Vec::new());
        let mut output = Vec::new();
        let outcome = super::prompt_confirmation(&mut input, &mut output, "确认？").unwrap();
        assert!(matches!(outcome, Confirmation::Eof));
    }
}
