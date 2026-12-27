#!/usr/bin/env python3
"""Disambiguate Grail's Linux-layout socket and HarfBuzz imports in private Win32 copies."""
import re
import sys
from pathlib import Path

# PE emission interns by symbol, not (library, symbol). These six also occur in
# Grail's native Winsock runtime, whose calls must keep going to ws2_32.dll.
conflict = re.compile(r'lib "c" as "(accept|bind|connect|getsockname|listen|setsockopt|shutdown)"')
hb = re.compile(r'lib "harfbuzz"')
hb_raster = re.compile(r'lib "harfbuzz-raster"')

for root in sys.argv[1:]:
    for path in Path(root).rglob('*.grl'):
        if path.is_symlink():
            continue
        source = path.read_text(encoding='utf-8')
        updated = conflict.sub(r'lib "c" as "borg_\1"', source)
        updated = hb.sub('lib "libharfbuzz-0"', updated)
        updated = hb_raster.sub('lib "libharfbuzz-raster-0"', updated)
        if updated != source:
            path.write_text(updated, encoding='utf-8')
