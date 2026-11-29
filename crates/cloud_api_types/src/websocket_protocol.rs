use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

/// The version of the Cloud WebSocket protocol.
pub const PROTOCOL_VERSION: u32 = 0;

/// The name of the header used to indicate the protocol version in use.
pub const PROTOCOL_VERSION_HEADER_NAME: &str = "x-zed-protocol-version";

/// A message from Cloud to the Zed client.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageToClient {
    /// The user was updated and should be refreshed.
    UserUpdated,
    /// The user's notifications were updated.
    NotificationsUpdated,
    /// The user's settings were updated and should be refreshed.
    SettingsUpdated,
    /// A settings sync group holds a new version of a document.
    SyncedSettingsChanged {
        group_id: String,
        kind: String,
        version: u64,
    },
    /// The user's settings sync hosts or groups changed, or synced documents were erased.
    SyncedSettingsInvalidated,
}

impl MessageToClient {
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let mut buffer = Vec::new();
        ciborium::into_writer(self, &mut buffer).context("failed to serialize message")?;

        Ok(buffer)
    }

    pub fn deserialize(data: &[u8]) -> Result<Self> {
        ciborium::from_reader(data).context("failed to deserialize message")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_updated_message_round_trips() -> Result<()> {
        let message = MessageToClient::NotificationsUpdated;

        assert_eq!(
            MessageToClient::deserialize(&message.serialize()?)?,
            message
        );

        Ok(())
    }

    #[test]
    fn notifications_updated_message_uses_the_expected_wire_format() -> Result<()> {
        assert_eq!(
            MessageToClient::NotificationsUpdated.serialize()?,
            b"\x74NotificationsUpdated"
        );

        Ok(())
    }

    #[test]
    fn settings_updated_message_round_trips_with_the_expected_wire_format() -> Result<()> {
        let message = MessageToClient::SettingsUpdated;
        let bytes = message.serialize()?;
        assert_eq!(bytes, b"\x6fSettingsUpdated");
        assert_eq!(MessageToClient::deserialize(&bytes)?, message);
        Ok(())
    }

    #[test]
    fn synced_settings_messages_keep_their_wire_format() -> Result<()> {
        let message = MessageToClient::SyncedSettingsChanged {
            group_id: "g".to_string(),
            kind: "settings".to_string(),
            version: 1,
        };
        let bytes = message.serialize()?;
        assert_eq!(
            bytes,
            b"\xa1\x75SyncedSettingsChanged\xa3\x68group_id\x61g\x64kind\x68settings\x67version\x01"
        );
        assert_eq!(MessageToClient::deserialize(&bytes)?, message);

        let message = MessageToClient::SyncedSettingsInvalidated;
        let bytes = message.serialize()?;
        assert_eq!(bytes, b"\x78\x19SyncedSettingsInvalidated");
        assert_eq!(MessageToClient::deserialize(&bytes)?, message);
        Ok(())
    }
}
