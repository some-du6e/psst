"""Fetch the pinned LGPL shared FFmpeg headers and runtime for Windows CI."""
import hashlib
from pathlib import Path, PurePosixPath
import urllib.request
import zipfile

URL = (
    "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/"
    "autobuild-2026-12-04-12-45/ffmpeg-n8.1.4-3-gdda796fddf-win64-lgpl-shared-8.1.zip"
)
SHA256 = "b5b8b170e1f682e5e6da8a759cfd36d542cb910c233145a2f555da635d9540df"
root = Path(__file__).resolve().parent
archive = root / "ffmpeg.zip"
urllib.request.urlretrieve(URL, archive)
if hashlib.file_digest(archive.open("rb"), "sha256").hexdigest() != SHA256:
    raise SystemExit("FFmpeg archive checksum mismatch")
with zipfile.ZipFile(archive) as package:
    for entry in package.infolist():
        parts = PurePosixPath(entry.filename).parts
        if ".." in parts or PurePosixPath(entry.filename).is_absolute():
            raise SystemExit("Unsafe archive entry")
    package.extractall(root / "ffmpeg")
print("Pinned LGPL FFmpeg runtime and headers prepared")
