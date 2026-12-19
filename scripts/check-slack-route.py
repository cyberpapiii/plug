"""Check Slack access through fresh Plug clients. Never print response bodies."""
import json
import signal
import subprocess
import time

MODERN = "2026-07-28"
CLIENT = {"name": "plug-route-check", "version": "1"}


def probe(version):
    start = time.monotonic()
    with subprocess.Popen(["plug", "connect"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True) as proc:
        def send(method, params, ident):
            if version == MODERN:
                params["_meta"] = {"io.modelcontextprotocol/protocolVersion": version,
                                   "io.modelcontextprotocol/clientCapabilities": {},
                                   "io.modelcontextprotocol/clientInfo": CLIENT}
            data = dict(jsonrpc="2.0", method=method, params=params)
            if ident is not None:
                data["id"] = ident
            proc.stdin.write(json.dumps(data) + "\n")
            proc.stdin.flush()
            if ident is None:
                return None
            for line in proc.stdout:
                reply = json.loads(line)
                if reply.get("id") != ident:
                    continue
                if "error" in reply:
                    raise RuntimeError(f'{method} protocol error {reply["error"].get("code")}')
                result = reply["result"]
                if result.get("isError"):
                    raise RuntimeError(f"{method} tool error")
                return result
            raise RuntimeError(f"{method} closed")

        try:
            signal.alarm(15)
            if version == MODERN:
                info = send("server/discover", {}, 1)
                if version not in info["supportedVersions"]:
                    raise RuntimeError("modern discovery unavailable")
            else:
                info = send("initialize", dict(protocolVersion=version, capabilities={},
                                               clientInfo=CLIENT), 1)
                if info["protocolVersion"] != version:
                    print(version, "negotiated", info["protocolVersion"])
                send("notifications/initialized", {}, None)
            params = {}
            for page in range(32):
                result = send("tools/list", params, page + 2)
                names = [t["name"] for t in result["tools"] if t["name"] in
                         ("Slack__auth_status", "slack__auth_status", "slack__slack_auth_status", "slack_auth_status")]
                if names:
                    break
                if not result.get("nextCursor"):
                    break
                params = {"cursor": result["nextCursor"]}
            if len(names) != 1:
                raise RuntimeError("Slack status unavailable or ambiguous")
            ready = time.monotonic()
            result = send("tools/call", {"name": names[0], "arguments": {}}, 50)
            data = result.get("structuredContent", {}).get("data") or {}
            if not data.get("cache_fully_ready") or not data.get("browser_features_available") or data.get("oauth_credential", {}).get("state") != "live":
                raise RuntimeError("Slack status failed readiness check")
            print(version, "ready", round((ready-start)*1000, 1), "ms, status",
                  round((time.monotonic()-ready)*1000, 1), "ms")
        finally:
            signal.alarm(0)
            proc.stdin.close()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()


def timeout(*_):
    raise TimeoutError("connector timeout")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, timeout)
    failed = False
    for revision in ("2025-06-18", "2025-11-25", MODERN):
        try:
            probe(revision)
        except (RuntimeError, OSError, ValueError, KeyError) as exc:
            print(revision, str(exc) if isinstance(exc, (RuntimeError, TimeoutError)) else type(exc).__name__)
            failed = True
    raise SystemExit(int(failed))
