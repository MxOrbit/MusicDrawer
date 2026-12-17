"""Exercise packaged Chromaprint tagging and reuse the tagged track to verify cover ranking."""

import base64
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
from pathlib import Path
import socket
import subprocess
import sys
import tarfile
from threading import Thread
from time import monotonic, sleep
from urllib.error import URLError
from urllib.parse import parse_qs, urlsplit
from urllib.request import ProxyHandler, Request, build_opener

CLIENT_KEY = "ci-acoustid-fixture"
USER_KEY = "ci-acoustid-user-fixture"
RECORDING_ID = "12345678-1234-4abc-8abc-123456789012"
RELEASE_ID = "87654321-4321-4abc-8abc-123456789012"
TITLE = "Fingerprint Fixture"
ARTIST = "Fixture Artist"
ALBUM = "Fixture Release"
PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="
)
LYRICS = "[00:00.30]First line\n[00:01.10]Second line"
RECORDING = {"id": RECORDING_ID, "title": TITLE, "artist-credit": [{"name": ARTIST}], "length": 150_000}
RELEASE = {
    "id": RELEASE_ID,
    "title": ALBUM,
    "date": "2024-01-02",
    "artist-credit": [{"name": ARTIST}],
    "media": [{"position": 1, "tracks": [
        {"position": 1, "title": TITLE, "length": 150_000, "recording": RECORDING},
    ]}],
}


class ProviderFixture(BaseHTTPRequestHandler):
    def respond(self, event, body, content_type="application/json"):
        self.server.events.append(event)
        if content_type == "application/json":
            body = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        assert self.path == "/v2/lookup", self.path
        assert self.headers.get_content_type() == "application/x-www-form-urlencoded"
        length = int(self.headers["Content-Length"])
        assert 0 < length <= 32 * 1024, length
        form = parse_qs(self.rfile.read(length).decode("ascii"), strict_parsing=True)
        fingerprint, = form.pop("fingerprint")
        assert form == {
            "client": [CLIENT_KEY], "user": [USER_KEY],
            "duration": ["150"], "format": ["json"], "meta": ["recordings"],
        }
        assert 128 <= len(fingerprint) <= 16 * 1024, len(fingerprint)
        compact = base64.b64decode(fingerprint + "=" * (-len(fingerprint) % 4), altchars=b"-_", validate=True)
        assert compact[0] == 1, "expected compact Chromaprint algorithm 2"
        words = int.from_bytes(compact[1:4], "big")
        assert 945 <= words <= 953, f"expected about 120 seconds of fingerprint, got {words} words"
        assert fingerprint == self.server.expected_fingerprint, "fingerprint differs from packaged reference"
        self.respond("acoustid", {"status": "ok", "results": [{
            "score": 0.99, "recordings": [{"id": RECORDING_ID}],
        }]})

    def do_GET(self):
        url = urlsplit(self.path)
        query = parse_qs(url.query)
        if url.path == "/ws/2/recording":
            assert query["query"] == [f"rid:{RECORDING_ID}"], query
            self.respond("recording", {"count": 1, "offset": 0, "recordings": [RECORDING]})
        elif url.path == "/ws/2/release":
            assert query["recording"] == [RECORDING_ID], query
            self.respond("browse", {"release-count": 1, "release-offset": 0, "releases": [
                {"id": RELEASE_ID, "title": ALBUM},
            ]})
        elif url.path == f"/ws/2/release/{RELEASE_ID}":
            self.respond("release", RELEASE)
        elif url.path == f"/release/{RELEASE_ID}/front-500":
            self.respond("art", PNG, "image/png")
        elif url.path == "/api/get":
            assert query == {
                "track_name": [TITLE], "artist_name": [ARTIST], "album_name": [ALBUM], "duration": ["150"],
            }, query
            self.respond("lyrics", {"duration": 150, "syncedLyrics": LYRICS})
        else:
            self.send_error(404)


def wave_chunks(data):
    assert data[:4] == b"RIFF" and data[8:12] == b"WAVE"
    chunks = {}
    offset = 12
    while offset + 8 <= len(data):
        size = int.from_bytes(data[offset + 4:offset + 8], "little")
        end = offset + 8 + size
        assert end <= len(data), "truncated WAV chunk"
        chunks[data[offset:offset + 4].lower()] = data[offset + 8:end]
        offset = end + (size % 2)
    return chunks


def id3_frames(data):
    assert data[:3] == b"ID3" and data[3] in (3, 4) and data[5] == 0, "unexpected ID3 header"
    frames = {}
    offset = 10
    while offset + 10 <= len(data) and data[offset] != 0:
        length = data[offset + 4:offset + 8]
        if data[3] == 4:
            size = sum(value << (7 * place) for place, value in enumerate(reversed(length)))
        else:
            size = int.from_bytes(length, "big")
        end = offset + 10 + size
        assert end <= len(data), "truncated ID3 frame"
        frames.setdefault(data[offset:offset + 4], []).append(data[offset + 10:end])
        offset = end
    return frames


def text(frame):
    return frame[1:].decode(("latin1", "utf-16", "utf-16-be", "utf-8")[frame[0]]).rstrip("\0")


def verify_tags(before, after):
    initial = wave_chunks(before)
    tagged = wave_chunks(after)
    assert b"id3 " not in initial and initial[b"data"] == tagged[b"data"]
    frames = id3_frames(tagged[b"id3 "])
    for field, value in [(b"TIT2", TITLE), (b"TPE1", ARTIST), (b"TALB", ALBUM)]:
        assert [text(frame) for frame in frames[field]] == [value], field
    assert b"http://musicbrainz.org\0" + RECORDING_ID.encode() in frames[b"UFID"]
    assert f"MusicBrainz Album Id\0{RELEASE_ID}" in [text(frame).replace("\ufeff", "") for frame in frames[b"TXXX"]]
    assert any(frame.endswith(PNG) for frame in frames[b"APIC"])
    lyrics, = frames[b"SYLT"]
    assert b"First line\0" + (300).to_bytes(4, "big") in lyrics
    assert b"Second line\0" + (1100).to_bytes(4, "big") in lyrics


def docker(*args, input=None):
    return subprocess.check_output(["docker", *args], input=input, timeout=40)


def copy_fixture(container, target, original):
    # Preserve numeric ownership so the runtime user can stage and replace the fixture.
    entry = tarfile.TarInfo(target.name)
    entry.uid = entry.gid = 10001
    entry.size = len(original)
    data = BytesIO()
    with tarfile.open(fileobj=data, mode="w") as archive:
        archive.addfile(entry, BytesIO(original))
    docker("cp", "-a", "-", f"{container}:{target.parent}", input=data.getvalue())


def read_fixture(container, target):
    data = docker("cp", f"{container}:{target}", "-")
    with tarfile.open(fileobj=BytesIO(data)) as archive:
        with archive.extractfile(target.name) as file:
            return file.read()


def run_job(app_origin, payload):
    opener = build_opener(ProxyHandler({}))

    def request(path, payload=None):
        data = json.dumps(payload).encode() if payload is not None else None
        with opener.open(Request(app_origin + path, data, {"Content-Type": "application/json"}), timeout=5) as response:
            return json.load(response)

    deadline = monotonic() + 20
    while True:
        try:
            request("/api/jobs")
            break
        except URLError:
            if monotonic() >= deadline:
                raise
            sleep(0.2)

    job = request("/api/jobs", payload)
    job_path = "/api/jobs/" + job["id"]
    deadline = monotonic() + 60
    while True:
        job = request(job_path)
        if job["state"] in {"finished", "cancelled"}:
            assert job["state"] == "finished" and job["result"] == "succeeded", job
            break
        assert monotonic() < deadline, job
        sleep(0.2)
    items = request(job_path + "/items")
    assert len(items) == 1, items
    return items[0]


def verify_job(app_origin):
    item = run_job(app_origin, {"kind": "tag", "directory": ""})
    assert item["result"]["path"] == "original.wav" and item["result"]["status"] == "updated", item
    assert item["current"]["path"] == "original.wav" and item["file_id"] == item["current"]["id"], item


def verify_cover_ranking(container, app_origin, tagged):
    # The packaged runtime must actually decode both images. The higher-resolution
    # cover is deliberately smaller in bytes, so a file-size fallback cannot pass.
    small = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACXRFWHRDb21tZW50AHjX9HQIAAAADElEQVR4nGPg5+cHAABeAC5T8sYiAAAAAElFTkSuQmCC"
    )
    large = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAADklEQVR4nGPQBQMGCAUADtICHc1ReyMAAAAASUVORK5CYII="
    )
    data = BytesIO()
    with tarfile.open(fileobj=data, mode="w") as archive:
        for directory in ("Incoming", "CoverRanking", f"CoverRanking/{ALBUM}"):
            folder = tarfile.TarInfo(directory)
            folder.type = tarfile.DIRTYPE
            folder.uid = folder.gid = 10001
            folder.mode = 0o755
            archive.addfile(folder)
    docker("cp", "-a", "-", f"{container}:/music", input=data.getvalue())
    incoming = Path("/music/Incoming")
    target = Path("/music/CoverRanking") / ALBUM
    copy_fixture(container, incoming / "track.wav", tagged)
    copy_fixture(container, incoming / "cover.png", large)
    copy_fixture(container, target / "cover.png", small)
    item = run_job(app_origin, {
        "kind": "archive_music", "directory": "Incoming",
        "archive_music": {"mode": "full", "albums": {
            "destination": "CoverRanking", "directory_template": "{album}", "lookup_release_date": False
        }},
    })
    assert item["result"]["status"] == "updated" and item["current"]["path"] == f"CoverRanking/{ALBUM}/track.wav", item
    assert read_fixture(container, target / "cover.png") == large, "packaged cover decoder did not choose the larger image"


def smoke(image, original):
    with ThreadingHTTPServer(("127.0.0.1", 0), ProviderFixture) as providers:
        providers.events = []
        fixture_origin = f"http://127.0.0.1:{providers.server_port}"
        with socket.socket() as address:
            address.bind(("127.0.0.1", 0))
            app_address = f"127.0.0.1:{address.getsockname()[1]}"
        server = Thread(target=providers.serve_forever, daemon=True)
        server.start()
        container = None
        try:
            container = docker(
                "run", "-d", "--network", "host", "--volume", "/data",
                "-e", f"BIND_ADDR={app_address}", "-e", f"ACOUSTID_API_KEY={CLIENT_KEY}",
                "-e", f"ACOUSTID_USER_KEY={USER_KEY}",
                "-e", "NO_PROXY=127.0.0.1", "-e", "RUST_LOG=musicdrawer=debug",
                "-e", f"ACOUSTID_BASE_URL={fixture_origin}", "-e", f"MUSICBRAINZ_BASE_URL={fixture_origin}",
                "-e", f"COVER_ART_BASE_URL={fixture_origin}", "-e", f"LRCLIB_BASE_URL={fixture_origin}",
                image,
            ).decode().strip()
            target = Path("/music/original.wav")
            original_bytes = original.read_bytes()
            copy_fixture(container, target, original_bytes)
            reference = json.loads(docker(
                "exec", container, "/usr/bin/fpcalc", "-json", "-algorithm", "2", "-length", "120", str(target),
            ))
            assert reference["duration"] == 150, reference["duration"]
            providers.expected_fingerprint = reference["fingerprint"]

            verify_job(f"http://{app_address}")
            assert providers.events[:4] == ["acoustid", "recording", "browse", "release"], providers.events
            assert Counter(providers.events[4:]) == Counter(["art", "lyrics"]), providers.events
            tagged = read_fixture(container, target)
            verify_tags(original_bytes, tagged)
            verify_cover_ranking(container, f"http://{app_address}", tagged)
        finally:
            providers.shutdown()
            server.join()
            if container:
                try:
                    if sys.exc_info()[0] is not None:
                        subprocess.run(["docker", "logs", container], timeout=10, check=False)
                finally:
                    docker("rm", "-fv", container)


if __name__ == "__main__":
    image, original = sys.argv[1:]
    smoke(image, Path(original))
