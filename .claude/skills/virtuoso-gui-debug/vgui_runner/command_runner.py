"""vgui_runner.command_runner — fixed-argv subprocess transport (Task 3).

Security contract (2026-09-01 live-executor design):
- every command runs as ``subprocess.run(list(argv), shell=False, ...)``;
- the child environment is cleaned to PATH/LANG/LC_ALL plus an explicit
  ``VCLI_CAPABILITY=admin``;
- the SSH adapter only executes a *fixed* vcli argv: argv[0] must be the
  configured vcli path, and every element is safely shell-quoted for the
  remote side — no arbitrary remote commands are accepted;
- argv elements containing NUL or newline are rejected before execution;
- timeouts produce a structured ``CommandResult(timed_out=True)``.
"""

import os
import tempfile
import re
import shlex
import subprocess
import time
from dataclasses import dataclass
from typing import List, Optional, Sequence

__all__ = [
    "CommandError",
    "CommandResult",
    "CommandRunner",
    "LocalRunner",
    "SshRunner",
]

# Keys kept from the parent environment. Most credentials, license paths,
# DISPLAY, and VB_* are dropped before spawning a child.
# Explicitly allowed:
#   VB_PORT, VB_REMOTE_HOST — needed for vcli to connect to the daemon
#   HOME — needed for vcli to resolve ~/.cache/virtuoso_bridge/sessions/
#   XDG_CACHE_HOME — needed for vcli to find session files
_ENV_ALLOWLIST = ("PATH", "LANG", "LC_ALL", "HOME", "XDG_CACHE_HOME", "VB_PORT", "VB_REMOTE_HOST")
_EXTRA_ENV = {"VCLI_CAPABILITY": "admin"}

# A syntactically safe SSH hostname: no whitespace, shell metacharacters,
# NUL, or newlines.
_HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")


class CommandError(Exception):
    """Structured rejection of an unsafe invocation.

    ``message`` is safe to log: it never embeds raw argv values that may
    carry typed input text.
    """

    def __init__(self, reason: str):
        super().__init__(reason)
        self.reason = reason

    def to_dict(self) -> dict:
        return {"error": self.reason}


@dataclass(frozen=True)
class CommandResult:
    """Outcome of one fixed-argv command."""

    exit_code: Optional[int]
    stdout: str
    stderr: str
    duration_ms: int
    timed_out: bool


def _clean_env() -> dict:
    env = {}
    for k in _ENV_ALLOWLIST:
        os_value = _getenv(k)
        if os_value is not None:
            env[k] = os_value
    env.update(_EXTRA_ENV)
    return env


def _getenv(key: str) -> Optional[str]:
    import os

    return os.environ.get(key)


def _validate_argv(argv: Sequence[str]) -> List[str]:
    if isinstance(argv, (str, bytes)):
        raise CommandError("argv must be a sequence of strings, not a shell string")
    items = list(argv)
    if not items:
        raise CommandError("argv must not be empty")
    for item in items:
        if not isinstance(item, str):
            raise CommandError("argv elements must be strings")
        if "\x00" in item:
            raise CommandError("argv element contains NUL")
        if "\n" in item or "\r" in item:
            raise CommandError("argv element contains a newline")
    return items


class CommandRunner:
    """Base class: runs a fixed argv with a timeout and cleaned env."""

    def __init__(self, vcli_path: str):
        self.vcli_path = vcli_path

    def run(self, argv: Sequence[str], timeout_seconds: int) -> CommandResult:
        items = _validate_argv(argv)
        return self._run_validated(items, timeout_seconds)

    def _run_validated(self, argv: List[str], timeout_seconds: int) -> CommandResult:
        raise NotImplementedError


class LocalRunner(CommandRunner):
    """Runs the fixed argv locally with shell=False and a cleaned env."""

    def _run_validated(self, argv: List[str], timeout_seconds: int) -> CommandResult:
        start = time.monotonic()
        try:
            proc = subprocess.run(
                argv,
                shell=False,
                timeout=timeout_seconds,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                universal_newlines=True,
                env=_clean_env(),
            )
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                duration_ms=duration_ms,
                timed_out=False,
            )
        except subprocess.TimeoutExpired:
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=None,
                stdout="",
                stderr=f"command timed out after {timeout_seconds}s",
                duration_ms=duration_ms,
                timed_out=True,
            )


class SshRunner(CommandRunner):
    """Runs a *fixed vcli argv* on a remote host over SSH.

    Only the configured vcli path may be argv[0]; every element is safely
    shell-quoted into a single remote command. This adapter never accepts
    arbitrary remote commands.
    """

    def __init__(self, vcli_path: str, ssh_host: str, *, reuse=False):
        super().__init__(vcli_path)
        if not isinstance(ssh_host, str) or not ssh_host:
            raise CommandError("ssh_host must be a non-empty string")
        if "\x00" in ssh_host or "\n" in ssh_host or "\r" in ssh_host:
            raise CommandError("ssh_host contains forbidden characters")
        if not _HOST_RE.match(ssh_host):
            raise CommandError(
                "ssh_host must be a plain hostname "
                "(alphanumerics, dots, underscores, hyphens)"
            )
        self.ssh_host = ssh_host
        if reuse and os.name != "posix":
            raise CommandError("--ssh-reuse requires a POSIX OpenSSH client")
        self._reuse = reuse
        self._mux = None

    def _options(self):
        if not self._reuse:
            return []
        if self._mux is None:
            # Short path without user-controlled OpenSSH expansion tokens.
            self._mux = tempfile.TemporaryDirectory(prefix="vgui-", dir="/tmp")
        return ["-o", "ControlMaster=auto", "-o", "ControlPersist=30s",
                "-o", "ControlPath=" + self._mux.name + "/ctl"]

    def close(self):
        mux, self._mux = self._mux, None
        if mux is None:
            return
        path = mux.name + "/ctl"
        try:
            if os.path.exists(path):
                subprocess.run(["ssh", "-S", path, "-O", "exit", "--", self.ssh_host],
                               shell=False, timeout=2, env=_clean_env(),
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
        except (OSError, subprocess.TimeoutExpired):
            pass  # The idle master also has a short ControlPersist deadline.
        finally:
            mux.cleanup()

    def ssh_argv(self, vcli_argv: Sequence[str]) -> List[str]:
        """Build the fixed local ssh argv for a vcli command.

        Returns ``["ssh", *options, "--", <host>, <quoted remote command>]`` where the
        remote command is the safely quoted vcli argv.
        """
        items = _validate_argv(vcli_argv)
        if items[0] != self.vcli_path:
            raise CommandError(
                "SSH mode only executes the fixed vcli argv; "
                f"argv[0] must be {self.vcli_path!r}"
            )
        remote = " ".join(shlex.quote(item) for item in items)
        return ["ssh", *self._options(), "--", self.ssh_host, remote]

    def _run_validated(self, argv: List[str], timeout_seconds: int) -> CommandResult:
        full_argv = self.ssh_argv(argv)
        start = time.monotonic()
        try:
            proc = subprocess.run(
                full_argv,
                shell=False,
                timeout=timeout_seconds,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                universal_newlines=True,
                env=_clean_env(),
            )
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                duration_ms=duration_ms,
                timed_out=False,
            )
        except subprocess.TimeoutExpired:
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=None,
                stdout="",
                stderr=f"ssh command timed out after {timeout_seconds}s",
                duration_ms=duration_ms,
                timed_out=True,
            )

    def scp_download(self, remote_path: str, local_path: str,
                     timeout_seconds: int = 60) -> CommandResult:
        """Download a single file from the remote host via ``scp``.

        Used by the live executor to fetch screenshots produced by a remote
        vcli invocation.  ``remote_path`` and ``local_path`` are validated
        against NUL/newline injection before use.
        """
        if not isinstance(remote_path, str) or not remote_path:
            raise CommandError("scp_download requires a non-empty remote_path")
        if not isinstance(local_path, str) or not local_path:
            raise CommandError("scp_download requires a non-empty local_path")
        if "\x00" in remote_path or "\n" in remote_path or "\r" in remote_path:
            raise CommandError("remote_path contains forbidden characters")
        if "\x00" in local_path or "\n" in local_path or "\r" in local_path:
            raise CommandError("local_path contains forbidden characters")
        argv = ["scp", *self._options(), "--", f"{self.ssh_host}:{remote_path}", local_path]
        start = time.monotonic()
        try:
            proc = subprocess.run(
                argv,
                shell=False,
                timeout=timeout_seconds,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                universal_newlines=True,
                env=_clean_env(),
            )
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                duration_ms=duration_ms,
                timed_out=False,
            )
        except subprocess.TimeoutExpired:
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=None,
                stdout="",
                stderr=f"scp timed out after {timeout_seconds}s",
                duration_ms=duration_ms,
                timed_out=True,
            )

    def ensure_remote_dir(self, remote_path: str,
                          timeout_seconds: int = 15) -> CommandResult:
        """Create a directory on the remote host (``mkdir -p``).

        vcli's screenshot operation requires the output directory to already
        exist — it does not create it.  The live executor calls this before
        every screenshot in SSH mode.
        """
        if not isinstance(remote_path, str) or not remote_path:
            raise CommandError("ensure_remote_dir requires a non-empty path")
        if "\x00" in remote_path or "\n" in remote_path or "\r" in remote_path:
            raise CommandError("remote_path contains forbidden characters")
        # mkdir -p is idempotent and safe; we quote the path to prevent
        # shell injection even though ssh passes it as a single argument.
        import shlex
        remote_cmd = f"mkdir -p {shlex.quote(remote_path)}"
        argv = ["ssh", *self._options(), "--", self.ssh_host, remote_cmd]
        start = time.monotonic()
        try:
            proc = subprocess.run(
                argv,
                shell=False,
                timeout=timeout_seconds,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                universal_newlines=True,
                env=_clean_env(),
            )
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=proc.returncode,
                stdout=proc.stdout,
                stderr=proc.stderr,
                duration_ms=duration_ms,
                timed_out=False,
            )
        except subprocess.TimeoutExpired:
            duration_ms = int((time.monotonic() - start) * 1000)
            return CommandResult(
                exit_code=None,
                stdout="",
                stderr=f"mkdir timed out after {timeout_seconds}s",
                duration_ms=duration_ms,
                timed_out=True,
            )
