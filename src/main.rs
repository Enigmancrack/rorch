//! `rorch` binary entry point: signal hygiene, logging, CLI dispatch.

#[tokio::main]
async fn main() {
    #[cfg(unix)]
    {
        // SAFETY: resetting SIGPIPE to the default disposition is process-wide and
        // has no memory-safety preconditions; it makes `rorch ... | head` exit
        // quietly instead of panicking on a closed stdout.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "rorch=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(err) = rorch::cli::main().await {
        eprintln!("rorch: {err:#}");
        std::process::exit(1);
    }
}
