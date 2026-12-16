use std::num::NonZeroU32;

/// The RTP and NTP timestamps paired by a sender report. Align tracks
/// only when their senders share the same clock reference and CNAME.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SenderClock {
    /// Stream SSRC.
    pub ssrc: u32,
    /// Reference NTP time as 32 seconds bits and 32 fractional bits.
    pub ntp: u64,
    /// The RTP timestamp at the same instant as `ntp`.
    pub timestamp: u32,
}

impl SenderClock {
    /// Extract the matching sender report from an authenticated RTCP compound
    /// packet. An all-zero NTP timestamp has no synchronization information.
    pub fn from_rtcp(data: &[u8], sender: u32) -> Option<Self> {
        find(data, |p| {
            if p[1] != 200 || p.len() < 28 + usize::from(p[0] & 31) * 24 {
                return None;
            }
            let ssrc = u32::from_be_bytes(p[4..8].try_into().ok()?);
            let ntp = u64::from_be_bytes(p[8..16].try_into().ok()?);
            let timestamp = u32::from_be_bytes(p[16..20].try_into().ok()?);
            (ssrc == sender && ntp != 0).then_some(Self {
                ssrc,
                ntp,
                timestamp,
            })
        })
    }

    /// Estimate this sample's NTP time on the nearest wrap of the RTP
    /// clock. Refresh with each sender report. The signed offset must be
    /// less than half of one 32-bit timestamp cycle.
    pub fn ntp_at(self, timestamp: u32, clock_rate: NonZeroU32) -> u64 {
        let ticks = timestamp.wrapping_sub(self.timestamp) as i32;
        let delta = (i64::from(ticks) << 32) / i64::from(clock_rate.get());
        self.ntp.wrapping_add_signed(delta)
    }
}

/// Detect a Picture Loss Indication for a particular media SSRC. Use only
/// on authenticated (S)RTCP. The encoder should rate-limit its response.
pub fn contains_pli(data: &[u8], media_ssrc: u32) -> bool {
    find(data, |p| {
        (p.len() == 12 && p[1] == 206 && p[0] & 31 == 1 && p[8..12] == media_ssrc.to_be_bytes())
            .then_some(())
    })
    .is_some()
}

/// Walk RTCP length fields and validate the whole compound packet, including
/// padding, before trusting any matched feedback.
fn find<T>(mut data: &[u8], mut inspect: impl FnMut(&[u8]) -> Option<T>) -> Option<T> {
    let mut result = None;
    while !data.is_empty() {
        if data.len() < 4 || data[0] >> 6 != 2 {
            return None;
        }
        let bytes = (usize::from(u16::from_be_bytes([data[2], data[3]])) + 1) * 4;
        let (mut packet, rest) = data.split_at_checked(bytes)?;
        if packet[0] & 32 != 0 {
            let padding = usize::from(*packet.last()?);
            if !rest.is_empty() || padding == 0 || padding % 4 != 0 || padding > bytes - 4 {
                return None;
            }
            packet = &packet[..bytes - padding];
        }
        if result.is_none() {
            result = inspect(packet);
        }
        data = rest;
    }
    result
}

pub(super) fn pli(reporter: u32, media: u32) -> [u8; 12] {
    let mut packet = [0x81, 206, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0];
    packet[4..8].copy_from_slice(&reporter.to_be_bytes());
    packet[8..12].copy_from_slice(&media.to_be_bytes());
    packet
}
