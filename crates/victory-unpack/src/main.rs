//! The helper (see the library). Built for the Mac's own architecture; it
//! reads from its standard input, answers on its standard output, and ends
//! when the input ends.
//!
//! - `victory-unpack-host <shared file>`: a call a stream (`victory_unpack::serve`).
//!   It opens the one file its argument names.
//! - `victory-unpack-host batch <the shared file> <threads> <port> <word>`: jobs by
//!   batches (`victory_unpack::batch::serve`). It opens the files its client
//!   names to it, for reading.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let run = match arguments.as_slice() {
        [mode, shared, threads, port, word] if mode == "batch" => {
            let number = |text: &std::ffi::OsString| text.to_str().and_then(|t| t.parse::<usize>().ok());
            // The word, as its client wrote it: 32 hexadecimal digits.
            let word: Option<Vec<u8>> = word.to_str().filter(|w| w.len() == 32 && w.is_ascii()).and_then(|w| (0..16).map(|n| u8::from_str_radix(&w[2 * n..2 * n + 2], 16).ok()).collect());
            match (number(threads), number(port).and_then(|p| u16::try_from(p).ok()), word) {
                (Some(threads), Some(port), Some(word)) if (1..=64).contains(&threads) => {
                    use std::io::Write;
                    // To this machine only, and to the port its client listens on.
                    std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).and_then(|mut stream| {
                        stream.set_nodelay(true)?;
                        stream.write_all(&word)?;
                        victory_unpack::batch::serve(std::path::Path::new(shared), threads, stream.try_clone()?, stream)
                    })
                }
                _ => Err(std::io::Error::other("batch <the shared file> <threads, 1 to 64> <port> <word>")),
            }
        }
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
