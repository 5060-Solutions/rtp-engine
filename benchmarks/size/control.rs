//! No rtp-engine. Use the same Rust I/O and one write with a fixed RTP header.
use std::io::{self, Read, Write};

fn main() -> io::Result<()> {
    let mut payload = vec![0_u8; 160];
    io::stdin().read_exact(&mut payload)?;
    let mut packet = Vec::with_capacity(12 + payload.len());
    packet.extend_from_slice(&[0x80, 0, 0, 42, 0, 0, 31, 64, 0, 0, 0, 7]);
    packet.extend_from_slice(&payload);
    io::stdout().write_all(&packet)
}
