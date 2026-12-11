#!/usr/bin/env python3
"""Request a clean guest shutdown over QMP."""

import argparse
import json
import socket
import time
from pathlib import Path


def shutdown(run: Path) -> None:
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(10)
        connection.connect(str(run / "qmp.sock"))
        with connection.makefile("rb") as messages:
            greeting = messages.readline()
            if not greeting or "QMP" not in json.loads(greeting):
                raise RuntimeError("Expected a QEMU monitor greeting.")

            for command in ("qmp_capabilities", "system_powerdown"):
                connection.sendall(
                    json.dumps({"execute": command, "id": command}).encode() + b"\n"
                )
                while line := messages.readline():
                    reply = json.loads(line)
                    if reply.get("id") != command:
                        continue
                    if "error" in reply:
                        raise RuntimeError(reply["error"]["desc"])
                    break
                else:
                    raise RuntimeError(f"QEMU disconnected before acknowledging {command}.")

            print("Guest shutdown requested. Waiting for QEMU to exit...", flush=True)
            deadline = time.monotonic() + 120
            while (remaining := deadline - time.monotonic()) > 0:
                connection.settimeout(remaining)
                if not messages.readline():
                    return
            raise TimeoutError("Timed out waiting for clean guest shutdown.")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_directory", type=Path)
    args = parser.parse_args()
    try:
        shutdown(args.run_directory)
    except (OSError, RuntimeError, ValueError, KeyError) as error:
        parser.exit(1, f"{error}\n")
    print("QEMU exited. The run directory and logs are preserved.")


if __name__ == "__main__":
    main()
