//! How a line crosses the wire between the boards.
//!
//! The wire is one pin with the chips' weak pull-ups: a damaged character is
//! possible, and `t 0204` read as `t 0205` types another letter. A line is
//! therefore sent as `#nnnn text*cccc`: a number and a checksum, in
//! hexadecimal. The answer carries the number of the command it answers.
//!
//! The number makes a command safe to send again when its answer got lost: the
//! board does not carry out twice a number it has just handled, it answers the
//! same thing again.
//!
//! A line without `#` is taken as it is, which leaves the boards usable by hand
//! from a serial terminal.
use core::fmt::{self, Display, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line<'a> {
    Framed { number: u16, text: &'a str },
    Plain(&'a str),
}

/// The line starts or ends like a frame, and is not one; or it holds something else than text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Damaged;

/// CRC-16/CCITT-FALSE.
pub fn checksum(bytes: &[u8]) -> u16 {
    extend(0xffff, bytes)
}

fn extend(sum: u16, bytes: &[u8]) -> u16 {
    bytes.iter().fold(sum, |mut sum, &byte| {
        sum ^= u16::from(byte) << 8;
        for _ in 0..8 {
            sum = if sum & 0x8000 != 0 { sum << 1 ^ 0x1021 } else { sum << 1 };
        }
        sum
    })
}

/// Four lower-case hexadecimal digits, and nothing else that Rust would accept as a number.
fn hex4(digits: &str) -> Option<u16> {
    let exact = digits.len() == 4 && digits.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    exact.then(|| u16::from_str_radix(digits, 16).ok()).flatten()
}

pub fn parse(line: &[u8]) -> Result<Line<'_>, Damaged> {
    let line = core::str::from_utf8(line).map_err(|_| Damaged)?;
    let Some(rest) = line.strip_prefix('#') else {
        // It may be a frame that has lost its beginning.
        let ends_like_one = line.rsplit_once('*').is_some_and(|(_, sum)| hex4(sum).is_some());
        return if ends_like_one { Err(Damaged) } else { Ok(Line::Plain(line)) };
    };
    let (body, sum) = line.rsplit_once('*').ok_or(Damaged)?;
    if hex4(sum) != Some(checksum(body.as_bytes())) {
        return Err(Damaged);
    }
    let (number, text) = rest[..body.len() - 1].split_once(' ').ok_or(Damaged)?;
    Ok(Line::Framed { number: hex4(number).ok_or(Damaged)?, text })
}

/// `text` as a frame, end of line excluded.
pub fn frame(number: u16, text: impl Display) -> impl Display {
    struct Framed<T>(u16, T);

    /// Writes through, keeping the checksum of what went by.
    struct Summing<'a, 'b>(&'a mut fmt::Formatter<'b>, u16);
    impl Write for Summing<'_, '_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.1 = extend(self.1, s.as_bytes());
            self.0.write_str(s)
        }
    }

    impl<T: Display> Display for Framed<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut out = Summing(f, 0xffff);
            write!(out, "#{:04x} {}", self.0, self.1)?;
            let sum = out.1;
            write!(f, "*{sum:04x}")
        }
    }
    Framed(number, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_is_the_usual_one() {
        assert_eq!(checksum(b"123456789"), 0x29b1);
    }

    #[test]
    fn a_frame_comes_back() {
        let line = frame(0x2a, "k 01 04").to_string();
        assert_eq!(line, format!("#002a k 01 04*{:04x}", checksum(b"#002a k 01 04")));
        assert_eq!(parse(line.as_bytes()), Ok(Line::Framed { number: 0x2a, text: "k 01 04" }));
        // The text may hold a star or nothing at all.
        for text in ["", "echo 2*3*4", "ok"] {
            let line = frame(7, text).to_string();
            assert_eq!(parse(line.as_bytes()), Ok(Line::Framed { number: 7, text }));
        }
    }

    #[test]
    fn any_changed_character_is_noticed() {
        let line = frame(0x1234, "t 0204 0004").to_string().into_bytes();
        for i in 0..line.len() {
            for bit in 0..7 {
                let mut bad = line.clone();
                bad[i] ^= 1 << bit;
                assert_eq!(parse(&bad), Err(Damaged), "character {i}, bit {bit}: {:?}", String::from_utf8_lossy(&bad));
            }
        }
        for cut in 1..line.len() {
            assert_eq!(parse(&line[..cut]), Err(Damaged));
        }
        for cut in 1..line.len() - 4 {
            assert_eq!(parse(&line[cut..]), Err(Damaged));
        }
    }

    #[test]
    fn a_plain_line_is_left_alone() {
        assert_eq!(parse(b"info"), Ok(Line::Plain("info")));
        assert_eq!(parse(b""), Ok(Line::Plain("")));
        assert_eq!(parse(&[0xff, b'k']), Err(Damaged));
    }
}
