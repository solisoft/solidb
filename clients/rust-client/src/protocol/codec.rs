use super::command::Command;
use super::error::DriverError;
use super::response::Response;
use serde::{Deserialize, Serialize};

pub const DRIVER_MAGIC: &[u8] = b"solidb-drv-v1\0";
pub const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

pub fn encode_command(cmd: &Command) -> Result<Vec<u8>, DriverError> {
    let payload = rmp_serde::to_vec_named(cmd)
        .map_err(|e| DriverError::ProtocolError(format!("Serialization failed: {}", e)))?;

    if payload.len() > MAX_MESSAGE_SIZE {
        return Err(DriverError::MessageTooLarge);
    }

    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

/// Append `cmd`'s frame to `buf`: the bytes [`encode_command`] returns,
/// written into a buffer the connection keeps from one request to the next
/// instead of into two new ones (the payload, then the payload behind its
/// length). On an error `buf` is left as it was.
pub(crate) fn encode_command_into(
    cmd: &impl Serialize,
    buf: &mut Vec<u8>,
) -> Result<(), DriverError> {
    let start = buf.len();
    buf.extend_from_slice(&[0u8; 4]);
    if let Err(e) = rmp_serde::encode::write_named(buf, cmd) {
        buf.truncate(start);
        return Err(DriverError::ProtocolError(format!(
            "Serialization failed: {}",
            e
        )));
    }
    let payload_len = buf.len() - start - 4;
    if payload_len > MAX_MESSAGE_SIZE {
        buf.truncate(start);
        return Err(DriverError::MessageTooLarge);
    }
    buf[start..start + 4].copy_from_slice(&(payload_len as u32).to_be_bytes());
    Ok(())
}

pub fn encode_response(resp: &Response) -> Result<Vec<u8>, DriverError> {
    let payload = rmp_serde::to_vec_named(resp)
        .map_err(|e| DriverError::ProtocolError(format!("Serialization failed: {}", e)))?;

    if payload.len() > MAX_MESSAGE_SIZE {
        return Err(DriverError::MessageTooLarge);
    }

    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

pub fn encode_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, DriverError> {
    let payload = rmp_serde::to_vec_named(msg)
        .map_err(|e| DriverError::ProtocolError(format!("Serialization failed: {}", e)))?;

    if payload.len() > MAX_MESSAGE_SIZE {
        return Err(DriverError::MessageTooLarge);
    }

    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

pub fn decode_message<T: for<'de> Deserialize<'de>>(data: &[u8]) -> Result<T, DriverError> {
    rmp_serde::from_slice(data)
        .map_err(|e| DriverError::ProtocolError(format!("Deserialization failed: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn insert_of(bytes: usize) -> Command {
        Command::Insert {
            database: "d".to_string(),
            collection: "c".to_string(),
            key: None,
            document: json!({"blob": "x".repeat(bytes)}),
        }
    }

    #[test]
    fn a_frame_written_in_place_is_the_frame_encoded_alone() {
        let command =
            crate::protocol::TransactionStep::update("d", "c", "k", json!({"n": 1})).command;
        let alone = encode_command(&command).unwrap();
        let mut buf = b"previous".to_vec();
        encode_command_into(&command, &mut buf).unwrap();
        assert_eq!(&buf[..8], b"previous");
        assert_eq!(&buf[8..], &alone[..]);
        let len = u32::from_be_bytes([alone[0], alone[1], alone[2], alone[3]]) as usize;
        assert_eq!(len, alone.len() - 4);
        let back: serde_json::Value = decode_message(&alone[4..]).unwrap();
        assert_eq!(back["cmd"], "update");
        assert_eq!(back["merge"], true);
    }

    #[test]
    fn an_oversized_command_is_refused_and_leaves_the_buffer_alone() {
        let big = insert_of(MAX_MESSAGE_SIZE);
        assert!(matches!(
            encode_command(&big),
            Err(DriverError::MessageTooLarge)
        ));
        let mut buf = b"kept".to_vec();
        assert!(matches!(
            encode_command_into(&big, &mut buf),
            Err(DriverError::MessageTooLarge)
        ));
        assert_eq!(buf, b"kept");
        assert!(matches!(
            encode_message(&json!({"blob": "x".repeat(MAX_MESSAGE_SIZE)})),
            Err(DriverError::MessageTooLarge)
        ));
        assert!(matches!(
            encode_response(&Response::ok(json!("x".repeat(MAX_MESSAGE_SIZE)))),
            Err(DriverError::MessageTooLarge)
        ));
    }

    #[test]
    fn messages_and_responses_round_trip() {
        let frame = encode_message(&json!({"a": [1, 2]})).unwrap();
        let back: serde_json::Value = decode_message(&frame[4..]).unwrap();
        assert_eq!(back, json!({"a": [1, 2]}));

        let frame = encode_response(&Response::pong()).unwrap();
        match decode_message::<Response>(&frame[4..]).unwrap() {
            Response::Pong { timestamp } => assert!(timestamp > 0),
            other => panic!("{other:?}"),
        }
        // A pong without its timestamp, a batch without its responses.
        for (wire, field) in [
            (json!({"status": "pong"}), "timestamp"),
            (json!({"status": "batch"}), "responses"),
        ] {
            let bytes = rmp_serde::to_vec_named(&wire).unwrap();
            let e = decode_message::<Response>(&bytes).unwrap_err();
            assert!(e.to_string().contains(field), "{e}");
        }
        let e = decode_message::<Response>(&[0xc1]).unwrap_err();
        assert!(e
            .to_string()
            .starts_with("Protocol error: Deserialization failed"));
    }

    #[test]
    fn errors_say_what_they_are() {
        for (error, text) in [
            (
                DriverError::ConnectionError("a".into()),
                "Connection error: a",
            ),
            (DriverError::ProtocolError("b".into()), "Protocol error: b"),
            (DriverError::DatabaseError("c".into()), "Database error: c"),
            (DriverError::AuthError("d".into()), "Auth error: d"),
            (
                DriverError::TransactionError("e".into()),
                "Transaction error: e",
            ),
            (DriverError::MessageTooLarge, "Message too large"),
            (
                DriverError::InvalidCommand("f".into()),
                "Invalid command: f",
            ),
            (DriverError::ServerError("g".into()), "Server error: g"),
        ] {
            assert_eq!(error.to_string(), text);
        }
    }

    #[test]
    fn transaction_steps_build_their_commands() {
        let step =
            crate::protocol::TransactionStep::update("d", "c", "k", json!({"n": 2})).require_rows();
        assert!(step.require_rows);
        match step.command {
            Command::Update { key, merge, .. } => {
                assert_eq!(key, "k");
                assert!(merge);
            }
            other => panic!("{other:?}"),
        }
        // A query sent without `cache` reads as cached, as the server takes it.
        let bytes = rmp_serde::to_vec_named(&json!({
            "cmd": "query", "database": "d", "sdbql": "RETURN 1", "bind_vars": null
        }))
        .unwrap();
        match decode_message::<Command>(&bytes).unwrap() {
            Command::Query { cache, .. } => assert!(cache),
            other => panic!("{other:?}"),
        }
    }
}
