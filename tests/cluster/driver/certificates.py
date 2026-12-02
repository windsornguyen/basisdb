#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Create isolated test-only CAs and identities in the Compose certificate volume."""

import os
import subprocess
from pathlib import Path
from urllib.parse import urlsplit

CERTS = Path("/certs")


def openssl(*args: str) -> None:
    result = subprocess.run(["openssl", *args], capture_output=True, text=True, check=False)
    if result.returncode:
        raise RuntimeError(result.stderr.strip())


def key(path: Path) -> None:
    openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(path))
    path.chmod(0o600)


def authority(name: str) -> Path:
    prefix = CERTS / name
    key(prefix.with_suffix(".key"))
    openssl("req", "-new", "-x509", "-key", str(prefix.with_suffix(".key")),
            "-out", str(prefix.with_suffix(".crt")), "-days", "36500",
            "-subj", f"/CN=BasisDB test {name}", "-addext", "basicConstraints=critical,CA:TRUE")
    database = prefix.with_suffix(".index")
    database.touch()
    prefix.with_suffix(".serial").write_text("01\n")
    config = prefix.with_suffix(".cnf")
    issued = CERTS / f"{name}-issued"
    issued.mkdir()
    config.write_text(
        f"[ca]\ndefault_ca=issuer\n[issuer]\ncertificate={prefix}.crt\n"
        f"private_key={prefix}.key\ndatabase={database}\nserial={prefix}.serial\n"
        f"new_certs_dir={issued}\n"
        "default_md=sha256\npolicy=subject\nunique_subject=no\n[subject]\ncommonName=supplied\n"
        "[root]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n"
    )
    openssl("req", "-new", "-key", f"{prefix}.key", "-out", f"{prefix}.csr",
            "-subj", f"/CN=BasisDB test {name}")
    openssl("ca", "-batch", "-selfsign", "-notext", "-config", str(config),
            "-keyfile", f"{prefix}.key", "-in", f"{prefix}.csr", "-out", f"{prefix}.backdated.crt",
            "-extensions", "root", "-startdate", "20200101000000Z", "-enddate", "21000101000000Z")
    prefix.with_suffix(".backdated.crt").replace(prefix.with_suffix(".crt"))
    return config


def identity(name: str, ca: Path, sans: str | None) -> None:
    prefix = CERTS / name
    key(prefix.with_suffix(".key"))
    openssl("req", "-new", "-key", f"{prefix}.key", "-out", f"{prefix}.csr", "-subj", f"/CN={name}")
    extensions = prefix.with_suffix(".ext")
    extensions.write_text(
        "[leaf]\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n"
        + ("extendedKeyUsage=serverAuth,clientAuth\n" if sans else "extendedKeyUsage=clientAuth\n")
        + (f"subjectAltName={sans}\n" if sans else "")
    )
    # Backdated test certificates remain valid when the fault harness skews clocks.
    openssl("ca", "-batch", "-notext", "-config", str(ca), "-in", f"{prefix}.csr",
            "-out", f"{prefix}.crt", "-extfile", str(extensions), "-extensions", "leaf",
            "-startdate", "20200101000000Z", "-enddate", "21000101000000Z")


def generate(urls: list[str]) -> None:
    if os.environ.get("BASISDB_TLS") != "1" or (CERTS / ".ready").exists():
        return
    CERTS.mkdir(parents=True, exist_ok=True)
    peers = authority("peer-ca")
    clients = authority("client-ca")
    for node, url in enumerate(urls, 1):
        host = urlsplit(url).hostname
        identity(f"node-{node}", peers, f"DNS:node-{node},IP:{host}")
    identity("client", clients, None)
    openssl("pkcs12", "-export", "-in", str(CERTS / "client.crt"),
            "-inkey", str(CERTS / "client.key"), "-certfile", str(CERTS / "client-ca.crt"),
            "-out", str(CERTS / "client.p12"), "-passout", "pass:test-only")
    (CERTS / ".ready").touch()
