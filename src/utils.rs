use log::{error, info, warn};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::{fmt::Display, thread, time::Duration};
use swayipc::{
    CommandType, Connection as SwayConnection, Error as SwayError, Fallible, Input, Success, MAGIC,
};

use crate::ipc;

const WORKSPACE_EVENT: u32 = 0x8000_0000;
const OUTPUT_EVENT: u32 = 0x8000_0001;
const TICK_EVENT: u32 = 0x8000_0007;
const INPUT_EVENT: u32 = 0x8000_0015;

/// Read one whole sway IPC message: its type and its payload. The payload is
/// read in full before it is decoded, so one that doesn't decode never
/// desynchronises the stream.
pub fn receive_message(stream: &mut UnixStream) -> Fallible<(u32, Vec<u8>)> {
    let mut header = [0_u8; 14];
    stream.read_exact(&mut header)?;
    if header[..6] != MAGIC {
        let mut magic = [0_u8; 6];
        magic.copy_from_slice(&header[..6]);
        return Err(SwayError::InvalidMagic(magic));
    }
    let len = u32::from_ne_bytes([header[6], header[7], header[8], header[9]]);
    let kind = u32::from_ne_bytes([header[10], header[11], header[12], header[13]]);
    let mut payload = vec![0_u8; len as usize];
    stream.read_exact(&mut payload)?;
    Ok((kind, payload))
}

/// sway's input devices, untyped. swayipc's `Input` requires `vendor` and
/// `product`, which sway reports for libinput devices only: virtual
/// keyboards (on-screen keyboards, remote-desktop servers) and the wlroots
/// X11/Wayland backends' devices have neither.
pub fn get_inputs_json() -> Fallible<Vec<serde_json::Value>> {
    let mut stream: UnixStream = SwayConnection::new()?.into();
    stream.write_all(&CommandType::GetInputs.encode())?;
    CommandType::GetInputs.decode(receive_message(&mut stream)?)
}

/// sway's outputs, untyped, disabled ones included. swayipc's `Output`
/// requires fields sway leaves out for some outputs.
pub fn get_outputs_json() -> Fallible<Vec<serde_json::Value>> {
    let mut stream: UnixStream = SwayConnection::new()?.into();
    stream.write_all(&CommandType::GetOutputs.encode())?;
    CommandType::GetOutputs.decode(receive_message(&mut stream)?)
}

/// The input devices swayipc's `Input` can describe; the others are left out.
pub fn get_inputs() -> Fallible<Vec<Input>> {
    Ok(get_inputs_json()?
        .into_iter()
        .filter_map(|i| serde_json::from_value(i).ok())
        .collect())
}

/// A string field of a GET_INPUTS or GET_OUTPUTS object, or "".
pub fn str_field<'a>(object: &'a Value, field: &str) -> &'a str {
    object[field].as_str().unwrap_or_default()
}

/// Whether a GET_INPUTS device is a trackball: a pointer whose name says so,
/// whatever its capitalisation, as GNOME tells trackballs from mice.
pub fn is_trackball(device: &Value) -> bool {
    str_field(device, "type") == "pointer"
        && str_field(device, "name")
            .to_lowercase()
            .contains("trackball")
}

/// Whether sway reports `setting` among a device's libinput settings. sway
/// lists only those the device supports.
pub fn offers(device: &Value, setting: &str) -> bool {
    device["libinput"].get(setting).is_some()
}

/// Run `commands` as one command list, so no other client's command can come
/// between them. A command sway rejects is logged; the others still run.
pub fn run_command_list(connection: &mut ipc::Connection, commands: &[String]) -> Fallible<()> {
    if commands.is_empty() {
        return Ok(());
    }
    let list = commands.join("; ");
    info!("Executing command: {list}");
    for outcome in connection.run_command(&list)? {
        if let Err(e) = outcome {
            warn!("sway rejected part of {list:?}: {e}");
        }
    }
    Ok(())
}

/// [`run_command_list`] on a connection of its own, for callers that may run
/// alongside a handler's own commands.
pub fn run_commands(commands: &[String]) -> Fallible<()> {
    if commands.is_empty() {
        return Ok(());
    }
    run_command_list(&mut ipc::Connection::new()?, commands)
}

/// An event from sway, as far as the daemon cares.
pub enum SwayEvent {
    /// Something about an input device changed.
    Input(InputEvent),
    /// Outputs were connected, disconnected or changed.
    Output,
    /// A tick sent with `swaymsg -t send_tick`, with its payload.
    Tick(String),
    /// sway loaded its configuration again.
    WorkspaceReload,
    Other,
}

/// An input event: what changed, the device as sway reports it at the
/// moment it sent the event, and the request id of the command that caused
/// it, if the command had one.
#[derive(Debug)]
pub struct InputEvent {
    pub change: String,
    pub device: Value,
    pub request_id: Option<String>,
}

impl InputEvent {
    /// Whether one of the daemon's own commands caused the event.
    pub fn is_own(&self) -> bool {
        self.request_id.as_deref().is_some_and(ipc::is_own_request)
    }
}

/// sway's input devices, and its input, output, tick and workspace events
/// from then on. Subscribed to over a connection of its own, so that input
/// events swayipc's `Input` can't decode (devices without vendor or
/// product ids) still get through.
///
/// The devices are asked for on the subscribed connection itself: sway
/// answers in turn with its events, so the reply describes the devices
/// after every event before it, and the events that follow it are the
/// changes made since. The events before the reply are left out.
pub fn subscribe_to_events(
) -> Fallible<(Vec<Value>, impl Iterator<Item = Fallible<SwayEvent>> + Send)> {
    let events = r#"["input", "output", "tick", "workspace"]"#;
    let mut stream: UnixStream = SwayConnection::new()?.into();
    stream.write_all(&CommandType::Subscribe.encode_with(events))?;
    let reply: Success = CommandType::Subscribe.decode(receive_message(&mut stream)?)?;
    if !reply.success {
        return Err(SwayError::SubscriptionFailed(events.to_string()));
    }
    stream.write_all(&CommandType::GetInputs.encode())?;
    let inputs = loop {
        let (kind, payload) = receive_message(&mut stream)?;
        if kind == u32::from(CommandType::GetInputs) {
            break CommandType::GetInputs.decode((kind, payload))?;
        }
    };
    let events = std::iter::from_fn(move || {
        Some(receive_message(&mut stream).map(|(kind, payload)| decode_event(kind, &payload)))
    });
    Ok((inputs, events))
}

fn decode_event(kind: u32, payload: &[u8]) -> SwayEvent {
    let mut payload: Value = serde_json::from_slice(payload).unwrap_or_default();
    match kind {
        INPUT_EVENT => SwayEvent::Input(InputEvent {
            change: str_field(&payload, "change").to_string(),
            request_id: payload["request_id"].as_str().map(String::from),
            device: payload["input"].take(),
        }),
        OUTPUT_EVENT => SwayEvent::Output,
        // The tick sent to every new subscriber is no reload.
        TICK_EVENT if payload["first"] == false => match payload["payload"].as_str() {
            Some(tick) => SwayEvent::Tick(tick.to_string()),
            None => SwayEvent::Other,
        },
        WORKSPACE_EVENT if payload["change"] == "reload" => SwayEvent::WorkspaceReload,
        _ => SwayEvent::Other,
    }
}

/// Run `action` until it succeeds, at most `max_retry` times more after
/// the first failure. If it still fails, the process exits, so that
/// systemd starts the daemon again: a thread left behind without sway would
/// leave the daemon running but deaf.
pub fn retry_action<F, T, E>(action: F, max_retry: usize, duration_before_retry: Duration) -> T
where
    F: Fn() -> Result<T, E>,
    E: Display,
{
    let mut retries_left = max_retry;
    loop {
        match action() {
            Ok(res) => break res,
            Err(e) => {
                if retries_left == 0 {
                    error!("{e}; giving up after {} attempts, exiting", max_retry + 1);
                    std::process::exit(1);
                }
                warn!("{e}");
                retries_left -= 1;
                thread::sleep(duration_before_retry);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::receive_message;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use swayipc::MAGIC;

    fn message(kind: u32, payload: &[u8]) -> Vec<u8> {
        let mut msg = MAGIC.to_vec();
        msg.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
        msg.extend_from_slice(&kind.to_ne_bytes());
        msg.extend_from_slice(payload);
        msg
    }

    #[test]
    fn messages_are_read_whole_whatever_their_payload() {
        let (mut sway, mut daemon) = UnixStream::pair().unwrap();
        // An input event swayipc's typed `Input` can't decode, then another.
        let virtual_keyboard = br#"{"change": "added", "input": {"identifier": "0:0:wlr_virtual_keyboard_v1", "type": "keyboard"}}"#;
        sway.write_all(&message(0x8000_0015, virtual_keyboard))
            .unwrap();
        sway.write_all(&message(
            0x8000_0007,
            br#"{"first": false, "payload": "x"}"#,
        ))
        .unwrap();
        assert_eq!(
            receive_message(&mut daemon).unwrap(),
            (0x8000_0015, virtual_keyboard.to_vec())
        );
        assert_eq!(receive_message(&mut daemon).unwrap().0, 0x8000_0007);
        sway.write_all(b"not-ipc-at-all").unwrap();
        assert!(receive_message(&mut daemon).is_err());
    }
}
