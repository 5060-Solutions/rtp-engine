//! RTCP (RTP Control Protocol) implementation.
//!
//! Provides Sender Reports (SR) and Receiver Reports (RR) per RFC 3550.

/// RTCP packet types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RtcpType {
    /// Sender Report
    SenderReport = 200,
    /// Receiver Report
    ReceiverReport = 201,
    /// Source Description
    SourceDescription = 202,
    /// Goodbye
    Goodbye = 203,
    /// Application-defined
    ApplicationDefined = 204,
}

impl RtcpType {
    /// Parse an RTCP type from a byte.
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            200 => Some(Self::SenderReport),
            201 => Some(Self::ReceiverReport),
            202 => Some(Self::SourceDescription),
            203 => Some(Self::Goodbye),
            204 => Some(Self::ApplicationDefined),
            _ => None,
        }
    }
}

/// A parsed RTCP packet.
#[derive(Debug, Clone)]
pub struct RtcpPacket {
    /// Packet type.
    pub packet_type: RtcpType,
    /// SSRC of the sender.
    pub ssrc: u32,
    /// Raw packet data.
    pub data: Vec<u8>,
}

impl RtcpPacket {
    /// Parse an RTCP packet from raw bytes.
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 8 {
            return None;
        }

        let version = (data[0] >> 6) & 0x03;
        if version != 2 {
            return None;
        }

        let packet_type = RtcpType::from_byte(data[1])?;
        let ssrc = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);

        Some(Self {
            packet_type,
            ssrc,
            data: data.to_vec(),
        })
    }
}

/// Build an RTCP Sender Report (SR) packet.
///
/// # Arguments
/// * `ssrc` - Synchronization source identifier
/// * `packets_sent` - Total RTP packets sent
/// * `octets_sent` - Total payload octets sent
/// * `rtp_ts` - The stream's RTP timestamp at this instant, on the codec's
///   clock — i.e. the timestamp the next RTP packet will carry. The receiver
///   pairs it with the NTP time to line the stream up against the wall clock,
///   so it must be the stream's own counter, not a guess derived at 8 kHz.
pub fn build_rtcp_sr(ssrc: u32, packets_sent: u32, octets_sent: u32, rtp_ts: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(28);

    // V=2, P=0, RC=0, PT=200 (SR)
    buf.push(0x80);
    buf.push(200);

    // Length in 32-bit words minus one = 6
    buf.extend_from_slice(&6u16.to_be_bytes());

    // SSRC
    buf.extend_from_slice(&ssrc.to_be_bytes());

    // NTP timestamp (simplified: use system time)
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let ntp_sec = now.as_secs() + 2_208_988_800; // NTP epoch offset
    let ntp_frac = ((now.subsec_nanos() as u64) << 32) / 1_000_000_000;
    buf.extend_from_slice(&(ntp_sec as u32).to_be_bytes());
    buf.extend_from_slice(&(ntp_frac as u32).to_be_bytes());

    // RTP timestamp, on the stream's own clock
    buf.extend_from_slice(&rtp_ts.to_be_bytes());

    // Sender's packet count
    buf.extend_from_slice(&packets_sent.to_be_bytes());

    // Sender's octet count
    buf.extend_from_slice(&octets_sent.to_be_bytes());

    buf
}

/// Build an RTCP Receiver Report (RR) packet.
///
/// # Arguments
/// * `ssrc` - Our SSRC
/// * `remote_ssrc` - SSRC of the source we're reporting on
/// * `loss_fraction` - Fraction of packets lost (0-255)
/// * `cumulative_lost` - Total packets lost (24-bit)
/// * `highest_seq` - Highest sequence number received (with cycles)
/// * `jitter` - Interarrival jitter
pub fn build_rtcp_rr(
    ssrc: u32,
    remote_ssrc: u32,
    loss_fraction: u8,
    cumulative_lost: u32,
    highest_seq: u32,
    jitter: u32,
) -> Vec<u8> {
    build_rtcp_rr_with_timing(
        ssrc,
        remote_ssrc,
        loss_fraction,
        cumulative_lost,
        highest_seq,
        jitter,
        0,
        0,
    )
}

/// [`build_rtcp_rr`] with the last-SR fields filled in, so the far end can
/// work out the round trip (RFC 3550 §6.4.1): `last_sr` is the middle 32 bits
/// of the NTP timestamp of the last SR received from `remote_ssrc` (zero for
/// none) and `delay_since_last_sr` the time since it arrived, in 1/65536 s.
#[allow(clippy::too_many_arguments)]
pub fn build_rtcp_rr_with_timing(
    ssrc: u32,
    remote_ssrc: u32,
    loss_fraction: u8,
    cumulative_lost: u32,
    highest_seq: u32,
    jitter: u32,
    last_sr: u32,
    delay_since_last_sr: u32,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32);

    // V=2, P=0, RC=1, PT=201 (RR)
    buf.push(0x81);
    buf.push(201);

    // Length = 7 (32-bit words minus one)
    buf.extend_from_slice(&7u16.to_be_bytes());

    // Our SSRC
    buf.extend_from_slice(&ssrc.to_be_bytes());

    // Report block
    buf.extend_from_slice(&remote_ssrc.to_be_bytes());

    // Fraction lost (8 bits) + cumulative lost (24 bits)
    let lost_word = ((loss_fraction as u32) << 24) | (cumulative_lost & 0x00FF_FFFF);
    buf.extend_from_slice(&lost_word.to_be_bytes());

    // Extended highest sequence number
    buf.extend_from_slice(&highest_seq.to_be_bytes());

    // Interarrival jitter
    buf.extend_from_slice(&jitter.to_be_bytes());

    // Last SR timestamp and the delay since it arrived
    buf.extend_from_slice(&last_sr.to_be_bytes());
    buf.extend_from_slice(&delay_since_last_sr.to_be_bytes());

    buf
}

/// The middle 32 bits of the NTP timestamp of `time` (16.16 fixed-point
/// seconds), the unit of an RTCP report block's LSR and DLSR fields.
pub fn ntp_middle_32(time: std::time::SystemTime) -> u32 {
    let since_epoch = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = since_epoch.as_secs() + 2_208_988_800;
    let frac = (u64::from(since_epoch.subsec_nanos()) << 32) / 1_000_000_000;
    (((secs & 0xFFFF) << 16) | (frac >> 16)) as u32
}

/// One report block of an SR or RR (RFC 3550 §6.4.1): what the reporter
/// measured of the stream from `ssrc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportBlock {
    /// The source this block reports on.
    pub ssrc: u32,
    /// Loss since the reporter's previous report, out of 256.
    pub fraction_lost: u8,
    /// Packets lost over the whole stream (signed 24 bits: duplicates can
    /// make it negative).
    pub cumulative_lost: i32,
    /// Extended highest sequence number received.
    pub highest_seq: u32,
    /// Interarrival jitter, in RTP timestamp units.
    pub jitter: u32,
    /// Middle 32 bits of the NTP time of the last SR the reporter received.
    pub last_sr: u32,
    /// Delay between receiving that SR and sending this block, in 1/65536 s.
    pub delay_since_last_sr: u32,
}

impl ReportBlock {
    fn parse(b: &[u8]) -> Option<Self> {
        let word = |i: usize| -> Option<u32> {
            Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
        };
        let lost = word(4)?;
        // Sign-extend the 24-bit cumulative loss.
        let cumulative_lost = ((lost << 8) as i32) >> 8;
        Some(Self {
            ssrc: word(0)?,
            fraction_lost: (lost >> 24) as u8,
            cumulative_lost,
            highest_seq: word(8)?,
            jitter: word(12)?,
            last_sr: word(16)?,
            delay_since_last_sr: word(20)?,
        })
    }

    /// The round trip this block shows, given when it arrived (`arrival`, in
    /// the same NTP middle-32 units): `arrival - LSR - DLSR`. `None` when the
    /// reporter has had no SR from us yet (LSR zero) or the result is
    /// negative, which clock trouble or a stale block can produce.
    pub fn round_trip(&self, arrival: u32) -> Option<std::time::Duration> {
        if self.last_sr == 0 {
            return None;
        }
        let units = arrival
            .wrapping_sub(self.last_sr)
            .wrapping_sub(self.delay_since_last_sr);
        if units >= 0x8000_0000 {
            return None;
        }
        Some(std::time::Duration::from_micros(
            u64::from(units) * 1_000_000 / 65_536,
        ))
    }
}

/// What one compound RTCP datagram said: the SRs it carried (sender SSRC
/// and the middle 32 bits of their NTP time) and every report block of its
/// SRs and RRs. Packets of other types are skipped; a truncated packet ends
/// the walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtcpReports {
    /// (sender SSRC, NTP middle 32 bits) of each SR.
    pub sender_reports: Vec<(u32, u32)>,
    /// (reporter SSRC, block) of every report block.
    pub blocks: Vec<(u32, ReportBlock)>,
}

/// Walk a compound RTCP datagram (RFC 3550 §6.1) for its reports.
pub fn parse_rtcp_reports(data: &[u8]) -> RtcpReports {
    let mut out = RtcpReports::default();
    let mut rest = data;
    while rest.len() >= 8 {
        if rest[0] >> 6 != 2 {
            break;
        }
        let count = usize::from(rest[0] & 0x1F);
        let pt = rest[1];
        let len = (usize::from(u16::from_be_bytes([rest[2], rest[3]])) + 1) * 4;
        let Some(packet) = rest.get(..len) else {
            break;
        };
        let reporter = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let blocks_at = match pt {
            200 if packet.len() >= 28 => {
                let ntp_mid = u32::from_be_bytes([packet[10], packet[11], packet[12], packet[13]]);
                out.sender_reports.push((reporter, ntp_mid));
                Some(28)
            }
            201 => Some(8),
            _ => None,
        };
        if let Some(at) = blocks_at {
            for i in 0..count {
                let start = at + i * 24;
                match packet.get(start..start + 24).and_then(ReportBlock::parse) {
                    Some(block) => out.blocks.push((reporter, block)),
                    None => break,
                }
            }
        }
        rest = &rest[len..];
    }
    out
}

/// Build an RTCP BYE packet.
///
/// # Arguments
/// * `ssrc` - SSRC of the source leaving
pub fn build_rtcp_bye(ssrc: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8);

    // V=2, P=0, SC=1, PT=203 (BYE)
    buf.push(0x81);
    buf.push(203);

    // Length = 1 (one 32-bit word of SSRC)
    buf.extend_from_slice(&1u16.to_be_bytes());

    // SSRC
    buf.extend_from_slice(&ssrc.to_be_bytes());

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_rtcp_sr() {
        let sr = build_rtcp_sr(0x12345678, 100, 16000, 0);

        // Check header
        assert_eq!(sr[0] & 0xC0, 0x80); // V=2
        assert_eq!(sr[1], 200); // PT=SR

        // Check SSRC
        let ssrc = u32::from_be_bytes([sr[4], sr[5], sr[6], sr[7]]);
        assert_eq!(ssrc, 0x12345678);
    }

    /// The SR carries the RTP timestamp it is given, verbatim: the stream's
    /// own counter on the codec's clock, whatever rate that is.
    #[test]
    fn sr_carries_the_streams_rtp_timestamp() {
        let sr = build_rtcp_sr(0x12345678, 100, 16000, 0xCAFE_F00D);
        let rtp_ts = u32::from_be_bytes([sr[16], sr[17], sr[18], sr[19]]);
        assert_eq!(rtp_ts, 0xCAFE_F00D);
    }

    #[test]
    fn test_build_rtcp_rr() {
        let rr = build_rtcp_rr(0xAAAAAAAA, 0xBBBBBBBB, 25, 100, 5000, 160);

        assert_eq!(rr[0] & 0xC0, 0x80); // V=2
        assert_eq!(rr[0] & 0x1F, 1); // RC=1
        assert_eq!(rr[1], 201); // PT=RR

        // Check our SSRC
        let ssrc = u32::from_be_bytes([rr[4], rr[5], rr[6], rr[7]]);
        assert_eq!(ssrc, 0xAAAAAAAA);

        // Check remote SSRC
        let remote_ssrc = u32::from_be_bytes([rr[8], rr[9], rr[10], rr[11]]);
        assert_eq!(remote_ssrc, 0xBBBBBBBB);
    }

    #[test]
    fn test_build_rtcp_bye() {
        let bye = build_rtcp_bye(0xDEADBEEF);

        assert_eq!(bye.len(), 8);
        assert_eq!(bye[1], 203); // PT=BYE

        let ssrc = u32::from_be_bytes([bye[4], bye[5], bye[6], bye[7]]);
        assert_eq!(ssrc, 0xDEADBEEF);
    }

    #[test]
    fn test_parse_rtcp() {
        let sr = build_rtcp_sr(0x12345678, 100, 16000, 0);
        let parsed = RtcpPacket::parse(&sr).unwrap();

        assert_eq!(parsed.packet_type, RtcpType::SenderReport);
        assert_eq!(parsed.ssrc, 0x12345678);
    }

    #[test]
    fn test_parse_rtcp_rr() {
        let rr = build_rtcp_rr(0xAAAAAAAA, 0xBBBBBBBB, 25, 100, 5000, 160);
        let parsed = RtcpPacket::parse(&rr).unwrap();

        assert_eq!(parsed.packet_type, RtcpType::ReceiverReport);
        assert_eq!(parsed.ssrc, 0xAAAAAAAA);
    }

    #[test]
    fn test_parse_rtcp_bye() {
        let bye = build_rtcp_bye(0xDEADBEEF);
        let parsed = RtcpPacket::parse(&bye).unwrap();

        assert_eq!(parsed.packet_type, RtcpType::Goodbye);
        assert_eq!(parsed.ssrc, 0xDEADBEEF);
    }

    #[test]
    fn test_parse_rtcp_too_short() {
        // Less than 8 bytes
        assert!(RtcpPacket::parse(&[0x80, 200, 0x00, 0x01]).is_none());
        assert!(RtcpPacket::parse(&[]).is_none());
    }

    #[test]
    fn test_parse_rtcp_invalid_version() {
        // Version 0
        let invalid = [0x00, 200, 0x00, 0x06, 0x12, 0x34, 0x56, 0x78];
        assert!(RtcpPacket::parse(&invalid).is_none());
    }

    #[test]
    fn test_parse_rtcp_unknown_type() {
        // Unknown packet type 199
        let unknown = [0x80, 199, 0x00, 0x01, 0x12, 0x34, 0x56, 0x78];
        assert!(RtcpPacket::parse(&unknown).is_none());
    }

    #[test]
    fn test_rtcp_type_from_byte() {
        assert_eq!(RtcpType::from_byte(200), Some(RtcpType::SenderReport));
        assert_eq!(RtcpType::from_byte(201), Some(RtcpType::ReceiverReport));
        assert_eq!(RtcpType::from_byte(202), Some(RtcpType::SourceDescription));
        assert_eq!(RtcpType::from_byte(203), Some(RtcpType::Goodbye));
        assert_eq!(RtcpType::from_byte(204), Some(RtcpType::ApplicationDefined));
        assert_eq!(RtcpType::from_byte(199), None);
        assert_eq!(RtcpType::from_byte(205), None);
    }

    #[test]
    fn test_rtcp_sr_structure() {
        let sr = build_rtcp_sr(0x12345678, 1000, 160000, 0);

        // Length check: header(4) + SSRC(4) + NTP(8) + RTP-ts(4) + counts(8) = 28 bytes
        assert_eq!(sr.len(), 28);

        // Version and type
        assert_eq!(sr[0] >> 6, 2); // V=2
        assert_eq!(sr[1], 200); // PT=SR

        // Length field (in 32-bit words minus 1)
        let length = u16::from_be_bytes([sr[2], sr[3]]);
        assert_eq!(length, 6); // (28 - 4) / 4 = 6

        // Packet count
        let packets = u32::from_be_bytes([sr[20], sr[21], sr[22], sr[23]]);
        assert_eq!(packets, 1000);

        // Octet count
        let octets = u32::from_be_bytes([sr[24], sr[25], sr[26], sr[27]]);
        assert_eq!(octets, 160000);
    }

    #[test]
    fn test_rtcp_rr_structure() {
        let rr = build_rtcp_rr(0xAAAAAAAA, 0xBBBBBBBB, 64, 256, 0x00010064, 320);

        // Length check: header(4) + SSRC(4) + report_block(24) = 32 bytes
        assert_eq!(rr.len(), 32);

        // Loss fraction and cumulative
        let loss_word = u32::from_be_bytes([rr[12], rr[13], rr[14], rr[15]]);
        let loss_fraction = (loss_word >> 24) as u8;
        let cumulative_lost = loss_word & 0x00FFFFFF;
        assert_eq!(loss_fraction, 64);
        assert_eq!(cumulative_lost, 256);

        // Extended highest seq
        let ext_seq = u32::from_be_bytes([rr[16], rr[17], rr[18], rr[19]]);
        assert_eq!(ext_seq, 0x00010064);

        // Jitter
        let jitter = u32::from_be_bytes([rr[20], rr[21], rr[22], rr[23]]);
        assert_eq!(jitter, 320);
    }

    #[test]
    fn test_rtcp_bye_structure() {
        let bye = build_rtcp_bye(0xCAFEBABE);

        // SC=1 in first byte
        assert_eq!(bye[0] & 0x1F, 1);

        // PT=BYE (203)
        assert_eq!(bye[1], 203);

        // Length = 1
        let length = u16::from_be_bytes([bye[2], bye[3]]);
        assert_eq!(length, 1);
    }

    #[test]
    fn rr_with_timing_carries_lsr_and_dlsr() {
        let rr = build_rtcp_rr_with_timing(1, 2, 3, 4, 5, 6, 0xAABB_CCDD, 0x0001_8000);
        assert_eq!(
            u32::from_be_bytes([rr[24], rr[25], rr[26], rr[27]]),
            0xAABB_CCDD
        );
        assert_eq!(
            u32::from_be_bytes([rr[28], rr[29], rr[30], rr[31]]),
            0x0001_8000
        );
        // The old builder leaves them zero.
        let plain = build_rtcp_rr(1, 2, 3, 4, 5, 6);
        assert_eq!(&plain[24..], &[0; 8]);
    }

    /// A compound SR + SDES from the far end: the SR's NTP time and its one
    /// report block, with the sign of a negative cumulative loss kept.
    #[test]
    fn compound_reports_are_parsed() {
        let mut sr = build_rtcp_sr(0xBBBB_BBBB, 10, 1600, 0);
        // Turn it into an SR with one report block on our stream.
        sr[0] = 0x81;
        sr[2..4].copy_from_slice(&12u16.to_be_bytes());
        let rr = build_rtcp_rr_with_timing(0, 0xAAAA_AAAA, 64, 0x00FF_FFFF, 900, 80, 77, 88);
        sr.extend_from_slice(&rr[8..]);
        let sdes = [0x81, 202, 0, 1, 0xBB, 0xBB, 0xBB, 0xBB];
        let mut datagram = sdes.to_vec();
        datagram.splice(0..0, sr.iter().copied());
        let ntp_mid = u32::from_be_bytes([sr[10], sr[11], sr[12], sr[13]]);

        let got = parse_rtcp_reports(&datagram);
        assert_eq!(got.sender_reports, vec![(0xBBBB_BBBB, ntp_mid)]);
        assert_eq!(got.blocks.len(), 1);
        let (reporter, block) = got.blocks[0];
        assert_eq!(reporter, 0xBBBB_BBBB);
        assert_eq!(block.ssrc, 0xAAAA_AAAA);
        assert_eq!(block.fraction_lost, 64);
        assert_eq!(block.cumulative_lost, -1);
        assert_eq!((block.highest_seq, block.jitter), (900, 80));
        assert_eq!((block.last_sr, block.delay_since_last_sr), (77, 88));
    }

    #[test]
    fn a_plain_rr_and_truncated_data_are_handled() {
        let rr = build_rtcp_rr(0xCC, 0xAA, 0, 0, 1, 2);
        let got = parse_rtcp_reports(&rr);
        assert_eq!(got.blocks.len(), 1);
        assert_eq!(got.sender_reports, Vec::<(u32, u32)>::new());
        assert_eq!(parse_rtcp_reports(&rr[..20]), RtcpReports::default());
        assert_eq!(parse_rtcp_reports(&[]), RtcpReports::default());
    }

    /// RTT = arrival - LSR - DLSR, in 1/65536 s.
    #[test]
    fn round_trip_from_a_report_block() {
        let block = ReportBlock {
            ssrc: 1,
            fraction_lost: 0,
            cumulative_lost: 0,
            highest_seq: 0,
            jitter: 0,
            last_sr: 0x0001_0000,
            // Held for 0.5 s.
            delay_since_last_sr: 0x0000_8000,
        };
        // Arrives 0.6 s after our SR left: 100 ms round trip.
        let arrival = 0x0001_0000 + 0x0000_8000 + 6554;
        let rtt = block.round_trip(arrival).unwrap();
        assert!((rtt.as_secs_f64() - 0.1).abs() < 0.001, "{rtt:?}");
        // No SR seen yet, and a negative result, give nothing.
        assert_eq!(
            ReportBlock {
                last_sr: 0,
                ..block
            }
            .round_trip(arrival),
            None
        );
        assert_eq!(block.round_trip(0x0001_0000), None);
    }

    #[test]
    fn ntp_middle_32_is_sixteen_dot_sixteen_seconds() {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_500);
        let mid = ntp_middle_32(t);
        let secs = (1 + 2_208_988_800u64) & 0xFFFF;
        assert_eq!(mid >> 16, secs as u32);
        assert_eq!(mid & 0xFFFF, 0x8000);
    }
}
