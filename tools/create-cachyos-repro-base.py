#!/usr/bin/env python3
"""Create and direct-boot test a CachyOS reproduction base from cached packages."""

import argparse
import json
import os
import queue
import re
import selectors
import shlex
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from import_repro_common import connect_socket, guest_password, stop_qemu, utc_now


RESULT_PATTERN = re.compile(rb"CFS_CACHYOS_BASE_RESULT=([0-9]+)")
ROOT_PROMPT_PATTERN = re.compile(rb"\[root@[^\]\r\n]+\][^\r\n]*# ")


def run_guest(phase: str, vm_arguments: list[str], guest_command: str, password: str, args: argparse.Namespace, sudo: list[str]) -> Path:
    tool_dir = Path(__file__).resolve().parent
    environment = {
        "RUN_PARENT": str(args.run_parent),
        "RUN_OWNER": str(os.getuid()),
        "VM_ACCEL": os.environ.get("VM_ACCEL", "kvm"),
        "VM_MEMORY": os.environ.get("VM_MEMORY", "4G"),
        "VM_VCPUS": os.environ.get("VM_VCPUS", "4"),
        "VM_SERIAL_SOCKET": "1",
        "VM_EXPORT_LOGS": "0",
        "VM_NETWORK": "0",
    }
    for name in ("OVMF_CODE", "OVMF_VARS_TEMPLATE"):
        if name in os.environ:
            environment[name] = os.environ[name]
    command = [*sudo, "env", *(f"{name}={value}" for name, value in environment.items()), str(tool_dir / "run-import-repro-vm.sh"), *vm_arguments]
    started = utc_now()
    start_time = time.monotonic()
    process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True, start_new_session=True)
    output_lines = queue.Queue()

    def pump_output() -> None:
        assert process.stdout is not None
        with process.stdout:
            for line in process.stdout:
                print(line, end="", flush=True)
                output_lines.put(line)
        output_lines.put(None)

    output_thread = threading.Thread(target=pump_output, daemon=True)
    output_thread.start()
    run = None
    serial = None
    result = None
    error = None
    try:
        while True:
            try:
                line = output_lines.get(timeout=1)
            except queue.Empty:
                if time.monotonic() - start_time > args.timeout:
                    raise TimeoutError(f"{phase}: launcher did not print a run directory before the timeout.")
                if process.poll() is not None:
                    raise RuntimeError(f"{phase}: launcher exited with status {process.returncode}.")
                continue
            if line is None:
                raise RuntimeError(f"{phase}: launcher exited with status {process.wait()} before printing a run directory.")
            if line.startswith("Run directory: "):
                run = Path(line.removeprefix("Run directory: ").strip())
                break

        serial = connect_socket(run / "serial.sock", process, start_time + args.timeout)
        login_deadline = time.monotonic() + args.login_timeout
        selector = selectors.DefaultSelector()
        selector.register(serial, selectors.EVENT_READ)
        stage = "login"
        recent = bytearray()
        result_time = None
        log = (run / f"{phase}-automation.log").open("wb", buffering=0)
        try:
            while True:
                now = time.monotonic()
                if now - start_time > args.timeout:
                    raise TimeoutError(f"{phase}: guest exceeded the {args.timeout}-second timeout.")
                if result is None and now > login_deadline:
                    raise TimeoutError(f"{phase}: guest login or command timed out.")
                if result_time is not None and now - result_time > 120:
                    raise TimeoutError(f"{phase}: guest did not power off after reporting its result.")
                if process.poll() is not None:
                    break
                for _key, _mask in selector.select(timeout=0.5):
                    try:
                        chunk = serial.recv(65536)
                    except BlockingIOError:
                        continue
                    if not chunk:
                        selector.unregister(serial)
                        serial.close()
                        continue
                    sys.stdout.buffer.write(chunk)
                    sys.stdout.buffer.flush()
                    log.write(chunk)
                    recent.extend(chunk)
                    if len(recent) > 65536:
                        del recent[:-65536]
                    if stage == "login" and b"login:" in recent:
                        serial.sendall(b"root\n")
                        recent.clear()
                        stage = "password"
                    elif stage == "password" and b"Password:" in recent:
                        serial.sendall(password.encode() + b"\n")
                        password = ""
                        recent.clear()
                        stage = "shell"
                    elif stage in ("password", "shell") and ROOT_PROMPT_PATTERN.search(recent):
                        serial.sendall(guest_command.encode() + b"\n")
                        recent.clear()
                        stage = "command"
                    if stage == "command" and result is None and (match := RESULT_PATTERN.search(recent)):
                        result = int(match.group(1))
                        result_time = time.monotonic()
        finally:
            log.close()
            selector.close()
    except (OSError, RuntimeError, TimeoutError, ValueError, KeyError) as caught:
        error = str(caught)
        print(f"{phase}: {error}", file=sys.stderr, flush=True)
    finally:
        if serial is not None:
            serial.close()
        if run is not None:
            stop_qemu(run, process)
        try:
            process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        output_thread.join(timeout=5)

    if run is not None:
        summary = {
            "phase": phase,
            "started": started,
            "finished": utc_now(),
            "duration_seconds": round(time.monotonic() - start_time, 3),
            "run_directory": str(run),
            "guest_exit_status": result,
            "qemu_exit_status": process.returncode,
            "error": error,
        }
        (run / f"{phase}.json").write_text(json.dumps(summary, indent=2) + "\n")
    if error is not None:
        raise RuntimeError(error)
    if result != 0 or process.returncode != 0:
        raise RuntimeError(f"{phase}: guest status {result}, QEMU status {process.returncode}; inspect {run}.")
    return run


def guest_finish(command: str) -> str:
    return f"{command}; status=$?; printf '\\nCFS_CACHYOS_BASE_RESULT=%s\\n' \"$status\"; sync; poweroff"


def create_base(args: argparse.Namespace) -> None:
    release = os.uname().release
    if not release.endswith("-cachyos"):
        raise RuntimeError(f"The host must run CachyOS, not {release}.")
    if args.output.exists():
        print(f"CachyOS base already exists: {args.output}")
        return
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.run_parent.mkdir(parents=True, exist_ok=True)
    kernel = Path(f"/usr/lib/modules/{release}/vmlinuz")
    if not kernel.is_file():
        raise FileNotFoundError(kernel)
    sudo = ["sudo"]
    if args.non_interactive:
        sudo.append("-n")
    if args.no_sudo:
        sudo = []
    else:
        subprocess.run([*sudo, "-v"], check=True)
    password = guest_password(args.root_password_file, args.env_file, args.non_interactive)

    tool_dir = Path(__file__).resolve().parent
    kit_parent = Path(tempfile.mkdtemp(prefix="host-kernel-inputs.", dir=args.output.parent))
    kit = kit_parent / "kit"
    subprocess.run([str(tool_dir / "stage-host-kernel-repro.sh"), str(kit)], check=True)
    if (kit / "release").read_text().strip() != release:
        raise RuntimeError("The staged kernel release changed during provisioning.")

    install_command = guest_finish(
        "mkdir -p /run/cfs-kit && modprobe 9pnet_virtio && "
        "mount -t 9p -o ro,trans=virtio,version=9p2000.L,msize=1048576 cfs-kit /run/cfs-kit && "
        "bash /run/cfs-kit/install-guest.sh"
    )
    install_run = run_guest("install", [str(args.dev_base), "-", str(kit), "-", "-"], install_command, password, args, sudo)

    subprocess.run([*sudo, "qemu-img", "check", str(install_run / "root.qcow2")], check=True)
    candidate = args.output.with_name(f".{args.output.name}.{release}.{os.getpid()}.candidate")
    subprocess.run([*sudo, "cp", "--reflink=auto", "--sparse=always", "--", str(install_run / "root.qcow2"), str(candidate)], check=True)
    subprocess.run([*sudo, "chown", f"{os.getuid()}:{os.getgid()}", str(candidate)], check=True)
    candidate.chmod(0o444)

    module_tree = f"/usr/lib/modules/{release}/build/.config"
    smoke_command = guest_finish(
        f"test \"$(uname -r)\" = {shlex.quote(release)} && test -r {shlex.quote(module_tree)}"
    )
    smoke_run = run_guest("smoke", [str(candidate), str(kernel), str(kit), "-", "-"], smoke_command, password, args, sudo)

    os.link(candidate, args.output)
    candidate.unlink()
    summary = {
        "release": release,
        "kernel_image": str(kernel),
        "base": str(args.output),
        "development_base": str(args.dev_base),
        "install_run": str(install_run),
        "smoke_run": str(smoke_run),
        "created": utc_now(),
    }
    (smoke_run / "cachyos-base.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"CachyOS base created and direct-boot tested: {args.output}")
    print(f"Provisioning summary: {smoke_run / 'cachyos-base.json'}")


def main() -> None:
    vm = Path.home() / "cfs-repro-vm"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dev-base", type=Path, default=vm / "dev-base.qcow2")
    parser.add_argument("--output", type=Path, default=vm / "cachyos-base.qcow2")
    parser.add_argument("--run-parent", type=Path, default=Path(os.environ.get("RUN_PARENT", vm / "runs")))
    parser.add_argument("--root-password-file", type=Path)
    parser.add_argument("--env-file", type=Path, help="dotenv file containing CFS_REPRO_ROOT_PASSWORD (default: .env when present)")
    parser.add_argument("--non-interactive", action="store_true")
    parser.add_argument("--no-sudo", action="store_true", help="run without host sudo; valid because provisioning attaches no physical devices")
    parser.add_argument("--timeout", type=float, default=1800, help="timeout for each boot in seconds (default: 1800)")
    parser.add_argument("--login-timeout", type=float, default=300, help="login and guest-command timeout before a result (default: 300)")
    args = parser.parse_args()
    args.dev_base = args.dev_base.resolve()
    args.output = args.output.resolve()
    args.run_parent = args.run_parent.resolve()
    if args.timeout <= 0 or args.login_timeout <= 0:
        parser.error("timeouts must be positive")
    try:
        create_base(args)
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"Could not create the CachyOS base: {error}")
    except KeyboardInterrupt:
        raise SystemExit("Interrupted; QEMU was stopped and provisioning logs were preserved.")


if __name__ == "__main__":
    main()
