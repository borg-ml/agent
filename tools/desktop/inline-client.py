#!/usr/bin/env python3
"""Bind ffi_client to the Grail implementation on targets without --staticlib.

Run on a private source tree. Lower the same C ABI as on Linux (a slice is
address + length, an out parameter is an address), without a second runtime.
"""
import re
import sys
from pathlib import Path

src = Path(sys.argv[1])
client = src / 'client/borg_client.grl'
ffi = src / 'ffi/ffi_client.grl'
impl = client.read_text().replace('module main;', 'module borg_client;')
client.write_text(impl.replace('pub extern "C" fn ', 'pub fn '))
addresses = {}


def wrapper(match):
    name, params, result = match.groups()
    args = []
    setup = ""
    for arg in params.split(','):
        field, kind = map(str.strip, arg.strip().split(':'))
        if kind in ('i32', 'u32', 'u64'):
            args.append(field)
            continue
        if kind == 'BorgClientConfig':
            params = params.replace(': BorgClientConfig', ': &BorgClientConfig')
            field += '.cptr()'
            kind = 'CPtr'
        ident = addresses.setdefault(kind, f'addr_{len(addresses)}')
        if kind.startswith('&mut '):
            field = '&mut ' + field
        args.append(f'{ident}({field})')
        if kind.endswith('[u8]'):
            size = field.removeprefix('&mut ')
            setup += f'{size}_size := {size}.len(); '
            args.append(f'{size}_size')
    call = f'borg_client::{name}({", ".join(args)})'
    return f'pub fn {name}({params}){result} {{ {setup}unsafe {{ {call} }} }}'


main = src / 'bin/borg_main.grl'
main.write_text(re.sub(r'(ffi_client::borg_client_new(?:_pairing)?\()cfgc,',
                       r'\1&cfgc,', main.read_text()))
bindings = re.sub(r'pub extern "C" lib "borg_client" fn (\w+)\(([^)]*)\)([^;]*);',
                  wrapper, ffi.read_text())
# One-word pointer casts. Slices already pass their length as the second word.
helpers = ['use borg_client;']
for kind, ident in addresses.items():
    helpers.append(f'extern "C" lib "c" as "borg_client_addr" fn {ident}(p: {kind}) -> u64;')
ffi.write_text(bindings.replace('extern "C" lib "borg_client";', '\n'.join(helpers)))
