//! Measure HTTP TTFB through an already-running SOCKS listener.
//!
//!   cargo run -p bamdad-core --example e2e_probe -- 10808
//!
//! Uses the same rustls HTTP probe as the app's Ping button, so the UI e2e
//! does not depend on the platform curl/TLS stack.

use std::time::Duration;

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .expect("usage: e2e_probe <socks-port>")
        .parse()
        .expect("invalid socks port");
    match bamdad_core::httpprobe::measure(
        bamdad_core::httpprobe::Route::Socks(port),
        Duration::from_secs(20),
    ) {
        Ok(ms) => println!("{ms} ms"),
        Err(error) => {
            eprintln!("probe failed: {error}");
            std::process::exit(1);
        }
    }
}
