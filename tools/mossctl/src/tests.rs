use crate::policy::{Action, Command, Config};
use serde_json::{Value, json};

fn sample() -> Value {
    let mut data: Value = serde_json::from_str(include_str!("../deploy/example.json")).unwrap();
    data["instances"].as_array_mut().unwrap().push(json!({
        "id":"creative","root":"/srv/creative","game_unit":"creative.service","game_port":25566,"update_unit":"creative-files.service","update_port":35385
    }));
    data["agents"] =
        json!([{"id":"ci-agent","uid":1234,"instances":["survival"],"expires_at":200}]);
    data
}

fn parse(v: Value) -> Config {
    Config::parse(&serde_json::to_vec(&v).unwrap()).unwrap()
}

#[test]
fn example_has_no_agent_by_default() {
    let c = Config::parse(include_bytes!("../deploy/example.json")).unwrap();
    assert!(c.authenticate(1234, 100).is_none());
    assert_eq!(c.authenticate(0, 100).unwrap().actor(), "owner");
}

#[test]
fn validation_fails_closed() {
    for (path, bad) in [
        ("/schema", json!(2)),
        ("/agents/0/uid", json!(0)),
        ("/agents/0/id", json!("owner")),
        ("/agents/0/instances", json!(["survival", "survival"])),
        ("/agents/0/instances/0", json!("missing")),
        ("/instances/1/game_port", json!(25565)),
        ("/instances/0/update_port", json!(22)),
        ("/instances/1/id", json!("survival")),
        ("/instances/0/root", json!("/tmp/../etc")),
        ("/instances/0/game_unit", json!("--system.service")),
        ("/instances/0/update_unit", json!("a.service;id")),
    ] {
        let mut v = sample();
        *v.pointer_mut(path).unwrap() = bad;
        assert!(
            Config::parse(&serde_json::to_vec(&v).unwrap()).is_err(),
            "{path}"
        );
    }
    let mut v = sample();
    v["agents"][0]["admin"] = json!(true);
    assert!(Config::parse(&serde_json::to_vec(&v).unwrap()).is_err());
}

#[test]
fn expiry_and_revocation_are_checked_per_request() {
    let cfg = parse(sample());
    assert!(cfg.authenticate(1234, 199).is_some());
    assert!(cfg.authenticate(1234, 200).is_none());
    assert!(cfg.authenticate(555, 199).is_none());
    let mut next = sample();
    next["agents"] = json!([]);
    assert!(parse(next).authenticate(1234, 199).is_none());
}

#[test]
fn list_and_implicit_instance_have_the_same_scope() {
    let cfg = parse(sample());
    let s = cfg.authenticate(1234, 1).unwrap();
    let Action::Reply(data) = s.authorize(Command::List, None).unwrap() else {
        panic!()
    };
    assert_eq!(data, json!({"instances":["survival"]}));
    for cmd in [
        Command::Select("creative"),
        Command::Status(None),
        Command::Status(Some("creative")),
        Command::Logs(Some("survival"), 1),
    ] {
        assert!(matches!(
            s.authorize(cmd, Some("creative")),
            Err("access_denied")
        ));
    }
    let Action::Select(i) = s.authorize(Command::Select("survival"), None).unwrap() else {
        panic!()
    };
    assert_eq!(i.id, "survival");
    let Action::Status(i) = s
        .authorize(Command::Status(None), Some("survival"))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(i.game_unit, "minecraft-survival.service");
    assert!(matches!(
        s.authorize(Command::Status(None), None),
        Err("instance_required")
    ));
    let owner = cfg.authenticate(0, 1).unwrap();
    let Action::Logs(i, n) = owner
        .authorize(Command::Logs(Some("creative"), 42), None)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((&*i.id, n), ("creative", 42));
}

#[test]
fn help_respects_grants_and_log_limit() {
    let mut config = sample();
    for allow in [false, true] {
        config["agents"][0]["logs"] = json!(allow);
        let cfg = parse(config.clone());
        let s = cfg.authenticate(1234, 1).unwrap();
        assert_eq!(
            s.authorize(Command::Help(Some("logs")), None).is_ok(),
            allow
        );
        let cmd = Command::parse("logs survival --last 100").unwrap();
        assert_eq!(cmd.name(), "logs");
        assert_eq!(s.authorize(cmd, None).is_ok(), allow);
    }
}

#[test]
fn no_shell_admin_or_write_commands() {
    for s in [
        "",
        "status test;id",
        "logs | cat",
        "logs a --last 0",
        "logs --last 101",
        "logs --last -1",
        "status ../etc",
        "status a\nstatus b",
        "status \0",
        "init",
        "configure",
        "agents grant test survival 60",
        "agents list",
        "agents revoke test",
        "worker",
        "ssh",
        "bash",
        "restart survival",
        "approve #42",
        "instance list --all",
        "status a b",
        "use --root",
        "logs $HOME",
    ] {
        assert!(Command::parse(s).is_none(), "{s:?}");
    }
    assert!(Command::parse(&"a".repeat(2048)).is_none());
    assert_eq!(
        Command::parse("logs --last 3"),
        Some(Command::Logs(None, 3))
    );
}

#[test]
fn logs_are_bounded_and_never_include_messages() {
    let events = crate::observe::events(
        b"ignored\n[foo/INFO] Alex joined the game\n[foo/WARN] Can't keep up! private-data\n",
        2,
    );
    assert_eq!(
        events,
        json!([{"level":"info","kind":"join"},{"level":"warn","kind":"tick_lag"}])
    );
}
