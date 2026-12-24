//! Short binary alias for Egregore.

/// Freed memory goes back to the system while the process is idle (ADR 0022).
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() {
    aletheia_egregore::broken_pipe::install();
    if let Err(error) = aletheia_egregore::cli::run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
