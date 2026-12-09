//! Command-line converter: `xt2step input.x_t output.step`.
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: xt2step INPUT.x_t OUTPUT.step");
        std::process::exit(2);
    }
    let bytes = match std::fs::read(&args[1]) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("read failed: {e}");
            std::process::exit(1);
        }
    };
    let name = std::path::Path::new(&args[1])
        .file_stem()
        .map_or(String::new(), |s| s.to_string_lossy().into_owned());
    match xt2step::convert(&bytes, &name) {
        Ok(c) => {
            if let Err(e) = std::fs::write(&args[2], c.step) {
                eprintln!("write failed: {e}");
                std::process::exit(1);
            }
            println!("bodies={} faces={} skipped={}", c.bodies, c.faces_written, c.faces_skipped);
        }
        Err(e) => {
            eprintln!("convert failed: {e}");
            std::process::exit(1);
        }
    }
}
