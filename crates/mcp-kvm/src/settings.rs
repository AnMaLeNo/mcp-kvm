//! Settings: options of the command line, or environment variables.
use std::str::FromStr;

use clap::Args;

use crate::keyboard::{LayoutName, TargetOs};
use crate::link::LinkSpec;
use crate::pointer::PointerMode;

/// Width and height, written `1920x1080`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl FromStr for Size {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let side = |text: &str| text.trim().parse().ok().filter(|side| (64..=8192).contains(side));
        let sides = text.to_lowercase();
        let (width, height) = sides.split_once('x').ok_or("expected <width>x<height>, as in 1920x1080")?;
        match (side(width), side(height)) {
            (Some(width), Some(height)) => Ok(Self { width, height }),
            _ => Err("expected <width>x<height>, as in 1920x1080".into()),
        }
    }
}

#[derive(Debug, Clone, Args)]
#[command(next_help_heading = "Hardware")]
pub struct Settings {
    /// Way to the board: `serial` (the port a board is on), `serial:<port>`, `ssh:<user@target>` or `program:<command>`
    #[arg(long, env = "KVM_LINK", default_value = "serial", global = true, hide_env_values = true)]
    pub link: LinkSpec,

    /// Capture dongle: its name, or on Linux its `/dev/video` path
    #[arg(long, env = "KVM_CAPTURE_DEVICE", default_value = "USB3. 0 capture", global = true, hide_env_values = true)]
    pub capture_device: String,

    /// Picture size asked of the dongle
    #[arg(long, env = "KVM_CAPTURE_SIZE", default_value = "1920x1080", global = true, hide_env_values = true)]
    pub capture_size: Size,

    /// Width of the screenshots given to the agent
    #[arg(long, env = "KVM_SCREENSHOT_WIDTH", default_value_t = 1280, global = true, hide_env_values = true)]
    pub screenshot_width: u32,

    /// Keyboard layout chosen on the target, to begin with
    #[arg(long, env = "KVM_LAYOUT", default_value = "us", global = true, hide_env_values = true)]
    pub layout: LayoutName,

    /// System of the target, to begin with
    #[arg(long, env = "KVM_TARGET_OS", default_value = "windows", global = true, hide_env_values = true)]
    pub target_os: TargetOs,

    /// Mouse to use
    #[arg(long, env = "KVM_POINTER", default_value = "auto", global = true, hide_env_values = true)]
    pub pointer: PointerMode,
}

impl Settings {
    /// Size of the screenshots: that of the capture, brought down to the width asked.
    pub fn screen(&self) -> (i32, i32) {
        let Size { width, height } = self.capture_size;
        let scaled = self.screenshot_width.clamp(64, width);
        let height = (f64::from(height) * f64::from(scaled) / f64::from(width)).round();
        (scaled as i32, height as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!("1920x1080".parse(), Ok(Size { width: 1920, height: 1080 }));
        assert_eq!("1280X720".parse(), Ok(Size { width: 1280, height: 720 }));
        for wrong in ["", "1920", "0x0", "axb"] {
            assert!(wrong.parse::<Size>().is_err(), "{wrong}");
        }
    }
}
