"""Predict the RX queue of each recorded flow with a Toeplitz model and compare variants.

Usage: python3 toeplitz.py results/ports-c128.txt <client-ip> <server-ip> <server-port>
"""
import ipaddress, sys
KEY = bytes.fromhex("6d5a56da255b0ec24167253d43a38fb0d0ca2bcbae7b30b477cb2da38030f20c6a42b73bbeac01fa")
QUEUES, TABLE = 4, 128

def toeplitz(data, key=KEY):
    k = int.from_bytes(key, "big"); kbits = len(key) * 8; h = 0
    for i, byte in enumerate(data):
        for b in range(8):
            if byte & (0x80 >> b):
                h ^= (k >> (kbits - 32 - (i * 8 + b))) & 0xFFFFFFFF
    return h

def verify():
    # Microsoft RSS verification suite, IPv4 with TCP ports (src 66.9.149.187:2794 -> dst 161.142.100.80:1766).
    data = ipaddress.ip_address("66.9.149.187").packed + ipaddress.ip_address("161.142.100.80").packed + (2794).to_bytes(2, "big") + (1766).to_bytes(2, "big")
    assert toeplitz(data) == 0x51CCC178, hex(toeplitz(data))
    assert toeplitz(data[:8]) == 0x323E8FC2, hex(toeplitz(data[:8]))

def main():
    verify()
    ports = [int(l) for l in open(sys.argv[1]) if l.strip()]
    cip, sip, sport = ipaddress.ip_address(sys.argv[2]).packed, ipaddress.ip_address(sys.argv[3]).packed, int(sys.argv[4])
    variants = {
        "L3+L4, low 7 bits":      lambda p: toeplitz(cip + sip + p.to_bytes(2, "big") + sport.to_bytes(2, "big")) & (TABLE - 1),
        "L3+L4, high 7 bits":     lambda p: toeplitz(cip + sip + p.to_bytes(2, "big") + sport.to_bytes(2, "big")) >> 25,
        "L3+L4 sorted, low bits": lambda p: toeplitz(max(cip, sip) + min(cip, sip) + max(p, sport).to_bytes(2, "big") + min(p, sport).to_bytes(2, "big")) & (TABLE - 1),
        "L3 only":                lambda p: toeplitz(cip + sip) & (TABLE - 1),
    }
    print(f"{len(ports)} flows from {sys.argv[2]} to {sys.argv[3]}:{sport}; table entry i -> queue i % {QUEUES}")
    for name, idx in variants.items():
        counts = [0] * QUEUES
        for p in ports:
            counts[idx(p) % QUEUES] += 1
        print(f"  {name:24} " + "  ".join(f"q{q} {c / len(ports) * 100:5.1f}%" for q, c in enumerate(counts)))

main()
