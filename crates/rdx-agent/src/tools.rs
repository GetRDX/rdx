//! The tool table and what each tool does with the session. A call runs to its end before
//! the next is read, so actions never overlap, and a call is logged before its answer goes.

mod apps;
mod catalog;
mod input;
mod keys;
mod native;
mod picture;
mod screen;
mod session;
mod view;

#[cfg(test)]
mod bench;

use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::clock::Clock;
use crate::driver::{Driver, HostDirectory};
use crate::policy::Policy;
use view::Seen;

/// One item of a tool's answer.
pub(crate) enum Content {
    Text(String),
    Image {
        data: Vec<u8>,
        mime_type: &'static str,
    },
}

pub(crate) struct ToolOutput {
    content: Vec<Content>,
    is_error: bool,
}

impl ToolOutput {
    fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![Content::Text(text.into())],
            is_error: false,
        }
    }

    fn json(value: &Value) -> Self {
        Self::text(value.to_string())
    }

    fn error(text: String) -> Self {
        Self {
            content: vec![Content::Text(text)],
            is_error: true,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let content: Vec<Value> = self
            .content
            .iter()
            .map(|item| match item {
                Content::Text(text) => json!({"type": "text", "text": text}),
                Content::Image { data, mime_type } => json!({
                    "type": "image",
                    "data": base64::engine::general_purpose::STANDARD.encode(data),
                    "mimeType": mime_type,
                }),
            })
            .collect();
        json!({"content": content, "isError": self.is_error})
    }

    fn first_text(&self) -> Option<&str> {
        self.content.iter().find_map(|item| match item {
            Content::Text(text) => Some(text.as_str()),
            Content::Image { .. } => None,
        })
    }
}

/// What a tool says when it fails; the agent reads it as the result's text.
type ToolResult = Result<ToolOutput, String>;

/// The gaps that keep input flowing. A host ends a session past 32 queued control packets,
/// so input leaves a packet at a time with a little air between; and the viewer's reliable
/// lane (keys, buttons, wheel) carries at most 16 packets per round trip and fails the
/// attempt once 64 more wait, so those packets are also spread over the round trip.
struct Pacer {
    clock: Box<dyn Clock>,
}

const PACKET_GAP: Duration = Duration::from_millis(8);
/// Reliable packets sent per round trip at most, below the 16 the lane carries.
const RELIABLE_PER_RTT: u32 = 12;
/// The round trip assumed while the session has measured none.
const UNKNOWN_RTT: Duration = Duration::from_millis(250);

impl Pacer {
    /// The gap after a reliable packet, when the round trip is `rtt`.
    fn reliable_gap(rtt: Option<Duration>) -> Duration {
        let rtt = rtt.unwrap_or(UNKNOWN_RTT);
        // Rounded up, so that a round trip never holds one more.
        let gap = rtt.as_nanos().div_ceil(u128::from(RELIABLE_PER_RTT));
        Duration::from_nanos(u64::try_from(gap).unwrap_or(u64::MAX)).max(PACKET_GAP)
    }

    fn packet(&self, rtt: Option<Duration>) {
        self.clock.sleep(Self::reliable_gap(rtt));
    }

    /// The viewer sends at most one move per this interval and drops older positions, so
    /// a drag whose moves came faster would lose the points between.
    fn movement(&self) {
        self.clock.sleep(rdx_input::viewer::MOVE_INTERVAL);
    }

    /// A move interval, and no less than a reliable packet's gap.
    fn movement_after_packet(&self, rtt: Option<Duration>) {
        self.movement_after_packet_within(rtt, Duration::ZERO);
    }

    /// The wait before a move that follows a reliable packet and is due `share` after it:
    /// the share, or the gap after that packet when that is longer, never less.
    fn movement_after_packet_within(&self, rtt: Option<Duration>, share: Duration) {
        let gap = Self::reliable_gap(rtt).max(rdx_input::viewer::MOVE_INTERVAL);
        self.clock.sleep(gap.max(share));
    }

    fn wait(&self, duration: Duration) {
        self.clock.sleep(duration);
    }

    fn now(&self) -> Duration {
        self.clock.now()
    }

    /// Waits until the clock reads `at`; no wait when it already does.
    fn wait_until(&self, at: Duration) {
        self.clock.sleep(at.saturating_sub(self.clock.now()));
    }
}

pub(crate) struct Tools {
    driver: Box<dyn Driver>,
    hosts: Box<dyn HostDirectory>,
    policy: Policy,
    permit: crate::Permit,
    pacer: Pacer,
    /// The screenshots the agent saw, which coordinates are read in; None before the first.
    seen: Option<Seen>,
    /// The input lease the action under way began under.
    watch: input::Watch,
}

impl Tools {
    pub(crate) fn new(
        driver: Box<dyn Driver>,
        hosts: Box<dyn HostDirectory>,
        settings_dir: PathBuf,
        clock: Box<dyn Clock>,
        permit: crate::Permit,
    ) -> Self {
        Self {
            driver,
            hosts,
            policy: Policy::new(settings_dir),
            permit,
            pacer: Pacer { clock },
            seen: None,
            watch: input::Watch::default(),
        }
    }

    pub(crate) fn catalog(&self) -> Vec<Value> {
        catalog::tools()
    }

    /// None for a tool the table does not have.
    pub(crate) fn call(&mut self, name: &str, arguments: Value) -> Option<ToolOutput> {
        if !catalog::is_known(name) {
            return None;
        }
        // Asked before the log opens: a refusal closes the session whatever became of the log.
        let permitted = self.permitted();
        let mut log = match self.policy.open_log() {
            Ok(log) => log,
            Err(error) => {
                return Some(ToolOutput::error(format!(
                    "Nothing was done: the action log {} cannot be opened: {error}",
                    self.policy.log_path().display()
                )))
            }
        };
        let output = permitted
            .and_then(|()| self.dispatch(name, &arguments))
            .unwrap_or_else(ToolOutput::error);
        let failure = output.is_error.then(|| output.first_text().unwrap_or(""));
        if let Err(error) = log.record(name, &arguments, failure) {
            let mut output = output;
            output.is_error = true;
            output.content.push(Content::Text(format!(
                "The call ran but the action log {} could not be written: {error}",
                self.policy.log_path().display()
            )));
            return Some(output);
        }
        Some(output)
    }

    /// Whether agent control lets this call run. Where it does not, the session the server
    /// holds is closed first, so that turning agent control off also lets go of the host.
    fn permitted(&mut self) -> Result<(), String> {
        (self.permit)().inspect_err(|_| {
            self.disconnect();
        })
    }

    pub(crate) fn close(&mut self) {
        self.driver.disconnect();
    }

    fn dispatch(&mut self, name: &str, arguments: &Value) -> ToolResult {
        match name {
            "list_hosts" => self.list_hosts(parse(name, arguments)?),
            "list_apps" => self.list_apps(parse(name, arguments)?),
            "connect" => self.connect(parse(name, arguments)?),
            "session_info" => Ok(self.session_info()),
            "disconnect" => Ok(self.disconnect()),
            "list_displays" => self.list_displays(),
            "select_display" => self.select_display(parse(name, arguments)?),
            "clipboard_write" => self.clipboard_write(parse(name, arguments)?),
            "clipboard_read" => self.clipboard_read(),
            "screenshot" => self.screenshot(parse(name, arguments)?),
            "wait_for_screen" => self.wait_for_screen(parse(name, arguments)?),
            "native_screenshot" => self.native_screenshot(parse(name, arguments)?),
            _ => self.act(name, arguments),
        }
    }

    /// An input action, followed by a fresh screenshot when the agent asked for one.
    fn act(&mut self, name: &str, arguments: &Value) -> ToolResult {
        let mut arguments = arguments.clone();
        let flag = arguments
            .as_object_mut()
            .and_then(|fields| fields.remove("screenshot"));
        let wants_screenshot = match flag {
            None => false,
            Some(Value::Bool(wants)) => wants,
            Some(_) => {
                return Err(format!(
                    "Invalid arguments for {name}: screenshot is true or false"
                ))
            }
        };
        let before_id = if wants_screenshot {
            self.driver
                .frame()
                .ok()
                .flatten()
                .map_or(0, |frame| frame.id)
        } else {
            0
        };
        let arguments = &arguments;
        self.watch = input::Watch::default();
        let output = match name {
            "click" => self.click(parse(name, arguments)?)?,
            "move" => self.move_to(parse(name, arguments)?)?,
            "drag" => self.drag(parse(name, arguments)?)?,
            "scroll" => self.scroll(parse(name, arguments)?)?,
            "key" => self.key(parse(name, arguments)?)?,
            "type_text" => self.type_text(parse(name, arguments)?)?,
            _ => return Err(format!("no tool {name}")),
        };
        self.confirm_input()?;
        if !wants_screenshot {
            return Ok(output);
        }
        let mut output = output;
        let shot = self.fresh_screenshot(before_id)?;
        output.content.extend(shot.content);
        Ok(output)
    }
}

fn parse<T: DeserializeOwned>(tool: &str, arguments: &Value) -> Result<T, String> {
    serde_json::from_value(arguments.clone())
        .map_err(|error| format!("Invalid arguments for {tool}: {error}"))
}
