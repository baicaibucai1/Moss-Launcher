use anyhow::Result;
use mossbridge_protocol::v2::{PROTOCOL_VERSION, ServerDescriptor};

/// Advertise only public metadata. V1 account modes do not imply that this
/// deployment supports any V2 authentication or other authenticated endpoint.
pub fn descriptor(server_id: &str, name: &str, game_address: &str) -> Result<ServerDescriptor> {
    let descriptor = ServerDescriptor {
        protocol_version: PROTOCOL_VERSION,
        server_id: server_id.to_owned(),
        name: name.to_owned(),
        game_address: game_address.to_owned(),
        capabilities: Vec::new(),
        admission: None,
    };
    descriptor.validate()?;
    Ok(descriptor)
}
