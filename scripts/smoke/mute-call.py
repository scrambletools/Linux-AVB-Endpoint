"""For scripts/smoke/call.sh: marks the call output in an avb-endpointd
configuration `muted = true`, as EndpointConfig::set_call_muted would, and
replaces the file whole so the daemon's watch sees one change.

    python3 -I mute-call.py <configuration>
"""

import os
import sys

path = sys.argv[1]
out, block = [], []


def flush():
    text = "\n".join(block)
    if 'direction = "out"' in text and "call = true" in text:
        at = max(i for i, line in enumerate(block) if line.strip() == "call = true")
        block.insert(at + 1, "muted = true")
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
