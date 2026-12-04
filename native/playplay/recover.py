"""Recover the pinned upstream resources for an experimental compatibility build."""
import hashlib
import io
import json
from pathlib import Path
import struct
import subprocess
import sys
import tarfile
import urllib.request

from prepare import write_header

URL = "https://github.com/klockky/spotiya/releases/download/v0.9.2/spotiya-playplay-armv7.tar.gz"
ARCHIVE_SHA = "2ceef18af81c9898af9ac2de1231c6b6884e4e3eb58a4c7303caef249bdcb90b"
BINARY_SHA = "b2961b600aeade16d0eb67a6e329bcd29fb9ad22eeae708b2288e6648851bc03"
PREFIX = "spotiya-playplay/playplay/"


def frame(operation):
    return struct.pack("<IB", 1, operation)


def main():
    output = Path(sys.argv[1])
    output.mkdir(parents=True, exist_ok=True)
    with urllib.request.urlopen(URL, timeout=30) as response:
        archive = response.read(2 * 1024 * 1024 + 1)
    if hashlib.sha256(archive).hexdigest() != ARCHIVE_SHA:
        raise ValueError("upstream archive checksum mismatch")
    with tarfile.open(fileobj=io.BytesIO(archive)) as source:
        binary = source.extractfile(PREFIX + "bin/playplay-decoder").read()
        for member in source.getmembers():
            relative = member.name.removeprefix(PREFIX)
            if member.isfile() and relative.startswith("licenses/") and ".." not in Path(relative).parts:
                target = output / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(source.extractfile(member).read())
    if hashlib.sha256(binary).hexdigest() != BINARY_SHA:
        raise ValueError("upstream decoder checksum mismatch")
    layout = json.loads(Path(__file__).with_name("layout.json").read_text())
    # This is a pinned, little-endian ELF32. Search only its read-only section.
    header = struct.unpack_from("<16sHHIIIIIHHHHHH", binary)
    sections = [struct.unpack_from("<IIIIIIIIII", binary, header[6] + i * header[11])
                for i in range(header[12])]
    names_section = sections[header[13]]
    names = binary[names_section[4]:names_section[4] + names_section[5]]
    rodata = None
    for section in sections:
        if names[section[0]:].split(b"\0", 1)[0] == b".rodata":
            rodata = memoryview(binary)[section[4]:section[4] + section[5]]
    if rodata is None:
        raise ValueError("pinned decoder has no rodata section")
    size = len(layout["pages"]) * 4096
    image = next((bytes(rodata[offset:offset + size])
                  for offset in range(0, len(rodata) - size + 1, 4)
                  if hashlib.sha256(rodata[offset:offset + size]).hexdigest() == layout["image_sha256"]), None)
    if image is None:
        raise ValueError("pinned static image not found")
    helper = output / "reference-decoder"
    helper.write_bytes(binary)
    helper.chmod(0o700)
    result = subprocess.run(["qemu-arm", "-L", "/usr/arm-linux-gnueabihf", str(helper), "--serve"],
                            input=frame(4) + frame(3), capture_output=True, check=True, timeout=15)
    if len(result.stdout) != 30 or result.stdout[:5] != struct.pack("<IB", 21, 0):
        raise ValueError("unexpected upstream configuration frame")
    configuration = result.stdout[5:25]
    if struct.unpack_from("<I", configuration)[0] != 5:
        raise ValueError("unexpected protocol version")
    raw = bytearray(layout["build_token_offset"] + 16)
    raw[-16:] = configuration[4:]
    write_header(output / "resources.h", raw, layout, image)
    (output / "baseline.json").write_text(json.dumps({
        "configuration_sha256": hashlib.sha256(configuration).hexdigest(),
        "image_sha256": layout["image_sha256"],
        "image_bytes": size,
    }))
    # Neither the build token nor any account material belongs in build logs.
    print("Verified upstream decoder and recovered its pinned static resources")


if __name__ == "__main__":
    main()
