#!/usr/bin/env python3
"""Exercise tunnel start through OpenSSH's command/stream boundary without CIW."""

import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import uuid


def skill_request(port, body):
    with socket.create_connection(("127.0.0.1", port), timeout=5) as stream:
        stream.sendall(body)
        stream.shutdown(socket.SHUT_WR)
        return stream.makefile("rb").read()


def main():
    vcli = Path(sys.argv[1]).resolve()
    version = subprocess.check_output([vcli, "--version"], text=True).strip().split()[-1]
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        shim = root / "ssh"
        shim.write_text(
            "#!/bin/bash\n"
            'if [[ "${*: -3}" == "sh -l -s" ]]; then\n'
            "  cmd=$(cat)\n"
            '  if [[ ${VCLI_TEST_STALE:-} && "$cmd" == *" --version" ]]; then\n'
            "    echo 0.4.0-alpha.7; exit 0\n"
            "  fi\n"
            '  exec sh -c "$cmd"\n'
            "fi\n"
            'exec sh -c "${@: -1}"\n'
        )
        shim.chmod(0o755)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("VB_", "VCLI_"))}
        env.update(
            HOME=directory, VB_CACHE_DIR=str(root / "cache"), VB_HOME=str(root / "vcli"),
            PATH=f"{directory}:{os.environ['PATH']}",
        )
        profile = f"daemon-smoke-{uuid.uuid4().hex}"
        stale_profile = f"{profile}-stale"
        deployed_dir = Path("/tmp") / f"virtuoso_bridge_{profile}"
        stale_dir = Path("/tmp") / f"virtuoso_bridge_{stale_profile}"

        def call(*args, command_env=None, check=True):
            result = subprocess.run(
                [vcli, "--format", "json", *args],
                env=command_env or env, capture_output=True, text=True, timeout=35,
            )
            if check:
                assert result.returncode == 0, (args, result)
                return json.loads(result.stdout)
            return result

        try:
            remote_env = dict(env, VB_REMOTE_HOST="test-host", VB_PROFILE=profile)
            stale = call(
                "tunnel", "start", check=False,
                command_env=dict(remote_env, VB_PROFILE=stale_profile, VCLI_TEST_STALE="1"),
            )
            assert stale.returncode != 0 and "refusing daemon version" in (stale.stdout + stale.stderr), stale
            assert not list(stale_dir.iterdir()), list(stale_dir.iterdir())
            deploy = call("tunnel", "start", command_env=remote_env)
            assert deploy["daemon_started"] is False, deploy
            bridge = Path(deploy["il_path"]).read_text()
            match = re.search(r'\bdeployPath = "([^"]+)"', bridge)
            assert match, bridge[:3000]
            daemon = Path(match[1])
            assert daemon.parent == deployed_dir and daemon.name.endswith(f"-{version}"), daemon
            assert subprocess.check_output([daemon, "--version"], text=True).strip() == version
            with subprocess.Popen(
                [daemon, "127.0.0.1", "0"], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                env=env,
            ) as child:
                port = None
                try:
                    assert child.stderr.readline().strip() == f"VERSION:{version}".encode()
                    port = int(child.stderr.readline().strip().split(b":")[1])
                    sessions = root / "cache" / "virtuoso_bridge" / "sessions"
                    sessions.mkdir(parents=True, exist_ok=True)
                    session = {"id": "fixture", "port": port, "pid": child.pid, "host": "localhost",
                               "user": env.get("USER", ""), "created": "2026-01-01"}
                    (sessions / "fixture.json").write_text(json.dumps(session))
                    ready = call("session", "show", "fixture")
                    assert ready["probe"]["channel_status"] == "ready", ready
                    assert b"skill_channel_hung" in skill_request(port, b'{"skill":"first()","timeout":1}')
                    assert b"skill_channel_hung" in skill_request(port, b'{"skill":"second()","timeout":3}')
                    hung = call("session", "show", "fixture")
                    assert hung["probe"]["tcp_reachable"] is True, hung
                    assert hung["probe"]["channel_status"] == "hung", hung
                    listed = call("session", "list")
                    assert listed["sessions"][0]["channel_status"] == "hung", listed
                finally:
                    child.terminate()
                    stdout, _ = child.communicate(timeout=5)
                    if port is not None:
                        Path(f"/tmp/.ramic_stats_{port}").unlink(missing_ok=True)
                        Path(f"/tmp/.ramic_hung_{port}.json").unlink(missing_ok=True)
                assert b"first()" in stdout and b"second()" not in stdout, stdout
        finally:
            shutil.rmtree(deployed_dir, ignore_errors=True)
            shutil.rmtree(stale_dir, ignore_errors=True)


def maestro_smoke(vcli):
    with tempfile.TemporaryDirectory() as directory:
        env = {k: v for k, v in os.environ.items() if not k.startswith(("VB_", "VCLI_"))}
        env.update(HOME=directory, VB_HOME=directory, VB_CACHE_DIR=directory, VB_TIMEOUT="19",
                   VCLI_CAPABILITY="admin")
        for flag, expected in [([], 120), (["--timeout", "7"], 7)]:
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                listener.settimeout(5)
                env["VB_PORT"] = str(listener.getsockname()[1])
                with subprocess.Popen(
                    [vcli, "--format", "json", "maestro", "open", "--lib", "lib",
                     "--cell", "cell", *flag], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                ) as cli:
                    client, _ = listener.accept()
                    with client:
                        client.settimeout(5)
                        payload = json.load(client.makefile("r"))
                        client.sendall(b'\x02"session-fixture"')
                    stdout, stderr = cli.communicate(timeout=5)
                    assert cli.returncode == 0, (stdout, stderr)
                    assert payload["timeout"] == expected, payload
                    assert '?mode "r"' in payload["skill"], payload
                    assert json.loads(stdout)["mode"] == "r", stdout


def bridge_batch_smoke(vcli):
    """Exercise the Python runner, real vcli and one loopback Bridge."""
    skill = Path(__file__).resolve().parents[1] / ".agents/skills/virtuoso-gui-debug"
    with tempfile.TemporaryDirectory() as directory, socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(6)
        port = listener.getsockname()[1]
        env = {k: v for k, v in os.environ.items() if not k.startswith(("VB_", "VCLI_"))}
        env.update(HOME=directory, VB_HOME=directory, VB_CACHE_DIR=directory,
                   VB_SESSION="wrong", VCLI_CAPABILITY="admin", VB_REMOTE_HOST="localhost",
                   PATH=f"{vcli.parent}{os.pathsep}{os.environ['PATH']}")
        sessions = Path(directory) / "virtuoso_bridge/sessions"
        sessions.mkdir(parents=True)
        session = dict(id="fixture", port=port, pid=os.getpid(), host="localhost",
                       user=env.get("USER", ""), created="2026-01-01")
        (sessions / "fixture.json").write_text(json.dumps(session))
        cmd = [sys.executable, "-m", "vgui_runner.bridge_batch", "--session", "fixture",
               "--cellview", "lib", "cell", "layout"]
        options = dict(cwd=skill, text=True, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        keys = [f"net:N{i}" for i in range(32)]
        with subprocess.Popen(cmd + keys, **options) as child:
            client, _ = listener.accept()
            with client:
                client.settimeout(5)
                request = json.load(client.makefile("r"))
                assert request["skill"].count("dbFindNetByName(") == 32, request
                client.sendall(b'\x02("lib" "cell" "layout" nil' + b' 1' * 31 + b')')
            stdout, stderr = child.communicate(timeout=7)
            assert child.returncode == 1, (stdout, stderr)
            rows = json.loads(stdout)["results"]
            assert [row["query"] for row in rows] == keys
            assert rows[0]["error"] == "read_failed" and all(r["value"] for r in rows[1:])

        with subprocess.Popen(cmd + ["--timeout", "1", "nets"], **options) as child:
            client, _ = listener.accept()
            with client:
                client.settimeout(5)
                assert json.load(client.makefile("r"))["timeout"] == 1
                stdout, stderr = child.communicate(timeout=7)  # Hold the socket open.
            assert child.returncode == 2 and json.loads(stdout)["error_code"] == "timeout", (stdout, stderr)

        rejected = subprocess.run(cmd + ["net:evalstring"], timeout=7, **options)
        assert rejected.returncode == 2, rejected
        assert "evalstring" in json.loads(rejected.stdout)["error"], rejected
        listener.setblocking(False)
        try:
            extra, _ = listener.accept()
        except BlockingIOError:
            return
        extra.close()
        raise AssertionError("unexpected extra Bridge request")


if __name__ == "__main__":
    main()
    maestro_smoke(Path(sys.argv[1]).resolve())
    bridge_batch_smoke(Path(sys.argv[1]).resolve())
