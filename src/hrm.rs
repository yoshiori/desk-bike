//! Bluetooth Heart Rate Measurement (0x2A37) parsing.

const UINT16_FORMAT: u8 = 0x01;
const CONTACT_DETECTED: u8 = 0x02;
const CONTACT_SUPPORTED: u8 = 0x04;

/// Beats per minute, or None when the band reports no skin contact or 0 bpm
/// (what it sends while it is not worn).
pub fn parse_heart_rate(data: &[u8]) -> Option<u16> {
    let flags = *data.first()?;
    if flags & CONTACT_SUPPORTED != 0 && flags & CONTACT_DETECTED == 0 {
        return None;
    }
    let bpm = if flags & UINT16_FORMAT != 0 {
        u16::from_le_bytes([*data.get(1)?, *data.get(2)?])
    } else {
        *data.get(1)? as u16
    };
    (bpm > 0).then_some(bpm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uint8_heart_rate() {
        assert_eq!(parse_heart_rate(&[0x00, 118]), Some(118));
    }

    #[test]
    fn uint16_heart_rate() {
        assert_eq!(parse_heart_rate(&[UINT16_FORMAT, 0x2C, 0x01]), Some(300));
    }

    #[test]
    fn rr_intervals_after_the_value_are_ignored() {
        assert_eq!(parse_heart_rate(&[0x10, 120, 0x00, 0x02]), Some(120));
    }

    #[test]
    fn no_skin_contact_is_no_reading() {
        assert_eq!(parse_heart_rate(&[CONTACT_SUPPORTED, 80]), None);
        assert_eq!(parse_heart_rate(&[CONTACT_SUPPORTED | CONTACT_DETECTED, 80]), Some(80));
    }

    #[test]
    fn zero_or_truncated_is_no_reading() {
        assert_eq!(parse_heart_rate(&[0x00, 0]), None);
        assert_eq!(parse_heart_rate(&[UINT16_FORMAT, 0x2C]), None);
        assert_eq!(parse_heart_rate(&[]), None);
    }
}
