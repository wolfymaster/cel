//! Runs the test S3 server in the foreground, for trying the object-store backend by hand:
//! `cargo run -p cel-app --example s3_test_server -- <port> <bucket>`. It keeps its objects in memory,
//! does not check signatures and exists only for development; it is not part of any shipped binary.

#[allow(dead_code, reason = "the example drives only the part of the test server that serves requests")]
#[path = "../tests/common/s3_server.rs"]
mod s3_server;

use std::process::ExitCode;

const USAGE: &str = "usage: s3_test_server <port> <bucket>";

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (Some(port), Some(bucket), None) = (args.next(), args.next(), args.next()) else {
        return Err(USAGE.to_owned());
    };
    let port: u16 = port.parse().map_err(|_| format!("{port:?} is not a port number; {USAGE}"))?;
    let server =
        s3_server::S3Server::start_on(&bucket, port).map_err(|e| format!("cannot start on port {port}: {e}"))?;
    println!("serving bucket {bucket} at {}", server.endpoint());
    loop {
        std::thread::park();
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}
