#!/usr/bin/python3 -I
"""Single test station. Local owner policy, no network input or arbitrary actions."""
import json
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import time

CLI = "/usr/local/bin/mossctl"
READS = "monitor.read,logs.read"
TTL = 300


def allowed(proposal, policy, now):
    fixed = policy["binding"]
    if (fixed["actions"] != READS or fixed["entry"] != "sshReadOnly" or
            fixed["maxSeconds"] != TTL or fixed["principalId"] != "link-station" or
            fixed["principalRevision"] != 1 or fixed["deviceRevision"] != 1):
        return False
    start = proposal.get("requestedAt")
    if type(start) is not int or not policy["from"] <= start <= now < start + 60:
        return False
    if start + TTL > policy["until"]:
        return False
    request = proposal.get("requestId")
    return (isinstance(request, str) and re.fullmatch(r"req-[a-f0-9]{32}", request)
            and proposal == dict(fixed, requestId=request, requestedAt=start,
                                 expiresAt=start + TTL, reviewUntil=start + 60))


def main():
    path = Path("/etc/moss-link/station.json")
    st = path.lstat()
    if st.st_uid or st.st_mode != 0o100600:
        raise SystemExit(1)
    policy = json.loads(path.read_bytes())
    uid = policy["uid"]
    sock = socket.socket(fileno=0)
    peer = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    if not 1000 <= uid < 60000 or peer[1] != uid or not policy["from"] <= time.time() < policy["until"]:
        raise SystemExit(1)
    base = Path(f"/run/moss-ssh-read-{uid}")
    if os.path.lexists(base):
        raise SystemExit(1)

    def command(action, *args):
        return [CLI, "auth", "ssh-read", action, str(uid), *args, "--json"]

    def control(action, *args):
        r = subprocess.run(command(action, *args), stdin=subprocess.DEVNULL,
                           stdout=subprocess.PIPE, timeout=5, check=True)
        result = json.loads(r.stdout)
        if result.get("ok") is not True:
            raise SystemExit(1)
        return result["data"]

    # This unit owns one short-lived broker. It never accepts wire fields from SSH.
    with subprocess.Popen(command("serve", policy["binding"]["hostKeySha256"]),
                          stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL) as broker:
        deadline = time.monotonic() + 4
        device = base / "device"
        while time.monotonic() < deadline and broker.poll() is None:
            if device.is_socket() and device.stat().st_uid == uid and base.stat().st_mode == 0o40711:
                sock.sendall(b"1")
                break
            time.sleep(0.03)
        else:
            return
        sock.close()
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline and broker.poll() is None:
            time.sleep(0.2)
            if device.exists():
                continue
            rows = control("list")
            if not rows:
                continue
            if len(rows) != 1 or rows[0].get("stage") != "pending":
                return
            p = rows[0]["proposal"]
            req = p["requestId"]
            if not re.fullmatch(r"req-[a-f0-9]{32}", req):
                return
            shown = control("show", req)
            if (shown["proposal"] == p and allowed(p, policy, int(time.time())) and
                    re.fullmatch(r"[a-f0-9]{64}", shown["digest"])):
                control("approve", req, shown["digest"], READS, str(TTL))
            else:
                control("reject", req)
            return


if __name__ == "__main__":
    main()
