#!/usr/bin/env python3
"""Disambiguate Grail's Linux-layout socket imports in a private Win32 source copy."""
import re
import sys
from pathlib import Path

# PE emission interns by symbol, not (library, symbol). These six also occur in
# Grail's native Winsock runtime, whose calls must keep going to ws2_32.dll.
conflict = re.compile(r'lib "c" as "(accept|bind|connect|getsockname|listen|setsockopt)"')
for path in Path(sys.argv[1]).rglob('*.grl'):
    if path.is_symlink():
        continue
    source = path.read_text(encoding='utf-8')
    updated = conflict.sub(r'lib "c" as "borg_\1"', source)
    if updated != source:
        path.write_text(updated, encoding='utf-8')
