"""Length-prefixed JSON frames on a dedicated control fd.

Wire format: a 4-byte big-endian unsigned length, then that many bytes of
UTF-8 JSON encoding one object. Frames larger than MAX_FRAME are refused in
both directions. The control fd is separate from fds 0/1/2, so nothing user
code prints or a child process writes can land inside a frame.
"""

import json
import os
import struct
import threading

MAX_FRAME = 16 * 1024 * 1024
_HEADER = struct.Struct(">I")
_ENCODER = json.JSONEncoder(separators=(",", ":"), ensure_ascii=False)


class ProtocolError(Exception):
    """The peer sent, or the caller tried to send, an invalid frame."""


def encode_frame(message):
    body = _ENCODER.encode(message).encode("utf-8")
    if len(body) > MAX_FRAME:
        raise ProtocolError(f"frame of {len(body)} bytes exceeds the {MAX_FRAME} byte limit")
    return _HEADER.pack(len(body)) + body


def decode_body(body):
    try:
        message = json.loads(body)
    except (UnicodeDecodeError, ValueError) as error:
        raise ProtocolError(f"frame is not valid JSON: {error}") from None
    if not isinstance(message, dict):
        raise ProtocolError("frame must encode a JSON object")
    return message


class FrameReader:
    """Blocking reader. `read()` returns a message, or None on clean EOF."""

    def __init__(self, fd):
        self.fd = fd
        self._buf = bytearray()

    def _fill(self, size):
        while len(self._buf) < size:
            chunk = os.read(self.fd, max(65536, size - len(self._buf)))
            if not chunk:
                if self._buf:
                    raise ProtocolError(f"EOF inside a frame ({len(self._buf)} of {size} bytes)")
                return False
            self._buf += chunk
        return True

    def read(self):
        if not self._fill(_HEADER.size):
            return None
        (length,) = _HEADER.unpack_from(self._buf)
        if length > MAX_FRAME:
            raise ProtocolError(f"incoming frame of {length} bytes exceeds the {MAX_FRAME} byte limit")
        self._fill(_HEADER.size + length)
        body = bytes(self._buf[_HEADER.size:_HEADER.size + length])
        del self._buf[:_HEADER.size + length]
        return decode_body(body)


class FrameWriter:
    """Thread-safe writer; each frame is written whole under one lock.

    `guard` is an optional context manager factory entered around the raw
    write, so the worker can defer asynchronous cancellation until the frame
    is complete and the stream can never be left with half a frame.
    """

    def __init__(self, fd, guard=None):
        self.fd = fd
        self._lock = threading.Lock()
        self._guard = guard

    def write(self, message):
        data = encode_frame(message)
        if self._guard is None:
            with self._lock:
                self._write_all(data)
        else:
            with self._guard(), self._lock:
                self._write_all(data)

    def _write_all(self, data):
        view = memoryview(data)
        while view:
            written = os.write(self.fd, view)
            if written <= 0:
                raise BrokenPipeError("control channel closed")
            view = view[written:]
