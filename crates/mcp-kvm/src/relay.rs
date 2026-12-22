//! A board alone: its serial port is on the target, next to its keyboard and mice.
//!
//! The control machine starts this there, through SSH, and speaks to the board
//! through it. Lines that start with "# " are about the relay itself.
use std::io::{BufRead, ErrorKind, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvm_protocol::BAUD;
use serialport::SerialPort;

use crate::link::find_port;

type Port = Arc<Mutex<Option<Box<dyn SerialPort>>>>;

/// Runs until the input is closed.
pub fn run() -> std::io::Result<()> {
    let port = Port::default();
    let current = port.clone();
    std::thread::spawn(move || {
        loop {
            follow_board(&current);
            std::thread::sleep(Duration::from_millis(300));
        }
    });
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut port = port.lock().unwrap_or_else(|e| e.into_inner());
        let sent = match port.as_mut() {
            Some(port) => port.write_all(format!("{line}\n").as_bytes()),
            None => Err(ErrorKind::NotConnected.into()),
        };
        if let Err(e) = sent {
            say(&format!("err not sent: {e}"));
        }
    }
    Ok(())
}

/// Passes on what the board says, until it is unplugged.
fn follow_board(current: &Port) {
    let Some(name) = find_port() else { return };
    let opened = serialport::new(&name, BAUD).timeout(Duration::from_millis(200)).dtr_on_open(true).open();
    let Ok((mut reader, writer)) = opened.and_then(|port| Ok((port.try_clone()?, port))) else { return };
    *current.lock().unwrap_or_else(|e| e.into_inner()) = Some(writer);
    say(&format!("# connected {name}"));
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => {
                say(String::from_utf8_lossy(&line).trim());
                line.clear();
            }
            Ok(_) => line.push(byte[0]),
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(_) => break,
        }
    }
    current.lock().unwrap_or_else(|e| e.into_inner()).take();
    say("# disconnected");
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    // Nobody listens any more: the input is about to be closed too.
    writeln!(out, "{line}").and_then(|()| out.flush()).ok();
}
