#!/usr/bin/python3 -I
"""Login shell for the dedicated test UID. One forced SSH command only."""
import os
import socket
import sys

cli = "/usr/local/bin/mossctl"
if (sys.argv[1:] != ["-c", cli + " device-ssh"] or
        "SSH_CONNECTION" not in os.environ or
        "SSH_ORIGINAL_COMMAND" in os.environ or "SSH_TTY" in os.environ or
        os.isatty(0) or os.isatty(1) or os.getuid() == 0):
    sys.exit(1)
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
    s.settimeout(5)
    s.connect("/run/moss-test-link.sock")
    if s.recv(1) != b"1":
        sys.exit(1)
os.execve(cli, [cli, "device-ssh"], {"PATH": "/usr/bin:/bin"})
