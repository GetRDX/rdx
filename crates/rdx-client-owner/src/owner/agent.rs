//! The owner's side of the headed agent: it relays a terminal's agent requests to
//! the app and the app's answers back, and tells the app when an agent's connection is gone.
//! It decides nothing of windows: which one an agent drives, and whether it may act, is the
//! app's (`rdx-app`, `owner::agent`). It refuses every request while no app is attached, and on a
//! terminal that opened or watches anything. It is built on every channel that has the
//! `agent-mcp` feature, release included.
//!
//! An agent has one request out at a time, so its answers come back in its own order and an
//! agent that does not wait for them cannot fill the app's queue. A request the queue has no
//! room for is answered busy here: an agent never makes the owner end itself.

use super::*;

/// What the owner keeps of its agents.
#[derive(Default)]
pub(super) struct Relay {
    links: HashMap<ConnectionId, Link>,
    last_call: u64,
    /// Agents whose connection closed and of which the app has yet to be told.
    gone: Vec<AgentId>,
    /// Where the planes of a screenshot wait for each terminal's writer, beside its queue:
    /// one screenshot's at a time, written after its header.
    pictures: HashMap<ConnectionId, mpsc::Sender<AgentPlanes>>,
}

impl Relay {
    /// The terminal `connection` was accepted: what its writer takes a screenshot's planes
    /// from.
    pub(super) fn accepted(&mut self, connection: ConnectionId) -> mpsc::Receiver<AgentPlanes> {
        let (pictures, receive) = mpsc::channel(1);
        self.pictures.insert(connection, pictures);
        receive
    }
}

struct Link {
    agent: AgentId,
    pending: Option<AgentCall>,
}

impl Runtime {
    pub(super) fn agent_command(
        &mut self,
        connection: ConnectionId,
        request: AgentRequest,
        now: Instant,
    ) {
        let is_bare = self
            .terminals
            .get(&connection)
            .is_some_and(|terminal| terminal.request.is_none())
            && !self.discovery.active(connection);
        if self.app.is_none() || !is_bare {
            self.error(connection, ErrorCode::InvalidRequest, false);
            return;
        }
        if !self.parent_alive {
            self.error(connection, ErrorCode::Unavailable, false);
            return;
        }
        let agent = match self.agents.links.get(&connection) {
            Some(link) if link.pending.is_some() => {
                self.error(connection, ErrorCode::Busy, false);
                return;
            }
            Some(link) => link.agent,
            None => match AgentId::new() {
                Ok(agent) => agent,
                Err(_) => {
                    self.error(connection, ErrorCode::Internal, false);
                    return;
                }
            },
        };
        if !self.agent_renew(connection, now) {
            return;
        }
        self.agents.last_call += 1;
        let call = AgentCall(self.agents.last_call);
        let message = ParentEvent::AgentCall {
            call,
            agent,
            request,
        };
        let last = false;
        if self.parent.try_send(Outbound { message, last }).is_err() {
            self.error(connection, ErrorCode::Busy, false);
            return;
        }
        let pending = Some(call);
        self.agents
            .links
            .insert(connection, Link { agent, pending });
    }

    /// Keeps an agent's terminal for its lease from `now`. False, with the terminal told,
    /// where the owner holds no such terminal any more.
    fn agent_renew(&mut self, connection: ConnectionId, now: Instant) -> bool {
        match self.owner.agent_renew(connection, now) {
            Ok(expires) => {
                if let Some(terminal) = self.terminals.get_mut(&connection) {
                    terminal.expires = expires;
                }
                true
            }
            Err(error) => {
                self.error(connection, reducer_error(error), false);
                false
            }
        }
    }

    /// The app answered `call`: to the agent that asked it, while its connection lasts.
    pub(super) fn agent_reply(&mut self, call: AgentCall, reply: AgentReply) {
        let Some(connection) = self.agent_answered(call) else {
            return;
        };
        // The app's channel is not read through the codec: what it answers is checked here as
        // the codec would, so a screenshot comes only with its planes.
        let command = ParentCommand::AgentReply { call, reply };
        if command.validate().is_err() {
            self.error(connection, ErrorCode::Internal, false);
            return;
        }
        let ParentCommand::AgentReply { reply, .. } = command else {
            return;
        };
        self.terminal(connection, TerminalEvent::Agent { reply }, false);
    }

    /// The app answered the screenshot `call` with `screenshot` and its `planes`: the header
    /// to the agent that asked, its planes after it in chunks. A writer that has not yet taken
    /// the planes of the last one leaves this one refused as busy.
    pub(super) fn agent_screenshot(
        &mut self,
        call: AgentCall,
        screenshot: AgentScreenshot,
        planes: AgentPlanes,
    ) {
        let Some(connection) = self.agent_answered(call) else {
            return;
        };
        let command = ParentCommand::AgentScreenshot {
            call,
            screenshot,
            planes,
        };
        if command.validate().is_err() {
            self.error(connection, ErrorCode::Internal, false);
            return;
        }
        let ParentCommand::AgentScreenshot {
            screenshot, planes, ..
        } = command
        else {
            return;
        };
        let is_taken = self
            .agents
            .pictures
            .get(&connection)
            .is_some_and(|pictures| pictures.try_send(planes).is_ok());
        let reply = if is_taken {
            AgentReply::Screenshot { screenshot }
        } else {
            let reason = AgentRefusal::ScreenshotBusy;
            AgentReply::Refused { reason }
        };
        self.terminal(connection, TerminalEvent::Agent { reply }, false);
    }

    /// The agent's terminal that waits for `call`, which is answered now and kept for its
    /// lease; None where none waits, or the owner holds it no more.
    fn agent_answered(&mut self, call: AgentCall) -> Option<ConnectionId> {
        let (connection, link) = self
            .agents
            .links
            .iter_mut()
            .find(|(_, link)| link.pending == Some(call))?;
        let connection = *connection;
        link.pending = None;
        self.agent_renew(connection, Instant::now())
            .then_some(connection)
    }

    /// The terminal `connection` closed: the app is told its agent is gone.
    pub(super) fn agent_ended(&mut self, connection: ConnectionId) {
        self.agents.pictures.remove(&connection);
        if let Some(link) = self.agents.links.remove(&connection) {
            self.agents.gone.push(link.agent);
        }
        self.agent_flush();
    }

    /// Tells the app of every agent that is gone, as far as its queue takes them now; the
    /// rest wait for the next turn. A window is never kept for an agent that left.
    pub(super) fn agent_flush(&mut self) {
        while let Some(&agent) = self.agents.gone.last() {
            if !self.parent_alive {
                self.agents.gone.clear();
                return;
            }
            let message = ParentEvent::AgentGone { agent };
            let last = false;
            if self.parent.try_send(Outbound { message, last }).is_err() {
                return;
            }
            self.agents.gone.pop();
        }
    }

    /// Tells the app what the window it opened for `key` was joined at, for an agent's list.
    /// A parent that is not the app, which serves no agent, is never told.
    pub(super) fn tell_window_target(&mut self, key: AttemptKey, window: WindowBinding) {
        if self.app.is_none() {
            return;
        }
        let Some(attempt) = self.attempts.get(&key) else {
            return;
        };
        let target = match attempt.origin {
            AttemptOrigin::Terminal(connection) => self
                .terminals
                .get(&connection)
                .and_then(|terminal| terminal.request.as_ref())
                .map(|request| &request.target),
            AttemptOrigin::DirectGui(origin) => {
                self.direct.get(&origin).map(|context| &context.target)
            }
        };
        let Some(target) = target.map(target_text) else {
            return;
        };
        if agent_target(&target).is_ok() {
            self.parent(ParentEvent::AgentTarget {
                attempt: key,
                window,
                target,
            });
        }
    }
}

/// A target as its terminal named it: a Tailscale address or name, or a LAN route.
fn target_text(target: &Target) -> String {
    match target {
        Target::Tailscale {
            target: rdx_control::viewer::Target::Literal { address },
            ..
        } => address.clone(),
        Target::Tailscale {
            target: rdx_control::viewer::Target::Selected { node, .. },
            ..
        } => node.clone(),
        Target::Lan { route, .. } => route.clone(),
    }
}
