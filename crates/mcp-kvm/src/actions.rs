//! What can be asked of a KVM, and what comes back.
//!
//! One type per action, read from three places: the arguments of the MCP tools,
//! the messages between machines, and the command line. The comments on the
//! fields are what the agent reads in the tool's description and what
//! `--help` shows.
//!
//! `group(skip)`: the command line would otherwise make of each type a group of
//! its name, which is also that of the command it is in.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::{Args, ValueEnum};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::flash::Which;
use crate::keyboard::{LayoutName, TargetOs};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Screenshot(Screenshot),
    Zoom(Zoom),
    Click(Click),
    Move(Move),
    Drag(Drag),
    Scroll(Scroll),
    TypeText(TypeText),
    Key(Key),
    Status,
    SetKeyboardLayout(SetKeyboardLayout),
    RecalibratePointer(RecalibratePointer),
    /// A line of the boards' protocol, as it is.
    Raw(String),
    /// A new firmware for one of the boards.
    Flash(Flash),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Flash {
    pub which: Which,
    #[serde(serialize_with = "to_base64", deserialize_with = "from_base64")]
    pub image: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
pub struct Screenshot {
    /// Wait up to this long, 60 at most, for the screen to look different from the last screenshot, then to hold
    /// still. For what takes time: a start-up, an installation
    #[serde(default)]
    #[arg(long, default_value_t = 0.0)]
    pub wait_seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
#[command(allow_negative_numbers = true)]
pub struct Zoom {
    /// Left edge of the region, in screenshot pixels
    #[serde(deserialize_with = "pixels")]
    pub x: i32,
    /// Top edge of the region
    #[serde(deserialize_with = "pixels")]
    pub y: i32,
    /// Width of the region
    #[serde(deserialize_with = "pixels")]
    pub width: i32,
    /// Height of the region
    #[serde(deserialize_with = "pixels")]
    pub height: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ValueEnum)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn bit(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
#[command(allow_negative_numbers = true)]
pub struct Click {
    /// Pixels from the left of the screenshot
    #[serde(deserialize_with = "pixels")]
    pub x: i32,
    /// Pixels from its top
    #[serde(deserialize_with = "pixels")]
    pub y: i32,
    /// Button of the mouse
    #[serde(default)]
    #[arg(long, value_enum, default_value_t)]
    pub button: Button,
    /// 2 for a double click, 3 for a triple click
    #[serde(default = "one")]
    #[arg(long, default_value_t = 1)]
    pub count: u32,
    /// Keys held during the click, e.g. "ctrl" or "ctrl+shift"
    #[serde(default)]
    #[arg(long, default_value = "")]
    pub modifiers: String,
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
#[command(allow_negative_numbers = true)]
pub struct Move {
    /// Pixels from the left of the screenshot
    #[serde(deserialize_with = "pixels")]
    pub x: i32,
    /// Pixels from its top
    #[serde(deserialize_with = "pixels")]
    pub y: i32,
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
#[command(allow_negative_numbers = true)]
pub struct Drag {
    /// Where to press: pixels from the left of the screenshot
    #[serde(deserialize_with = "pixels")]
    pub from_x: i32,
    /// Where to press: pixels from its top
    #[serde(deserialize_with = "pixels")]
    pub from_y: i32,
    /// Where to release: pixels from the left
    #[serde(deserialize_with = "pixels")]
    pub to_x: i32,
    /// Where to release: pixels from the top
    #[serde(deserialize_with = "pixels")]
    pub to_y: i32,
    /// Button of the mouse
    #[serde(default)]
    #[arg(long, value_enum, default_value_t)]
    pub button: Button,
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ValueEnum)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

impl Direction {
    pub fn name(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
#[command(allow_negative_numbers = true)]
pub struct Scroll {
    /// Pixels from the left of the screenshot
    #[serde(deserialize_with = "pixels")]
    pub x: i32,
    /// Pixels from its top
    #[serde(deserialize_with = "pixels")]
    pub y: i32,
    /// Which way to look: "down" shows what is further down
    pub direction: Direction,
    /// Wheel notches, 1 to 100
    #[serde(default = "three")]
    #[arg(default_value_t = 3)]
    pub amount: u32,
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
pub struct TypeText {
    /// The text, as it should appear
    pub text: String,
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
pub struct Key {
    /// A key or a combination, e.g. "enter", "ctrl+c", "win+r", "f5"
    pub keys: String,
    /// How many times to press it, 1 to 200
    #[serde(default = "one")]
    #[arg(long, default_value_t = 1)]
    pub repeat: u32,
    /// How long to hold it down each time, 20 at most
    #[serde(default)]
    #[arg(long, default_value_t = 0.0)]
    pub hold_seconds: f64,
    /// Time between two presses. With it, a press that the target cannot take because it is restarting is skipped
    /// instead of failing
    #[serde(default)]
    #[arg(long, default_value_t = 0.0)]
    pub interval_seconds: f64,
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
pub struct SetKeyboardLayout {
    /// "us" is QWERTY, "fr" is AZERTY
    #[arg(value_enum)]
    pub layout: LayoutName,
    /// The system the target runs, if it is not the one shown by `status`. "other" is a firmware setup, a boot
    /// loader, an installer, or any other system
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "none_if_empty")]
    #[arg(value_enum)]
    pub target_os: Option<TargetOs>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Args)]
#[group(skip)]
pub struct RecalibratePointer {
    /// Return the screen once it has settled
    #[serde(default = "yes")]
    #[arg(skip)]
    pub screenshot: bool,
}

impl Action {
    /// Whether the screen is to be returned with the outcome.
    pub fn want_screenshot(&mut self, wanted: bool) {
        match self {
            Self::Click(Click { screenshot, .. })
            | Self::Move(Move { screenshot, .. })
            | Self::Drag(Drag { screenshot, .. })
            | Self::Scroll(Scroll { screenshot, .. })
            | Self::TypeText(TypeText { screenshot, .. })
            | Self::Key(Key { screenshot, .. })
            | Self::RecalibratePointer(RecalibratePointer { screenshot }) => *screenshot = wanted,
            _ => {}
        }
    }
}

/// What an action gave: words, and the screen if there is something to see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
}

impl From<String> for Outcome {
    fn from(text: String) -> Self {
        Self { text, image: None }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub mime: String,
    #[serde(serialize_with = "to_base64", deserialize_with = "from_base64")]
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} bytes)", self.mime, self.data.len())
    }
}

impl Image {
    pub fn base64(&self) -> String {
        BASE64.encode(&self.data)
    }
}

fn to_base64<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&BASE64.encode(data))
}

fn from_base64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    BASE64.decode(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

/// Agents compute coordinates, and may write 640.0 or 640.5.
fn pixels<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    let value = f64::deserialize(deserializer)?;
    let inside = value.is_finite() && value.abs() < 1e6;
    inside.then(|| value.round() as i32).ok_or_else(|| serde::de::Error::custom("not a number of pixels"))
}

/// An agent may fill in what it could leave out.
fn none_if_empty<'de, D: Deserializer<'de>, T: DeserializeOwned>(deserializer: D) -> Result<Option<T>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let value = value.filter(|value| value.as_str().is_none_or(|text| !text.trim().is_empty()));
    value.map(|value| serde_json::from_value(value).map_err(serde::de::Error::custom)).transpose()
}

fn one() -> u32 {
    1
}

fn three() -> u32 {
    3
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_an_agent_leaves_out_has_a_default() {
        let click: Click = serde_json::from_value(json!({"x": 640.4, "y": 12})).unwrap();
        assert_eq!((click.x, click.y, click.button, click.count), (640, 12, Button::Left, 1));
        assert!(click.screenshot && click.modifiers.is_empty());
        assert!(serde_json::from_value::<Click>(json!({"x": 1, "y": 1, "button": "wheel"})).is_err());
        let layout = |value| serde_json::from_value::<SetKeyboardLayout>(value);
        let french = |target_os| SetKeyboardLayout { layout: LayoutName::Fr, target_os };
        for empty in [
            json!({"layout": "fr"}),
            json!({"layout": "fr", "target_os": ""}),
            json!({"layout": "fr", "target_os": null}),
        ] {
            assert_eq!(layout(empty).unwrap(), french(None));
        }
        assert_eq!(layout(json!({"layout": "fr", "target_os": "linux"})).unwrap(), french(Some(TargetOs::Linux)));
        let error = layout(json!({"layout": "fr", "target_os": "beos"})).unwrap_err().to_string();
        assert!(error.contains("beos") && error.contains("macos"), "{error}");
    }

    #[test]
    fn actions_and_outcomes_travel() {
        let mut action = Action::Key(Key {
            keys: "ctrl+c".into(),
            repeat: 2,
            hold_seconds: 0.5,
            interval_seconds: 0.0,
            screenshot: true,
        });
        action.want_screenshot(false);
        let sent = serde_json::to_string(&action).unwrap();
        assert_eq!(serde_json::from_str::<Action>(&sent).unwrap(), action);
        assert!(sent.contains("\"screenshot\":false"));

        let image = Some(Image { mime: "image/png".into(), data: vec![0, 1, 255] });
        let outcome = Outcome { text: "ok".into(), image };
        let sent = serde_json::to_string(&outcome).unwrap();
        assert_eq!(serde_json::from_str::<Outcome>(&sent).unwrap(), outcome);
    }
}
