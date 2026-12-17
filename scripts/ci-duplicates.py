"""Generate audio and verify the packaged weak duplicate scan over HTTP."""

from array import array
from functools import lru_cache
import json
from math import pi, sin
from pathlib import Path
from random import Random
import subprocess
import sys
from time import monotonic, sleep
from urllib.request import Request, urlopen
import wave

RATE = 22_050
BEAT = RATE // 2
BEATS = 300
SHARED_BEATS = 248  # 124 seconds, beyond fpcalc's default 120-second window.


@lru_cache(maxsize=96)
def tone(note):
    radians = 2 * pi * 440 * 2 ** ((note - 69) / 12) / RATE
    return [
        sin(frame * radians)
        + 0.35 * sin(frame * radians * 2)
        + 0.22 * sin(frame * radians * 3)
        for frame in range(BEAT)
    ]


def write_song(path, seed, ending_seed=None):
    phrase = Random(seed)
    with wave.open(str(path), "wb") as song:
        song.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
        for beat in range(BEATS):
            if ending_seed is not None and beat == SHARED_BEATS:
                phrase = Random(ending_seed)
            root = phrase.randrange(42, 61)
            notes = (root, root + phrase.choice((3, 4, 7)), phrase.randrange(66, 85))
            samples = array("h")
            for i, (bass, chord, lead) in enumerate(zip(*(tone(note) for note in notes))):
                envelope = min(i / 400, 1, (BEAT - i) / 1400)
                samples.append(round(envelope * (5500 * bass + 3200 * chord + 4400 * lead)))
            if sys.byteorder == "big":
                samples.byteswap()
            song.writeframes(samples.tobytes())


def fixtures(root):
    root.mkdir(parents=True, exist_ok=True)
    write_song(root / "original.wav", 193)
    write_song(root / "different-ending.wav", 193, 359)
    write_song(root / "unrelated.wav", 599)
    subprocess.run(
        ["ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-i", str(root / "original.wav"),
         "-c:a", "aac", "-b:a", "96k", str(root / "transcode.m4a")],
        check=True,
    )


def verify(base_url):
    def request(path, payload=None):
        headers = {"Content-Type": "application/json"} if payload is not None else {}
        data = json.dumps(payload).encode() if payload is not None else None
        with urlopen(Request(base_url + path, data, headers), timeout=10) as response:
            return json.load(response)

    created = request("/api/jobs", {"kind": "find_duplicates", "duplicates": {"include_weak": True}})
    job_path = "/api/jobs/" + created["id"]
    deadline = monotonic() + 60
    while True:
        job = request(job_path)
        if job["state"] in {"finished", "cancelled"}:
            assert job["state"] == "finished" and job["result"] == "succeeded", job
            break
        assert monotonic() < deadline, job
        sleep(0.2)

    items = [row["result"] for row in request(job_path + "/items?include_unchanged=true")]
    assert {item["path"] for item in items} == {
        "original.wav", "transcode.m4a", "different-ending.wav", "unrelated.wav",
    }, items
    assert all(item["status"] == "unchanged" and not item.get("reason") for item in items), items
    groups = request(job_path + "/duplicates")
    assert len(groups) == 1, groups
    group = groups[0]
    expected = {"original.wav", "transcode.m4a"}
    assert {file["path"] for file in group["files"]} == expected, group
    assert len(group["pairs"]) == 1, group
    pair = group["pairs"][0]
    assert pair["evidence"] == "similar_audio" and {pair["left"], pair["right"]} == expected, pair


if __name__ == "__main__":
    mode, argument = sys.argv[1:]
    if mode == "fixtures":
        fixtures(Path(argument))
    elif mode == "verify":
        verify(argument.rstrip("/"))
    else:
        raise SystemExit(f"unknown mode: {mode}")
