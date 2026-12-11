"""Verify the running image from its Linux CI runner."""

from io import BytesIO
from pathlib import Path
import re
import ssl
import subprocess
import sys
import tarfile


def read_container_file(container, path):
    data = subprocess.check_output(["docker", "cp", "-L", f"{container}:{path}", "-"], timeout=30)
    with tarfile.open(fileobj=BytesIO(data)) as archive:
        member = archive.next()
        assert member is not None and member.isfile(), f"expected a regular file at {path}"
        with archive.extractfile(member) as file:
            return file.read()


def verify(container, served_index):
    pid = int(subprocess.check_output(["docker", "inspect", "--format", "{{.State.Pid}}", container], timeout=10))
    assert pid > 0, "container is not running"
    # Read the server's actual Linux credentials, including effective and filesystem IDs.
    status = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
    for key in ("Uid", "Gid"):
        assert status[key].split() == ["10001"] * 4, f"unexpected server {key}: {status[key].strip()}"

    logs = subprocess.check_output(["docker", "logs", container], stderr=subprocess.STDOUT, timeout=10)
    logs = re.sub(rb"\x1b\[[0-9;]*m", b"", logs)
    assert b'allocator="jemalloc"' in logs, "expected jemalloc in the running server"

    assert read_container_file(container, "/app/web/index.html") == served_index.read_bytes(), "served index differs"
    # SQLite must initialize a database on the fresh /data volume as that user.
    database = read_container_file(container, "/data/musicdrawer.db")
    assert database.startswith(b"SQLite format 3\0"), "missing initialized SQLite database"

    bundle = read_container_file(container, "/etc/ssl/certs/ca-certificates.crt")
    trust = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    trust.load_verify_locations(cadata=bundle.decode("ascii"))
    assert trust.cert_store_stats()["x509_ca"] > 0, "packaged CA bundle contains no CA certificates"

    subprocess.run(["docker", "exec", container, "/usr/bin/fpcalc", "-version"], check=True, timeout=30)


if __name__ == "__main__":
    container, served_index = sys.argv[1:]
    verify(container, Path(served_index))
