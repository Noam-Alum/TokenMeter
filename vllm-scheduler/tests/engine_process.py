"""Runs the plugin in a process of its own, for tests of the real TokenMeter.

usage: engine_process.py VLLM_SOURCE < commands

Commands, one per line: ``add REQUEST_ID MAX_TOKENS`` and ``abort REQUEST_ID``.
Prints ``ended REQUEST_ID TOKENS`` for each request that ran to its end. Stops
at the end of its input.
"""

import queue
import sys
import threading
import time
from pathlib import Path

import upstream

STEP_SECS = 0.002


def main() -> None:
    upstream.install(Path(sys.argv[1]))
    from engine import Engine
    from tokenmeter_scheduler.link import Link

    engine = Engine(step_secs=STEP_SECS, link=Link)
    commands: queue.Queue = queue.Queue()

    def read() -> None:
        for line in sys.stdin:
            commands.put(line.split())
        commands.put(["stop"])

    threading.Thread(target=read, daemon=True).start()
    reported: set[str] = set()
    while True:
        busy = engine.scheduler.has_requests()
        try:
            command, *arguments = commands.get(timeout=STEP_SECS if busy else None)
        except queue.Empty:
            pass
        else:
            if command == "stop":
                return
            if command == "add":
                engine.add(arguments[0], max_tokens=int(arguments[1]))
            elif command == "abort":
                engine.abort(arguments[0])
        if engine.scheduler.has_requests():
            engine.step()
        else:
            engine.now = max(engine.now, time.monotonic())
        for name in engine.ended.keys() - reported:
            reported.add(name)
            print("ended", name, len(engine.outputs[name]), flush=True)


if __name__ == "__main__":
    main()
