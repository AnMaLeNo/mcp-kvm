//! The tools an agent sees.
use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::actions::{
    Action, Click, Drag, Key, Move, Outcome, RecalibratePointer, Screenshot, Scroll, SetKeyboardLayout, TypeText, Zoom,
};
use crate::client::Service;
use crate::machines::Machines;

const INSTRUCTIONS: &str = "\
Controls a physical computer, the target: the screen comes from its HDMI output, input goes through a USB keyboard \
and mouse. Start with `screenshot`. Every point is in pixels of the screenshot, from its top left corner. An action \
returns the screen once it has settled; use `zoom` to read small text.\n\
The same tools work before an operating system runs (firmware setup, boot menu). A text screen has no mouse: use the \
keyboard. Pointer tools say which mouse they used: the absolute pointer, or the relative mouse where the target only \
accepts that one, slower and without a wheel. If the cursor does not land on the point, call `recalibrate_pointer`.\n\
Keys are sent for a keyboard layout and a system, which must be those of the target: `status` shows them, \
`set_keyboard_layout` changes them. A firmware setup or a boot loader usually reads keys as `us`.\n\
For something that takes time (a start-up, an installation, a boot loader that draws late), call `screenshot` with \
`wait_seconds`: it returns when the screen changes.\n\
Several machines may carry a KVM: `status` lists them then, results start with the name of the one used, and \
`machine` chooses one. It names the machine that carries the KVM, not the target, which is whatever its cables lead \
to: only the screen tells which computer that is.\n\
The target is shared: another agent may be using it. Look at the screen before you act.";

/// Where the actions are carried out.
#[derive(Clone)]
pub enum Backend {
    /// By this process, which holds the hardware and the links with other machines.
    Here(Arc<Machines>),
    /// By the service of this machine, which holds them already.
    Service(Arc<Service>),
}

impl Backend {
    pub async fn run(&self, machine: Option<&str>, action: Action) -> Result<Outcome, String> {
        match self {
            Self::Here(machines) => machines.run(machine, action).await,
            Self::Service(service) => service.run(machine, action).await,
        }
    }
}

#[derive(Clone)]
pub struct Tools {
    pub backend: Backend,
}

/// An action, and the machine it is for.
#[derive(Deserialize, JsonSchema)]
struct On<T> {
    #[serde(flatten)]
    ask: T,
    /// The machine whose KVM to use. Leave it out unless several have one ready
    #[serde(default)]
    machine: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct Nothing {}

impl Tools {
    /// `gone` ends when the client leaves, or takes its request back. The operator then learns that nobody waits for
    /// the outcome, and does what is best for the target.
    async fn run<T>(
        &self,
        Parameters(on): Parameters<On<T>>,
        gone: CancellationToken,
        action: impl FnOnce(T) -> Action,
    ) -> CallToolResult {
        let outcome = tokio::select! {
            outcome = self.backend.run(on.machine.as_deref(), action(on.ask)) => outcome,
            () = gone.cancelled() => Err("the request was cancelled".into()),
        };
        match outcome {
            Ok(outcome) => {
                let image = outcome.image.map(|image| ContentBlock::image(image.base64(), image.mime.clone()));
                CallToolResult::success([ContentBlock::text(outcome.text)].into_iter().chain(image).collect())
            }
            Err(why) => CallToolResult::error(vec![ContentBlock::text(why)]),
        }
    }
}

#[tool_router]
impl Tools {
    /// Current screen of the target. The points given to the other tools are pixels of this image. An all-black
    /// screen is taken for a display gone to sleep: Shift is pressed, and the screen watched for a few seconds.
    #[tool(annotations(read_only_hint = true))]
    async fn screenshot(&self, on: Parameters<On<Screenshot>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Screenshot).await
    }

    /// A region of the screen at the full resolution of the capture, enlarged if it is small: to read small text.
    #[tool(annotations(read_only_hint = true))]
    async fn zoom(&self, on: Parameters<On<Zoom>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Zoom).await
    }

    /// Click at a point.
    #[tool]
    async fn click(&self, on: Parameters<On<Click>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Click).await
    }

    /// Move the pointer to a point without clicking, e.g. to reveal a tooltip or a hover menu.
    #[tool]
    async fn r#move(&self, on: Parameters<On<Move>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Move).await
    }

    /// Press at one point, move to another, release.
    #[tool]
    async fn drag(&self, on: Parameters<On<Drag>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Drag).await
    }

    /// Turn the wheel with the pointer at a point.
    #[tool]
    async fn scroll(&self, on: Parameters<On<Scroll>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Scroll).await
    }

    /// Type text where the keyboard focus is. A newline presses Enter, a tab presses Tab. If what appears on the
    /// screen differs from the text (letters swapped, wrong symbols), the target reads another layout: see
    /// `set_keyboard_layout`.
    #[tool]
    async fn type_text(&self, on: Parameters<On<TypeText>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::TypeText).await
    }

    /// Press a key or a combination. Names: enter, esc, tab, space, backspace, delete, insert, home, end, pageup,
    /// pagedown, up, down, left, right, f1 to f24, capslock, numlock, printscreen, pause, menu; modifiers ctrl,
    /// shift, alt (option), altgr, win (cmd). A character stands for its key: "ctrl+c", "alt+1", "+". To enter a
    /// firmware setup, tap its key while the target restarts: keys "delete", repeat 60, interval_seconds 0.5.
    #[tool]
    async fn key(&self, on: Parameters<On<Key>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, Action::Key).await
    }

    /// State of the KVM: whether the target takes input, its Caps Lock and Num Lock, which mouse it accepts, the
    /// keyboard layout and target system that `type_text` and `key` type for, and the machines that carry a KVM
    /// when there are several.
    #[tool(annotations(read_only_hint = true))]
    async fn status(&self, on: Parameters<On<Nothing>>, gone: CancellationToken) -> CallToolResult {
        self.run(on, gone, |_| Action::Status).await
    }

    /// Say which keyboard layout the target reads keys with, and which system it runs. Windows also gets characters
    /// that the layout lacks, as Alt codes; "fr" is not the same keyboard on a Mac and on a PC. It applies to
    /// `type_text` and `key`, for every agent: there is one target. Use it when typed text comes out wrong.
    #[tool(annotations(idempotent_hint = true, destructive_hint = false))]
    async fn set_keyboard_layout(
        &self,
        on: Parameters<On<SetKeyboardLayout>>,
        gone: CancellationToken,
    ) -> CallToolResult {
        self.run(on, gone, Action::SetKeyboardLayout).await
    }

    /// Find out again which mouse the target accepts and how far it moves the cursor. Use it when clicks land beside
    /// the point, or after the screen changed kind without a restart; a restart is noticed by itself. The cursor
    /// moves about for a few seconds, nothing is clicked.
    #[tool(annotations(destructive_hint = false))]
    async fn recalibrate_pointer(
        &self,
        on: Parameters<On<RecalibratePointer>>,
        gone: CancellationToken,
    ) -> CallToolResult {
        self.run(on, gone, Action::RecalibratePointer).await
    }
}

#[tool_handler]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mcp-kvm", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}
