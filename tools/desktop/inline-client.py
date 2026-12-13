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
# A pointer's address as one word, through the C identity function for its kind: one C
# symbol has one prototype. Slices and records are viewed as a CPtr.
ADDRESS = {
    'CPtr': ('client_addr', 'borg_client_addr'),
    'CMutPtr': ('client_addr_mut', 'borg_client_addr_mut'),
    'CStr': ('client_addr_str', 'borg_client_addr_str'),
    '&mut CPtr': ('client_addr_slot', 'borg_client_addr_slot'),
}
helpers = {}


def address(field, kind):
    if kind not in ADDRESS:
        field += '.cptr()'
        kind = 'CPtr'
    name, symbol = ADDRESS[kind]
    helpers[kind] = f'extern "C" lib "c" as "{symbol}" fn {name}(p: {kind}) -> u64;'
    return f'{name}({field})'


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
        args.append(address(field, kind))
        if kind.endswith('[u8]'):
            setup += f'{field}_size := {field}.len(); '
            args.append(f'{field}_size')
    call = f'borg_client::{name}({", ".join(args)})'
    return f'pub fn {name}({params}){result} {{ {setup}unsafe {{ {call} }} }}'


main = src / 'bin/borg_main.grl'
main.write_text(re.sub(r'(ffi_client::borg_client_new(?:_pairing)?\()cfgc,',
                       r'\1&cfgc,', main.read_text()))
bindings = re.sub(r'pub extern "C" lib "borg_client" fn (\w+)\(([^)]*)\)([^;]*);',
                  wrapper, ffi.read_text())
ffi.write_text(bindings.replace('extern "C" lib "borg_client";',
                                '\n'.join(['use borg_client;', *helpers.values()])))
