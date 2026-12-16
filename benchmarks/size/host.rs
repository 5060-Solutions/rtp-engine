//! Minimal native ABI adapter for the C-host test only.
//! Keep the values dynamic across the ABI boundary (no cross-language LTO).
use rtp_engine::rtp::RtpHeader;

#[repr(C)]
pub struct Header {
    bytes: [u8; 12],
    length: u32,
}

// Only this benchmark exports a C symbol. The engine uses safe Rust.
#[unsafe(no_mangle)]
pub extern "C" fn probe_rtp_header(pt: u8, seq: u16, timestamp: u32, ssrc: u32) -> Header {
    let header = RtpHeader::new(pt, seq, timestamp, ssrc);
    let mut bytes = [0; 12];
    let length = header.write_packet(&[], &mut bytes).unwrap_or(0) as u32;
    Header { bytes, length }
}
