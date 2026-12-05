"""Exercise the Windows binary pipe protocol without an account or network."""
import hashlib
import json
from pathlib import Path
import struct
import subprocess
import sys


def frame(data):
    return struct.pack("<I", len(data)) + data


def main():
    executable, baseline = sys.argv[1:]
    expected = json.loads(Path(baseline).read_text())
    info = json.loads(subprocess.check_output([executable, "--info"], timeout=5))
    assert info["static_image_bytes"] == expected["image_bytes"]
    # All byte values exercise Windows CR/LF and Ctrl-Z handling in pipes.
    data = frame(bytes([255]) + bytes(range(256))) + frame(bytes([4])) + frame(bytes([3]))
    result = subprocess.run([executable, "--serve"], input=data, capture_output=True, timeout=15)
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert result.stdout[:5] == struct.pack("<IB", 1, 2)
    assert result.stdout[5:10] == struct.pack("<IB", 21, 0)
    configuration = result.stdout[10:30]
    assert hashlib.sha256(configuration).hexdigest() == expected["configuration_sha256"]
    assert result.stdout[30:] == struct.pack("<IB", 1, 0)
    for bad in [b"\0\0\0\0", struct.pack("<I", 0xffffffff), b"\x01\0"]:
        result = subprocess.run([executable, "--serve"], input=bad, capture_output=True, timeout=5)
        assert result.returncode == 2
    print("Windows binary pipes, configuration, shutdown and malformed-frame checks passed")


if __name__ == "__main__":
    main()
