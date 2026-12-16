// Ported from pintaildb-inet src/ipaddress.cpp and src/include/ipaddress.hpp (`IPAddress`) @ fe7f60b
//
//! An IPv4 or IPv6 address with its prefix length: parsing, formatting and the masks of its network.
//!
//! As the extension does, the parsing and formatting are written out here rather than taken from the system's
//! `inet_pton`/`inet_ntop`, for the same results everywhere and errors that say what is wrong.

/// `IPAddressType`: how the INET's `ip_type` field tells IPv4 from IPv6.
pub const IP_ADDRESS_V4: u8 = 1;
pub const IP_ADDRESS_V6: u8 = 2;

pub const IPV4_DEFAULT_MASK: u16 = 32;
pub const IPV6_DEFAULT_MASK: u16 = 128;
const IPV6_QUIBBLE_BITS: u32 = 16;
const IPV6_NUM_QUIBBLE: usize = 8;
const MAX_QUIBBLE_DIGITS: usize = 4;
const QUIBBLES_PER_HALF: usize = 4;
const IPV4_NETWORK_MASK: u128 = 0xffff_ffff;
const IPV6_NETWORK_MASK: u128 = u128::MAX;

/// `IPAddress`: the address as an unsigned 128-bit number, whatever its family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpAddress {
    pub ip_type: u8,
    pub address: u128,
    pub mask: u16,
}

/// `IPAddressError`: the message of a string that is no address.
fn error(input: &[u8], message: &str) -> String {
    format!(
        "Failed to convert string \"{}\" to inet: {message}",
        String::from_utf8_lossy(input)
    )
}

/// `TryCast::Operation<string_t, uint8_t>` of a run of decimal digits: `None` when empty or above 255.
fn digits_to_u8(digits: &[u8]) -> Option<u8> {
    if digits.is_empty() {
        return None;
    }
    let mut value: u32 = 0;
    for &digit in digits {
        value = value * 10 + u32::from(digit - b'0');
        if value > u32::from(u8::MAX) {
            return None;
        }
    }
    Some(value as u8)
}

fn digit_run(data: &[u8], mut c: usize) -> usize {
    while c < data.len() && data[c].is_ascii_digit() {
        c += 1;
    }
    c
}

/// `TryParseIPv4`.
fn parse_ipv4(input: &[u8]) -> Result<IpAddress, String> {
    let mut c = 0;
    let mut address: u32 = 0;
    for number_count in 1..=4 {
        let start = c;
        c = digit_run(input, c);
        if start == c {
            return Err(error(input, "Expected a number"));
        }
        let Some(number) = digits_to_u8(&input[start..c]) else {
            return Err(error(input, "Expected a number between 0 and 255"));
        };
        address = (address << 8) + u32::from(number);
        if number_count < 4 {
            if c == input.len() || input[c] != b'.' {
                return Err(error(input, "Expected a dot"));
            }
            c += 1;
        }
    }
    let mut result = IpAddress {
        ip_type: IP_ADDRESS_V4,
        address: u128::from(address),
        mask: IPV4_DEFAULT_MASK,
    };
    if c == input.len() {
        return Ok(result);
    }
    if input[c] != b'/' {
        return Err(error(input, "Expected a slash"));
    }
    let start = c + 1;
    // what follows the digits of the mask is not looked at, as in the extension
    let end = digit_run(input, start);
    match digits_to_u8(&input[start..end]) {
        Some(mask) if mask <= 32 => result.mask = u16::from(mask),
        _ => return Err(error(input, "Expected a number between 0 and 32")),
    }
    Ok(result)
}

/// `ParseQuibble`.
fn parse_quibble(digits: &[u8]) -> u16 {
    digits.iter().fold(0u16, |quibble, &digit| {
        (quibble << 4) + (char::from(digit).to_digit(16).expect("a hex digit") as u16)
    })
}

/// `QuibbleHalfAddressBitShift`: where quibble `quibble` sits in its half of the address, and whether that is the
/// upper half.
fn quibble_shift(quibble: usize) -> (u32, bool) {
    let shift = (QUIBBLES_PER_HALF - 1) - quibble % QUIBBLES_PER_HALF;
    (shift as u32 * IPV6_QUIBBLE_BITS, quibble < QUIBBLES_PER_HALF)
}

/// `TryParseIPv6`.
fn parse_ipv6(input: &[u8]) -> Result<IpAddress, String> {
    let size = input.len();
    let mut c = 0;
    let mut parsed = 0;
    let mut quibbles = [0u16; IPV6_NUM_QUIBBLE];
    let mut first_quibble_count: Option<usize> = None;
    let mut mask = IPV6_DEFAULT_MASK;
    while c < size && parsed < IPV6_NUM_QUIBBLE {
        // the next quibble
        let start = c;
        while c < size && input[c].is_ascii_hexdigit() {
            c += 1;
        }
        let len = c - start;
        if len > MAX_QUIBBLE_DIGITS {
            return Err(error(input, "Expected 4 or fewer hex digits"));
        }
        if c < size && input[c] == b'.' {
            // the dotted decimal form of IPv4, which must come last: up to the end or the "/" of the mask
            c = start;
            while c < size && (input[c].is_ascii_digit() || input[c] == b'.') {
                c += 1;
            }
            if c < size && input[c] != b'/' {
                return Err(error(input, "IPv4 format can only be used for the final 2 quibbles."));
            }
            let ipv4 = parse_ipv4(&input[start..c])?;
            if parsed + 2 > IPV6_NUM_QUIBBLE {
                // C++ writes past its eight quibbles here
                return Err(error(input, "Unexpected extra characters"));
            }
            quibbles[parsed] = (ipv4.address >> IPV6_QUIBBLE_BITS) as u16;
            quibbles[parsed + 1] = (ipv4.address & 0xffff) as u16;
            parsed += 2;
            continue;
        }
        if c < size && input[c] != b':' && input[c] != b'/' {
            return Err(error(input, "Unexpected character found"));
        }
        if len > 0 {
            quibbles[parsed] = parse_quibble(&input[start..c]);
            parsed += 1;
        }
        // a double colon
        if c + 1 < size && input[c] == b':' && input[c + 1] == b':' {
            if first_quibble_count.is_some() {
                return Err(error(input, "Encountered more than one double-colon"));
            }
            if c + 2 < size && input[c + 2] == b':' {
                return Err(error(input, "Encountered more than two consecutive colons"));
            }
            first_quibble_count = Some(parsed);
            c += 1;
        }
        // the mask
        if c < size && input[c] == b'/' {
            let start = c + 1;
            c = digit_run(input, start);
            match digits_to_u8(&input[start..c]) {
                Some(bits) if u16::from(bits) <= IPV6_DEFAULT_MASK => mask = u16::from(bits),
                _ => return Err(error(input, "Expected a number between 0 and 128")),
            }
            break;
        }
        c += 1;
    }
    if parsed < IPV6_NUM_QUIBBLE && first_quibble_count.is_none() {
        return Err(error(input, "Expected 8 sets of 4 hex digits."));
    }
    if c < size {
        return Err(error(input, "Unexpected extra characters"));
    }
    let (mut upper, mut lower) = (0u64, 0u64);
    let mut output = 0;
    for (parsed_index, &quibble) in quibbles[..parsed].iter().enumerate() {
        if Some(parsed_index) == first_quibble_count {
            // the quibbles before the double colon are out: skip to where those after it go
            let missing = IPV6_NUM_QUIBBLE - parsed;
            if missing == 0 {
                return Err(error(input, "Invalid double-colon, too many hex digits."));
            }
            output += missing;
        }
        let (shift, is_upper) = quibble_shift(output);
        if is_upper {
            upper |= u64::from(quibble) << shift;
        } else {
            lower |= u64::from(quibble) << shift;
        }
        output += 1;
    }
    Ok(IpAddress {
        ip_type: IP_ADDRESS_V6,
        address: (u128::from(upper) << 64) | u128::from(lower),
        mask,
    })
}

impl IpAddress {
    /// `IPAddress::TryParse`: an IPv4 or IPv6 address, as its first characters say, or the error of the string.
    pub fn parse(input: &[u8]) -> Result<Self, String> {
        let mut c = 0;
        while c < input.len() && input[c].is_ascii_hexdigit() {
            c += 1;
        }
        if c == input.len() {
            return Err(error(input, "Expected an IP address"));
        }
        // IPv6 can start with a colon
        if input[c] == b':' {
            return parse_ipv6(input);
        }
        if c == 0 {
            return Err(error(input, "Expected a number"));
        }
        if input[c] == b'.' {
            return parse_ipv4(input);
        }
        Err(error(input, "Expected an IP address"))
    }

    /// `IPAddress::ToString`.
    pub fn write_text(&self, out: &mut Vec<u8>) {
        use std::io::Write;
        match self.ip_type {
            IP_ADDRESS_V4 => ipv4_text(self.address, self.mask, out),
            IP_ADDRESS_V6 => ipv6_text(self, out),
            // what no cast or function of the extension makes
            other => {
                let _ = write!(out, "<invalid INET type {other}>");
            }
        }
    }

    /// `IPAddress::Netmask`.
    pub fn netmask(&self) -> Self {
        let all = if self.ip_type == IP_ADDRESS_V4 {
            IPV4_NETWORK_MASK
        } else {
            IPV6_NETWORK_MASK
        };
        // a shift by all 128 bits gives 0, as `uhugeint_t`'s does
        let netmask = all ^ all.checked_shr(u32::from(self.mask)).unwrap_or(0);
        Self {
            address: netmask,
            ..*self
        }
    }

    /// `IPAddress::Network`.
    pub fn network(&self) -> Self {
        Self {
            address: self.address & self.netmask().address,
            ..*self
        }
    }

    /// `IPAddress::Broadcast`: the network with every bit outside the mask set, of all 128 bits (an IPv4
    /// broadcast keeps the 96 bits above its address set, as in the extension).
    pub fn broadcast(&self) -> Self {
        Self {
            address: self.network().address | !self.netmask().address,
            ..*self
        }
    }
}

/// `ToStringIPv4`.
fn ipv4_text(address: u128, mask: u16, out: &mut Vec<u8>) {
    use std::io::Write;
    for i in 0..4 {
        if i > 0 {
            out.push(b'.');
        }
        let byte = (address >> ((3 - i) * 8)) & 0xff;
        let _ = write!(out, "{byte}");
    }
    if mask != IPV4_DEFAULT_MASK {
        let _ = write!(out, "/{mask}");
    }
}

/// `ToStringIPv6`: the canonical form, the longest run of two or more zero quibbles (the first of equal ones) as
/// "::", and the IPv4 forms of compatible, mapped and translated addresses in dotted decimal.
fn ipv6_text(addr: &IpAddress, out: &mut Vec<u8>) {
    use std::io::Write;
    let (upper, lower) = ((addr.address >> 64) as u64, addr.address as u64);
    let mut quibbles = [0u16; IPV6_NUM_QUIBBLE];
    let (mut zero_run, mut zero_start) = (0, 0);
    // IPV6_NUM_QUIBBLE: no run of zeros going on
    let mut this_zero_start = IPV6_NUM_QUIBBLE;
    for (i, quibble) in quibbles.iter_mut().enumerate() {
        let (shift, is_upper) = quibble_shift(i);
        *quibble = (if is_upper { upper } else { lower } >> shift) as u16;
        if *quibble == 0 && this_zero_start == IPV6_NUM_QUIBBLE {
            this_zero_start = i;
        } else if *quibble != 0 && this_zero_start != IPV6_NUM_QUIBBLE {
            let this_run = i - this_zero_start;
            if this_run > 1 && this_run > zero_run {
                zero_run = this_run;
                zero_start = this_zero_start;
            }
            this_zero_start = IPV6_NUM_QUIBBLE;
        }
    }
    // a run of zeros to the end
    if this_zero_start != IPV6_NUM_QUIBBLE {
        let this_run = IPV6_NUM_QUIBBLE - this_zero_start;
        if this_run > 1 && this_run > zero_run {
            zero_run = this_run;
            zero_start = this_zero_start;
        }
    }
    let zero_end = zero_start + zero_run;
    let mut i = 0;
    while i < IPV6_NUM_QUIBBLE {
        if i > 0 {
            out.push(b':');
        }
        if i < zero_end && i >= zero_start {
            if i == 0 {
                out.push(b':');
            }
            i = zero_end - 1;
            if i == IPV6_NUM_QUIBBLE - 1 {
                out.push(b':');
            }
        } else if (i == 6 && zero_start == 0 && zero_end == 6 && quibbles[7] != 1)
            // IPv4-mapped: ::ffff:111.222.33.44
            || (i == 6 && zero_start == 0 && zero_end == 5 && quibbles[5] == 0xffff)
            // IPv4-translated: ::ffff:0:111.222.33.44
            || (i == 6 && zero_start == 0 && zero_end == 4 && quibbles[4] == 0xffff && quibbles[5] == 0)
        {
            ipv4_text(addr.address & 0xffff_ffff, IPV4_DEFAULT_MASK, out);
            break;
        } else {
            let _ = write!(out, "{:x}", quibbles[i]);
        }
        i += 1;
    }
    if addr.mask != IPV6_DEFAULT_MASK {
        let _ = write!(out, "/{}", addr.mask);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) -> String {
        let mut out = Vec::new();
        IpAddress::parse(text.as_bytes()).unwrap().write_text(&mut out);
        String::from_utf8(out).unwrap()
    }

    fn parse_error(text: &str) -> String {
        IpAddress::parse(text.as_bytes()).unwrap_err()
    }

    #[test]
    fn formats_as_the_extension() {
        assert_eq!(round_trip("127.000.0000.1"), "127.0.0.1");
        assert_eq!(round_trip("127.0.0.1/17"), "127.0.0.1/17");
        assert_eq!(
            round_trip("2001:DB8:100::C59B:CEF3:A0D1:6DE4"),
            "2001:db8:100:0:c59b:cef3:a0d1:6de4"
        );
        assert_eq!(round_trip("2001:db8:0:0:0:cef3:35:363/96"), "2001:db8::cef3:35:363/96");
        assert_eq!(round_trip("0:0:0:0:0:0:0:1"), "::1");
        assert_eq!(round_trip("::"), "::");
        assert_eq!(round_trip("2001:db8::"), "2001:db8::");
        assert_eq!(round_trip("::c000:280/96"), "::192.0.2.128/96");
        assert_eq!(round_trip("::ffff:c000:280/96"), "::ffff:192.0.2.128/96");
        assert_eq!(round_trip("::ffff:0:c000:280/96"), "::ffff:0:192.0.2.128/96");
        assert_eq!(round_trip("64:ff9b::192.0.2.128/96"), "64:ff9b::c000:280/96");
        assert_eq!(
            round_trip("2001:db8:100:0:c59b:cef3:160.209.109.228"),
            "2001:db8:100:0:c59b:cef3:a0d1:6de4"
        );
    }

    #[test]
    fn errors_as_the_extension() {
        assert!(parse_error("127").ends_with("Expected an IP address"));
        assert!(parse_error("127..1").ends_with("Expected a number"));
        assert!(parse_error("1.2.3.4#34").ends_with("Expected a slash"));
        assert!(parse_error("1.2.3.4/33").ends_with("Expected a number between 0 and 32"));
        assert!(parse_error("2001:db8:100:0:c59b:cef3:a0d1").ends_with("Expected 8 sets of 4 hex digits."));
        assert!(parse_error(":::1234:5678").ends_with("Encountered more than two consecutive colons"));
        assert!(
            parse_error("2001:DB8:100:30::C59B:CEF3:A0D1:6DE4").ends_with("Invalid double-colon, too many hex digits.")
        );
        // the IPv4 part is named in its own error, as the extension names it
        assert_eq!(
            parse_error("::ffff:0:192.0.268.128/96"),
            "Failed to convert string \"192.0.268.128\" to inet: Expected a number between 0 and 255"
        );
    }

    #[test]
    fn masks() {
        let inet = IpAddress::parse(b"192.168.1.5/24").unwrap();
        let text = |a: IpAddress| {
            let mut out = Vec::new();
            a.write_text(&mut out);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(text(inet.netmask()), "255.255.255.0/24");
        assert_eq!(text(inet.network()), "192.168.1.0/24");
        assert_eq!(text(inet.broadcast()), "192.168.1.255/24");
        let full = IpAddress::parse(b"::1/128").unwrap();
        assert_eq!(text(full.netmask()), "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff");
    }
}
