# Codec 20 (Opus) test vector

These files are identical to `couplet-physical-ai/talia-band`'s `protocol/fixtures/audio/` fixtures, which are pinned by the firmware host test (`firmware/band/host/test_main.c`, test `opus`).
See that directory's README for how they are made.

| File | Contents |
|---|---|
| `opus-tv.packets` | 150 Opus packets as `[length u16 LE][packet]`, each one BLE audio payload: 79 bytes, TOC `0xB1`, 20 ms. FNV-1a 64 over the packet bytes in order (lengths excluded): `0372b0a5b0db0168` |
| `opus-tv.input.pcm` | The encoder's input: 48,000 samples of a synthetic signal (never real audio), PCM16 LE, 16 kHz mono |
| `opus-tv.decoded.pcm` | The vendored fixed-point libopus 1.5.2 decode (fresh decoder, one `opus_decode` per packet): 48,000 samples, PCM16 LE |

`src/opus.rs` tests check the FNV, decode every packet and require the output to equal `opus-tv.decoded.pcm`
bit for bit (the same fixed-point source is compiled here), and require at least 15 dB against the input with the
40-sample encoder lookahead, skipping the first 8,000 samples (measured: 20.00 dB, as on the firmware). `src/band.rs`
tests feed the same packets through the TCP and BLE paths, with gaps, fragments and session changes.

sha256: `7b2e9be597d1cdd68e1e37f3deb238539182ce57705162dc2a99931c37e47484` packets,
`0b1f1d4c938ac956746bae071c64a38875d84d96c6947d29aaa13be6193eed7c` input,
`18e0f23b15b869056eef4e8cb978c233b66cde38610f5746b2bb1b4d4bbdceb7` decoded.
