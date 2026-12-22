#!/usr/bin/env python3
"""Lightweight Wayland wire-protocol proxy with SCM_RIGHTS FD forwarding.

Tracks wl_display.get_registry -> wl_registry.bind("wl_compositor") ->
wl_compositor.create_surface -> wl_surface.commit (opcode 6) and
wl_surface.destroy (opcode 0) to measure real compositor commits and
first-commit latency without touching terminal source code.
"""

from __future__ import annotations

import array
import errno
import os
import selectors
import socket
import struct
import threading
import time
from dataclasses import dataclass, field
from typing import Dict, List, Optional, Set, Tuple

_HEADER_STRUCT = struct.Struct("<II")
_U32_STRUCT = struct.Struct("<I")
_ATTACH_STRUCT = struct.Struct("<Iii")
_MAX_RECV_BYTES = 65536
_MAX_FDS_PER_MSG = 64
_ANCILLARY_BUF_SIZE = socket.CMSG_SPACE(_MAX_FDS_PER_MSG * array.array("i").itemsize)


def _close_fds(fds: List[int]) -> None:
    for fd in fds:
        try:
            os.close(fd)
        except OSError:
            pass


def _align4(n: int) -> int:
    return (n + 3) & ~3


@dataclass
class CommitEvent:
    surface_id: int
    timestamp_ns: int
    commit_index: int


class WaylandClientTracker:
    """Stateful parser for client->server Wayland wire frames of one client."""

    def __init__(self, on_commit=None) -> None:
        self._buf = bytearray()
        self.registry_ids: Set[int] = set()
        self.compositor_ids: Set[int] = set()
        self.surface_ids: Set[int] = set()
        self.surface_has_buffer: Dict[int, bool] = {}
        self.commit_count: int = 0
        self.empty_commit_count: int = 0
        self.first_commit_ns: Optional[int] = None
        self.last_commit_ns: Optional[int] = None
        self._on_commit = on_commit

    def feed(self, data: bytes, timestamp_ns: Optional[int] = None) -> List[CommitEvent]:
        """Feed arbitrary byte chunk (may split or coalesce Wayland messages)."""
        if not data:
            return []
        self._buf.extend(data)
        events: List[CommitEvent] = []
        pos = 0
        buf = self._buf
        total = len(buf)

        while total - pos >= _HEADER_STRUCT.size:
            obj_id, size_op = _HEADER_STRUCT.unpack_from(buf, pos)
            msg_size = size_op >> 16
            opcode = size_op & 0xFFFF
            if msg_size < _HEADER_STRUCT.size or (msg_size & 3) != 0:
                # Malformed stream: resync is impossible on raw Wayland wire; stop parsing.
                self._buf.clear()
                return events
            if total - pos < msg_size:
                break
            payload_start = pos + _HEADER_STRUCT.size
            payload_end = pos + msg_size
            ev = self._handle_message(obj_id, opcode, buf[payload_start:payload_end], timestamp_ns)
            if ev is not None:
                events.append(ev)
            pos = payload_end

        if pos:
            del buf[:pos]
        return events

    def _handle_message(
        self,
        obj_id: int,
        opcode: int,
        payload: bytes | bytearray,
        timestamp_ns: Optional[int],
    ) -> Optional[CommitEvent]:
        # wl_display (id=1): get_registry (opcode=1) -> new_id: u32
        if obj_id == 1 and opcode == 1 and len(payload) == 4:
            (new_id,) = _U32_STRUCT.unpack_from(payload, 0)
            self.registry_ids.add(new_id)
            return None

        # wl_registry: bind (opcode=0) -> name: u32, interface: string, version: u32, new_id: u32
        if obj_id in self.registry_ids and opcode == 0 and len(payload) >= 16:
            offset = 4  # skip name: u32
            (str_len,) = _U32_STRUCT.unpack_from(payload, offset)
            offset += 4
            padded_len = _align4(str_len)
            if str_len >= 1 and offset + padded_len + 8 <= len(payload):
                raw_name = bytes(payload[offset : offset + str_len - 1])
                offset += padded_len
                if raw_name == b"wl_compositor":
                    # skip version: u32, read new_id: u32
                    (new_id,) = _U32_STRUCT.unpack_from(payload, offset + 4)
                    self.compositor_ids.add(new_id)
            return None

        # wl_compositor: create_surface (opcode=0) -> new_id: u32
        if obj_id in self.compositor_ids and opcode == 0 and len(payload) == 4:
            (new_id,) = _U32_STRUCT.unpack_from(payload, 0)
            self.surface_ids.add(new_id)
            return None

        # wl_surface
        if obj_id in self.surface_ids:
            if opcode == 0:  # destroy
                self.surface_ids.discard(obj_id)
                self.surface_has_buffer.pop(obj_id, None)
                return None
            if opcode == 1 and len(payload) == 12:  # attach(buffer_id: u32, x: i32, y: i32)
                buffer_id, _x, _y = _ATTACH_STRUCT.unpack_from(payload, 0)
                self.surface_has_buffer[obj_id] = buffer_id != 0
                return None
            if opcode == 6:  # commit
                if not self.surface_has_buffer.get(obj_id, False):
                    # Ignore bufferless xdg_shell handshake / unmapped commits.
                    self.empty_commit_count += 1
                    return None
                ts = timestamp_ns if timestamp_ns is not None else time.monotonic_ns()
                self.commit_count += 1
                if self.first_commit_ns is None:
                    self.first_commit_ns = ts
                self.last_commit_ns = ts
                ev = CommitEvent(
                    surface_id=obj_id,
                    timestamp_ns=ts,
                    commit_index=self.commit_count,
                )
                if self._on_commit is not None:
                    self._on_commit(ev)
                return ev

        return None


@dataclass
class _PendingChunk:
    data: bytearray
    fds: List[int] = field(default_factory=list)


@dataclass
class _ConnState:
    sock: socket.socket
    peer: Optional["_ConnState"] = None
    is_client: bool = False
    tracker: Optional[WaylandClientTracker] = None
    out_queue: List[_PendingChunk] = field(default_factory=list)
    closed: bool = False


class WaylandProxy:
    """Thread-backed non-blocking Wayland proxy preserving SCM_RIGHTS FDs."""

    def __init__(
        self,
        upstream_path: Optional[str] = None,
        socket_dir: Optional[str] = None,
        socket_name: Optional[str] = None,
    ) -> None:
        xdg = os.environ.get("XDG_RUNTIME_DIR", "")
        disp = os.environ.get("WAYLAND_DISPLAY", "wayland-0")
        if upstream_path is None:
            if os.path.isabs(disp):
                upstream_path = disp
            elif xdg:
                upstream_path = os.path.join(xdg, disp)
            else:
                upstream_path = ""
        self.upstream_path = upstream_path

        if socket_dir is None:
            socket_dir = xdg if xdg else "/tmp"
        self.socket_dir = socket_dir

        if socket_name is None:
            socket_name = f"axion-bench-{os.getpid()}-{time.monotonic_ns() & 0xFFFF:04x}"
        self.socket_name = socket_name
        self.socket_path = os.path.join(self.socket_dir, self.socket_name)

        self._listen_sock: Optional[socket.socket] = None
        self._wake_r: Optional[socket.socket] = None
        self._wake_w: Optional[socket.socket] = None
        self._selector: Optional[selectors.BaseSelector] = None
        self._thread: Optional[threading.Thread] = None
        self._stop_event = threading.Event()
        self._started = False

        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._commit_count = 0
        self._first_commit_ns: Optional[int] = None
        self._last_commit_ns: Optional[int] = None
        self._client_connections = 0
        self._forwarded_bytes_c2s = 0
        self._forwarded_bytes_s2c = 0
        self._forwarded_fds = 0
        self._errors: List[str] = []

    def _on_commit(self, ev: CommitEvent) -> None:
        with self._cond:
            self._commit_count += 1
            if self._first_commit_ns is None:
                self._first_commit_ns = ev.timestamp_ns
            self._last_commit_ns = ev.timestamp_ns
            self._cond.notify_all()

    @property
    def commit_count(self) -> int:
        with self._lock:
            return self._commit_count

    @property
    def first_commit_ns(self) -> Optional[int]:
        with self._lock:
            return self._first_commit_ns

    @property
    def last_commit_ns(self) -> Optional[int]:
        with self._lock:
            return self._last_commit_ns

    def reset_commits(self) -> None:
        with self._cond:
            self._commit_count = 0
            self._first_commit_ns = None
            self._last_commit_ns = None

    def wait_for_commit(self, min_count: int = 1, timeout: float = 10.0) -> Optional[int]:
        """Block until commit_count >= min_count or timeout; returns first_commit_ns."""
        deadline = time.monotonic() + timeout
        with self._cond:
            while self._commit_count < min_count:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self._cond.wait(timeout=remaining)
            return self._first_commit_ns

    def wait_for_commit_count(
        self, min_count: int, timeout: float = 0.5
    ) -> Optional[Tuple[int, Optional[int]]]:
        """Block until commit_count >= min_count; returns (commit_count, last_commit_ns)."""
        deadline = time.monotonic() + timeout
        with self._cond:
            while self._commit_count < min_count:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self._cond.wait(timeout=remaining)
            return self._commit_count, self._last_commit_ns

    def stats(self) -> Dict[str, Optional[int]]:
        with self._lock:
            return {
                "commit_count": self._commit_count,
                "first_commit_ns": self._first_commit_ns,
                "last_commit_ns": self._last_commit_ns,
                "client_connections": self._client_connections,
                "forwarded_bytes_c2s": self._forwarded_bytes_c2s,
                "forwarded_bytes_s2c": self._forwarded_bytes_s2c,
                "forwarded_fds": self._forwarded_fds,
            }

    def start(self) -> "WaylandProxy":
        if self._started:
            return self
        if not self.upstream_path or not os.path.exists(self.upstream_path):
            raise FileNotFoundError(
                f"Wayland upstream socket not found: {self.upstream_path!r}"
            )
        if os.path.exists(self.socket_path):
            os.unlink(self.socket_path)

        lsock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        lsock.bind(self.socket_path)
        lsock.listen(16)
        lsock.setblocking(False)
        self._listen_sock = lsock

        wake_r, wake_w = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
        wake_r.setblocking(False)
        wake_w.setblocking(False)
        self._wake_r = wake_r
        self._wake_w = wake_w

        self._selector = selectors.DefaultSelector()
        self._selector.register(lsock, selectors.EVENT_READ, data="accept")
        self._selector.register(wake_r, selectors.EVENT_READ, data="wake")

        self._stop_event.clear()
        self._thread = threading.Thread(
            target=self._run_loop, name=f"wl-proxy-{self.socket_name}", daemon=True
        )
        self._thread.start()
        self._started = True
        return self

    def stop(self) -> None:
        if not self._started:
            return
        self._stop_event.set()
        if self._wake_w is not None:
            try:
                self._wake_w.send(b"\x01")
            except OSError:
                pass
        if self._thread is not None:
            self._thread.join(timeout=3.0)
            self._thread = None
        if self._selector is not None:
            self._selector.close()
            self._selector = None
        for s in (self._listen_sock, self._wake_r, self._wake_w):
            if s is not None:
                try:
                    s.close()
                except OSError:
                    pass
        self._listen_sock = None
        self._wake_r = None
        self._wake_w = None
        if os.path.exists(self.socket_path):
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass
        self._started = False

    def __enter__(self) -> "WaylandProxy":
        return self.start()

    def __exit__(self, exc_type, exc, tb) -> None:
        self.stop()

    def _update_interest(self, conn: _ConnState) -> None:
        if conn.closed or self._selector is None:
            return
        events = selectors.EVENT_READ
        if conn.out_queue:
            events |= selectors.EVENT_WRITE
        try:
            self._selector.modify(conn.sock, events, data=conn)
        except (KeyError, ValueError, OSError):
            pass

    def _close_conn(self, conn: _ConnState) -> None:
        if conn.closed:
            return
        conn.closed = True
        if self._selector is not None:
            try:
                self._selector.unregister(conn.sock)
            except (KeyError, ValueError, OSError):
                pass
        try:
            conn.sock.close()
        except OSError:
            pass
        for chunk in conn.out_queue:
            _close_fds(chunk.fds)
            chunk.fds.clear()
        conn.out_queue.clear()

    def _close_pair(self, conn: _ConnState) -> None:
        peer = conn.peer
        self._close_conn(conn)
        if peer is not None and not peer.closed:
            # Flush remaining bytes if possible, otherwise close immediately.
            self._close_conn(peer)

    def _accept_client(self) -> None:
        assert self._listen_sock is not None and self._selector is not None
        while True:
            try:
                client_sock, _ = self._listen_sock.accept()
            except BlockingIOError:
                break
            except OSError:
                break
            client_sock.setblocking(False)

            upstream_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                upstream_sock.connect(self.upstream_path)
            except OSError as exc:
                with self._lock:
                    self._errors.append(f"upstream connect failed: {exc}")
                client_sock.close()
                upstream_sock.close()
                continue
            upstream_sock.setblocking(False)

            tracker = WaylandClientTracker(on_commit=self._on_commit)
            c_state = _ConnState(sock=client_sock, is_client=True, tracker=tracker)
            u_state = _ConnState(sock=upstream_sock, is_client=False)
            c_state.peer = u_state
            u_state.peer = c_state

            self._selector.register(client_sock, selectors.EVENT_READ, data=c_state)
            self._selector.register(upstream_sock, selectors.EVENT_READ, data=u_state)
            with self._lock:
                self._client_connections += 1

    def _recv_and_forward(self, conn: _ConnState) -> None:
        peer = conn.peer
        if peer is None or peer.closed:
            self._close_pair(conn)
            return

        while True:
            fds: List[int] = []
            try:
                data, ancdata, flags, _ = conn.sock.recvmsg(
                    _MAX_RECV_BYTES, _ANCILLARY_BUF_SIZE
                )
            except BlockingIOError:
                break
            except InterruptedError:
                continue
            except OSError:
                self._close_pair(conn)
                return

            for cmsg_level, cmsg_type, cmsg_data in ancdata:
                if cmsg_level == socket.SOL_SOCKET and cmsg_type == socket.SCM_RIGHTS:
                    arr = array.array("i")
                    valid_len = len(cmsg_data) - (len(cmsg_data) % arr.itemsize)
                    arr.frombytes(cmsg_data[:valid_len])
                    fds.extend(arr)

            if flags & getattr(socket, "MSG_CTRUNC", 0):
                _close_fds(fds)
                with self._lock:
                    self._errors.append("SCM_RIGHTS ancillary buffer truncated")
                self._close_pair(conn)
                return

            if not data and not fds:
                self._close_pair(conn)
                return

            if conn.is_client and conn.tracker is not None and data:
                conn.tracker.feed(data, timestamp_ns=time.monotonic_ns())
                with self._lock:
                    self._forwarded_bytes_c2s += len(data)
            elif not conn.is_client and data:
                with self._lock:
                    self._forwarded_bytes_s2c += len(data)

            if fds:
                with self._lock:
                    self._forwarded_fds += len(fds)

            peer.out_queue.append(_PendingChunk(data=bytearray(data), fds=fds))
            self._flush_out(peer)
            if peer.closed:
                return
            self._update_interest(peer)

    def _flush_out(self, conn: _ConnState) -> None:
        while conn.out_queue and not conn.closed:
            chunk = conn.out_queue[0]
            ancdata = []
            if chunk.fds:
                fd_bytes = array.array("i", chunk.fds).tobytes()
                ancdata.append((socket.SOL_SOCKET, socket.SCM_RIGHTS, fd_bytes))
            try:
                sent = conn.sock.sendmsg([chunk.data], ancdata)
            except BlockingIOError:
                break
            except InterruptedError:
                continue
            except OSError as exc:
                if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    break
                self._close_pair(conn)
                return

            if sent == 0 and chunk.data:
                break

            # On Unix stream sockets, ancillary FDs are transferred with the first byte sent.
            if chunk.fds:
                _close_fds(chunk.fds)
                chunk.fds.clear()

            if sent >= len(chunk.data):
                conn.out_queue.pop(0)
            else:
                del chunk.data[:sent]
                break

        if not conn.closed:
            self._update_interest(conn)

    def _run_loop(self) -> None:
        assert self._selector is not None
        conns: Set[int] = set()
        try:
            while not self._stop_event.is_set():
                try:
                    events = self._selector.select(timeout=0.5)
                except InterruptedError:
                    continue
                except OSError:
                    break

                for key, mask in events:
                    data = key.data
                    if data == "wake":
                        try:
                            key.fileobj.recv(1024)
                        except OSError:
                            pass
                        continue
                    if data == "accept":
                        self._accept_client()
                        continue
                    conn: _ConnState = data
                    conns.add(id(conn))
                    if mask & selectors.EVENT_READ and not conn.closed:
                        self._recv_and_forward(conn)
                    if mask & selectors.EVENT_WRITE and not conn.closed:
                        self._flush_out(conn)
        finally:
            # Close any still-registered client/upstream sockets cleanly.
            for key in list(self._selector.get_map().values()):
                if isinstance(key.data, _ConnState):
                    self._close_conn(key.data)
