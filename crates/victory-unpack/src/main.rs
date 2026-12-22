//! The helper (see the library). Built for the Mac's own architecture; it
//! reads from its standard input, answers on its standard output, and ends
//! when the input ends.
//!
//! - `victory-unpack-host <shared file>`: a call a stream (`victory_unpack::serve`).
//!   It opens the one file its argument names.
//! - `victory-unpack-host batch <shared memory's name> <threads>`: jobs by
//!   batches (`victory_unpack::batch::serve`). It opens the files its client
//!   names to it, for reading.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let run = match arguments.as_slice() {
        [mode, name, threads] if mode == "batch" => match (name.to_str(), threads.to_str().and_then(|t| t.parse::<usize>().ok())) {
            (Some(name), Some(threads)) if (1..=64).contains(&threads) => victory_unpack::batch::serve(name, threads, std::io::stdin().lock(), std::io::stdout()),
            _ => Err(std::io::Error::other("batch <shared memory's name> <threads, 1 to 64>")),
        },
        [path] => victory_unpack::serve(std::path::Path::new(path), std::io::stdin().lock(), std::io::stdout().lock()),
        _ => Err(std::io::Error::other("no shared file named")),
    };
    match run {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("victory-unpack-host: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
