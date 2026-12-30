mod backend;
mod compiler_env;
mod driver;
mod frontend;
mod ir;
mod lower;
mod opt;
mod platform;

fn main() -> std::process::ExitCode {
    // Parsing and lowering walk the syntax tree recursively even though the
    // persistent HIR is flat. Give the compiler worker a large reserve so
    // pathological source nesting cannot exhaust the default thread stack.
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
