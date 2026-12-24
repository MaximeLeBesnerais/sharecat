"""Embedded helper for legacy BlueZ. Own one Linux MGMT instance until stdin EOF."""
import ctypes
import os
import socket
import struct
import sys
import time

def command(op, data=b''):
    sock.sendall(struct.pack('<HHH', op, index, len(data)) + data)
    deadline = time.monotonic() + 2
    while True:
        sock.settimeout(max(0.001, deadline - time.monotonic()))
        if time.monotonic() >= deadline:
            raise TimeoutError('Bluetooth management timeout')
        packet = sock.recv(4096)
        event, adapter, size = struct.unpack_from('<HHH', packet)
        if adapter != index or event not in (1, 2) or size < 3:
            continue
        reply, status = struct.unpack_from('<HB', packet, 6)
        if reply != op:
            continue
        if status:
            raise RuntimeError(f'MGMT {op:#x} status {status}')
        return packet[9:]

if __name__ == '__main__':
    index = int(sys.argv[1])
    adv, scan = map(bytes.fromhex, sys.argv[2:])
    if len(adv) != 28 or len(scan) != 31 or scan[:4] != bytes.fromhex('1e16ffff'):
        raise ValueError('invalid MTA packet')
    sock = socket.socket(socket.AF_BLUETOOTH, socket.SOCK_RAW, socket.BTPROTO_HCI)
    # Python's HCI bind API cannot select HCI_CHANNEL_CONTROL.
    address = struct.pack('HHH', socket.AF_BLUETOOTH, 0xffff, 3)
    if ctypes.CDLL(None).bind(sock.fileno(), address, len(address)):
        raise OSError('cannot open Bluetooth control channel')
    if 'SUDO_UID' in os.environ:
        os.setgroups([])
        os.setgid(int(os.environ['SUDO_GID']))
        os.setuid(int(os.environ['SUDO_UID']))
    features = command(0x003d)
    # Avoid replacing a BlueZ-managed or another application's advertisement.
    instance = features[6]
    if not instance or features[7]:
        raise RuntimeError('advertising controller busy')
    # Connectable + managed flags. No secondary PHY, so both packets are legacy.
    params = struct.pack('<BIHHBB', instance, 0x09, 0, 0, len(adv), len(scan))
    command(0x003e, params + adv + scan)
    try:
        print('ready', flush=True)
        sys.stdin.buffer.read(1)
    finally:
        command(0x003f, bytes([instance]))
