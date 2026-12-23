"""Run the official MCP suite through Plug to a pinned, disposable upstream.

  python3 scripts/mcp-reference.py        with the SSE correction applied
  python3 scripts/mcp-reference.py --raw  with the original upstream responses

Needs Node, npm, patch, Cargo and network. No installed daemon is used.
"""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parent
BASE = "https://raw.githubusercontent.com/modelcontextprotocol/conformance/42652fa94e5797dab97380c765564ecb2d4ccbbe/examples/servers/typescript/"
PINS = {
    "everything-server.ts": "f9f7a6cc03f3be7e24f63452ab3908dd719ad73fa4444b29a59e7fe777c0a7a3",
    "package.json": "ed7d4ef32d89dacaddc465a27c9130d0e97ed925f434b43779f8fb7862b5ad0f",
    "package-lock.json": "08117d35f1e72224414799eba0c93be820c590b54d5201b34dc574f70e111f41",
}


def prepare(root, env, raw):
    for file, digest in PINS.items():
        with urlopen(BASE + file, timeout=30) as response:
            data = response.read()
        if hashlib.sha256(data).hexdigest() != digest:
            raise SystemExit("Unexpected reference file: " + file)
        (root / file).write_bytes(data)
    if raw:
        print("Using original upstream responses", flush=True)
    else:
        print("Using the upstream SSE and progress correction", flush=True)
        subprocess.run(["patch", "-p0", "-i", str(ROOT / "mcp-reference-sse.patch")],
                       cwd=root, env=env, check=True)
    source = root / "everything-server.ts"
    text = source.read_text()
    source.write_text(text[:text.index("// Start server")] +
                      "import {writeFileSync} from 'node:fs';\n"
                      "const listener = app.listen(0, '127.0.0.1', () => "
                      "writeFileSync('port', String(listener.address().port)));\n")
    subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
                   cwd=root, env=env, check=True)


def wait_for_port(root, server):
    for _ in range(200):
        if (root / "port").exists() and (port := (root / "port").read_text()).isdigit():
            return port
        try:
            server.wait(timeout=0.05)
        except subprocess.TimeoutExpired:
            continue
        raise SystemExit("Reference server exited before binding")
    raise SystemExit("Reference server did not bind")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--raw", action="store_true", help="skip the SSE correction")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="plug-reference-") as directory:
        root = Path(directory)
        env = {"PATH": os.environ["PATH"], "HOME": directory}
        prepare(root, env, options.raw)
        server = subprocess.Popen(["node", "--import", "tsx", "everything-server.ts"],
                                  cwd=root, env=env, stdout=subprocess.DEVNULL)
        try:
            port = wait_for_port(root, server)
            result = subprocess.run(
                ["cargo", "test", "--workspace", "--locked", "--test", "integration_tests",
                 "official_mcp_server_suites", "--", "--ignored", "--nocapture"],
                cwd=ROOT.parent, env=dict(os.environ, PLUG_CONFORMANCE_FIXTURE_PORT=port))
            sys.exit(result.returncode)
        finally:
            server.terminate()
            server.wait()
