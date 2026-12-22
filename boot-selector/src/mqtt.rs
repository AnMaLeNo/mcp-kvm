//! The little of MQTT 3.1.1 that is needed: read one retained message, leave another.
use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

use crate::Result;

/// Longest wait for each answer of the broker.
const PATIENCE: Duration = Duration::from_secs(3);
/// A retained message comes right after the subscription: this long without one means there is none.
const RETAINED_WITHIN: Duration = Duration::from_millis(1500);

const CONNECT: u8 = 0x10;
const CONNACK: u8 = 0x20;
const PUBLISH: u8 = 0x30;
const PUBACK: u8 = 0x40;
const SUBSCRIBE: u8 = 0x82;
const SUBACK: u8 = 0x90;
const DISCONNECT: u8 = 0xe0;

/// A conversation with the broker. The stream must give up reading after a while (see [`Timed`]).
pub struct Client<S: Read + Write + Timed> {
    stream: S,
}

/// A stream whose reads can be bounded.
pub trait Timed {
    fn read_within(&self, time: Duration) -> std::io::Result<()>;
}

impl Timed for std::net::TcpStream {
    fn read_within(&self, time: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(time.max(Duration::from_millis(1))))
    }
}

impl<S: Read + Write + Timed> Client<S> {
    pub fn connect(stream: S, name: &str) -> Result<Self> {
        let mut client = Self { stream };
        // Version 4 is MQTT 3.1.1; a clean session; no news for 30 s would end it.
        let mut body = vec![0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 30];
        string(&mut body, name);
        client.send(CONNECT, &body)?;
        match client.receive(PATIENCE)? {
            Some((CONNACK, answer)) if answer.get(1) == Some(&0) => Ok(client),
            Some((CONNACK, answer)) => Err(format!("the broker refuses the connection (code {:?})", answer.get(1))),
            _ => Err("the broker does not answer as MQTT".into()),
        }
    }

    /// The message retained on this topic, if there is one.
    pub fn retained(&mut self, topic: &str) -> Result<Option<String>> {
        let mut body = vec![0, 1];
        string(&mut body, topic);
        body.push(0);
        self.send(SUBSCRIBE, &body)?;
        let mut deadline = Instant::now() + PATIENCE;
        let mut subscribed = false;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.receive(left)? {
                Some((SUBACK, answer)) => {
                    if answer.last() == Some(&0x80) {
                        return Err(format!("the broker refuses to give {topic}"));
                    }
                    subscribed = true;
                    deadline = Instant::now() + RETAINED_WITHIN;
                }
                Some((kind, message)) if kind & 0xf0 == PUBLISH => {
                    let length = message.get(..2).map_or(0, |l| usize::from(u16::from_be_bytes([l[0], l[1]])));
                    let start = 2 + length + if kind & 0x06 != 0 { 2 } else { 0 };
                    let text = message.get(start..).ok_or("the broker sent half a message")?;
                    return Ok(Some(String::from_utf8_lossy(text).trim().to_owned()).filter(|text| !text.is_empty()));
                }
                Some(_) => {}
                None if subscribed => return Ok(None),
                None => return Err("the broker does not answer".into()),
            }
        }
    }

    /// Leaves a message for whoever comes later, and waits until the broker has it.
    pub fn leave(&mut self, topic: &str, message: &str) -> Result<()> {
        let mut body = Vec::new();
        string(&mut body, topic);
        body.extend([0, 2]);
        body.extend(message.as_bytes());
        // Quality 1, retained.
        self.send(PUBLISH | 0x03, &body)?;
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.receive(deadline.saturating_duration_since(Instant::now()))? {
                Some((PUBACK, _)) => return Ok(()),
                Some(_) => {}
                None => return Err("the broker did not confirm the message".into()),
            }
        }
    }

    pub fn end(mut self) {
        self.send(DISCONNECT, &[]).ok();
    }

    fn send(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        let mut packet = vec![kind];
        let mut left = body.len();
        loop {
            let seven = (left % 128) as u8;
            left /= 128;
            packet.push(if left > 0 { seven | 0x80 } else { seven });
            if left == 0 {
                break;
            }
        }
        packet.extend(body);
        self.stream.write_all(&packet).and_then(|()| self.stream.flush()).map_err(|e| format!("broker: {e}"))
    }

    /// The next packet: its kind, and the rest. None if nothing comes in time.
    fn receive(&mut self, within: Duration) -> Result<Option<(u8, Vec<u8>)>> {
        let failed = |e: std::io::Error| format!("broker: {e}");
        self.stream.read_within(within).map_err(failed)?;
        let mut byte = [0];
        match self.stream.read(&mut byte) {
            Ok(0) => return Err("the broker closed the connection".into()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(failed(e)),
        }
        // The rest follows at once.
        self.stream.read_within(PATIENCE).map_err(failed)?;
        let kind = byte[0];
        let mut length = 0;
        for shift in [0, 7, 14, 21] {
            self.stream.read_exact(&mut byte).map_err(failed)?;
            length |= usize::from(byte[0] & 0x7f) << shift;
            if byte[0] & 0x80 == 0 {
                break;
            }
        }
        if length > 64 * 1024 {
            return Err("the broker sends too much".into());
        }
        let mut body = vec![0; length];
        self.stream.read_exact(&mut body).map_err(failed)?;
        Ok(Some((kind, body)))
    }
}

fn string(packet: &mut Vec<u8>, text: &str) {
    packet.extend((text.len() as u16).to_be_bytes());
    packet.extend(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// A broker that answers what it is told to, whatever it is asked.
    fn broker(answers: Vec<Vec<u8>>) -> (TcpStream, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let heard = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut heard = Vec::new();
            let mut packet = [0; 512];
            for answer in answers {
                let length = stream.read(&mut packet).unwrap();
                heard.extend(&packet[..length]);
                stream.write_all(&answer).unwrap();
            }
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.read_to_end(&mut heard).ok();
            heard
        });
        (TcpStream::connect(address).unwrap(), heard)
    }

    #[test]
    fn the_wish_is_read_and_the_report_left() {
        let mut wish = vec![0x90, 3, 0, 1, 0, 0x31, 9, 0, 1];
        wish.extend(b"tubuntu");
        let (stream, heard) = broker(vec![vec![0x20, 2, 0, 0], wish, vec![0x40, 2, 0, 2]]);
        let mut client = Client::connect(stream, "me").unwrap();
        assert_eq!(client.retained("a/target").unwrap().as_deref(), Some("ubuntu"));
        client.leave("a/status", "{}").unwrap();
        client.end();
        let expected: &[&[u8]] = &[
            b"\x10\x0e\x00\x04MQTT\x04\x02\x00\x1e\x00\x02me",
            b"\x82\x0d\x00\x01\x00\x08a/target\x00",
            b"\x33\x0e\x00\x08a/status\x00\x02{}",
            b"\xe0\x00",
        ];
        assert_eq!(heard.join().unwrap(), expected.concat());
    }

    #[test]
    fn a_broker_without_a_wish_is_not_a_broker_that_is_silent() {
        let (stream, _heard) = broker(vec![vec![0x20, 2, 0, 0], vec![0x90, 3, 0, 1, 0], vec![]]);
        assert_eq!(Client::connect(stream, "me").unwrap().retained("t").unwrap(), None);
        let (stream, _heard) = broker(vec![vec![0x20, 2, 0, 5]]);
        assert!(Client::connect(stream, "me").err().unwrap().contains("refuses"));
        let (stream, _heard) = broker(vec![b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec()]);
        assert!(Client::connect(stream, "me").is_err());
    }
}
