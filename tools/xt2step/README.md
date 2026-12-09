# xt2step: Parasolid (.x_t / .x_b) to STEP for the estimator

OpenCASCADE (the 3D reader in `public/occt-import-js.*`) cannot read Parasolid
files: the only complete readers are licensed from Siemens. This tool converts a
Parasolid transmit file into a STEP file **in the browser**, and the app then reads
that STEP exactly like any other upload (sizes, holes, part names, 3D view).

* Parsing: [parasolid-kit](https://github.com/monozukuri-ai/parasolid-kit)'s
  `parasolid-core` crate (MIT AND Apache-2.0), pinned by git revision in `Cargo.toml`.
  It reads X_T text and X_B binary from Parasolid 8 up to current versions
  (SolidWorks, NX, Onshape, Inventor, Solid Edge, iCAD and others).
* Writing: `src/lib.rs` turns the parsed B-Rep into AP214 STEP in millimetres.
  Planes, cylinders, cones, spheres, tori, NURBS, swept, spun and offset
  surfaces and lines, circles, ellipses and NURBS curves are written exactly.
  Surface/surface intersection curves are rebuilt as smooth curves through
  points on both surfaces, and rolling-ball fillets as the pipe of the fillet
  radius around their spine (the same approach parasolid-kit uses).
* Assemblies: every body instance is placed with its transform and named from
  its Parasolid name attribute.

## Build

```sh
rustup target add wasm32-unknown-unknown
cargo build --release --lib --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/xt2step.wasm ../../public/xt2step.wasm
```

A command-line version for testing: `cargo run --release -- part.x_t part.step`.

## Browser interface

The wasm module has no imports. Exports: `memory`, `xt_alloc(len)`,
`xt_free(ptr,len)`, `xt_convert(ptr,len) -> 1|0`, `xt_out_ptr()`, `xt_out_len()`,
`xt_out_clear()`. On success the output is three lines (bodies, faces written,
faces skipped) followed by the STEP text; on failure it is the error message.
See `parasolidToStep` in `public/index.html`.

## Tested

81 of 82 public .x_t files (SolidWorks 1998 to 2024, NX, Onshape, Inventor,
MicroStation) convert and load in the app's reader; one file uses a Parasolid
schema the parser does not cover yet and gets a clear message.
