# Experimental Windows decoder

The C decoder, resource layout and original preparation script come from
[Spotiya](https://github.com/klockky/spotiya/tree/5e6b6e403dc09160ee06093f1dea079b4dc9802b/decoder).
Its MIT license is in LICENSE.spotiya. Windows pipe, clock and memory handling
are adapted here. Unicorn is pinned to revision
8028ec436f2d9376525352dd38ed9ed6b9f6be10; its licenses accompany the build.

The compatibility build recovers the checksum-verified static resources from
Spotiya's published v0.9.2 decoder. Those include fragments of Spotify Android
9.1.92.3058 and are not covered by Spotiya's MIT license. No APK, generated
resources, build token or account credentials are committed to this repository.
Generated files stay in GitHub Actions artifacts for this experiment.

This helper has no network access or audio output. It receives a per-file
license and encrypted byte ranges over stdin, and returns decrypted byte ranges
over stdout. psst retains login, fetching, seeking, decoding and audio output.
No Soloist or Spotify application process runs behind the interface.

License request encoding and parsing follow klockky/librespot's experimental
core/src/playplay.rs at ebacab525375858be6932cbc6c9867d74c957f7a.
The original license is included as LICENSE.librespot.
