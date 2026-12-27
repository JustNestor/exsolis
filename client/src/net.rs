//! Single door for the Renet client.
//!
//! Inbound: drain every channel → [`IncomingPacket`] messages.
//! Outbound: gameplay writes [`OutgoingPacket`] → flushed to the socket.
//!
//! Nothing outside this module (and transport setup in `main`) should
//! touch `RenetClient`. `receive_message` is a consume, not a broadcast:
//! when player.rs and streaming.rs both drained Unreliable, one of them
//! silently ate the other's packets (`YourPosition` vs `PlayerMoved`).

use std::net::{SocketAddr, UdpSocket};
use std::time::SystemTime;

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_log::{debug, warn};
use bevy_renet::netcode::NetcodeClientTransport;
use bevy_renet::renet::DefaultChannel;
use bevy_renet::{RenetClient, netcode::ClientAuthentication};
use exsolis_common::{ClientMessage, SERVER_ADDR, ServerMessage};

use crate::ui::LOOPBACK_UI_PREFIX;

/// All inbound packets for this frame, after a single deserialize.
/// Many systems may `MessageReader` this; each sees every packet.
#[derive(Message)]
pub struct IncomingPacket(pub ServerMessage);

/// Gameplay's request to send a packet. Flushed once, at the end of Update.
#[derive(Message)]
pub struct OutgoingPacket {
    pub msg: ClientMessage,
    pub channel: u8,
}

impl OutgoingPacket {
    pub fn reliable(msg: ClientMessage) -> Self {
        Self {
            msg,
            channel: DefaultChannel::ReliableOrdered.into(),
        }
    }

    pub fn unreliable(msg: ClientMessage) -> Self {
        Self {
            msg,
            channel: DefaultChannel::Unreliable.into(),
        }
    }
}

/// Latest connection flag, updated in [`NetSet::Receive`] before gameplay.
/// Prefer this over reaching into `RenetClient`.
#[derive(Resource, Default, Clone, Copy, PartialEq, Eq)]
pub struct NetConnected(bool);

impl NetConnected {
    #[inline]
    pub fn get(self) -> bool {
        self.0
    }
}

#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum NetSet {
    Receive,
    Send,
}

/// Gameplay that reads [`IncomingPacket`] or writes [`OutgoingPacket`]
/// belongs here so it runs after the drain and before the flush.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct GameplaySet;

pub struct NetPlugin;

impl Plugin for NetPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<NetConnected>()
            .add_message::<IncomingPacket>()
            .add_message::<OutgoingPacket>()
            .configure_sets(Update, (NetSet::Receive, GameplaySet, NetSet::Send).chain())
            .add_systems(
                Update,
                (sync_connection_state, drain_incoming)
                    .chain()
                    .in_set(NetSet::Receive),
            )
            .add_systems(Update, flush_outgoing.in_set(NetSet::Send));
    }
}

fn sync_connection_state(client: Res<RenetClient>, mut connected: ResMut<NetConnected>) {
    connected.0 = client.is_connected();
}

const INCOMING_CHANNELS: [u8; 3] = [0, 1, 2];

fn drain_incoming(mut client: ResMut<RenetClient>, mut incoming: MessageWriter<IncomingPacket>) {
    if !client.is_connected() {
        return;
    }
    for channel in INCOMING_CHANNELS {
        while let Some(bytes) = client.receive_message(channel) {
            let deser_started = std::time::Instant::now();
            match bincode::deserialize::<ServerMessage>(&bytes) {
                Ok(msg) => {
                    let deser_ms = deser_started.elapsed().as_secs_f64() * 1000.0;
                    if let ServerMessage::UiMount { id, xml, .. } = &msg {
                        bevy_log::debug!(
                            target: "inventory.trace",
                            screen = %id,
                            xml_bytes = xml.len(),
                            packet_bytes = bytes.len(),
                            deser_ms,
                            at_ms = exsolis_common::epoch_ms(),
                            "client received UiMount packet"
                        );
                    }
                    // Never Debug-format UiMount/UiPatch/ChunkData in full: the
                    // inventory mount state is 2000+ items, and formatting it
                    // on the receive path costs more than the mount itself
                    // when debug logging is on.
                    match &msg {
                        ServerMessage::UiMount { .. }
                        | ServerMessage::UiPatch { .. }
                        | ServerMessage::ChunkData { .. } => {}
                        _ => debug!("incoming packet {:?}", msg),
                    }
                    if is_spoofed_loopback(&msg) {
                        warn!("server tried to use reserved clientui: id, dropping");
                        continue;
                    }
                    incoming.write(IncomingPacket(msg));
                }
                Err(e) => {
                    warn!(
                        "bad packet from server, dropping: {e} ({} bytes)",
                        bytes.len()
                    );
                }
            }
        }
    }
}

fn flush_outgoing(mut client: ResMut<RenetClient>, mut outgoing: MessageReader<OutgoingPacket>) {
    let connected = client.is_connected();
    for packet in outgoing.read() {
        if !connected {
            // Still consume so a reconnect doesn't flush stale break/move packets.
            continue;
        }
        if let ClientMessage::KeybindAction { id, state } = &packet.msg {
            bevy_log::debug!(
                target: "inventory.trace",
                bind = %id,
                state = ?state,
                at_ms = exsolis_common::epoch_ms(),
                "client flushing keybind packet"
            );
        } else {
            debug!("outgoing packet {:?}", packet.msg);
        }
        match bincode::serialize(&packet.msg) {
            Ok(bytes) => client.send_message(packet.channel, bytes),
            Err(e) => warn!("failed to serialize client packet: {e}"),
        }
    }
}

pub fn default_server_addr() -> SocketAddr {
    std::env::var("EXSOLIS_SERVER_ADDR")
        .unwrap_or_else(|_| SERVER_ADDR.to_string())
        .parse()
        .expect("bad EXSOLIS_SERVER_ADDR")
}

/// Fresh client + transport. Replaces any previous connection.
pub fn start_connection(commands: &mut Commands, server_addr: SocketAddr) -> Result<(), String> {
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    let auth = ClientAuthentication::Unsecure {
        client_id: rand::random::<u64>(),
        protocol_id: 1,
        server_addr,
        user_data: None,
    };
    let transport = NetcodeClientTransport::new(now, auth, socket).map_err(|e| e.to_string())?;
    commands.insert_resource(RenetClient::new(crate::connection_config()));
    commands.insert_resource(transport);
    Ok(())
}

pub fn is_loopback_id(id: &str) -> bool {
    id.starts_with(LOOPBACK_UI_PREFIX)
}

fn is_spoofed_loopback(msg: &ServerMessage) -> bool {
    matches!(
        msg,
        ServerMessage::UiMount { id, .. }
            | ServerMessage::UiPatch { id, .. }
            | ServerMessage::UiHide { id }
            | ServerMessage::UiShow { id, .. }
            if is_loopback_id(id)
    )
}
