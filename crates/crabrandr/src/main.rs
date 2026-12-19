//! Command-line interface and daemon entry point.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [debug, dump, rest @ ..] = args.as_slice()
        && debug == "debug"
        && dump == "dump"
    {
        if let Err(error) = crabrandr::debug_dump::run(rest) {
            eprintln!("crabrandr: {error}");
            std::process::exit(1);
        }
        return;
    }
    println!("crabrandr {}", env!("CARGO_PKG_VERSION"));
}
