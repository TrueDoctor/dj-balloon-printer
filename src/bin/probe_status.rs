//! Open the printer device via tokio-serial, run one full status poll,
//! print the result. Verifies that our Rust-side bidirectional I/O
//! works without needing the daemon's full pipeline.
//!
//! Usage:
//!     cargo run --bin probe-status

#[path = "../status.rs"]
mod status;

use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/dev/thermal-printer".to_string());

    eprintln!("opening {} via tokio-serial (9600 8N1)", path);
    let builder = tokio_serial::new(&path, 9600)
        .data_bits(tokio_serial::DataBits::Eight)
        .parity(tokio_serial::Parity::None)
        .stop_bits(tokio_serial::StopBits::One)
        .flow_control(tokio_serial::FlowControl::None)
        .timeout(Duration::from_millis(500));
    let mut f = tokio_serial::SerialStream::open(&builder)?;

    tokio::time::sleep(Duration::from_millis(100)).await;

    eprintln!("running status::poll...");
    let s = status::poll(&mut f).await;
    eprintln!("poll returned");
    println!("result: {:?}", s);
    println!("label:  {}", s.label());
    println!("clean:  {}", s.is_clean());

    drop(f);
    std::process::exit(0);
}
