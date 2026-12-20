# Decode QR codes in-process with rqrr

## Context

textlens captures a screen selection and copies what it recognises, entirely in memory.
It must also copy the payload of a QR code in the selection, with no screenshot written
to disk. The existing pipeline shells out to `slurp`, `grim`, `tesseract` and `wl-copy`
and has no Cargo dependencies. External decoders exist in Arch (`zbar`, `zxing-cpp`),
but their stdin support is unverified and a temporary file would break the no-disk
invariant.

## Decision

Decode QR codes in-process with the pure-Rust `rqrr` crate, decoding `grim`'s PNG with
`image` enabled only for its `png` feature. QR decoding runs before OCR; if no QR code
decodes, the same PNG goes to `tesseract`.

## Consequences

- No new runtime package; the pipeline stays in memory.
- First Cargo dependencies: build time grows, mainly from `image`.
- `rqrr` is weaker than `zxing-cpp` on photographed or low-quality codes; screen captures
  are crisp enough. Switching would mean changing `decode_qr` and this ADR.
