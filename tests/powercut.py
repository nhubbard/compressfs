#!/usr/bin/env python3
"""Kill the disposable QEMU guest immediately after its durability-test marker."""
import os
import selectors
import signal
import subprocess
import sys
import time

deadline = time.monotonic() + float(sys.argv[1])
cut_marker = sys.argv[2].encode("ascii")
vm = subprocess.Popen(
    sys.argv[3:], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True
)
marker = False
with selectors.DefaultSelector() as selector:
    selector.register(vm.stdout, selectors.EVENT_READ)
    pending = b""
    try:
        while not marker:
            wait = deadline - time.monotonic()
            if wait <= 0 or not selector.select(wait):
                break
            chunk = os.read(vm.stdout.fileno(), 4096)
            if not chunk:
                break
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
            lines = (pending + chunk).split(b"\n")
            pending = lines.pop()
            marker = any(line.rstrip(b"\r") == cut_marker for line in lines)
    finally:
        if vm.poll() is None:
            os.killpg(vm.pid, signal.SIGKILL)
        vm.wait()
if not marker or vm.returncode != -signal.SIGKILL:
    sys.exit("QEMU did not reach the requested durability-test marker")
