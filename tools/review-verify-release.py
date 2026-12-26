#!/usr/bin/env python3
"""Independent review check for WBOX-RS dist-release package.

Does NOT reuse release-pack.ps1 / verify outputs:
  1. Recompute sha256 of every file listed in SHA256SUMS.txt.
  2. Verify release.json.minisig (minisign format) with the public key
     hard-coded in src/plugin_sign.rs (PLUGIN_PUBKEY_B64).
  3. Verify each of the 8 plugin zip signatures embedded in release.json.
"""
import base64
import hashlib
import json
import re
import sys
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS))
import minisign_sign as ms  # noqa: E402

P = 2 ** 255 - 19
L = 2 ** 252 + 27742317777372353535851937790883648493


def decodepoint(b: bytes):
    y = int.from_bytes(b, "little")
    sign = (y >> 255) & 1
    y &= (1 << 255) - 1
    x = ms.xrecover(y)
    if (x & 1) != sign:
        x = P - x
    return (x % P, y % P)


def ed25519_verify(msg: bytes, sig: bytes, pub: bytes) -> bool:
    if len(sig) != 64 or len(pub) != 32:
        return False
    r_pt = decodepoint(sig[:32])
    a_pt = decodepoint(pub)
    s = int.from_bytes(sig[32:], "little")
    if s >= L:
        return False
    k = int.from_bytes(hashlib.sha512(sig[:32] + pub + msg).digest(), "little") % L
    lhs = ms.encodepoint(ms.scalarmult(ms.B, s))
    rhs = ms.encodepoint(ms.edwards(r_pt, ms.scalarmult(a_pt, k)))
    return lhs == rhs


def parse_minisig(text: str):
    lines = [x for x in text.strip().splitlines() if x.strip()]
    untrusted = lines[0] if lines[0].startswith("untrusted comment:") else ""
    trusted = lines[2] if len(lines) > 2 and lines[2].startswith("trusted comment:") else ""
    return lines, untrusted, trusted


def verify_minisig(msg: bytes, sigtext: str, pubkey_b64: str):
    lines, untrusted, trusted = parse_minisig(sigtext)
    raw = base64.b64decode(lines[1])
    if raw[0] != 0x45 or raw[1] != 0x44:
        return False, "sig header not 0x45 0x44"
    keyid = raw[2:10]
    sig = raw[10:74]
    pub = base64.b64decode(pubkey_b64)
    if pub[0] != 0x45 or pub[1] != 0x44:
        return False, "pubkey header not 0x45 0x44"
    if pub[2:10] != keyid:
        return False, "key id mismatch sig=%s pub=%s" % (keyid.hex(), pub[2:10].hex())
    pk = pub[10:42]
    digest = hashlib.blake2b(msg, digest_size=64).digest()
    if not ed25519_verify(digest, sig, pk):
        return False, "ed25519 verify failed on blake2b digest"
    if len(lines) > 3:
        gsig = base64.b64decode(lines[3])
        tmsg = sig + trusted.split(":", 1)[1].strip().encode("utf-8")
        if not ed25519_verify(tmsg, gsig, pk):
            return False, "global signature failed"
    return True, "ok keyid=%s" % keyid.hex()


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    dist = Path(sys.argv[1]) if len(sys.argv) > 1 else (root / "target" / "dist-release" / "v1.0.0-rc.14")
    src = (root / "src" / "plugin_sign.rs").read_text(encoding="utf-8", errors="replace")
    m = re.search(r'PLUGIN_PUBKEY_B64\s*:\s*&str\s*=\s*"([^"]+)"', src)
    if not m:
        print("FAIL pubkey not found in src/plugin_sign.rs")
        return 2
    pub = m.group(1)
    print("pubkey_b64 =", pub)
    print("pubkey_fp  =", hashlib.sha256(base64.b64decode(pub)).hexdigest())

    fails = 0
    # 1. SHA256SUMS
    sums = dist / "SHA256SUMS.txt"
    if not sums.exists():
        print("FAIL SHA256SUMS.txt missing")
        fails += 1
    else:
        checked = 0
        for line in sums.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if not line:
                continue
            parts = line.split()
            if len(parts) < 2:
                continue
            want, name = parts[0].lower(), parts[-1].lstrip("*")
            f = dist / name
            if not f.exists():
                print("FAIL missing file", name)
                fails += 1
                continue
            got = hashlib.sha256(f.read_bytes()).hexdigest()
            checked += 1
            if got != want:
                print("FAIL sha256 mismatch", name, got, "!=", want)
                fails += 1
        print("SHA256SUMS entries checked =", checked)

    # 2. release.json signature
    rj = dist / "release.json"
    rjsig = dist / "release.json.minisig"
    rel = json.loads(rj.read_text(encoding="utf-8"))
    ok, why = verify_minisig(rj.read_bytes(), rjsig.read_text(encoding="ascii"), pub)
    print("release.json.minisig:", "PASS" if ok else "FAIL", why)
    fails += 0 if ok else 1
    print("release.json version =", rel.get("version"), "fingerprint =", rel.get("pubkey_fingerprint"))

    # 3. plugin packages: signature covers the ENTRY DLL bytes (src/plugin_sign.rs:4-5),
    #    so unzip and verify DLL bytes, exactly like the kernel does.
    import io
    import zipfile

    for p in rel.get("plugins", []):
        hits = list(dist.rglob(p["file"]))
        if not hits:
            print("FAIL plugin zip missing", p["file"])
            fails += 1
            continue
        zf = hits[0]
        sha = hashlib.sha256(zf.read_bytes()).hexdigest()
        ok_sha = sha == p["sha256"]
        try:
            with zipfile.ZipFile(zf) as z:
                man = json.loads(z.read("plugin.json").decode("utf-8"))
                dll = z.read(man["entry"])
            ok2, why2 = verify_minisig(dll, man["signature"], pub)
            same = man["signature"].strip() == p["signature"].strip()
            if not same:
                ok2, why2 = False, "plugin.json signature != release.json signature"
        except Exception as e:  # noqa: BLE001
            ok2, why2 = False, "unzip/parse failed: %s" % e
        print("plugin %-13s dllsig=%s zipsha=%s %s" % (p["id"], "PASS" if ok2 else "FAIL", "PASS" if ok_sha else "FAIL", "" if ok2 and ok_sha else why2))
        fails += 0 if (ok2 and ok_sha) else 1

    print("RESULT", "PASS" if fails == 0 else "FAIL", "fails=%d" % fails)
    return 0 if fails == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
