"""One fixed synthetic player backend. Only child pipes carry control messages."""
import http.client
import json
import queue
import re
import socket
import ssl
import sys
import threading
import time

HOST = "127.0.0.1"
CRLF = bytes([13, 10])
ROUTES = {"get": ("GET", "/v2/server"), "post": ("POST", "/v2/sessions"),
          "delete": ("DELETE", "/v2/sessions/current"), "presentation": ("GET", "/v2/presentation")}
TARGETS = {f"{m} {p} HTTP/1.1".encode(): k for k, (m, p) in ROUTES.items()}
HEADERS = {b"host", b"accept", b"connection", b"content-type", b"content-length", b"authorization"}


def require(condition):
    if not condition:
        raise ValueError("invalid fixture input")


def unique(items):
    obj = dict(items)
    require(len(obj) == len(items))
    return obj


def decode_request(sock, authority, first):
    deadline = time.monotonic() + 3
    data = bytearray(first)

    def read():
        sock.settimeout(max(0, deadline - time.monotonic()))
        chunk = sock.recv(2048)
        require(chunk and len(data) + len(chunk) <= 8192)
        data.extend(chunk)

    while CRLF * 2 not in data:
        read()
    head, _, _ = bytes(data).partition(CRLF * 2)
    lines = head.split(CRLF)
    route = TARGETS.get(lines[0])
    path = None
    if route is None:
        match = re.fullmatch(rb"GET (/v2/(channels/[a-z0-9][a-z0-9_-]{0,31}|releases/[a-f0-9]{64})) HTTP/1[.]1", lines[0])
        require(match)
        path = match[1].decode("ascii")
        route = "channel" if path.startswith("/v2/channels/") else "manifest"
    headers = {}
    for line in lines[1:]:
        key, sep, value = line.partition(b":")
        key = key.lower()
        require(sep and key in HEADERS and key not in headers)
        require(all(32 <= c <= 126 for c in value))
        headers[key] = value.strip()
    require(headers[b"host"] == authority)
    require(headers.get(b"connection", b"close").lower() == b"close")
    require(headers.get(b"accept") in (b"application/json", b"*/*"))
    length = headers.get(b"content-length", b"0")
    require(re.fullmatch(rb"0|[1-9][0-9]{0,3}", length) and int(length) <= 1024)
    require((route == "post") == (int(length) > 0))
    auth = headers.get(b"authorization")
    if route in ("delete", "presentation", "channel", "manifest"):
        require(auth and re.fullmatch(rb"Bearer [0-9a-f]{64}", auth))
    else:
        require(auth is None)
    if route == "post":
        require(headers.get(b"content-type") == b"application/json")
    else:
        require(b"content-type" not in headers)
    start = len(head) + 4
    while len(data) < start + int(length):
        read()
    require(len(data) == start + int(length))
    body = bytes(data[start:])
    if body:
        obj = json.loads(body.decode("utf-8"), object_pairs_hook=unique)
        require(isinstance(obj, dict) and set(obj) == {"method", "playerName"})
        require(obj["method"] == "guest" and obj["playerName"] in ("Guest_7", "Blocked"))
    return route, body, auth, path


def forward(port, route, body, auth, path):
    # Never use the incoming authority, target or arbitrary headers for routing.
    method, path = ROUTES[route] if path is None else ("GET", path)
    headers = {"Host": f"{HOST}:{port}", "Connection": "close", "Accept": "application/json"}
    if body:
        headers["Content-Type"] = "application/json"
    if auth:
        headers["Authorization"] = auth
    backend = http.client.HTTPConnection(HOST, port, timeout=3)
    try:
        backend.request(method, path, body or None, headers)
        with backend.getresponse() as response:
            private = route in ("presentation", "channel", "manifest") and response.status == 200
            limit = {"manifest": 2097152, "presentation": 65536}.get(route, 16384) if private else 16384
            data = response.read(limit + 1)
            require(len(data) <= limit and response.getheader("Cache-Control") ==
                    ("private, no-store" if private else "no-store"))
            require(response.status in (200, 204, 400, 401, 403, 409, 429, 503) or
                    (route in ("channel", "manifest") and response.status == 404))
            if response.status != 204:
                require(response.getheader("Content-Type").split(";")[0] == "application/json")
            return response.status, data
    finally:
        backend.close()


def reply(sock, status, data=b"", location=None, private=False):
    lines = [f"HTTP/1.1 {status} {http.client.responses[status]}",
             "Connection: close", "Cache-Control: private, no-store" if private else "Cache-Control: no-store"]
    if location:
        lines.append(f"Location: {location}")
    if status != 204:
        lines += ["Content-Type: application/json", f"Content-Length: {len(data)}"]
    sock.sendall(CRLF.join(line.encode("ascii") for line in lines) + CRLF * 2 + data)


def context(name):
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    ctx.options |= ssl.OP_NO_TICKET
    ctx.load_cert_chain(name + ".pem", "leaf.key")
    return ctx


def controls(commands):
    for line in sys.stdin:
        commands.put(line.strip())
    commands.put("stop")


def run(backend):
    require(1024 <= backend <= 65535)
    contexts = {name: context(name) for name in ("valid", "unknown", "wrong")}
    commands = queue.Queue(maxsize=8)
    threading.Thread(target=controls, args=(commands,), daemon=True).start()
    until = time.monotonic() + 90
    mode = "valid"
    with socket.socket() as listener, socket.socket() as sink:
        for server in (listener, sink):
            server.bind((HOST, 0))
            server.listen(4)
        sink.setblocking(False)
        listener.settimeout(0.02)
        port = listener.getsockname()[1]
        authority = f"{HOST}:{port}".encode("ascii")
        target = f"https://{HOST}:{sink.getsockname()[1]}"
        counts = dict(port=port, connections=0, http=0, get=0, post=0, delete=0,
                      presentation=0, channel=0, manifest=0, bearer=0, redirected=0, denied=0, invalid=0, redirects=0)
        print(json.dumps(counts), flush=True)
        while time.monotonic() < until:
            try:
                # Even a connection attempt at the redirect destination fails the test.
                peer, _ = sink.accept()
                peer.close()
                counts["redirected"] += 1
            except BlockingIOError:
                pass
            try:
                cmd = commands.get_nowait()
                if cmd == "stop":
                    return
                if cmd != "stats":
                    require(cmd in contexts or cmd in ("redirect_get", "redirect_post", "redirect_delete",
                                                       "after_get_wrong", "after_get_unknown", "redirect_presentation",
                                                       "redirect_channel", "redirect_manifest", "drift", "tamper",
                                                       "oversize", "bad_cache", "deny_manifest", "expire_manifest", "pause_manifest"))
                    mode = cmd
                    first_channel = counts["channel"]
                print(json.dumps(counts), flush=True)
            except queue.Empty:
                pass
            try:
                raw, address = listener.accept()
            except TimeoutError:
                continue
            with raw:
                require(address[0] == HOST)
                counts["connections"] += 1
                raw.settimeout(3)
                try:
                    with contexts.get(mode, contexts["valid"]).wrap_socket(raw, server_side=True) as tls:
                        first = tls.recv(1)
                        if not first:
                            continue
                        counts["http"] += 1
                        try:
                            route, body, auth, path = decode_request(tls, authority, first)
                        except (ValueError, KeyError, TypeError, RecursionError):
                            counts["invalid"] += 1
                            reply(tls, 400)
                            continue
                        counts[route] += 1
                        counts["bearer"] += int(auth is not None)
                        if mode == "redirect_" + route:
                            counts["redirects"] += 1
                            reply(tls, 307, location=target + "/v2/server")
                            continue
                        if route == "get" and mode.startswith("after_get_"):
                            mode = mode.removeprefix("after_get_")
                        status, data = forward(backend, route, body, auth, path)
                        if route == "manifest" and status == 200:
                            if mode == "tamper":
                                data += b" "
                            elif mode == "oversize":
                                data += b" " * (2097153 - len(data))
                            elif mode == "deny_manifest":
                                status, data = 403, b"{}"
                            elif mode == "expire_manifest":
                                status, data = 401, b"{}"
                            elif mode == "pause_manifest":
                                print(json.dumps(counts), flush=True)
                                require(commands.get(timeout=6) == "valid")
                                mode = "valid"
                                print(json.dumps(counts), flush=True)
                        if route == "channel" and mode == "drift" and counts["channel"] > first_channel and status == 200:
                            doc = json.loads(data)
                            doc["active"]["revision"] = "0" * 64
                            data = json.dumps(doc).encode()
                        counts["denied"] += int(status == 403)
                        private = route in ("presentation", "channel", "manifest") and status == 200
                        reply(tls, status, data, private=private and mode != "bad_cache")
                except OSError:
                    # Native TLS may close either during or just after the handshake.
                    continue
    raise TimeoutError


if __name__ == "__main__":
    try:
        run(int(sys.argv[1]))
    except Exception:
        # Never include socket errors, HTTP data, paths or key material in diagnostics.
        sys.exit(1)
