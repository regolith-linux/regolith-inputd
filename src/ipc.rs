//! The daemon's commands to sway, marked with a request id where sway
//! supports it.
//!
//! Regolith's sway runs a `RUN_COMMAND_WITH_ID` message like `RUN_COMMAND`
//! and puts the message's request id on every input event the commands
//! cause, so the daemon can tell its own changes from the user's. sway
//! lists the `request_id` extension in its GET_VERSION reply; a sway
//! without it never replies to the message, so it is only sent once sway
//! has said it knows it.

use crate::utils::receive_message;
use log::info;
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use swayipc::{CommandOutcome, Connection as SwayConnection, Fallible, MAGIC};

const RUN_COMMAND: u32 = 0;
const GET_VERSION: u32 = 7;
const SEND_TICK: u32 = 10;
const RUN_COMMAND_WITH_ID: u32 = 200;

/// The prefix of the daemon's request ids, if sway supports them.
static REQUEST_IDS: OnceLock<Option<String>> = OnceLock::new();
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

/// Ask sway whether it marks input events with request ids, and from now
/// on send commands with one if it does. Returns whether it does.
pub fn detect_request_ids() -> Fallible<bool> {
    let mut connection = Connection::new()?;
    let version: Value = connection.request(GET_VERSION, "")?;
    let supported = version["extensions"]
        .as_array()
        .is_some_and(|extensions| extensions.iter().any(|e| e == "request_id"));
    let prefix = supported.then(|| format!("regolith-inputd:{}:", std::process::id()));
    let _ = REQUEST_IDS.set(prefix);
    Ok(supported)
}

/// Whether `request_id`, from an input event, is one of the daemon's own.
pub fn is_own_request(request_id: &str) -> bool {
    matches!(REQUEST_IDS.get(), Some(Some(prefix)) if request_id.starts_with(prefix.as_str()))
}

/// A connection to sway for commands and ticks. After a failure it
/// connects again for the next request, so that trying a change again
/// doesn't reuse a broken connection.
pub struct Connection(Option<UnixStream>);

impl Connection {
    pub fn new() -> Fallible<Connection> {
        Ok(Connection(Some(SwayConnection::new()?.into())))
    }

    fn request<T: serde::de::DeserializeOwned>(&mut self, kind: u32, payload: &str) -> Fallible<T> {
        if self.0.is_none() {
            self.0 = Some(SwayConnection::new()?.into());
        }
        let stream = self.0.as_mut().expect("connected just now");
        let reply = exchange(stream, kind, payload);
        if reply.is_err() {
            self.0 = None;
        }
        Ok(serde_json::from_slice(&reply?)?)
    }

    /// Run `payload` as sway commands, with a request id of the daemon's if
    /// sway supports them. The outcome of each command, as swayipc's
    /// `run_command` gives it.
    pub fn run_command<T: AsRef<str>>(&mut self, payload: T) -> Fallible<Vec<Fallible<()>>> {
        let commands = payload.as_ref();
        let outcomes: Vec<CommandOutcome> = match REQUEST_IDS.get() {
            Some(Some(prefix)) => {
                let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
                let message = json!({"request_id": format!("{prefix}{id}"), "command": commands});
                self.request(RUN_COMMAND_WITH_ID, &message.to_string())?
            }
            _ => self.request(RUN_COMMAND, commands)?,
        };
        Ok(outcomes.into_iter().map(CommandOutcome::decode).collect())
    }

    /// Send a tick with `payload` to sway's tick subscribers. sway sends
    /// the tick event before it replies.
    pub fn send_tick(&mut self, payload: &str) -> Fallible<()> {
        let reply: swayipc::Success = self.request(SEND_TICK, payload)?;
        if !reply.success {
            info!("sway refused the tick {payload:?}");
            return Err(swayipc::Error::CommandFailed(format!(
                "send_tick {payload}"
            )));
        }
        Ok(())
    }
}

/// Send one message and read its reply's payload.
fn exchange(stream: &mut UnixStream, kind: u32, payload: &str) -> Fallible<Vec<u8>> {
    let mut message = MAGIC.to_vec();
    message.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(payload.as_bytes());
    stream.write_all(&message)?;
    let (reply_kind, reply) = receive_message(stream)?;
    if reply_kind != kind {
        return Err(swayipc::Error::InvalidCommandType(reply_kind, kind));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::{Connection, RUN_COMMAND};
    use crate::utils::receive_message;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use swayipc::MAGIC;

    fn reply(stream: &mut UnixStream, kind: u32, payload: &str) {
        let mut message = MAGIC.to_vec();
        message.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
        message.extend_from_slice(&kind.to_ne_bytes());
        message.extend_from_slice(payload.as_bytes());
        stream.write_all(&message).unwrap();
    }

    /// Without request ids, commands go out as RUN_COMMAND and the
    /// outcomes are decoded like swayipc's.
    #[test]
    fn commands_without_request_ids_are_plain() {
        let (daemon, mut sway) = UnixStream::pair().unwrap();
        let mut connection = Connection(Some(daemon));
        let server = std::thread::spawn(move || {
            let (kind, payload) = receive_message(&mut sway).unwrap();
            assert_eq!(kind, RUN_COMMAND);
            assert_eq!(payload, b"input type:touchpad tap enabled; nonsense");
            reply(
                &mut sway,
                RUN_COMMAND,
                r#"[{"success": true}, {"success": false, "parse_error": true, "error": "Unknown"}]"#,
            );
        });
        let outcomes = connection
            .run_command("input type:touchpad tap enabled; nonsense")
            .unwrap();
        server.join().unwrap();
        assert!(outcomes[0].is_ok());
        assert!(outcomes[1].is_err());
    }

    /// A reply of another type than the request is an error, not taken for
    /// the reply.
    #[test]
    fn a_reply_of_another_type_is_refused() {
        let (daemon, mut sway) = UnixStream::pair().unwrap();
        let mut connection = Connection(Some(daemon));
        let server = std::thread::spawn(move || {
            receive_message(&mut sway).unwrap();
            reply(&mut sway, 0x8000_0015, "{}");
        });
        assert!(connection.run_command("reload").is_err());
        server.join().unwrap();
        // The next request connects again rather than reuse the stream.
        assert!(connection.0.is_none());
    }
}
