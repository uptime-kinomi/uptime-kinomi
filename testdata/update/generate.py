#!/usr/bin/env python3
"""Generate minisign test vectors for src/update.rs.

The Ed25519 keys are deterministic TEST keys (fixed seeds), the SLH-DSA
TEST keys are new on every run; none has any relation to the real release
keys in keys/. Requires the Python 'cryptography' package and OpenSSL 3.5
or newer (SLH-DSA). Run from the repository root:
python3 -I testdata/update/generate.py
"""
import base64
import hashlib
import subprocess
import tempfile
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

OUT = Path(__file__).parent


def key(seed_byte, key_id):
    return Ed25519PrivateKey.from_private_bytes(bytes([seed_byte]) * 32), key_id


def public_key_file(k):
    sk, key_id = k
    pk = sk.public_key().public_bytes_raw()
    b64 = base64.b64encode(b"Ed" + key_id + pk).decode()
    return f"untrusted comment: minisign public key (TEST ONLY)\n{b64}\n"


def signature_file(k, data, trusted_comment, prehashed=True):
    sk, key_id = k
    message = hashlib.blake2b(data, digest_size=64).digest() if prehashed else data
    sig = sk.sign(message)
    algorithm = b"ED" if prehashed else b"Ed"
    global_sig = sk.sign(sig + trusted_comment.encode())
    return (
        "untrusted comment: signature from TEST key\n"
        f"{base64.b64encode(algorithm + key_id + sig).decode()}\n"
        f"trusted comment: {trusted_comment}\n"
        f"{base64.b64encode(global_sig).decode()}\n"
    )


test_key = key(0x11, bytes(range(1, 9)))
other_key = key(0x22, bytes(range(1, 9)))  # same key ID, different key

sums = "".join(
    f"{hashlib.sha256(name.encode()).hexdigest()}  {name}\n"
    for name in [
        "uptime-kinomi-aarch64",
        "uptime-kinomi-armv6",
        "uptime-kinomi-armv7",
        "uptime-kinomi-riscv64",
        "uptime-kinomi-x86_64",
    ]
).encode()

(OUT / "test.pub").write_text(public_key_file(test_key))
(OUT / "SHA256SUMS").write_bytes(sums)
(OUT / "good.minisig").write_text(signature_file(test_key, sums, "uptime-kinomi 1.2.3"))
(OUT / "wrong-comment.minisig").write_text(signature_file(test_key, sums, "other-tool 1.2.3"))
(OUT / "other-key.minisig").write_text(signature_file(other_key, sums, "uptime-kinomi 1.2.3"))
(OUT / "legacy.minisig").write_text(
    signature_file(test_key, sums, "uptime-kinomi 1.2.3", prehashed=False)
)


# Post-quantum: SLH-DSA-SHA2-128s keys and signatures as Minisign 2 makes
# them ("SL" keys, <file>.minisig2). The signed message is
# SHA-256(file) || trusted comment, with the context string "minisign".


def openssl(*args, data=None):
    return subprocess.run(
        ["openssl", *args], input=data, capture_output=True, check=True
    ).stdout


def slh_key(directory, name, key_id):
    pem = Path(directory) / f"{name}.pem"
    openssl("genpkey", "-algorithm", "SLH-DSA-SHA2-128s", "-out", str(pem))
    # The SubjectPublicKeyInfo ends with the raw 32-byte public key.
    der = openssl("pkey", "-in", str(pem), "-pubout", "-outform", "DER")
    return pem, key_id, der[-32:]


def slh_public_key_file(k):
    _, key_id, pk = k
    b64 = base64.b64encode(b"SL" + key_id + pk).decode()
    return f"untrusted comment: minisign public key (TEST ONLY)\n{b64}\n"


def slh_signature_file(k, data, trusted_comment):
    pem, key_id, _ = k
    message = pem.with_suffix(".msg")
    message.write_bytes(hashlib.sha256(data).digest() + trusted_comment.encode())
    # -rawin (one-shot signing of the message itself) needs -in a file.
    sig = openssl(
        "pkeyutl", "-sign", "-inkey", str(pem), "-rawin", "-in", str(message),
        "-pkeyopt", "context-string:minisign",
    )
    assert len(sig) == 7856
    return (
        "untrusted comment: signature from TEST key\n"
        f"{base64.b64encode(b'SL' + key_id + sig).decode()}\n"
        f"trusted comment: {trusted_comment}\n"
    )


with tempfile.TemporaryDirectory() as tmp:
    pq_key = slh_key(tmp, "test", bytes(range(11, 19)))
    other_pq_key = slh_key(tmp, "other", bytes(range(11, 19)))  # same key ID
    (OUT / "test-pq.pub").write_text(slh_public_key_file(pq_key))
    for name, k, comment in [
        ("good.minisig2", pq_key, "uptime-kinomi 1.2.3"),
        ("wrong-comment.minisig2", pq_key, "other-tool 1.2.3"),
        ("other-key.minisig2", other_pq_key, "uptime-kinomi 1.2.3"),
        ("other-version.minisig2", pq_key, "uptime-kinomi 1.2.4"),
    ]:
        (OUT / name).write_text(slh_signature_file(k, sums, comment))
