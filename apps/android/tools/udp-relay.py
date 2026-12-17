#!/usr/bin/env python3
"""UDP relay in front of the Android emulator's port forward.

`adb emu redir add udp:HOST:GUEST` delivers datagrams into the emulator, but
the guest's replies come back from a random host port instead of HOST. QUIC
(rightly) ignores packets from an address it did not connect to, so a
receiver in the emulator never completes the handshake.

This relay listens on LISTEN (default 0.0.0.0:47000), forwards each client's
datagrams to TARGET (default 127.0.0.1:47001, the redirected port) from a
per-client socket, and sends whatever comes back on that socket to the client
from LISTEN, so the client always sees one consistent address.

    adb emu redir add udp:47001:47000
    python3 apps/android/tools/udp-relay.py
    echosync send 127.0.0.1:47000 --pin ...
"""

import argparse
import selectors
import socket
import time


def addr(s: str):
    host, port = s.rsplit(":", 1)
    return host, int(port)


errors = 0


def send(sock, data, dest):
    """Sends a datagram; a failure loses it, like the network would.

    In WSL's mirrored networking mode a send can fail with "Network is
    unreachable" for a moment; that must not end the relay."""
    global errors
    try:
        sock.sendto(data, dest)
    except OSError as e:
        errors += 1
        if errors <= 5 or errors % 1000 == 0:
            print(f"send to {dest[0]}:{dest[1]} failed ({errors} so far): {e}", flush=True)


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--listen", type=addr, default=("0.0.0.0", 47000))
    p.add_argument("--target", type=addr, default=("127.0.0.1", 47001))
    p.add_argument("--idle", type=float, default=60.0, help="seconds before a client is forgotten")
    a = p.parse_args()

    sel = selectors.DefaultSelector()
    front = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    front.bind(a.listen)
    sel.register(front, selectors.EVENT_READ, None)
    clients = {}  # client addr -> [upstream socket, last activity]
    print(f"relaying {a.listen[0]}:{a.listen[1]} -> {a.target[0]}:{a.target[1]}", flush=True)

    while True:
        for key, _ in sel.select(timeout=5):
            if key.data is None:
                data, client = front.recvfrom(65535)
                entry = clients.get(client)
                if entry is None:
                    up = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                    up.bind(("127.0.0.1", 0))
                    sel.register(up, selectors.EVENT_READ, client)
                    entry = clients[client] = [up, 0.0]
                    print(f"new client {client[0]}:{client[1]}", flush=True)
                entry[1] = time.monotonic()
                send(entry[0], data, a.target)
            else:
                client = key.data
                data, _ = key.fileobj.recvfrom(65535)
                send(front, data, client)
                clients[client][1] = time.monotonic()
        now = time.monotonic()
        for client, (up, last) in list(clients.items()):
            if now - last > a.idle:
                sel.unregister(up)
                up.close()
                del clients[client]


if __name__ == "__main__":
    main()
