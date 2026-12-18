"""Minisign keys and legacy (non-prehashed) Ed25519 signatures in plain Python, for tests and throwaway keys only.

    python -I tools/minisign_lite.py keygen SECRET_KEY PUBLIC_KEY [--comment TEXT]
    python -I tools/minisign_lite.py sign SECRET_KEY FILE --trusted-comment TEXT     writes FILE.minisig
    python -I tools/minisign_lite.py verify PUBLIC_KEY FILE                          checks FILE.minisig
    python -I tools/minisign_lite.py --self-test

A release is signed offline by its owner with the real minisign (`minisign -S -l`), never with this file and
never in CI. This exists so the packager's tests and the container qualification can make and use keys without
installing minisign. The secret key it writes is minisign's unencrypted format (as `minisign -G -W` writes), so
the real tool can read it. The Ed25519 code follows RFC 8032 section 6 and is neither constant time nor fast.
"""
import argparse
import base64
import hashlib
import os
import sys

P = 2**255 - 19
L = 2**252 + 27742317777372353535851937790883648493
D = -121665 * pow(121666, P - 2, P) % P
SQRT_M1 = pow(2, (P - 1) // 4, P)


def _inv(x):
    return pow(x, P - 2, P)


def _add(a, b):
    x1, y1, z1, t1 = a
    x2, y2, z2, t2 = b
    e1, e2 = (y1 - x1) * (y2 - x2) % P, (y1 + x1) * (y2 + x2) % P
    c, dd = t1 * 2 * D * t2 % P, z1 * 2 * z2 % P
    e, f, g, h = e2 - e1, dd - c, dd + c, e2 + e1
    return e * f % P, g * h % P, f * g % P, e * h % P


def _mul(scalar, point):
    result = (0, 1, 1, 0)
    while scalar > 0:
        if scalar & 1:
            result = _add(result, point)
        point = _add(point, point)
        scalar >>= 1
    return result


def _recover_x(y, sign):
    if y >= P:
        return None
    xx = (y * y - 1) * _inv(D * y * y + 1) % P
    if xx == 0:
        return None if sign else 0
    x = pow(xx, (P + 3) // 8, P)
    if (x * x - xx) % P:
        x = x * SQRT_M1 % P
    if (x * x - xx) % P:
        return None
    if x & 1 != sign:
        x = P - x
    return x


_GY = 4 * _inv(5) % P
_GX = _recover_x(_GY, 0)
BASE = (_GX, _GY, 1, _GX * _GY % P)


def _encode(point):
    x, y, z, _ = point
    zi = _inv(z)
    x, y = x * zi % P, y * zi % P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def _decode(data):
    if len(data) != 32:
        return None
    y = int.from_bytes(data, "little")
    sign, y = y >> 255, y & ((1 << 255) - 1)
    x = _recover_x(y, sign)
    return None if x is None else (x, y, 1, x * y % P)


def _expand(seed):
    digest = hashlib.sha512(seed).digest()
    scalar = int.from_bytes(digest[:32], "little")
    scalar &= (1 << 254) - 8
    scalar |= 1 << 254
    return scalar, digest[32:]


def public_key(seed):
    return _encode(_mul(_expand(seed)[0], BASE))


def ed25519_sign(seed, message):
    scalar, prefix = _expand(seed)
    public = _encode(_mul(scalar, BASE))
    r = int.from_bytes(hashlib.sha512(prefix + message).digest(), "little") % L
    big_r = _encode(_mul(r, BASE))
    h = int.from_bytes(hashlib.sha512(big_r + public + message).digest(), "little") % L
    return big_r + ((r + h * scalar) % L).to_bytes(32, "little")


def ed25519_verify(public, message, signature):
    if len(signature) != 64:
        return False
    a, r = _decode(public), _decode(signature[:32])
    s = int.from_bytes(signature[32:], "little")
    if a is None or r is None or s >= L:
        return False
    h = int.from_bytes(hashlib.sha512(signature[:32] + public + message).digest(), "little") % L
    return _encode(_mul(s, BASE)) == _encode(_add(r, _mul(h, a)))


# ---------------------------------------------------------------- minisign files

def key_id_text(key_id):
    return int.from_bytes(key_id, "little").to_bytes(8, "big").hex().upper()


def public_key_text(key_id, public, comment=None):
    comment = comment or f"minisign public key {key_id_text(key_id)}"
    return f"untrusted comment: {comment}\n{base64.b64encode(b'Ed' + key_id + public).decode()}\n"


def secret_key_text(key_id, seed):
    """minisign's secret key with no password: Ed, kdf 0, B2 checksum, empty kdf fields, then the key."""
    secret = seed + public_key(seed)
    checksum = hashlib.blake2b(b"Ed" + key_id + secret, digest_size=32).digest()
    blob = b"Ed" + b"\0\0" + b"B2" + bytes(32) + bytes(8) + bytes(8) + key_id + secret + checksum
    return f"untrusted comment: minisign secret key (unencrypted)\n{base64.b64encode(blob).decode()}\n"


def keygen(comment=None):
    """(secret key text, public key text) for a new key."""
    seed, key_id = os.urandom(32), os.urandom(8)
    return secret_key_text(key_id, seed), public_key_text(key_id, public_key(seed), comment)


def _last_b64(text):
    lines = [line for line in text.splitlines() if line.strip()]
    return base64.b64decode(lines[1], validate=True)


def read_secret_key(text):
    blob = _last_b64(text)
    if len(blob) != 158 or blob[:6] != b"Ed\0\0B2":
        raise ValueError("not an unencrypted minisign Ed25519 secret key")
    key_id, secret, checksum = blob[54:62], blob[62:126], blob[126:158]
    if hashlib.blake2b(b"Ed" + key_id + secret, digest_size=32).digest() != checksum:
        raise ValueError("the secret key's checksum is wrong")
    return key_id, secret[:32]


def read_public_key(text):
    blob = _last_b64(text)
    if len(blob) != 42 or blob[:2] != b"Ed":
        raise ValueError("not a minisign Ed25519 public key")
    return blob[2:10], blob[10:]


def signature_text(secret_text, data, trusted_comment, untrusted_comment="signature from minisign secret key"):
    """A legacy minisign signature: Ed25519 over the file's own bytes, not over its hash."""
    if "\n" in trusted_comment or "\r" in trusted_comment:
        raise ValueError("a trusted comment is one line")
    key_id, seed = read_secret_key(secret_text)
    signature = ed25519_sign(seed, data)
    global_signature = ed25519_sign(seed, signature + trusted_comment.encode("utf-8"))
    return (f"untrusted comment: {untrusted_comment}\n{base64.b64encode(b'Ed' + key_id + signature).decode()}\n"
            f"trusted comment: {trusted_comment}\n{base64.b64encode(global_signature).decode()}\n")


def verify_text(public_text, data, signature):
    """The trusted comment when `signature` is a valid legacy signature of `data` by the key; raises otherwise."""
    key_id, public = read_public_key(public_text)
    lines = signature.splitlines()
    if len(lines) < 4 or not lines[0].startswith("untrusted comment: ") or not lines[2].startswith("trusted comment: "):
        raise ValueError("not a minisign signature")
    blob = base64.b64decode(lines[1], validate=True)
    if len(blob) != 74 or blob[:2] != b"Ed":
        raise ValueError("not a legacy Ed25519 minisign signature")
    if blob[2:10] != key_id:
        raise ValueError("signed by another key")
    comment = lines[2][len("trusted comment: "):]
    if not ed25519_verify(public, data, blob[10:]):
        raise ValueError("the signature does not match the file")
    if not ed25519_verify(public, blob[10:] + comment.encode("utf-8"), base64.b64decode(lines[3], validate=True)):
        raise ValueError("the trusted comment was changed")
    return comment


def self_test():
    # RFC 8032 section 7.1, test 1 and test 2.
    seed = bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
    assert public_key(seed).hex() == "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    assert ed25519_sign(seed, b"").hex() == ("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
                                             "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b")
    seed2 = bytes.fromhex("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb")
    sig2 = ed25519_sign(seed2, b"\x72")
    assert sig2.hex().startswith("92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da")
    assert ed25519_verify(public_key(seed2), b"\x72", sig2)
    assert not ed25519_verify(public_key(seed2), b"\x73", sig2)
    secret, public = keygen()
    text = signature_text(secret, b"hello\n", "ark-server-hub-release version:1.2.3")
    assert verify_text(public, b"hello\n", text) == "ark-server-hub-release version:1.2.3"
    for bad_data, bad_text in ((b"hellO\n", text), (b"hello\n", text.replace("1.2.3", "1.2.4"))):
        try:
            verify_text(public, bad_data, bad_text)
        except ValueError:
            continue
        raise AssertionError("a changed file or comment verified")
    print("minisign_lite self-test passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--self-test", action="store_true")
    commands = parser.add_subparsers(dest="command")
    gen = commands.add_parser("keygen")
    gen.add_argument("secret")
    gen.add_argument("public")
    gen.add_argument("--comment")
    sign = commands.add_parser("sign")
    sign.add_argument("secret")
    sign.add_argument("file")
    sign.add_argument("--trusted-comment", required=True)
    check = commands.add_parser("verify")
    check.add_argument("public")
    check.add_argument("file")
    args = parser.parse_args()
    if args.self_test:
        self_test()
    elif args.command == "keygen":
        secret, public = keygen(args.comment)
        fd = os.open(args.secret, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as file:
            file.write(secret)
        with open(args.public, "x", encoding="utf-8", newline="\n") as file:
            file.write(public)
    elif args.command == "sign":
        with open(args.secret, encoding="utf-8") as file:
            secret = file.read()
        with open(args.file, "rb") as file:
            data = file.read()
        with open(args.file + ".minisig", "w", encoding="utf-8", newline="\n") as file:
            file.write(signature_text(secret, data, args.trusted_comment))
    elif args.command == "verify":
        with open(args.public, encoding="utf-8") as file:
            public = file.read()
        with open(args.file, "rb") as file:
            data = file.read()
        with open(args.file + ".minisig", encoding="utf-8") as file:
            signature = file.read()
        try:
            print("Trusted comment:", verify_text(public, data, signature))
        except ValueError as error:
            raise SystemExit(f"{args.file}: {error}") from error
    else:
        parser.print_help()
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
