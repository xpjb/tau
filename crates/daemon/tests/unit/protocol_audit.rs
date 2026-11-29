//! Acceptance tests for the protocol cutover.
use serde_json::json;
use tau_net::{ClientRequest, ServerMessage};

#[test]
fn retired_transcript_and_block_commands_are_not_wire_apis() {
    for name in ["open_session", "get_history", "get_commands", "connect_blocks", "input"] {
        assert!(serde_json::from_value::<ClientRequest>(json!({"id":"old","type":name,"sessionId":"chat","generation":"g","before":1})).is_err());
    }
    for name in ["transcript_snapshot", "transcript_update", "transcript_page", "sessions", "projects", "commands", "block_connection", "data"] {
        assert!(serde_json::from_value::<ServerMessage>(json!({"type":name,"sessionId":"chat","sessions":[],"projects":[],"commands":[]})).is_err());
    }
}
