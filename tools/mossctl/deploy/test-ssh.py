#!/usr/bin/env python3
"""Opt-in integration test for a Linux test host with two registered instances.
Creates one short-lived, locked system account and ephemeral OpenSSH keys.
The real SSH daemon and its authorized keys are never modified.
"""
import json
import os
from pathlib import Path
import secrets
import select
import socket
import subprocess as sp
import sys
import tempfile
import time
from contextlib import contextmanager

CTL = "/usr/local/bin/mossctl"


def run(*args, data=None):
    # Keep command parameters, key material and potentially private output out of errors.
    p = sp.run(args, input=data, capture_output=True, timeout=15)
    if p.returncode:
        raise RuntimeError(f"{Path(args[0]).name} failed ({p.returncode})")
    return p.stdout


def admin(*args):
    return json.loads(run(CTL, "agents", *args))


def account_exists(user):
    return sp.run(["id", "-u", user], capture_output=True).returncode == 0


@contextmanager
def account():
    user = "moss-qa-" + secrets.token_hex(5)
    original = admin("list")["agents"]
    assert not account_exists(user) and not any(a["id"] == user for a in original)
    run("useradd", "--system", "--no-create-home", "--home-dir", "/nonexistent",
        "--shell", "/bin/sh", "-g", "moss-control", user)
    try:
        yield user
    finally:
        if any(a["id"] == user for a in admin("list")["agents"]):
            admin("revoke", user)
        for _ in range(10):
            if sp.run(["userdel", user], capture_output=True).returncode == 0:
                break
            time.sleep(0.3)
        if account_exists(user) or original != admin("list")["agents"]:
            raise RuntimeError("check temporary account cleanup and policy")
        print("PASS temporary account removed, original grants preserved", flush=True)


def setup(directory, user):
    # The SSH daemon may read only the public key as the temporary user.
    directory.chmod(0o711)
    for name in ["host", "client"]:
        run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(directory/name))
    auth = directory/user
    auth.write_text('restrict,from="127.0.0.1" ' + (directory/"client.pub").read_text())
    auth.chmod(0o644)
    (directory/"known").write_text("moss-loopback " + (directory/"host.pub").read_text())
    example = Path(__file__).with_name("agent-sshd.conf.example").read_text()
    config = directory/"sshd_config"
    config.write_text(f"""HostKey {directory}/host
AllowUsers {user}
ListenAddress 127.0.0.1
UsePAM yes
PermitRootLogin no
PermitUserEnvironment no
LoginGraceTime 10
""" + example.replace("/etc/moss-agent-keys/", str(directory) + "/"))
    run("/usr/sbin/sshd", "-t", "-f", str(config))
    effective = run("/usr/sbin/sshd", "-T", "-f", str(config), "-C",
                    f"user={user},host=localhost,addr=127.0.0.1").decode().splitlines()
    for line in ("disableforwarding yes", "permittty no", "permituserrc no",
                 "permittunnel no", "forcecommand /usr/local/bin/mossctl agent",
                 "authenticationmethods publickey"):
        if line not in effective:
            raise RuntimeError("unexpected sshd restrictions")


@contextmanager
def ssh(directory, user, command):
    # Feed one loopback connection to inetd-mode sshd. No persistent test listener.
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(8)
        args = ["ssh", "-T", "-F", "none", "-o", "BatchMode=yes", "-o",
                "IdentitiesOnly=yes", "-o", "IdentityAgent=none", "-o",
                "StrictHostKeyChecking=yes", "-o", "HostKeyAlias=moss-loopback",
                "-o", "GlobalKnownHostsFile=none", "-o", f"UserKnownHostsFile={directory}/known",
                "-o", "ConnectTimeout=8", "-p", str(listener.getsockname()[1]),
                "-i", str(directory/"client"), "-l", user, "127.0.0.1", command]
        client = sp.Popen(args, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.DEVNULL)
        server = None
        try:
            with listener.accept()[0] as conn:
                listener.close()
                server = sp.Popen(["/usr/sbin/sshd", "-i", "-e", "-f",
                                   str(directory/"sshd_config")],
                                  stdin=conn, stdout=conn, stderr=sp.DEVNULL)
            yield client
        finally:
            if not client.stdin.closed:
                client.stdin.close()
            for p in [client, server]:
                if p is not None:
                    try:
                        p.wait(timeout=6)
                    except sp.TimeoutExpired:
                        p.terminate()
                        p.wait(timeout=4)
            client.stdout.close()


def exchange(client, command=None, error=None):
    if command:
        client.stdin.write(command.encode() + b"\n")
        client.stdin.flush()
    if not select.select([client.stdout], [], [], 18)[0]:
        raise RuntimeError("SSH response timeout")
    line = client.stdout.readline(65537)
    if not line:
        raise RuntimeError("SSH closed before response")
    reply = json.loads(line)
    if error:
        assert not reply["ok"] and reply["error"]["code"] == error
    else:
        assert reply["ok"]
        return reply["data"]


def test(directory, user, allowed, forbidden):
    setup(directory, user)
    with ssh(directory, user, "permissions") as c:
        exchange(c, error="access_denied")
    admin("grant", user, allowed, "120")
    spoof = run("runuser", "-u", user, "--", "python3", "-c", """
import socket
with socket.socket(socket.AF_UNIX) as s:
    s.connect('/run/moss-control.sock')
    s.sendall(b'{"line":"permissions","uid":0}\\n')
    print(s.makefile("r").readline())
""")
    assert json.loads(spoof)["error"]["code"] == "invalid_request"
    with ssh(directory, user, "permissions") as c:
        data = exchange(c)
        assert data["actor"] == user and data["instances"] == [allowed] and not data["logs"]
    print("PASS SSH forced command, peer UID check, unregistered denial and scoped login", flush=True)
    with ssh(directory, user, "jsonl") as c:
        assert exchange(c, "instance list")["instances"] == [allowed]
        assert exchange(c, "use " + allowed)["selected"] == allowed
        assert exchange(c, "status")["instance"] == allowed
        assert exchange(c, "capabilities")["write"] is False
        exchange(c, "status " + forbidden, "access_denied")
        exchange(c, "logs --last 1", "access_denied")
        exchange(c, "agents list", "command_not_allowed")
        exchange(c, "auth status", "command_not_allowed")
        exchange(c, "auth live list 65001", "command_not_allowed")
        exchange(c, "auth live approve 65001 req digest monitor.read 60", "command_not_allowed")
        exchange(c, "auth requests approve test", "command_not_allowed")
        exchange(c, "restart " + allowed, "command_not_allowed")
        exchange(c, "help | echo moss-audit-canary", "command_not_allowed")
        admin("revoke", user)
        exchange(c, "status", "access_denied")
    print("PASS instance scope, restricted verbs, revocation in open SSH session", flush=True)
    admin("grant", user, allowed, "120")
    with ssh(directory, user, "jsonl") as c:
        assert not exchange(c, "permissions")["logs"]
        admin("revoke", user)
        admin("grant", user, allowed, "120", "--logs")
        exchange(c, "logs " + allowed, "session_expired")
        assert c.wait(timeout=6) != 0
    print("PASS re-grant cannot elevate an older connection", flush=True)
    with ssh(directory, user, "logs " + allowed + " --last 2") as c:
        data = exchange(c)
        assert data["mode"] == "events-only" and len(data["events"]) <= 2
        assert all(set(e) == {"kind", "level"} for e in data["events"])
    admin("revoke", user)
    grant = admin("grant", user, allowed, "2")
    time.sleep(max(0, grant["expiresAt"] - time.time()) + 0.1)
    with ssh(directory, user, "permissions") as c:
        exchange(c, error="access_denied")
    print("PASS structured events and grant expiry", flush=True)


def main():
    if not __debug__ or os.geteuid() != 0 or sys.argv[1:] != ["--test-host"]:
        raise SystemExit("run as root on a test host with --test-host, without -O")
    os.umask(0o077)
    ids = json.loads(run(CTL, "instance", "list", "--json"))["data"]["instances"]
    if len(ids) < 2:
        raise SystemExit("requires two registered test instances")
    with tempfile.TemporaryDirectory(dir="/run", prefix="moss-test-") as d, account() as user:
        test(Path(d), user, *ids[:2])


if __name__ == "__main__":
    main()
