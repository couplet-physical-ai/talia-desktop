# Provenance: libopus (vendored subset)

| | |
|---|---|
| Upstream | Xiph.Org Opus reference implementation, <https://opus-codec.org> |
| Release | 1.5.2 |
| Tarball | <https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz> |
| Tarball sha256 | `65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1` |
| License | BSD 3-clause ([`COPYING`](COPYING)); patent licenses as described there |
| Vendored here | 2026-12-09, to decode TALIA Band codec 20 (Opus) in the desktop app |

## What is here

Byte-for-byte copies of the upstream files, in the upstream layout, the same subset the Band firmware uses.
[`SHA256SUMS`](SHA256SUMS) lists every upstream file. The upstream tarball sha256 was checked and all listed files matched. Do not edit them here. To update, replace the tree from a newer upstream release, update `SHA256SUMS` and this file, and re-run the decoder tests.

| Directory | Contents |
|---|---|
| `celt/` | `CELT_SOURCES` from `celt_sources.mk`, and every `celt/*.h` except the float and NE10 static modes |
| `silk/`, `silk/fixed/` | `SILK_SOURCES` and `SILK_SOURCES_FIXED` from `silk_sources.mk`, and their headers |
| `src/` | `OPUS_SOURCES` from `opus_sources.mk` without multistream, projection and `mapping_matrix` |
| `include/` | the public headers |

Not vendored: `dnn/` (DRED, LACE/NoLACE, deep PLC), float SILK, the analysis/MLP float sources, the ARM/x86/MIPS intrinsics and assembly, tests, docs and the build systems.

## How TALIA builds it

`build.rs` compiles every `.c` file here with the `cc` crate into a static library; there is no `config.h` and no system libopus. The defines match the Band firmware configuration except its static pseudostack:

- `OPUS_BUILD`, `FIXED_POINT`, `DISABLE_FLOAT_API`: fixed point, so the decoder output is bit-exact on every CPU and compiler (checked against the protocol test vector in `tests/fixtures/opus/`);
- `HAVE_LRINT`, `HAVE_LRINTF`;
- `VAR_ARRAYS` for scratch memory, or `USE_ALLOCA` with MSVC, which has no C99 variable-length arrays;
- generic C only (no `OPUS_ARM_*`/`OPUS_X86_*`, no run-time CPU detection).

Only the decoder is called (`src/opus.rs`: `opus_decoder_create`, `opus_decode`, `opus_decoder_destroy`); the linker leaves out the encoder.
