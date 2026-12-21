#!/usr/bin/env python3
"""Minisign-compatible Ed25519 signer (no external Python dependencies).

WBOX-RS uses minisign-verify 0.3.0 in the kernel to verify plugin packages.
This tool produces signatures in the exact minisign text format so the kernel
needs only the verification half. Implements RFC 8032 Ed25519 + BLAKE2b-512,
matching minisign's default (non-prehashed) signature layout:

    untrusted comment: <text>
    base64(0x45 0x44 || keyid[8] || ed25519_sign(blake2b-512(message)))
    trusted comment: <text>
    base64(ed25519_sign(sig || trusted_comment))

Self-test uses RFC 8032 TEST 1 vector and must pass before any signing.
"""
import base64
import hashlib
import os
import sys
from pathlib import Path

P = 2 ** 255 - 19
L = 2 ** 252 + 27742317777372353535851937790883648493
D = -121665 * pow(121666, P - 2, P) % P
I = pow(2, (P - 1) // 4, P)


def xrecover(y: int) -> int:
    xx = (y * y - 1) * pow(D * y * y + 1, P - 2, P)
    x = pow(xx, (P + 3) // 8, P)
    if (x * x - xx) % P != 0:
        x = x * I % P
    if x % 2 != 0:
        x = P - x
    return x


BY = 4 * pow(5, P - 2, P) % P
BX = xrecover(BY)
B = (BX % P, BY % P)


def edwards(p1, p2):
    x1, y1 = p1
    x2, y2 = p2
    k = D * x1 * x2 * y1 * y2 % P
    x3 = (x1 * y2 + x2 * y1) * pow(1 + k, P - 2, P) % P
    y3 = (y1 * y2 + x1 * x2) * pow(1 - k, P - 2, P) % P
    return x3, y3


def scalarmult(pt, e: int):
    if e == 0:
        return (0, 1)
    q = scalarmult(pt, e // 2)
    q = edwards(q, q)
    if e & 1:
        q = edwards(q, pt)
    return q


def encodepoint(pt) -> bytes:
    x, y = pt
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def secretkey(seed: bytes):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:]


def publickey(sk) -> bytes:
    a, _ = sk
    return encodepoint(scalarmult(B, a))


def ed25519_sign(msg: bytes, sk) -> bytes:
    a, prefix = sk
    h = hashlib.sha512(prefix + msg).digest()
    r = int.from_bytes(h, "little") % L
    R = encodepoint(scalarmult(B, r))
    k = int.from_bytes(hashlib.sha512(R + publickey(sk) + msg).digest(), "little") % L
    S = (r + k * a) % L
    return R + S.to_bytes(32, "little")


def self_test() -> None:
    seed = bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
    want_pk = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    want_sig = (
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e0652249015"
        "55fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
    )
    sk = secretkey(seed)
    assert publickey(sk).hex() == want_pk, "Ed25519 public key vector failed"
    assert ed25519_sign(b"", sk).hex() == want_sig, "Ed25519 signature vector failed"


def keygen(path: Path) -> None:
    seed = os.urandom(32)
    pub = publickey(secretkey(seed))
    keyid = hashlib.sha512(pub).digest()[:8]
    path.write_text(
        "untrusted comment: WBOX-RS plugin signing key\n"
        + base64.b64encode(b"\x45" + keyid + seed + pub).decode() + "\n",
        encoding="ascii",
    )
    print("generated:", path)
    print("public key (embed in kernel):")
    print(base64.b64encode(b"\x45\x44" + keyid + pub).decode())


def read_key(path: Path):
    lines = path.read_text(encoding="ascii").strip().splitlines()
    raw = base64.b64decode([x for x in lines if not x.startswith("untrusted")][0])
    if len(raw) != 73 or raw[0] != 0x45:
        raise SystemExit("bad minisign secret key file")
    keyid, seed = raw[1:9], raw[9:41]
    return keyid, secretkey(seed)


def sign_bytes(data: bytes, keyfile: Path, trusted: str) -> str:
    keyid, sk = read_key(keyfile)
    digest = hashlib.blake2b(data, digest_size=64).digest()
    sig = ed25519_sign(digest, sk)
    tcomment = trusted.encode("utf-8")
    # minisign global signature covers sig || trusted_comment (no key id)
    global_sig = ed25519_sign(sig + tcomment, sk)
    return (
        "untrusted comment: WBOX-RS plugin signature\n"
        + base64.b64encode(b"\x45\x44" + keyid + sig).decode() + "\n"
        + "trusted comment: " + trusted + "\n"
        + base64.b64encode(global_sig).decode() + "\n"
    )


def sign_file(path: Path, keyfile: Path, out: Path, trusted: str) -> None:
    out.write_text(sign_bytes(path.read_bytes(), keyfile, trusted), encoding="ascii")
    print("signed:", path.name, "->", out.name)


if __name__ == "__main__":
    self_test()
    args = sys.argv[1:]
    if not args:
        raise SystemExit("usage: minisign_sign.py keygen <keyfile> | sign <file> <keyfile> <out> [trusted]")
    if args[0] == "keygen":
        keygen(Path(args[1]))
    elif args[0] == "sign":
        sign_file(Path(args[1]), Path(args[2]), Path(args[3]), args[4] if len(args) > 4 else "wbox-rs")
    else:
        raise SystemExit("unknown command: " + args[0])
