#!/usr/bin/env python3
"""Boot the reproduction VM, run the import, and preserve crash evidence."""

import argparse
import json
import os
import queue
import re
import selectors
import shlex
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

from import_repro_common import connect_socket, guest_password, stop_qemu, utc_now


FAULT_PATTERNS = {
    "kernel-panic": re.compile(rb"Kernel panic(?: - not syncing)?"),
    "kernel-bug": re.compile(rb"(?:kernel BUG at |BUG: unable to handle |Oops:|invalid opcode:)"),
    "protection-fault": re.compile(rb"general protection fault|unable to handle (?:kernel )?(?:NULL pointer|paging request|page fault)"),
    "sanitizer": re.compile(rb"KASAN:|UBSAN:"),
    "watchdog": re.compile(rb"watchdog: BUG:"),
    "hung-task": re.compile(rb"INFO: task .* blocked for more than"),
}
RESULT_PATTERN = re.compile(rb"CFS_IMPORT_REPRO_RESULT=([0-9]+)")
SESSION_RESULT_PATTERN = re.compile(rb"CFS_IMPORT_REPRO_SESSION_STATUS=([0-9]+)")
HEARTBEAT_PATTERN = re.compile(rb"CFS_IMPORT_REPRO_HEARTBEAT=([0-9]+)")
ROOT_PROMPT_PATTERN = re.compile(rb"\[root@[^\]\r\n]+\][^\r\n]*# ")
TMUX_PROMPT_PATTERN = re.compile(rb"\[root@[^\]\r\n]+ compressfs\]# ")


def guest_replay_command(heartbeat_interval: float) -> str:
    forwarded = {"CFS_BUFFER_MIB": "4096"}
    for name in ("BUILD_JOBS", "CFS_SOURCE_TIMEOUT", "CFS_READERS", "CFS_JOBS", "CFS_BUFFER_MIB", "CFS_MOUNT_OPTIONS", "CFS_MODULE_PARAMS"):
        if name in os.environ:
            forwarded[name] = os.environ[name]
    assignments = " ".join(f"{name}={shlex.quote(value)}" for name, value in forwarded.items())
    replay = "bash /root/compressfs/tools/run-import-repro-guest.sh --overwrite-cfs-target"
    if assignments:
        replay = f"{assignments} {replay}"
    interval = shlex.quote(str(heartbeat_interval))
    return (
        "( while :; do printf '\\nCFS_IMPORT_REPRO_HEARTBEAT=%s\\n' \"$SECONDS\"; "
        f"sleep {interval}; done ) & heartbeat_pid=$!; "
        f"{replay}; status=$?; "
        "kill \"$heartbeat_pid\" 2>/dev/null; wait \"$heartbeat_pid\" 2>/dev/null; "
        "printf '\\nCFS_ZSTDIO_PANE_BEGIN\\n'; "
        "tmux capture-pane -a -p -S -200 -t cfs-repro:zstdio 2>/dev/null || true; "
        "printf '\\nCFS_ZSTDIO_PANE_END\\n'; "
        "printf '\\nCFS_ZSTDIO_LOG_BEGIN\\n'; "
        "cat /var/log/cfs-repro/zstdio.log 2>/dev/null || true; "
        "printf '\\nCFS_ZSTDIO_LOG_END\\n'; "
        "printf '\\nCFS_ZSTDIO_STATE_BEGIN\\n'; "
        "findmnt -R /root/grh-verification 2>/dev/null || true; "
        "ps -eo pid,stat,wchan:32,args | grep '[z]stdio_fuse' || true; "
        "printf '\\nCFS_ZSTDIO_STATE_END\\n'; "
        "printf '\\nCFS_IMPORT_REPRO_RESULT=%s\\n' \"$status\"; "
        "sync; poweroff"
    )


def write_summary(run: Path, summary: dict, transcript: bytes) -> None:
    (run / "automation.json").write_text(json.dumps(summary, indent=2) + "\n")
    if summary["faults"]:
        (run / "fault.log").write_bytes(transcript[-4 * 1024 * 1024:])


def capture_gdb(run: Path, vmlinux: Path | None, log_name: str = "gdb.log") -> str | None:
    if vmlinux is None:
        return "No matching vmlinux was configured; use --vmlinux to enable GDB capture."
    if not vmlinux.is_file():
        return f"Matching vmlinux does not exist: {vmlinux}"
    socket = shlex.quote(str(run / "gdb.sock"))
    module = run / "artifacts" / "compressfs.ko"
    address_file = run / "artifacts" / "compressfs.text-address"
    module_command = []
    if module.is_file() and address_file.is_file():
        address = address_file.read_text().strip()
        if re.fullmatch(r"0x[0-9a-fA-F]+", address):
            module_command = ["-ex", f"add-symbol-file {shlex.quote(str(module))} {address}"]
    command = [
        "gdb", "--batch",
        "-ex", "set debuginfod enabled off",
        "-ex", "set pagination off",
        "-ex", "set confirm off",
        "-ex", f"file {shlex.quote(str(vmlinux))}",
        *module_command,
        "-ex", f"target remote | socat - UNIX-CONNECT:{socket}",
        "-ex", "info threads",
        "-ex", "thread apply all bt",
        "-ex", "thread apply all info registers",
        "-ex", "detach",
    ]
    try:
        result = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=120, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        (run / log_name).write_text(f"GDB capture failed: {error}\n")
        return f"GDB capture failed: {error}"
    (run / log_name).write_text(result.stdout)
    if result.returncode:
        return f"GDB exited with status {result.returncode}; inspect {log_name}."
    return None


def matching_vmlinux(args: argparse.Namespace) -> Path | None:
    if args.vmlinux:
        return args.vmlinux
    if not args.kernel_image:
        return None
    build = args.kernel_image.parent / "build" / "vmlinux"
    return build if build.is_file() else args.kernel_image.with_name("vmlinux")


def automate(args: argparse.Namespace) -> int:
    if not args.no_sudo:
        sudo = ["sudo"]
        if args.non_interactive:
            sudo.append("-n")
        subprocess.run([*sudo, "-v"], check=True)
    password = guest_password(args.root_password_file, args.env_file, args.non_interactive)

    tool_dir = Path(__file__).resolve().parent
    launcher = tool_dir / "start-import-repro-run.sh"
    command = [str(launcher), str(args.base), str(args.target), str(args.source)]
    environment = os.environ.copy()
    environment["VM_SERIAL_SOCKET"] = "1"
    if args.no_sudo:
        environment["CFS_REPRO_NO_SUDO"] = "1"
    if args.kernel_image:
        environment["VM_KERNEL_IMAGE"] = str(args.kernel_image.resolve())
    started = utc_now()
    start_time = time.monotonic()
    process = subprocess.Popen(
        command,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=None,
        text=True,
        env=environment,
        start_new_session=True,
    )
    run = None
    serial = None
    output_lines = queue.Queue()

    def pump_launcher_output() -> None:
        assert process.stdout is not None
        with process.stdout:
            for line in process.stdout:
                print(line, end="", flush=True)
                output_lines.put(line)
        output_lines.put(None)

    output_thread = threading.Thread(target=pump_launcher_output, daemon=True)
    output_thread.start()
    transcript = bytearray()
    recent = bytearray()
    faults = set()
    result = None
    last_heartbeat = None
    heartbeat_sequence = None
    heartbeat_window = bytearray()
    hang_detected = False
    outcome = "automation-error"
    error = None
    gdb_error = None
    gdb_logs = []
    try:
        while True:
            try:
                line = output_lines.get(timeout=1)
            except queue.Empty:
                if time.monotonic() - start_time > args.timeout:
                    raise TimeoutError("Launcher did not print a run directory before the overall timeout.")
                if process.poll() is not None:
                    raise RuntimeError(f"Launcher exited with status {process.returncode} before printing a run directory.")
                continue
            if line is None:
                raise RuntimeError(f"Launcher exited with status {process.wait()} before printing a run directory.")
            if line.startswith("Run directory: "):
                run = Path(line.removeprefix("Run directory: ").strip())
                break

        serial = connect_socket(run / "serial.sock", process, start_time + args.timeout)
        login_deadline = time.monotonic() + args.login_timeout
        selector = selectors.DefaultSelector()
        selector.register(serial, selectors.EVENT_READ)
        stage = "login"
        session_status = None
        detach_sent = False
        first_fault_time = None
        result_time = None
        driver_log = (run / "automation.log").open("wb", buffering=0)
        try:
            while True:
                now = time.monotonic()
                if now - start_time > args.timeout:
                    raise TimeoutError(f"Run exceeded the {args.timeout}-second timeout.")
                if stage != "replay" and now > login_deadline:
                    raise TimeoutError("Guest login or session setup timed out.")
                if result_time is not None and now - result_time > 120:
                    print("Guest did not power off after the import; stopping QEMU.", file=sys.stderr, flush=True)
                    break
                if stage == "replay" and result is None and last_heartbeat is not None and now - last_heartbeat > args.heartbeat_timeout:
                    hang_detected = True
                    faults.add("heartbeat-timeout")
                    error = f"No guest heartbeat for {now - last_heartbeat:.1f} seconds; the kernel may be completely hung."
                    print(error, file=sys.stderr, flush=True)
                    first_fault_time = now
                    last_heartbeat = None
                if first_fault_time is not None and now - first_fault_time >= args.crash_grace:
                    print("Kernel fault or hang captured; stopping QEMU and preserving the serial log.", file=sys.stderr, flush=True)
                    break
                if process.poll() is not None:
                    break
                events = selector.select(timeout=0.5)
                for _key, _mask in events:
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
                    driver_log.write(chunk)
                    transcript.extend(chunk)
                    if len(transcript) > 4 * 1024 * 1024:
                        del transcript[:-4 * 1024 * 1024]
                    recent.extend(chunk)
                    if len(recent) > 65536:
                        del recent[:-65536]
                    heartbeat_window.extend(chunk)
                    if len(heartbeat_window) > 256:
                        del heartbeat_window[:-256]
                    heartbeat_matches = list(HEARTBEAT_PATTERN.finditer(heartbeat_window))
                    if heartbeat_matches:
                        sequence = int(heartbeat_matches[-1].group(1))
                        if heartbeat_sequence is None or sequence > heartbeat_sequence:
                            heartbeat_sequence = sequence
                            last_heartbeat = time.monotonic()
                    for name, pattern in FAULT_PATTERNS.items():
                        if name not in faults and pattern.search(recent):
                            faults.add(name)
                            if name == "hung-task":
                                log_name = "gdb-hung-task.log"
                                print(f"Hung-task warning captured; saving {log_name} and resuming the guest.", file=sys.stderr, flush=True)
                                warning_error = capture_gdb(run, matching_vmlinux(args), log_name)
                                gdb_logs.append(log_name)
                                if warning_error:
                                    gdb_error = "; ".join(filter(None, (gdb_error, warning_error)))
                                    print(warning_error, file=sys.stderr, flush=True)
                                if stage == "replay" and result is None:
                                    last_heartbeat = time.monotonic()
                            elif first_fault_time is None:
                                first_fault_time = time.monotonic()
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
                        serial.sendall(
                            b"mkdir -p /run/cfs-kit && modprobe 9pnet_virtio && "
                            b"{ mountpoint -q /run/cfs-kit || mount -t 9p -o ro,trans=virtio,version=9p2000.L,msize=1048576 cfs-kit /run/cfs-kit; } && "
                            b"bash /run/cfs-kit/start-import-repro-guest.sh; "
                            b"printf '\\nCFS_IMPORT_REPRO_SESSION_STATUS=%s\\n' \"$?\"\n"
                        )
                        recent.clear()
                        stage = "session"
                    elif stage == "session" and not detach_sent and TMUX_PROMPT_PATTERN.search(recent):
                        serial.sendall(b"\x02d")
                        detach_sent = True
                        recent.clear()
                    elif stage == "session" and (match := SESSION_RESULT_PATTERN.search(recent)):
                        session_status = int(match.group(1))
                        if session_status == 0:
                            serial.sendall(guest_replay_command(args.heartbeat_interval).encode() + b"\n")
                            last_heartbeat = time.monotonic()
                            stage = "replay"
                        else:
                            serial.sendall(f"printf '\\nCFS_IMPORT_REPRO_RESULT={session_status}\\n'; sync; poweroff\n".encode())
                            stage = "replay"
                        recent.clear()
                    if stage == "replay" and result is None and (match := RESULT_PATTERN.search(recent)):
                        result = int(match.group(1))
                        result_time = time.monotonic()
        finally:
            driver_log.close()
            selector.close()
    except (OSError, RuntimeError, TimeoutError, ValueError, KeyError) as caught:
        error = str(caught)
        print(f"Automation error: {error}", file=sys.stderr, flush=True)
    finally:
        if serial is not None:
            serial.close()
        if run is not None:
            if faults and process.poll() is None:
                vmlinux = matching_vmlinux(args)
                final_gdb_error = capture_gdb(run, vmlinux)
                gdb_logs.append("gdb.log")
                if final_gdb_error:
                    gdb_error = "; ".join(filter(None, (gdb_error, final_gdb_error)))
                    print(final_gdb_error, file=sys.stderr, flush=True)
            stop_qemu(run, process)
        else:
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        try:
            process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        output_thread.join(timeout=5)

    if hang_detected:
        outcome = "kernel-hang"
    elif faults:
        outcome = "kernel-fault"
    elif error is not None:
        outcome = "automation-error"
    elif result is None:
        outcome = "automation-error"
        error = f"QEMU exited with status {process.returncode} before reporting an import result."
    elif result != 0:
        outcome = "import-failed"
    elif process.returncode == 0:
        outcome = "passed"
    else:
        outcome = "automation-error"
        error = f"QEMU exited unexpectedly with status {process.returncode}."

    return_code = {"passed": 0, "import-failed": 1, "automation-error": 3, "kernel-fault": 4, "kernel-hang": 4}[outcome]
    if run is not None:
        summary = {
            "outcome": outcome,
            "error": error,
            "started": started,
            "finished": utc_now(),
            "duration_seconds": round(time.monotonic() - start_time, 3),
            "run_directory": str(run),
            "base": str(args.base.resolve()),
            "target": str(args.target.resolve()),
            "source": str(args.source.resolve()),
            "kernel_image": str(args.kernel_image.resolve()) if args.kernel_image else None,
            "vmlinux": str(matching_vmlinux(args).resolve()) if matching_vmlinux(args) else None,
            "gdb_log": str(run / "gdb.log") if (run / "gdb.log").exists() else None,
            "gdb_logs": [str(run / name) for name in gdb_logs],
            "gdb_error": gdb_error,
            "host_sudo": not args.no_sudo,
            "import_exit_status": result,
            "qemu_exit_status": process.returncode,
            "last_heartbeat_sequence": heartbeat_sequence,
            "heartbeat_timeout_seconds": args.heartbeat_timeout,
            "faults": sorted(faults),
        }
        write_summary(run, summary, bytes(transcript))
        print(f"Automation outcome: {outcome}; summary: {run / 'automation.json'}", flush=True)
    return return_code


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path, help="development-base QCOW2 image")
    parser.add_argument("target", type=Path, help="dedicated physical partition to overwrite")
    parser.add_argument("source", type=Path, help="quiescent source directory")
    parser.add_argument("--root-password-file", type=Path, help="file containing only the guest root password")
    parser.add_argument("--env-file", type=Path, help="dotenv file containing CFS_REPRO_ROOT_PASSWORD (default: .env when present)")
    parser.add_argument("--kernel-image", type=Path, help="boot this host kernel image instead of the guest's GRUB kernel")
    parser.add_argument("--vmlinux", type=Path, help="matching uncompressed kernel ELF for automatic GDB capture (default: vmlinux beside --kernel-image)")
    parser.add_argument("--non-interactive", action="store_true", help="disable all prompts; requires cached or passwordless sudo and a configured guest password")
    parser.add_argument("--no-sudo", action="store_true", help="run QEMU as the current user; requires read/write access to the dedicated target")
    parser.add_argument("--overwrite-cfs-target", action="store_true", required=True, help="confirm that the target partition is dedicated to this destructive test")
    parser.add_argument("--timeout", type=float, default=6 * 60 * 60, help="overall run timeout in seconds (default: 21600)")
    parser.add_argument("--login-timeout", type=float, default=300, help="boot, login, and session timeout in seconds (default: 300)")
    parser.add_argument("--crash-grace", type=float, default=10, help="seconds to collect output after a kernel fault (default: 10)")
    parser.add_argument("--heartbeat-interval", type=float, default=10, help="seconds between guest liveness markers (default: 10)")
    parser.add_argument("--heartbeat-timeout", type=float, default=120, help="seconds without a new heartbeat before declaring a kernel hang (default: 120)")
    args = parser.parse_args()
    if args.timeout <= 0 or args.login_timeout <= 0 or args.crash_grace < 0:
        parser.error("timeouts must be positive and --crash-grace cannot be negative")
    if args.heartbeat_interval < 1 or args.heartbeat_timeout <= args.heartbeat_interval:
        parser.error("--heartbeat-interval must be at least 1 and --heartbeat-timeout must be longer")
    try:
        raise SystemExit(automate(args))
    except KeyboardInterrupt:
        raise SystemExit("Interrupted; QEMU was stopped and any available logs were preserved.")
    except (OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"Could not start the reproduction: {error}")


if __name__ == "__main__":
    main()
