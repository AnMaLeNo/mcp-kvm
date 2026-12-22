//! Gets an address on an interface that has none.
//!
//! The requests are written and the answers read as whole packets, below the
//! kernel's own idea of addresses: some servers answer to the address they are
//! giving, which the kernel would not yet take for its own.
use std::io::{ErrorKind, Read};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, SockAddr, SockAddrStorage, Socket, Type};

use crate::Result;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;
const COOKIE: [u8; 4] = [99, 130, 83, 99];

const MASK: u8 = 1;
const ROUTER: u8 = 3;
const REQUESTED: u8 = 50;
const KIND: u8 = 53;
const SERVER: u8 = 54;
const WANTED: u8 = 55;
const END: u8 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub router: Option<Ipv4Addr>,
}

struct Answer {
    kind: u8,
    lease: Lease,
    server: Option<Ipv4Addr>,
}

/// Asks for an address, again and again until the deadline.
pub fn lease(index: u32, hardware: [u8; 6], deadline: Instant) -> Result<Lease> {
    let failed = |e: std::io::Error| format!("DHCP: {e}");
    let everybody = ip_packets(index);
    let mut socket =
        Socket::new(Domain::PACKET, Type::DGRAM, Some(Protocol::from(i32::from(IP.to_be())))).map_err(failed)?;
    socket.bind(&everybody).map_err(failed)?;
    // Two machines that start together must not take each other's answers.
    let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    let mut number = clock ^ u32::from_be_bytes([hardware[2], hardware[3], hardware[4], hardware[5]]);
    let mut patience = Duration::from_millis(700);
    while Instant::now() < deadline {
        number = number.wrapping_add(1);
        let ask = |kind, offer: Option<&Answer>| packet(kind, number, hardware, offer);
        socket.send_to(&ask(DISCOVER, None), &everybody).map_err(failed)?;
        if let Some(offer) = wait(&mut socket, number, &[OFFER], patience)? {
            for _ in 0..2 {
                socket.send_to(&ask(REQUEST, Some(&offer)), &everybody).map_err(failed)?;
                match wait(&mut socket, number, &[ACK, NAK], patience)? {
                    Some(answer) if answer.kind == ACK => return Ok(answer.lease),
                    Some(_) => break,
                    None => {}
                }
            }
        }
        patience = (patience * 2).min(Duration::from_secs(3));
    }
    Err("no address from DHCP".into())
}

const IP: u16 = libc::ETH_P_IP as u16;

/// Every IP packet of the interface, to everybody there.
fn ip_packets(index: u32) -> SockAddr {
    let mut storage = SockAddrStorage::zeroed();
    // SAFETY: the storage is larger than this address, aligned for it, and all zeros is a valid value of it.
    let address = unsafe { storage.view_as::<libc::sockaddr_ll>() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = IP.to_be();
    address.sll_ifindex = index as i32;
    address.sll_halen = 6;
    address.sll_addr[..6].fill(0xff);
    // SAFETY: the length is that of the address just written.
    unsafe { SockAddr::new(storage, size_of::<libc::sockaddr_ll>() as u32) }
}

fn wait(socket: &mut Socket, number: u32, kinds: &[u8], patience: Duration) -> Result<Option<Answer>> {
    let deadline = Instant::now() + patience;
    let mut packet = [0; 2048];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        socket.set_read_timeout(Some(left)).map_err(|e| format!("DHCP: {e}"))?;
        match socket.read(&mut packet) {
            Ok(length) => {
                if let Some(answer) = read(&packet[..length], number).filter(|answer| kinds.contains(&answer.kind)) {
                    return Ok(Some(answer));
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) => return Err(format!("DHCP: {e}")),
        }
    }
}

/// A question, as a whole IP packet from nobody to everybody.
fn packet(kind: u8, number: u32, hardware: [u8; 6], offer: Option<&Answer>) -> Vec<u8> {
    // A question, on Ethernet, with addresses of 6 bytes.
    let mut message = vec![1, 1, 6, 0];
    message.extend(number.to_be_bytes());
    // Answers may go to everybody: this machine has no address yet.
    message.extend([0, 0, 0x80, 0]);
    message.resize(28, 0);
    message.extend(hardware);
    message.resize(236, 0);
    message.extend(COOKIE);
    message.extend([KIND, 1, kind]);
    if let Some(offer) = offer {
        message.extend([REQUESTED, 4]);
        message.extend(offer.lease.address.octets());
        if let Some(server) = offer.server {
            message.extend([SERVER, 4]);
            message.extend(server.octets());
        }
    }
    message.extend([WANTED, 2, MASK, ROUTER, END]);
    message.resize(message.len().max(300), 0);

    let mut udp = Vec::new();
    udp.extend(68u16.to_be_bytes());
    udp.extend(67u16.to_be_bytes());
    udp.extend((8 + message.len() as u16).to_be_bytes());
    // No checksum: allowed in UDP over IPv4.
    udp.extend([0, 0]);
    udp.extend(message);

    let mut ip = vec![0x45, 0];
    ip.extend((20 + udp.len() as u16).to_be_bytes());
    ip.extend([0, 0, 0, 0, 64, 17, 0, 0]);
    ip.extend([0, 0, 0, 0, 255, 255, 255, 255]);
    let sum = checksum(&ip);
    ip[10..12].copy_from_slice(&sum.to_be_bytes());
    ip.extend(udp);
    ip
}

fn checksum(header: &[u8]) -> u16 {
    let sum: u32 = header.as_chunks::<2>().0.iter().map(|pair| u32::from(u16::from_be_bytes(*pair))).sum();
    !((sum & 0xffff) + (sum >> 16)) as u16
}

/// The answer to question `number` that this IP packet holds, if it does.
fn read(packet: &[u8], number: u32) -> Option<Answer> {
    let header = usize::from(packet.first()? & 0x0f) * 4;
    let is_udp = packet.first()? >> 4 == 4 && *packet.get(9)? == 17;
    let udp = packet.get(header..).filter(|_| is_udp)?;
    let to_a_client = udp.get(2..4)? == 68u16.to_be_bytes();
    let message = udp.get(8..).filter(|_| to_a_client)?;
    if message.first()? != &2 || message.get(4..8)? != number.to_be_bytes() || message.get(236..240)? != COOKIE {
        return None;
    }
    let address = |bytes: &[u8]| <[u8; 4]>::try_from(bytes.get(..4)?).ok().map(Ipv4Addr::from);
    let mut answer = Answer {
        kind: 0,
        lease: Lease { address: address(&message[16..])?, mask: Ipv4Addr::new(255, 255, 255, 0), router: None },
        server: None,
    };
    let mut options = &message[240..];
    while let [code, rest @ ..] = options {
        match *code {
            0 => options = rest,
            END => break,
            code => {
                let (length, rest) = rest.split_first()?;
                let value = rest.get(..usize::from(*length))?;
                match code {
                    KIND => answer.kind = *value.first()?,
                    MASK => answer.lease.mask = address(value)?,
                    ROUTER => answer.lease.router = address(value),
                    SERVER => answer.server = address(value),
                    _ => {}
                }
                options = &rest[value.len()..];
            }
        }
    }
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(question: &[u8], kind: u8) -> Vec<u8> {
        let mut packet = question.to_vec();
        // From the port of servers to that of clients.
        packet[20..24].copy_from_slice(&[0, 67, 0, 68]);
        packet[28] = 2;
        packet[28 + 16..28 + 20].copy_from_slice(&[192, 168, 1, 42]);
        packet.truncate(28 + 240);
        packet.extend([0, KIND, 1, kind, SERVER, 4, 192, 168, 1, 254, MASK, 4, 255, 255, 252, 0]);
        packet.extend([15, 3, b'l', b'a', b'n', ROUTER, 8, 192, 168, 1, 254, 1, 1, 1, 1, END, 0, 0]);
        packet
    }

    #[test]
    fn an_offer_is_read() {
        let question = packet(DISCOVER, 77, [2, 0, 0, 0, 0, 1], None);
        assert!(read(&question, 77).is_none(), "a question is not an answer");
        let offer = read(&answered(&question, OFFER), 77).unwrap();
        assert_eq!(offer.kind, OFFER);
        let lease = Lease {
            address: Ipv4Addr::new(192, 168, 1, 42),
            mask: Ipv4Addr::new(255, 255, 252, 0),
            router: Some(Ipv4Addr::new(192, 168, 1, 254)),
        };
        assert_eq!((offer.lease, offer.server), (lease, Some(Ipv4Addr::new(192, 168, 1, 254))));
        assert!(read(&answered(&question, OFFER), 78).is_none(), "the answer to somebody else");

        let request = packet(REQUEST, 77, [2, 0, 0, 0, 0, 1], Some(&offer));
        let options = [KIND, 1, REQUEST, REQUESTED, 4, 192, 168, 1, 42, SERVER, 4, 192, 168, 1, 254];
        assert_eq!(request[28 + 240..][..options.len()], options);
        assert_eq!(checksum(&request[..20]), 0, "the header adds up");
    }

    #[test]
    fn broken_packets_are_ignored() {
        let whole = answered(&packet(DISCOVER, 1, [0; 6], None), ACK);
        for length in 0..whole.len() {
            read(&whole[..length], 1);
        }
    }
}
