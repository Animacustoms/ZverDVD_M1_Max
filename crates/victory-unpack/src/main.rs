//! `victory-unpack-host <shared file>`: the helper (see the library). Built
//! for the Mac's own architecture; it reads requests from its standard
//! input, answers on its standard output, and ends when the input ends.
//! It opens the one file its argument names and nothing else.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    let Some(path) = std::env::args_os().nth(1) else {
        eprintln!("victory-unpack-host: no shared file named");
        return std::process::ExitCode::from(2);
    };
    match victory_unpack::serve(std::path::Path::new(&path), std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("victory-unpack-host: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
