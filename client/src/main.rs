#![allow(
    dead_code,
    unsafe_op_in_unsafe_fn,
    unused_variables,
    clippy::too_many_arguments,
    clippy::unnecessary_wraps,
    unused_imports
)]

use std::{
    net::{SocketAddr, UdpSocket},
    time::{Duration, SystemTime},
};

use bevy_a11y::AccessibilityPlugin;
use bevy_app::prelude::*;
use bevy_asset::AssetPlugin;
use bevy_ecs::prelude::*;
use bevy_image::ImagePlugin;
use bevy_internal::DefaultPlugins;
use bevy_log::{LogPlugin, prelude::*};
use bevy_picking::events::{Click, Pointer};
use bevy_renet::{
    RenetClient, RenetClientPlugin, client_connected,
    netcode::{
        ClientAuthentication, NetcodeClientPlugin, NetcodeClientTransport, NetcodeErrorEvent,
    },
    renet::{ChannelConfig, ConnectionConfig, DefaultChannel, SendType},
};

use bevy_window::{Window, WindowPlugin, WindowResolution};
use exsolis_common::{PROTOCOL_ID, SERVER_ADDR};

mod anim;
mod assets;
mod block_textures;
mod blocks;
mod chunk;
mod chunk_registry;
mod entities;
mod gltf;
mod gltf_utils;
mod interaction;
mod keybinds;
mod loader;
mod mesh;
mod net;
mod player;
mod render;
mod streaming;
mod texture;
mod ui;
mod vulkan_prelude;

use player::PlayerPlugin;
use render::*;
use streaming::StreamingPlugin;
use vulkan_prelude::*;

use crate::net::NetPlugin;

pub fn connection_config() -> ConnectionConfig {
    let mut config = ConnectionConfig::default();

    for channel in config
        .server_channels_config
        .iter_mut()
        .chain(config.client_channels_config.iter_mut())
    {
        // channel_id 2 == DefaultChannel::ReliableOrdered
        if channel.channel_id == DefaultChannel::ReliableOrdered as u8 {
            channel.max_memory_usage_bytes = 64 * 1024 * 1024;
        }
    }

    config
}

use tracing_subscriber::prelude::*;

/// File log sink (in addition to stdout): previous `exsolis.log` is renamed
/// aside at startup (`<path>.<epoch-secs>`, suffixed on collision) — plain
/// rename, no compression/archiving. `EXSOLIS_LOG_FILE` overrides the path;
/// `off` disables file logging.
fn log_file_layer(_app: &mut App) -> Option<bevy_log::BoxedLayer> {
    #[cfg(feature = "tracy")]
    {
        return None;
    }
    #[cfg(not(feature = "tracy"))]
    {
        let path = match std::env::var("EXSOLIS_LOG_FILE") {
            Ok(v) if v == "off" => return None,
            Ok(v) => std::path::PathBuf::from(v),
            Err(_) => std::path::PathBuf::from("exsolis.log"),
        };
        rotate_log_file(&path);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .inspect_err(|e| eprintln!("warning: cannot open log file {}: {e}", path.display()))
            .ok()?;
        let writer = LogFileWriter(std::sync::Arc::new(std::sync::Mutex::new(file)));
        Some(Box::new(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(false),
        ))
    }
}

fn rotate_log_file(path: &std::path::Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() == 0 {
        return;
    }
    let secs = exsolis_common::epoch_ms() / 1000;
    let mut candidate = std::path::PathBuf::from(format!("{}.{secs}", path.display()));
    let mut n = 1;
    while candidate.exists() {
        candidate = std::path::PathBuf::from(format!("{}.{secs}.{n}", path.display()));
        n += 1;
    }
    match std::fs::rename(path, &candidate) {
        Ok(()) => eprintln!("rotated previous log to {}", candidate.display()),
        Err(e) => eprintln!("warning: cannot rotate log file {}: {e}", path.display()),
    }
}

#[derive(Clone)]
struct LogFileWriter(std::sync::Arc<std::sync::Mutex<std::fs::File>>);

struct LogFileGuard<'a>(std::sync::MutexGuard<'a, std::fs::File>);

impl std::io::Write for LogFileGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogFileWriter {
    type Writer = LogFileGuard<'a>;
    fn make_writer(&'a self) -> Self::Writer {
        LogFileGuard(self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn main() {
    #[cfg(feature = "tracy")]
    {
        let subscriber = tracing_subscriber::registry().with(tracing_tracy::TracyLayer::default());
        tracing::subscriber::set_global_default(subscriber).expect("tracing subscriber");
    }

    App::new()
        .add_plugins((
            // AccessibilityPlugin,
            // LogPlugin::default(),
            // AssetPlugin::default(),
            // ImagePlugin::default(),
            // bevy_ui::UiPlugin,
            DefaultPlugins
                .set(WindowPlugin {
                    primary_window: Some(Window {
                        present_mode: bevy_window::PresentMode::Mailbox,
                        title: "Exsolis".to_string(),
                        resolution: WindowResolution::new(1920, 1080)
                            .with_scale_factor_override(1.0),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .set(LogPlugin {
                    custom_layer: log_file_layer,
                    filter: "wgpu=error,naga=warn,cranelift_jit=warn,cranelift_codegen=warn".into(),
                    ..Default::default()
                }),
        ))
        // .add_plugins(bevy_winit::WinitPlugin::default())
        .add_plugins((RenetClientPlugin, NetcodeClientPlugin))
        .insert_resource(RenetClient::new(connection_config()))
        .add_observer(log_netcode_error)
        .add_plugins(NetPlugin)
        .add_plugins(crate::blocks::BlocksPlugin)
        .add_plugins(crate::loader::McAssetsPlugin)
        .add_plugins(assets::AssetClientPlugin)
        .add_plugins(ui::UiPlugin)
        .add_plugins(StreamingPlugin)
        .add_plugins(crate::entities::EntityClientPlugin)
        .add_plugins(crate::interaction::InteractionPlugin)
        .add_plugins((RendererPlugin, PlayerPlugin))
        .add_plugins(keybinds::KeybindPlugin)
        .add_systems(
            Update,
            setup_vulkan.run_if(not(resource_exists::<VulkanContext>)),
        )
        .run();
}

fn log_netcode_error(error: On<NetcodeErrorEvent>) {
    warn!("netcode error: {}", *error);
}
