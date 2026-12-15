//! Short binary alias for Egregore.

fn main() {
    aletheia_egregore::broken_pipe::install();
    if let Err(error) = aletheia_egregore::cli::run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
