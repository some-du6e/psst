This experimental host uses a separately installed, signed Widevine CDM.
No DRM module, device private key, license, or media key is distributed here.
The host uses temporary sessions and reports unsupported platform and output
protection features as unsupported. It does not emulate host verification.

The public CDM interface headers are from Kodi InputStream Adaptive commit
456aedc119b80064dff96bf535bb5f99ba6f2abb, under lib/cdm/cdm/media/cdm/api/.
These Chromium interface headers use BSD-3-Clause; see LICENSE.chromium.
The probe.cpp implementation uses the repository's MIT license.

The native sample test dynamically loads LGPL FFmpeg libraries for CENC
demuxing and AAC decoding. prepare_ffmpeg.py pins the shared LGPL build and
checks its SHA-256. Its license and documentation accompany the CI artifact.
Build source/configuration: https://github.com/FFmpeg-Builds/FFmpeg-Builds
FFmpeg source: https://github.com/FFmpeg/FFmpeg
