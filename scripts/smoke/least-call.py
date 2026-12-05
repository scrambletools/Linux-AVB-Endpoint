"""For scripts/smoke/call.sh: gives the call input in an avb-endpointd
configuration `least_delay = <nanoseconds>`, as
EndpointConfig::set_call_least_delay would, and replaces the file whole so
the daemon's watch sees one change.

    python3 -I least-call.py <configuration> <nanoseconds>
"""

import os
import sys

path, least = sys.argv[1], int(sys.argv[2])
out, block = [], []


def flush():
    text = "\n".join(block)
    if 'direction = "in"' in text and "call = true" in text:
        at = max(i for i, line in enumerate(block) if line.strip() == "call = true")
        block.insert(at + 1, f"least_delay = {least}")
    out.extend(block)


for line in open(path).read().split("\n"):
    if line.startswith("["):
        flush()
        block.clear()
    block.append(line)
flush()
with open(path + ".new", "w") as new:
    new.write("\n".join(out))
os.replace(path + ".new", path)
