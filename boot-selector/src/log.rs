//! What happens at power-on, said on the screen and kept in a file.
//!
//! The file is written again at every line: a run that goes wrong still leaves its trace.
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
struct Log {
    text: String,
    file: Option<PathBuf>,
}

static LOG: Mutex<Log> = Mutex::new(Log { text: String::new(), file: None });

#[macro_export]
macro_rules! say {
    ($($words:tt)*) => { $crate::log::say(&format!($($words)*)) };
}

pub fn say(line: &str) {
    let uptime = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let line = format!("[selector {:>5}s] {line}\n", uptime.split(' ').next().unwrap_or("?"));
    if let Ok(mut console) = fs::OpenOptions::new().write(true).open("/dev/console") {
        console.write_all(line.as_bytes()).ok();
    }
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    log.text.push_str(&line);
    log.save();
}

/// From now on the log is kept in this file too, or no longer is.
pub fn keep_in(file: Option<PathBuf>) {
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    log.file = file;
    log.save();
}

impl Log {
    fn save(&self) {
        let Some(path) = &self.file else { return };
        let saved = fs::File::create(path).and_then(|mut file| {
            file.write_all(self.text.as_bytes())?;
            file.sync_all()
        });
        // Nobody to tell.
        saved.ok();
    }
}
