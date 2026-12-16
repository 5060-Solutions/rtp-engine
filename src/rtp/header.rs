//! RTP header structures and parsing.

/// A validated, borrowed RTP packet. Parsing never allocates, including
/// for CSRC lists and header extensions. `payload` excludes RTP padding.
///
/// ```
/// use rtp_engine::rtp::{RtpHeader, RtpView};
/// let bytes = RtpHeader::new(0, 42, 8000, 7).packet_bytes(&[0xff; 160]);
/// let packet = RtpView::parse(&bytes).unwrap();
/// assert_eq!((packet.sequence, packet.ssrc), (42, 7));
/// assert_eq!(packet.payload, &[0xff; 160]);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpView<'a> {
    /// The marker bit.
    pub marker: bool,
    /// Payload type, excluding the marker bit.
    pub payload_type: u8,
    /// Sequence number in host byte order.
    pub sequence: u16,
    /// Timestamp in RTP clock ticks.
    pub timestamp: u32,
    /// Synchronization source identifier.
    pub ssrc: u32,
    /// Media bytes after the header, excluding any RTP padding.
    pub payload: &'a [u8],
    header: &'a [u8],
}

impl<'a> RtpView<'a> {
    /// Parse an RTP v2 datagram. Returns `None` for an invalid version,
    /// a truncated header, or invalid padding. Authenticate and decrypt
    /// SRTP packets before calling this function.
    #[inline]
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let mut view = Self::with_padding(data)?;
        if view.header[0] & 0x20 != 0 {
            let pad = usize::from(*view.payload.last()?);
            if pad == 0 {
                return None;
            }
            view.payload = view.payload.get(..view.payload.len().checked_sub(pad)?)?;
        }
        Some(view)
    }

    // Header-only callers can provide a header without the trailing bytes.
    // The original parse_rtp API also returns the padding in its payload.
    #[inline]
    pub(super) fn with_padding(data: &'a [u8]) -> Option<Self> {
        let fixed = data.first_chunk::<12>()?;
        let end = if fixed[0] == 0x80 {
            12
        } else {
            optional_end(data, fixed[0])?
        };
        let (header, payload) = data.split_at(end);
        Some(Self {
            marker: fixed[1] & 128 != 0,
            payload_type: fixed[1] & 127,
            sequence: u16::from_be_bytes([fixed[2], fixed[3]]),
            timestamp: u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]),
            ssrc: u32::from_be_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]),
            header,
            payload,
        })
    }

    /// The complete wire header, including CSRCs and any extension.
    #[inline]
    pub fn header_bytes(&self) -> &'a [u8] {
        self.header
    }

    /// Iterate contributing source identifiers without copying the list.
    pub fn csrcs(&self) -> impl ExactSizeIterator<Item = u32> + 'a {
        let end = 12 + usize::from(self.header[0] & 15) * 4;
        self.header[12..end]
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_be_bytes)
    }

    /// Extension bytes including the four-byte profile and word count.
    pub fn extension(&self) -> Option<&'a [u8]> {
        (self.header[0] & 0x10 != 0)
            .then(|| &self.header[12 + usize::from(self.header[0] & 15) * 4..])
    }

    /// Own the decoded header when it needs to outlive the packet.
    #[inline]
    pub fn to_header(&self) -> RtpHeader {
        let mut header =
            RtpHeader::new(self.payload_type, self.sequence, self.timestamp, self.ssrc);
        header.marker = self.marker;
        header.padding = self.header[0] & 0x20 != 0;
        if self.header.len() != 12 {
            header.csrc_count = self.header[0] & 15;
            header.csrc = self.csrcs().collect();
            header.extension = self.header[0] & 0x10 != 0;
            header.extension_data = self.extension().map(<[u8]>::to_vec);
        }
        header
    }
}

fn optional_end(data: &[u8], flags: u8) -> Option<usize> {
    if flags >> 6 != 2 {
        return None;
    }
    let mut end = 12 + usize::from(flags & 15) * 4;
    if flags & 0x10 != 0 {
        let prefix = data.get(end..)?.first_chunk::<4>()?;
        let words = u16::from_be_bytes([prefix[2], prefix[3]]);
        end += 4 + usize::from(words) * 4;
    }
    (end <= data.len()).then_some(end)
}

/// RTP packet header (RFC 3550).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpHeader {
    /// RTP version (always 2).
    pub version: u8,
    /// Padding flag.
    pub padding: bool,
    /// Extension flag.
    pub extension: bool,
    /// CSRC count.
    pub csrc_count: u8,
    /// Marker bit.
    pub marker: bool,
    /// Payload type (0-127).
    pub payload_type: u8,
    /// Sequence number (wraps at 65535).
    pub sequence: u16,
    /// Timestamp in clock rate units.
    pub timestamp: u32,
    /// Synchronization source identifier.
    pub ssrc: u32,
    /// Contributing source identifiers (0-15 entries).
    pub csrc: Vec<u32>,
    /// Header extension data (if extension flag is set).
    pub extension_data: Option<Vec<u8>>,
}

impl RtpHeader {
    /// Create a new RTP header with default values.
    #[inline]
    pub fn new(payload_type: u8, sequence: u16, timestamp: u32, ssrc: u32) -> Self {
        Self {
            version: 2,
            padding: false,
            extension: false,
            csrc_count: 0,
            marker: false,
            payload_type,
            sequence,
            timestamp,
            ssrc,
            csrc: Vec::new(),
            extension_data: None,
        }
    }

    /// Create a header with the marker bit set (e.g., for first packet of a talkspurt).
    pub fn with_marker(mut self) -> Self {
        self.marker = true;
        self
    }

    /// Parse an RTP header from raw bytes. See [`RtpView`] to borrow it instead.
    #[inline]
    pub fn parse(data: &[u8]) -> Option<Self> {
        Some(RtpView::with_padding(data)?.to_header())
    }

    #[inline]
    fn fixed_bytes(&self) -> [u8; 12] {
        let flags = (self.version << 6)
            | (u8::from(self.padding) << 5)
            | (u8::from(self.extension) << 4)
            | (self.csrc.len() as u8 & 0x0f);
        let pt = (u8::from(self.marker) << 7) | (self.payload_type & 0x7f);
        let [s0, s1] = self.sequence.to_be_bytes();
        let [t0, t1, t2, t3] = self.timestamp.to_be_bytes();
        let [i0, i1, i2, i3] = self.ssrc.to_be_bytes();
        [flags, pt, s0, s1, t0, t1, t2, t3, i0, i1, i2, i3]
    }

    /// Serialize just this header, including CSRCs and extensions.
    #[inline]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.packet_bytes(&[])
    }

    /// Build an owned datagram in one allocation, borrowing the encoded payload.
    /// For a reusable buffer, see [`Self::write_packet`].
    #[inline]
    pub fn packet_bytes(&self, payload: &[u8]) -> Vec<u8> {
        self.packet_with_tailroom(payload, 0)
    }

    #[inline]
    pub(crate) fn packet_with_tailroom(&self, payload: &[u8], extra: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.replace_packet(payload, extra, &mut bytes);
        bytes
    }

    #[inline]
    pub(crate) fn replace_packet(&self, payload: &[u8], extra: usize, bytes: &mut Vec<u8>) {
        bytes.clear();
        bytes.reserve(self.header_length() + payload.len() + extra);
        bytes.extend_from_slice(&self.fixed_bytes());
        if !self.csrc.is_empty() || self.extension_data.is_some() {
            bytes.resize(self.header_length(), 0);
            self.write_optional_fields(&mut bytes[12..]);
        }
        bytes.extend_from_slice(payload);
    }

    /// Write one datagram into caller-owned memory without allocating.
    /// Returns its length or `None` without modifying a short buffer.
    ///
    /// ```
    /// use rtp_engine::rtp::RtpHeader;
    /// let mut wire = [0u8; 1500];
    /// let header = RtpHeader::new(0, 42, 8000, 7);
    /// let len = header.write_packet(&[0xff; 160], &mut wire).unwrap();
    /// assert_eq!(len, 172);
    /// ```
    #[inline]
    pub fn write_packet(&self, payload: &[u8], output: &mut [u8]) -> Option<usize> {
        if self.csrc.is_empty() && self.extension_data.is_none() {
            let length = 12 + payload.len();
            let packet = output.get_mut(..length)?;
            packet[..12].copy_from_slice(&self.fixed_bytes());
            packet[12..].copy_from_slice(payload);
            return Some(length);
        }
        let header_len = self.header_length();
        let length = header_len.checked_add(payload.len())?;
        let buffer = output.get_mut(..length)?;
        let (header, body) = buffer.split_at_mut(header_len);
        header[..12].copy_from_slice(&self.fixed_bytes());
        self.write_optional_fields(&mut header[12..]);
        body.copy_from_slice(payload);
        Some(length)
    }

    fn write_optional_fields(&self, output: &mut [u8]) {
        let (list, ext) = output.split_at_mut(self.csrc.len() * 4);
        for (chunk, source) in list.as_chunks_mut::<4>().0.iter_mut().zip(&self.csrc) {
            chunk.copy_from_slice(&source.to_be_bytes());
        }
        if let Some(bytes) = &self.extension_data {
            ext.copy_from_slice(bytes);
        }
    }

    /// Get the total header length in bytes.
    #[inline]
    pub fn header_length(&self) -> usize {
        let base = 12 + self.csrc.len() * 4;
        if let Some(ref ext) = self.extension_data {
            base + ext.len()
        } else {
            base
        }
    }
}

impl Default for RtpHeader {
    fn default() -> Self {
        Self::new(0, 0, 0, 0)
    }
}

/// A complete RTP packet (header + payload).
#[derive(Debug, Clone)]
pub struct RtpPacket {
    /// The RTP header.
    pub header: RtpHeader,
    /// The payload data.
    pub payload: Vec<u8>,
}

impl RtpPacket {
    /// Create a new RTP packet.
    pub fn new(header: RtpHeader, payload: Vec<u8>) -> Self {
        Self { header, payload }
    }

    /// Create a packet with just the essential fields.
    pub fn simple(
        payload_type: u8,
        sequence: u16,
        timestamp: u32,
        ssrc: u32,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            header: RtpHeader::new(payload_type, sequence, timestamp, ssrc),
            payload,
        }
    }

    /// Parse an RTP packet from raw bytes.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let header = RtpHeader::parse(data)?;
        let payload_offset = header.header_length();
        if payload_offset > data.len() {
            return None;
        }
        Some(Self {
            header,
            payload: data[payload_offset..].to_vec(),
        })
    }

    /// Serialize the packet to bytes.
    #[inline]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.header.packet_bytes(&self.payload)
    }

    /// Serialize into a reusable buffer. See [`RtpHeader::write_packet`].
    #[inline]
    pub fn write_to(&self, output: &mut [u8]) -> Option<usize> {
        self.header.write_packet(&self.payload, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_and_owned_agree_on_sources_extensions_and_rollover() {
        for count in 0..=15 {
            for extension in [false, true] {
                let mut header = RtpHeader::new(127, u16::MAX, u32::MAX, 0x8000_0001).with_marker();
                header.csrc_count = count;
                header.csrc = (0..u32::from(count)).map(|n| u32::MAX - n).collect();
                header.extension = extension;
                header.extension_data = extension.then(|| vec![0xbe, 0xde, 0, 1, 0x41, 10, 20, 0]);
                let packet = RtpPacket::new(header, vec![1, 2, 3, 4]);
                let bytes = packet.to_bytes();
                let mut wire = [0x55; 100];
                let n = packet.write_to(&mut wire).unwrap();
                assert_eq!(&wire[..n], &bytes);
                assert!(wire[n..].iter().all(|b| *b == 0x55));
                let view = RtpView::parse(&wire[..n]).unwrap();
                assert_eq!(view.to_header(), packet.header);
                assert_eq!(view.header_bytes(), packet.header.to_bytes());
                assert_eq!(view.payload, packet.payload);
                assert_eq!(view.payload.as_ptr(), wire[n - 4..].as_ptr());
                assert!(view.csrcs().eq(packet.header.csrc.iter().copied()));
                assert_eq!(view.extension(), packet.header.extension_data.as_deref());
                assert_eq!(RtpHeader::parse(&bytes).unwrap(), packet.header);
                for len in 0..n {
                    let mut short = [0x55; 100];
                    assert_eq!(packet.write_to(&mut short[..len]), None);
                    assert_eq!(short, [0x55; 100]);
                    if len < view.header_bytes().len() {
                        assert!(RtpView::parse(&wire[..len]).is_none());
                        assert!(RtpHeader::parse(&wire[..len]).is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn borrowed_validates_padding_and_legacy_parser_keeps_it() {
        let header = RtpHeader {
            padding: true,
            ..RtpHeader::default()
        };
        for raw in [&[][..], &[0], &[2], &[9, 0], &[0, 1, 255]] {
            let packet = header.packet_bytes(raw);
            assert!(RtpView::parse(&packet).is_none());
            assert_eq!(crate::rtp::parse_rtp(&packet).unwrap().1, raw);
        }
        let bytes = header.packet_bytes(&[11, 22, 0, 0, 3]);
        let view = RtpView::parse(&bytes).unwrap();
        assert_eq!(view.payload, &[11, 22]);
        assert!(view.to_header().padding);
        assert_eq!(crate::rtp::parse_rtp(&bytes).unwrap().1, &bytes[12..]);
        let bytes = header.packet_bytes(&[1]);
        assert_eq!(RtpView::parse(&bytes).unwrap().payload, &[]);
    }

    #[test]
    fn borrowed_rejects_every_bad_version_and_truncated_optional_header() {
        for flags in 0..=255u8 {
            let mut data = [0u8; 80];
            data[0] = flags;
            let words = usize::from(flags & 15);
            let end = 12 + words * 4;
            data[end..end + 4].copy_from_slice(&[0, 1, 255, 255]);
            data[79] = 1;
            let valid = flags >> 6 == 2 && flags & 0x10 == 0;
            assert_eq!(RtpView::parse(&data).is_some(), valid);
        }
    }

    #[test]
    fn test_header_roundtrip() {
        let header = RtpHeader::new(8, 1234, 160000, 0xDEADBEEF);
        let bytes = header.to_bytes();
        let parsed = RtpHeader::parse(&bytes).unwrap();

        assert_eq!(header.payload_type, parsed.payload_type);
        assert_eq!(header.sequence, parsed.sequence);
        assert_eq!(header.timestamp, parsed.timestamp);
        assert_eq!(header.ssrc, parsed.ssrc);
    }

    #[test]
    fn test_header_with_marker() {
        let header = RtpHeader::new(0, 1, 160, 0x12345678).with_marker();
        let bytes = header.to_bytes();
        assert!(bytes[1] & 0x80 != 0);
    }

    #[test]
    fn test_packet_roundtrip() {
        let packet = RtpPacket::simple(0, 100, 16000, 0xABCDEF01, vec![1, 2, 3, 4, 5]);
        let bytes = packet.to_bytes();
        let parsed = RtpPacket::parse(&bytes).unwrap();

        assert_eq!(packet.header.sequence, parsed.header.sequence);
        assert_eq!(packet.payload, parsed.payload);
    }

    #[test]
    fn test_header_with_csrc() {
        let mut header = RtpHeader::new(0, 1, 160, 0x12345678);
        header.csrc.push(0xAAAAAAAA);
        header.csrc.push(0xBBBBBBBB);

        let bytes = header.to_bytes();
        let parsed = RtpHeader::parse(&bytes).unwrap();

        assert_eq!(parsed.csrc.len(), 2);
        assert_eq!(parsed.csrc[0], 0xAAAAAAAA);
        assert_eq!(parsed.csrc[1], 0xBBBBBBBB);
    }

    #[test]
    fn test_invalid_version() {
        // Version 0 packet
        let data = [
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xA0, 0x12, 0x34, 0x56, 0x78,
        ];
        assert!(RtpHeader::parse(&data).is_none());
    }

    #[test]
    fn test_packet_too_short() {
        // Less than 12 bytes
        assert!(RtpHeader::parse(&[0x80, 0x00, 0x00]).is_none());
        assert!(RtpHeader::parse(&[]).is_none());
    }

    #[test]
    fn test_header_default() {
        let header = RtpHeader::default();
        assert_eq!(header.version, 2);
        assert_eq!(header.payload_type, 0);
        assert_eq!(header.sequence, 0);
        assert_eq!(header.timestamp, 0);
        assert_eq!(header.ssrc, 0);
        assert!(!header.marker);
        assert!(!header.padding);
        assert!(!header.extension);
    }

    #[test]
    fn test_all_payload_types() {
        // Test all valid payload types (0-127)
        for pt in 0u8..128 {
            let header = RtpHeader::new(pt, 1, 160, 0x12345678);
            let bytes = header.to_bytes();
            let parsed = RtpHeader::parse(&bytes).unwrap();
            assert_eq!(parsed.payload_type, pt);
        }
    }

    #[test]
    fn test_sequence_wrap() {
        let header = RtpHeader::new(0, 65535, 160, 0x12345678);
        let bytes = header.to_bytes();
        let parsed = RtpHeader::parse(&bytes).unwrap();
        assert_eq!(parsed.sequence, 65535);

        let header2 = RtpHeader::new(0, 0, 320, 0x12345678);
        let bytes2 = header2.to_bytes();
        let parsed2 = RtpHeader::parse(&bytes2).unwrap();
        assert_eq!(parsed2.sequence, 0);
    }

    #[test]
    fn test_timestamp_max() {
        let header = RtpHeader::new(0, 1, u32::MAX, 0x12345678);
        let bytes = header.to_bytes();
        let parsed = RtpHeader::parse(&bytes).unwrap();
        assert_eq!(parsed.timestamp, u32::MAX);
    }

    #[test]
    fn test_header_length() {
        let mut header = RtpHeader::new(0, 1, 160, 0x12345678);
        assert_eq!(header.header_length(), 12);

        header.csrc.push(0xAAAAAAAA);
        assert_eq!(header.header_length(), 16);

        header.csrc.push(0xBBBBBBBB);
        assert_eq!(header.header_length(), 20);
    }

    #[test]
    fn test_padding_flag() {
        let mut header = RtpHeader::new(0, 1, 160, 0x12345678);
        header.padding = true;

        let bytes = header.to_bytes();
        assert!(bytes[0] & 0x20 != 0);

        let parsed = RtpHeader::parse(&bytes).unwrap();
        assert!(parsed.padding);
    }

    #[test]
    fn test_extension_flag() {
        let mut header = RtpHeader::new(0, 1, 160, 0x12345678);
        header.extension = true;
        // Extension data: 2-byte profile + 2-byte length (0) = 4 bytes
        header.extension_data = Some(vec![0xBE, 0xDE, 0x00, 0x00]);

        let bytes = header.to_bytes();
        assert!(bytes[0] & 0x10 != 0);

        let parsed = RtpHeader::parse(&bytes).unwrap();
        assert!(parsed.extension);
        assert!(parsed.extension_data.is_some());
    }

    #[test]
    fn test_csrc_count_max() {
        let mut header = RtpHeader::new(0, 1, 160, 0x12345678);
        // Add 15 CSRCs (max allowed by 4-bit CC field)
        for i in 0..15 {
            header.csrc.push(0x11111111 * (i + 1));
        }

        let bytes = header.to_bytes();
        let parsed = RtpHeader::parse(&bytes).unwrap();
        assert_eq!(parsed.csrc.len(), 15);
    }

    #[test]
    fn test_truncated_csrc() {
        // Header claims 2 CSRCs but data is truncated
        let data = [
            0x82, 0x00, // V=2, CC=2
            0x00, 0x01, 0x00, 0x00, 0x00, 0xA0, 0x12, 0x34, 0x56, 0x78,
            // Only 4 bytes of CSRC instead of 8
            0xAA, 0xAA, 0xAA, 0xAA,
        ];
        assert!(RtpHeader::parse(&data).is_none());
    }

    #[test]
    fn test_packet_with_payload() {
        let payload = vec![0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
        let packet = RtpPacket::simple(0, 1, 160, 0x12345678, payload.clone());

        let bytes = packet.to_bytes();
        assert_eq!(bytes.len(), 12 + 8);

        let parsed = RtpPacket::parse(&bytes).unwrap();
        assert_eq!(parsed.payload, payload);
    }

    #[test]
    fn test_packet_empty_payload() {
        let packet = RtpPacket::simple(0, 1, 160, 0x12345678, vec![]);
        let bytes = packet.to_bytes();
        assert_eq!(bytes.len(), 12);

        let parsed = RtpPacket::parse(&bytes).unwrap();
        assert_eq!(parsed.payload, [] as [u8; 0]);
    }

    #[test]
    fn test_rtp_packet_new() {
        let header = RtpHeader::new(8, 100, 16000, 0xABCDEF01);
        let packet = RtpPacket::new(header.clone(), vec![1, 2, 3]);

        assert_eq!(packet.header.payload_type, 8);
        assert_eq!(packet.payload, vec![1, 2, 3]);
    }
}
