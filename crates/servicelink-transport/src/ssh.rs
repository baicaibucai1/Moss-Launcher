//! Closed OpenSSH command line. The caller never supplies paths, options or commands.
use crate::{Config, Error};
#[cfg(any(target_os = "linux", windows, test))]
use base64::{Engine, engine::general_purpose::STANDARD};
use std::process::{Command, Stdio};

#[cfg(not(windows))]
const SSH: &str = "/usr/bin/ssh";
#[cfg(windows)]
const SSH: &str = r"C:\Windows\System32\OpenSSH\ssh.exe";
#[cfg(not(windows))]
const LOGIN: &str = "/run/moss-link/login";
#[cfg(windows)]
const LOGIN: &str = "C:/ProgramData/Moss/ServiceLink/login";
#[cfg(not(windows))]
const HOSTS: &str = "/run/moss-link/known_hosts";
#[cfg(windows)]
const HOSTS: &str = "C:/ProgramData/Moss/ServiceLink/known_hosts";

const OPTIONS: &[&str] = &[
    "BatchMode=yes",
    "NumberOfPasswordPrompts=0",
    "PasswordAuthentication=no",
    "KbdInteractiveAuthentication=no",
    "HostbasedAuthentication=no",
    "PubkeyAuthentication=yes",
    "PreferredAuthentications=publickey",
    "PubkeyAcceptedAlgorithms=ssh-ed25519",
    "IdentitiesOnly=yes",
    "IdentityFile=none",
    "IdentityAgent=none",
    "CertificateFile=none",
    "StrictHostKeyChecking=yes",
    "HostKeyAlias=moss-servicelink",
    "HostKeyAlgorithms=ssh-ed25519",
    "GlobalKnownHostsFile=none",
    "UpdateHostKeys=no",
    "VerifyHostKeyDNS=no",
    "CheckHostIP=no",
    "CanonicalizeHostname=no",
    "ProxyCommand=none",
    "ProxyJump=none",
    "ClearAllForwardings=yes",
    "ForwardAgent=no",
    "ForwardX11=no",
    "Tunnel=no",
    "ControlMaster=no",
    "ControlPath=none",
    "ControlPersist=no",
    "RequestTTY=no",
    "PermitLocalCommand=no",
    "EscapeChar=none",
    "ConnectionAttempts=1",
    "ConnectTimeout=8",
    "ServerAliveInterval=5",
    "ServerAliveCountMax=2",
    "LogLevel=QUIET",
];

pub(super) fn hide(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn command(c: &Config) -> Command {
    configured(c, HOSTS, LOGIN, &c.address.to_string())
}

fn configured(c: &Config, hosts: &str, login: &str, destination: &str) -> Command {
    let mut cmd = Command::new(SSH);
    hide(&mut cmd);
    cmd.env_clear()
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("LC_ALL", "C");
    #[cfg(windows)]
    cmd.env("SystemRoot", r"C:\Windows")
        .env("ProgramData", r"C:\ProgramData")
        .current_dir(r"C:\Windows\System32");
    #[cfg(target_os = "linux")]
    cmd.current_dir("/");
    cmd.args(["-4", "-T", "-F", "none"]);
    for option in OPTIONS {
        cmd.args(["-o", option]);
    }
    cmd.arg("-o")
        .arg(format!("UserKnownHostsFile={hosts}"))
        .args(["-i", login, "-p"])
        .arg(c.port.to_string())
        .args(["-l", &c.enrollment.login])
        .arg(destination)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

#[cfg(any(target_os = "linux", windows, test))]
pub(super) fn known_hosts(c: &Config) -> String {
    format!(
        "moss-servicelink ssh-ed25519 {}\n",
        STANDARD.encode(c.enrollment.host_key)
    )
}

// The Linux harness installs this profile after unsharing mount, net and PID.
// A production profile requires separate secure provisioning and approval.
#[cfg(target_os = "linux")]
pub(super) fn provisioned(c: &Config) -> Result<(), Error> {
    use rustix::process::{geteuid, getuid};
    use std::{fs, os::unix::fs::MetadataExt};
    let unavailable = Error::Unavailable;
    let uid = getuid().as_raw();
    if !(1000..=59999).contains(&uid) || getuid() != geteuid() || !c.address.is_loopback() {
        return Err(unavailable);
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(|_| unavailable)?;
    for dir in [
        "/run", "/etc", "/tmp", "/var/lib", "/var/log", "/home", "/root",
    ] {
        if !mounts
            .lines()
            .any(|line| line.split_whitespace().nth(4) == Some(dir) && line.contains(" - tmpfs "))
        {
            return Err(unavailable);
        }
    }
    for dir in ["/", "/usr", "/usr/bin", "/run", "/run/moss-link"] {
        let m = fs::symlink_metadata(dir).map_err(|_| unavailable)?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(unavailable);
        }
    }
    // Bind the profile to the client UID and the three namespaces in which
    // the privileged test wrapper provisioned it.
    let mut isolation = format!("{uid}\n");
    for ns in ["mnt", "pid", "net"] {
        let id = fs::read_link(format!("/proc/self/ns/{ns}")).map_err(|_| unavailable)?;
        isolation.push_str(id.to_str().ok_or(unavailable)?);
        isolation.push('\n');
    }
    // These files live under a root-owned, non-writable directory. Match the
    // exact bytes, excluding any extra host/CA, wildcard, alias or comment.
    for (path, expected) in [
        ("/run/moss-link/isolation", isolation),
        (HOSTS, known_hosts(c)),
        (
            "/run/moss-link/account",
            format!("{} {}\n", c.enrollment.login, c.enrollment.uid),
        ),
    ] {
        let m = fs::symlink_metadata(path).map_err(|_| unavailable)?;
        if !m.is_file()
            || m.uid() != 0
            || m.mode() & 0o022 != 0
            || m.nlink() != 1
            || m.len() != expected.len() as u64
            || fs::read(path).map_err(|_| unavailable)? != expected.as_bytes()
        {
            return Err(Error::Binding);
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn profile(c: &Config) -> Result<(), Error> {
    use std::{fs, os::unix::fs::MetadataExt};
    provisioned(c)?;
    let unavailable = Error::Unavailable;
    let uid = rustix::process::getuid().as_raw();
    let ssh = fs::symlink_metadata(SSH).map_err(|_| unavailable)?;
    if !ssh.is_file() || ssh.uid() != 0 || ssh.mode() & 0o6022 != 0 || ssh.mode() & 0o001 == 0 {
        return Err(unavailable);
    }
    let key = fs::symlink_metadata(LOGIN).map_err(|_| unavailable)?;
    if !key.is_file()
        || key.uid() != uid
        || key.nlink() != 1
        || key.mode() & 0o7777 != 0o400
        || key.len() == 0
        || ["/run/moss-link/login-cert.pub", "/run/moss-link/login.pub"].iter().any(|path|
            !matches!(fs::symlink_metadata(path), Err(e) if e.kind()==std::io::ErrorKind::NotFound))
    {
        return Err(unavailable);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn profile(_: &Config) -> Result<(), Error> {
    // Never substitute a user's home or a PATH lookup. No approved Windows
    // generic account provider exists. Windows test stations use a separate entry.
    Err(Error::Unavailable)
}

pub(super) fn prepare(c: &Config) -> Result<Command, Error> {
    profile(c)?;
    Ok(command(c))
}

#[cfg(windows)]
pub(super) fn station(c: &Config, dns: &str) -> Result<Command, Error> {
    let root = dirs::data_local_dir()
        .ok_or(Error::Unavailable)?
        .join("MossLinkStation");
    let dir = root.to_str().ok_or(Error::Unavailable)?.replace('\\', "/");
    if dir.contains(['%', '"', '$', '\n', '\r']) {
        return Err(Error::Binding);
    }
    let hosts = format!("\"{dir}/known_hosts\"");
    if std::fs::read(root.join("known_hosts")).map_err(|_| Error::Binding)?
        != known_hosts(c).as_bytes()
    {
        return Err(Error::Binding);
    }
    Ok(configured(c, &hosts, &format!("{dir}/login"), dns))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pinned_arguments_and_no_command_or_personal_configuration() {
        let c = crate::tests::config();
        let cmd = command(&c);
        assert_eq!(cmd.get_program(), SSH);
        assert!(std::path::Path::new(SSH).is_absolute());
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(&args[..4], ["-4", "-T", "-F", "none"]);
        assert_eq!(
            &args[args.len() - 7..],
            ["-i", LOGIN, "-p", "34567", "-l", "moss-read-1", "127.0.0.1"]
        );
        for option in [
            "StrictHostKeyChecking=yes",
            "VerifyHostKeyDNS=no",
            "GlobalKnownHostsFile=none",
            "IdentityAgent=none",
            "IdentitiesOnly=yes",
            "IdentityFile=none",
            "ProxyCommand=none",
            "ProxyJump=none",
            "ControlPath=none",
            "ForwardAgent=no",
            "ForwardX11=no",
            "ClearAllForwardings=yes",
            "BatchMode=yes",
            "RequestTTY=no",
            "PermitLocalCommand=no",
            "UpdateHostKeys=no",
            "HostKeyAlgorithms=ssh-ed25519",
            "LogLevel=QUIET",
        ] {
            assert!(args.windows(2).any(|pair| pair == ["-o", option]));
        }
        assert!(args.contains(&format!("UserKnownHostsFile={HOSTS}").as_str()));
        assert_eq!(known_hosts(&c).lines().count(), 1);
        assert!(cmd.get_envs().all(|(key, _)| matches!(
            key.to_str(),
            Some("SSH_ASKPASS_REQUIRE" | "LC_ALL" | "SystemRoot" | "ProgramData")
        )));
    }
}
