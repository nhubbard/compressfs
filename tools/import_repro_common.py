"""Shared credential and QEMU helpers for the reproduction drivers."""

import getpass
import json
import os
import re
import shlex
import signal
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


def load_dotenv(path: Path) -> dict[str, str]:
    values = {}
    for number, raw_line in enumerate(path.read_text().splitlines(), 1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("export "):
            line = line.removeprefix("export ").lstrip()
        name, separator, value = line.partition("=")
        if not separator or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
            raise ValueError(f"{path}:{number}: expected NAME=VALUE")
        try:
            parsed = shlex.split(value, comments=True, posix=True)
        except ValueError as error:
            raise ValueError(f"{path}:{number}: {error}") from error
        if len(parsed) != 1:
            raise ValueError(f"{path}:{number}: quote values containing spaces or '#', including an empty value")
        values[name] = parsed[0]
    return values


def read_secret_file(path: Path) -> str:
    if path.stat().st_mode & 0o077:
        raise RuntimeError(f"Credential file {path} is accessible by group or others; run chmod 600 {path}.")
    return path.read_text().splitlines()[0] if path.stat().st_size else ""


def guest_password(password_file: Path | None, env_file: Path | None, non_interactive: bool) -> str:
    if password_file:
        return read_secret_file(password_file)
    if "CFS_REPRO_ROOT_PASSWORD" in os.environ:
        return os.environ["CFS_REPRO_ROOT_PASSWORD"]
    path = env_file or Path(".env")
    if path.exists():
        password = load_dotenv(path).get("CFS_REPRO_ROOT_PASSWORD")
        if password is not None:
            if path.stat().st_mode & 0o077:
                raise RuntimeError(f"Credential file {path} is accessible by group or others; run chmod 600 {path}.")
            return password
    elif env_file:
        raise FileNotFoundError(env_file)
    if non_interactive:
        raise RuntimeError("Noninteractive mode requires CFS_REPRO_ROOT_PASSWORD in .env or the process environment, or --root-password-file.")
    return getpass.getpass("Guest root password: ")


def connect_socket(path: Path, process: subprocess.Popen, deadline: float) -> socket.socket:
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"QEMU exited with status {process.returncode} before opening {path.name}.")
        connection = socket.socket(socket.AF_UNIX)
        try:
            connection.connect(str(path))
            connection.setblocking(False)
            return connection
        except (FileNotFoundError, ConnectionRefusedError):
            connection.close()
            time.sleep(0.1)
        except OSError:
            connection.close()
            raise
    raise TimeoutError(f"Timed out waiting for {path}.")


def qmp_command(run: Path, command: str, timeout: float = 10) -> None:
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(timeout)
        connection.connect(str(run / "qmp.sock"))
        with connection.makefile("rb") as messages:
            greeting = messages.readline()
            if not greeting or "QMP" not in json.loads(greeting):
                raise RuntimeError("Expected a QEMU monitor greeting.")
            connection.sendall(json.dumps({"execute": "qmp_capabilities", "id": "capabilities"}).encode() + b"\n")
            while line := messages.readline():
                reply = json.loads(line)
                if reply.get("id") == "capabilities":
                    if "error" in reply:
                        raise RuntimeError(reply["error"]["desc"])
                    break
            else:
                raise RuntimeError("QEMU disconnected before acknowledging qmp_capabilities.")
            connection.sendall(json.dumps({"execute": command, "id": command}).encode() + b"\n")
            while line := messages.readline():
                reply = json.loads(line)
                if reply.get("id") == command:
                    if "error" in reply:
                        raise RuntimeError(reply["error"]["desc"])
                    return
            raise RuntimeError(f"QEMU disconnected before acknowledging {command}.")


def stop_qemu(run: Path, process: subprocess.Popen) -> None:
    if process.poll() is not None:
        return
    try:
        qmp_command(run, "quit")
    except (OSError, RuntimeError, ValueError, KeyError) as error:
        print(f"QMP quit failed ({error}); terminating QEMU.", file=sys.stderr, flush=True)
        try:
            os.killpg(process.pid, signal.SIGTERM)
        except ProcessLookupError:
            return
    try:
        process.wait(timeout=30)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait()
