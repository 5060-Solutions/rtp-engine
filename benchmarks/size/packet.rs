//! Build the same PCMU media packet as the two C probes.
use rtp_engine::rtp::RtpPacket;
use std::io::{self, Read, Write};

fn main() -> io::Result<()> {
    let mut payload = vec![0_u8; 160];
    io::stdin().read_exact(&mut payload)?;
    let packet = RtpPacket::simple(0, 42, 8_000, 7, payload);
    io::stdout().write_all(&packet.to_bytes())
}
