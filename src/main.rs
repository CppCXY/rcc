mod backend;
mod driver;
mod frontend;
mod ir;
mod lower;

fn main() -> std::process::ExitCode {
    // Lowering still walks deeply nested source trees for diagnostics and
    // macro-heavy headers. Keep the persistent HIR arena flat, and give the
    // compiler worker a large reserve so pathological nesting cannot exhaust
    // the default thread stack while that transient traversal runs.
    match std::thread::Builder::new()
        .name("rcc-compile".to_string())
        .stack_size(128 * 1024 * 1024)
        .spawn(driver::main)
    {
        Ok(worker) => worker.join().unwrap_or(std::process::ExitCode::FAILURE),
        Err(error) => {
            eprintln!("rcc: error: cannot start compiler worker: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
