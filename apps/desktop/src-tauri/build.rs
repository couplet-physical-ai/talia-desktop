use std::path::Path;

fn main() {
    build_opus();
    tauri_build::build()
}

/// Compiles the vendored libopus 1.5.2 (`vendor/opus`, see its PROVENANCE.md) as fixed point, for
/// TALIA Band codec 20. It is plain C linked statically, so Linux, macOS (both universal halves) and
/// Windows (MSVC) need nothing beyond the C compiler Rust already uses.
fn build_opus() {
    let root = Path::new("vendor/opus");
    let mut build = cc::Build::new();
    for dir in ["celt", "silk", "silk/fixed", "src"] {
        let mut files: Vec<_> = std::fs::read_dir(root.join(dir))
            .expect("vendor/opus is missing")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "c"))
            .collect();
        files.sort();
        build.files(files);
    }
    for dir in ["include", "celt", "silk", "silk/fixed", "src"] {
        build.include(root.join(dir));
    }
    // The firmware's configuration (talia-band firmware/band/core/band_opus_config.h) without its
    // static pseudostack: fixed point, so decoding is bit-exact on every CPU and compiler.
    build
        .define("OPUS_BUILD", None)
        .define("FIXED_POINT", None)
        .define("DISABLE_FLOAT_API", None)
        .define("HAVE_LRINT", None)
        .define("HAVE_LRINTF", None);
    // Scratch arrays live on the stack. MSVC has no C99 variable-length arrays, so it uses alloca.
    if build.get_compiler().is_like_msvc() {
        build.define("USE_ALLOCA", None);
    } else {
        build.define("VAR_ARRAYS", None);
    }
    // Debug builds (the smoke tests run one) still decode at full speed; release keeps its profile.
    if std::env::var("OPT_LEVEL").as_deref() == Ok("0") {
        build.opt_level(2);
    }
    build.warnings(false).compile("opus");
    println!("cargo:rerun-if-changed=vendor/opus");
}
