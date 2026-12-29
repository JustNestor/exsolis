//! Asset catalog and on-demand HTTP(S) pak delivery.
//!
//! Renet carries only control messages. Asset bytes are sent by this Axum
//! service as fastpak archives, and the listener is stopped after 30 idle
//! seconds with no connected Renet clients.

use rustc_hash::FxHashMap as HashMap;
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Router,
    body::Body,
    extract::{Path as AxumPath, State},
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_log::{error, info, warn};
use bevy_renet::RenetServer;
use exsolis_common::{AssetHash, ClientMessage, PlayerId, ServerMessage};
use fastpack::{Intent, Pak, PakBuilder};
use tokio::sync::oneshot;

use crate::{
    PlayerMap,
    message_intercept::IMessageWriter,
    net::{self, IncomingPacket, OutgoingPacket},
};

const IDLE_SHUTDOWN: Duration = Duration::from_secs(30);

fn delta_cache_key(requested: &[AssetHash]) -> String {
    let mut sorted = requested.to_vec();
    sorted.sort_by(|a, b| a.path.cmp(&b.path).then(a.checksum.cmp(&b.checksum)));
    sorted
        .iter()
        .map(|item| format!("{}:{:016x}", item.path, item.checksum))
        .collect::<Vec<_>>()
        .join("|")
}

#[derive(Resource)]
pub struct AssetCatalog {
    assets: HashMap<String, AssetHash>,
    files: HashMap<String, PathBuf>,
    disk_state: HashMap<String, (u64, Option<SystemTime>)>,
    last_scan: Instant,
    delta_cache: RwLock<HashMap<String, (Instant, Vec<u8>, Vec<AssetHash>)>>,
}

impl AssetCatalog {
    fn new() -> Self {
        let assets_root = asset_root();
        let mods_root = mods_directory();
        let (assets, files, disk_state) =
            scan_catalog(&assets_root, &mods_root).unwrap_or_else(|e| {
                warn!("could not build asset catalog: {e}");
                (HashMap::default(), HashMap::default(), HashMap::default())
            });
        Self {
            assets,
            files,
            disk_state,
            last_scan: Instant::now(),
            delta_cache: RwLock::new(HashMap::default()),
        }
    }

    pub fn manifest(&self) -> Vec<AssetHash> {
        let mut assets: Vec<_> = self.assets.values().cloned().collect();
        assets.sort_by(|a, b| a.path.cmp(&b.path));
        assets
    }

    fn make_delta(&self, requested: &[AssetHash]) -> Result<(Vec<u8>, Vec<AssetHash>), String> {
        let mut requested_sorted = requested.to_vec();
        requested_sorted.sort_by(|a, b| a.path.cmp(&b.path).then(a.checksum.cmp(&b.checksum)));
        let key = delta_cache_key(&requested_sorted);

        if let Ok(cache) = self.delta_cache.read()
            && let Some((created, bytes, included)) = cache.get(&key)
            && created.elapsed() < Duration::from_secs(600)
            && included.len() == requested_sorted.len()
            && included
                .iter()
                .zip(&requested_sorted)
                .all(|(actual, requested)| {
                    actual.path == requested.path && actual.checksum == requested.checksum
                })
        {
            return Ok((bytes.clone(), included.clone()));
        }

        let mut builder = PakBuilder::new();
        builder.intent(Intent::Fast);
        let mut included = Vec::new();
        for item in &requested_sorted {
            let Some(actual) = self.assets.get(&item.path) else {
                return Err(format!("asset is absent from catalog: {}", item.path));
            };
            if actual.checksum != item.checksum {
                return Err(format!("asset checksum changed: {}", item.path));
            }
            let Some(path) = self.files.get(&item.path) else {
                return Err(format!("asset file is absent from catalog: {}", item.path));
            };
            builder
                .add_file(&item.path, path)
                .map_err(|e| e.to_string())?;
            included.push(actual.clone());
        }
        let output = temp_pak_path("delta");
        builder.build(&output).map_err(|e| e.to_string())?;
        let bytes = fs::read(&output).map_err(|e| e.to_string());
        let _ = fs::remove_file(output);
        match bytes {
            Ok(bytes) => {
                if let Ok(mut cache) = self.delta_cache.write() {
                    cache.retain(|_, (created, _, _)| created.elapsed() < Duration::from_secs(600));
                    cache.insert(key, (Instant::now(), bytes.clone(), included.clone()));
                }
                Ok((bytes, included))
            }
            Err(error) => Err(error),
        }
    }

    fn refresh_if_changed(&mut self) -> Option<(Vec<AssetHash>, Vec<String>)> {
        if self.last_scan.elapsed() < Duration::from_millis(750) {
            return None;
        }
        self.last_scan = Instant::now();
        let assets_root = asset_root();
        let mods_root = mods_directory();
        let current_state = disk_snapshot(&assets_root, &mods_root).unwrap_or_default();
        if current_state == self.disk_state {
            return None;
        }
        match scan_catalog(&assets_root, &mods_root) {
            Ok((assets, files, state)) => {
                self.disk_state = state;
                let changed: Vec<_> = assets
                    .iter()
                    .filter_map(|(path, hash)| {
                        (self.assets.get(path).map(|old| old.checksum) != Some(hash.checksum))
                            .then_some(hash.clone())
                    })
                    .collect();
                let removed = self
                    .assets
                    .keys()
                    .filter(|path| !assets.contains_key(*path))
                    .cloned()
                    .collect();
                self.assets = assets;
                self.files = files;
                if let Ok(mut cache) = self.delta_cache.write() {
                    cache.clear();
                }
                Some((changed, removed))
            }
            Err(e) => {
                warn!("asset catalog refresh failed: {e}");
                None
            }
        }
    }
}

#[derive(Clone, Default)]
struct HttpState(Arc<RwLock<HashMap<String, (Instant, bytes::Bytes)>>>);

async fn download(
    State(state): State<HttpState>,
    AxumPath(ticket): AxumPath<String>,
) -> Result<Response, StatusCode> {
    let bytes = {
        let mut downloads = state
            .0
            .write()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        downloads.retain(|_, (created, _)| created.elapsed() < Duration::from_secs(600));
        downloads
            .get(&ticket)
            .map(|(_, bytes)| bytes.clone())
            .ok_or(StatusCode::NOT_FOUND)?
    };
    let len = bytes.len();
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.exsolis.fastpak")
        .header(header::CONTENT_LENGTH, len)
        .header(header::CACHE_CONTROL, "public, max-age=600, immutable")
        .header(header::ETAG, format!("\"{ticket}\""))
        .body(Body::from(bytes))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(response)
}

struct RunningHttp {
    shutdown: oneshot::Sender<()>,
    thread: JoinHandle<()>,
}

#[derive(Resource)]
pub struct AssetHttpService {
    state: HttpState,
    running: Option<RunningHttp>,
    empty_since: Option<Instant>,
    bind_addr: SocketAddr,
    public_base: String,
}

impl AssetHttpService {
    fn from_env() -> Self {
        let bind_addr = std::env::var("EXSOLIS_ASSET_BIND_ADDR")
            .unwrap_or_else(|_| "0.0.0.0:5001".into())
            .parse()
            .expect("bad EXSOLIS_ASSET_BIND_ADDR");
        let public_base = std::env::var("EXSOLIS_ASSET_BASE_URL").unwrap_or_else(|_| {
            let addr =
                std::env::var("EXSOLIS_PUBLIC_ADDR").unwrap_or_else(|_| "127.0.0.1:5000".into());
            let host = addr
                .rsplit_once(':')
                .map(|(host, _)| host)
                .unwrap_or("127.0.0.1");
            format!("http://{host}:5001")
        });
        Self {
            state: HttpState::default(),
            running: None,
            empty_since: None,
            bind_addr,
            public_base,
        }
    }

    fn ensure_running(&mut self) -> Result<(), String> {
        if self.running.is_some() {
            return Ok(());
        }
        let listener = std::net::TcpListener::bind(self.bind_addr).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let (shutdown, shutdown_rx) = oneshot::channel();
        let state = self.state.clone();
        let thread = thread::Builder::new()
            .name("exsolis-asset-http".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        eprintln!("asset HTTP runtime failed: {e}");
                        return;
                    }
                };
                runtime.block_on(async move {
                    let listener = match tokio::net::TcpListener::from_std(listener) {
                        Ok(listener) => listener,
                        Err(e) => {
                            eprintln!("asset HTTP listener failed: {e}");
                            return;
                        }
                    };
                    let app = Router::new()
                        .route("/assets/{ticket}", get(download))
                        .with_state(state);
                    if let Err(e) = axum::serve(listener, app)
                        .with_graceful_shutdown(async {
                            let _ = shutdown_rx.await;
                        })
                        .await
                    {
                        eprintln!("asset HTTP server stopped: {e}");
                    }
                });
            })
            .map_err(|e| e.to_string())?;
        self.running = Some(RunningHttp { shutdown, thread });
        info!("asset HTTP server listening on {}", self.bind_addr);
        Ok(())
    }

    fn publish(&self, bytes: Vec<u8>) -> Result<String, String> {
        let ticket = format!(
            "{:016x}{:016x}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            rand::random::<u64>()
        );
        self.state
            .0
            .write()
            .map_err(|_| "asset HTTP state poisoned".to_owned())?
            .insert(ticket.clone(), (Instant::now(), bytes::Bytes::from(bytes)));
        Ok(format!(
            "{}/assets/{ticket}",
            self.public_base.trim_end_matches('/')
        ))
    }

    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = running.shutdown.send(());
            let _ = running.thread.join();
        }
        if let Ok(mut downloads) = self.state.0.write() {
            downloads.clear();
        }
        self.empty_since = None;
    }
}

#[derive(Resource, Default)]
pub struct PendingAssetJoins(pub std::collections::HashSet<PlayerId>);

pub struct AssetServerPlugin;

impl Plugin for AssetServerPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(AssetCatalog::new())
            .insert_resource(AssetHttpService::from_env())
            .init_resource::<PendingAssetJoins>()
            .add_systems(
                Update,
                (
                    handle_asset_packets,
                    refresh_and_push_updates,
                    maintain_http,
                )
                    .chain()
                    .in_set(net::GameplaySet),
            );
    }
}

pub fn handle_connected(
    client_id: PlayerId,
    catalog: &AssetCatalog,
    http: &mut AssetHttpService,
    pending: &mut PendingAssetJoins,
    outgoing: &mut MessageWriter<OutgoingPacket>,
) {
    pending.0.insert(client_id);
    if let Err(e) = http.ensure_running() {
        error!("could not start asset HTTP server: {e}");
    }
    outgoing.write(OutgoingPacket::to(
        client_id,
        ServerMessage::AssetManifest {
            assets: catalog.manifest(),
            base_url: http.public_base.clone(),
        },
    ));
}

pub fn handle_disconnected(client_id: PlayerId, pending: &mut PendingAssetJoins) {
    pending.0.remove(&client_id);
}

/// Push named assets to one connected client as a pak delta. Paths are
/// resolved through the server catalog, so caller-provided strings never
/// become filesystem paths.
#[allow(dead_code)]
pub fn push_assets(
    player_id: PlayerId,
    paths: &[String],
    catalog: &AssetCatalog,
    http: &mut AssetHttpService,
    outgoing: &mut MessageWriter<OutgoingPacket>,
) -> Result<(), String> {
    let selected: Vec<_> = paths
        .iter()
        .filter_map(|path| catalog.assets.get(path).cloned())
        .collect();
    let (bytes, selected) = catalog.make_delta(&selected)?;
    http.ensure_running()?;
    let url = http.publish(bytes)?;
    outgoing.write(OutgoingPacket::to(
        player_id,
        ServerMessage::AssetUpdate {
            url,
            assets: selected,
        },
    ));
    Ok(())
}

/// Instruct a client to make assets resident using its registered handlers.
#[allow(dead_code)]
pub fn request_load(
    outgoing: &mut MessageWriter<OutgoingPacket>,
    player_id: PlayerId,
    paths: Vec<String>,
) {
    outgoing.write(OutgoingPacket::to(
        player_id,
        ServerMessage::AssetLoad { paths },
    ));
}

pub(crate) fn handle_asset_packets(
    mut incoming: MessageReader<IncomingPacket>,
    catalog: Res<AssetCatalog>,
    mut http: ResMut<AssetHttpService>,
    mut pending: ResMut<PendingAssetJoins>,
    mut outgoing: MessageWriter<OutgoingPacket>,
    mut player_map: ResMut<PlayerMap>,
    mut joining: ResMut<crate::events::JoiningPlayers>,
    mut spawns: IMessageWriter<crate::entities::SpawnEntityRequest>,
    mut joined: IMessageWriter<crate::events::PlayerJoined>,
    blocks: Res<crate::blocks::ServerBlocks>,
    positions: Query<(&crate::chunks::PlayerPosition, &crate::movement::PlayerLook)>,
) {
    for packet in incoming.read() {
        match &packet.msg {
            ClientMessage::AssetRequest { assets } if pending.0.contains(&packet.player_id) => {
                match http
                    .ensure_running()
                    .and_then(|_| catalog.make_delta(assets))
                    .and_then(|(bytes, included)| http.publish(bytes).map(|url| (url, included)))
                {
                    Ok((url, included)) => {
                        outgoing.write(OutgoingPacket::to(
                            packet.player_id,
                            ServerMessage::AssetDownload {
                                url,
                                assets: included,
                            },
                        ));
                    }
                    Err(e) => {
                        warn!("could not build asset delta for {}: {e}", packet.player_id);
                        outgoing.write(OutgoingPacket::to(
                            packet.player_id,
                            ServerMessage::AssetDownloadFailed { reason: e },
                        ));
                    }
                }
            }
            ClientMessage::AssetSyncComplete if pending.0.remove(&packet.player_id) => {
                crate::events::spawn_joined_player(
                    packet.player_id,
                    &mut player_map,
                    &mut joining,
                    &positions,
                    &mut outgoing,
                    &mut spawns,
                    &mut joined,
                    &blocks,
                );
            }
            ClientMessage::AssetLoadComplete { .. } => {}
            _ => {}
        }
    }
}

fn refresh_and_push_updates(
    mut catalog: ResMut<AssetCatalog>,
    mut http: ResMut<AssetHttpService>,
    player_map: Res<PlayerMap>,
    mut outgoing: MessageWriter<OutgoingPacket>,
) {
    let Some((changed, removed)) = catalog.refresh_if_changed() else {
        return;
    };
    if player_map.playerid_to_entity.is_empty() {
        return;
    }
    if changed.is_empty() && removed.is_empty() {
        return;
    }
    if !changed.is_empty() {
        let (bytes, changed) = match catalog.make_delta(&changed) {
            Ok(delta) => delta,
            Err(e) => {
                warn!("could not build hot-reload pak: {e}");
                return;
            }
        };
        if let Err(e) = http.ensure_running() {
            warn!("could not start asset HTTP server: {e}");
            return;
        }
        let url = match http.publish(bytes) {
            Ok(url) => url,
            Err(e) => {
                warn!("could not publish hot-reload pak: {e}");
                return;
            }
        };
        for player in player_map.playerid_to_entity.keys() {
            outgoing.write(OutgoingPacket::to(
                *player,
                ServerMessage::AssetUpdate {
                    url: url.clone(),
                    assets: changed.clone(),
                },
            ));
        }
    }
    if !removed.is_empty() {
        for player in player_map.playerid_to_entity.keys() {
            outgoing.write(OutgoingPacket::to(
                *player,
                ServerMessage::AssetRemove {
                    paths: removed.clone(),
                },
            ));
        }
    }
}

fn maintain_http(mut http: ResMut<AssetHttpService>, server: Res<RenetServer>) {
    if !server.clients_id().is_empty() {
        http.empty_since = None;
    } else if http.running.is_some() {
        let since = http.empty_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= IDLE_SHUTDOWN {
            http.stop();
        }
    }
}

fn asset_root() -> PathBuf {
    if let Some(path) = std::env::var_os("EXSOLIS_ASSET_DIR") {
        return PathBuf::from(path);
    }
    let cwd = PathBuf::from("assets");
    if cwd.is_dir() {
        return cwd;
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets")
}

/// Directory containing server-side mod folders. Each mod may have Lua
/// sources anywhere below its folder and client assets under `assets/`.
pub(crate) fn mods_directory() -> PathBuf {
    if let Some(path) = std::env::var_os("EXSOLIS_MODS_DIR") {
        return PathBuf::from(path);
    }
    let cwd = PathBuf::from("mods");
    if cwd.is_dir() {
        return cwd;
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../mods")
}

fn scan_catalog(
    assets_root: &Path,
    mods_root: &Path,
) -> Result<
    (
        HashMap<String, AssetHash>,
        HashMap<String, PathBuf>,
        HashMap<String, (u64, Option<SystemTime>)>,
    ),
    String,
> {
    let files = discover_client_assets(assets_root, mods_root)?;
    let state = snapshot_files(&files).map_err(|e| e.to_string())?;
    let mut builder = PakBuilder::new();
    builder.intent(Intent::Fast);
    // Auto-convert `.gltf` sources to self-contained `.glb` next to the
    // source, then ship only allowlisted extensions. Raw `.gltf`/`.bin`
    // sources stay out of the pak (but remain mtime-tracked for hot-reload).
    // A committed `.glb` next to a `.gltf` wins over conversion.
    let mut shippable: HashMap<String, PathBuf> = HashMap::default();
    for (logical_path, disk_path) in &files {
        if logical_path.ends_with(".gltf") {
            continue;
        }
        if !is_client_asset_path(disk_path) {
            continue;
        }
        if logical_path.ends_with(".glb")
            && let Ok(size) = disk_path.metadata().map(|m| m.len())
            && size > exsolis_common::GLB_MAX_BYTES as u64
        {
            warn!(
                "skipping oversized model {logical_path} (size {size} > {} bytes)",
                exsolis_common::GLB_MAX_BYTES
            );
            continue;
        }
        shippable.insert(logical_path.clone(), disk_path.clone());
    }
    for (logical_path, disk_path) in &files {
        if !logical_path.ends_with(".gltf") {
            continue;
        }
        let glb_logical = format!("{}.glb", logical_path.trim_end_matches(".gltf"));
        if shippable.contains_key(&glb_logical) {
            warn!("skipping gltf conversion for {logical_path}: {glb_logical} already present");
            continue;
        }
        match crate::gltf_pack::ensure_converted_glb(disk_path) {
            Ok(glb_disk) => {
                shippable.insert(glb_logical, glb_disk);
            }
            Err(e) => warn!("gltf conversion failed for {logical_path}: {e}"),
        }
    }
    // Committed `.glb` sources skip the converter above, so normalize their
    // texture encodings here instead: the client loader only understands
    // PNG and JPEG, and a WebP texture would make the whole model fail to
    // load. The normalized copy is a build artifact, so it goes under
    // `.exsolis/cache` rather than next to the source — writing it beside
    // the source would make the catalog pick it up on the next scan and ship
    // a second, redundant copy of the model to every client.
    let mut normalized: HashMap<String, PathBuf> = HashMap::default();
    // Scratch space for generated artifacts. Kept out of the asset tree so
    // the catalog never sees them.
    let cache_dir = std::path::PathBuf::from(".exsolis/cache/gltf-pack");
    for (logical_path, disk_path) in &shippable {
        if !logical_path.ends_with(".glb") {
            continue;
        }
        let Ok(bytes) = std::fs::read(disk_path) else {
            continue;
        };
        match crate::gltf_pack::normalize_glb_textures(&bytes) {
            Ok(normalized_bytes) if normalized_bytes != bytes => {
                let target = cache_dir.join(format!(
                    "{}.normalized.glb",
                    logical_path.replace(['/', '\\'], "_")
                ));
                // The catalog is rebuilt whenever any asset changes, and
                // decoding + re-encoding a 2 MB texture every time is pure
                // waste. Reuse the artifact if it is newer than the source.
                let fresh = std::fs::metadata(&target)
                    .ok()
                    .zip(std::fs::metadata(disk_path).ok())
                    .map(|(t, s)| match (t.modified(), s.modified()) {
                        (Ok(t), Ok(s)) => t >= s,
                        _ => false,
                    })
                    .unwrap_or(false);
                if fresh {
                    normalized.insert(logical_path.clone(), target);
                    continue;
                }
                if let Err(e) = std::fs::create_dir_all(&cache_dir)
                    .and_then(|()| std::fs::write(&target, &normalized_bytes))
                {
                    warn!("texture normalization failed for {logical_path}: {e}");
                    continue;
                }
                info!(
                    "normalized {logical_path}: {} -> {} bytes (PNG textures)",
                    bytes.len(),
                    normalized_bytes.len()
                );
                normalized.insert(logical_path.clone(), target);
            }
            Ok(_) => {}
            Err(e) => warn!("texture normalization failed for {logical_path}: {e}"),
        }
    }
    shippable.extend(normalized);
    for (logical_path, disk_path) in &shippable {
        builder
            .add_file(logical_path, disk_path)
            .map_err(|e| format!("could not add asset '{logical_path}': {e}"))?;
    }
    let pak_path = temp_pak_path("catalog");
    builder.build(&pak_path).map_err(|e| e.to_string())?;
    let pak = Pak::open(&pak_path).map_err(|e| e.to_string())?;
    let assets = pak
        .iter()
        .map(|entry| {
            (
                entry.path.to_owned(),
                AssetHash {
                    path: entry.path.to_owned(),
                    checksum: entry.checksum,
                },
            )
        })
        .collect();
    drop(pak);
    let _ = fs::remove_file(pak_path);
    // Return the shippable map (not raw discovery): converted `.glb`s live
    // here so `make_delta` can serve them from disk; raw `.gltf`/`.bin`
    // sources stay mtime-tracked via `state` but are never served.
    let mut served = files;
    served.extend(shippable);
    Ok((assets, served, state))
}

fn discover_client_assets(
    assets_root: &Path,
    mods_root: &Path,
) -> Result<HashMap<String, PathBuf>, String> {
    fn walk_assets(
        dir: &Path,
        root: &Path,
        logical_prefix: &str,
        filter_extensions: bool,
        out: &mut HashMap<String, PathBuf>,
    ) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let ty = entry.file_type()?;
            if ty.is_dir() {
                walk_assets(&path, root, logical_prefix, filter_extensions, out)?;
            } else if ty.is_file() {
                if filter_extensions && !is_client_asset_path(&path) {
                    continue;
                }
                // Oversized models never enter the manifest: one bad asset
                // must not stall joins or exhaust client GPU buffers.
                if path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("glb"))
                {
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    if size > exsolis_common::GLB_MAX_BYTES as u64 {
                        warn!(
                            "skipping oversized model {} ({size} > {} bytes)",
                            path.display(),
                            exsolis_common::GLB_MAX_BYTES
                        );
                        continue;
                    }
                }
                let relative = path.strip_prefix(root).unwrap_or(&path);
                let relative = relative.to_string_lossy().replace('\\', "/");
                let logical = if logical_prefix.is_empty() {
                    relative
                } else {
                    format!("{logical_prefix}/{relative}")
                };
                out.insert(logical, path);
            }
        }
        Ok(())
    }

    fn walk_mod_directories(
        dir: &Path,
        mods_root: &Path,
        out: &mut HashMap<String, PathBuf>,
    ) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if name == "assets" {
                let Some(mod_dir) = path.parent() else {
                    continue;
                };
                let relative_mod = mod_dir.strip_prefix(mods_root).unwrap_or(mod_dir);
                if relative_mod.as_os_str().is_empty() {
                    continue;
                }
                let mod_name = relative_mod.to_string_lossy().replace('\\', "/");
                let prefix = format!("mods/{mod_name}");
                walk_assets(&path, &path, &prefix, true, out)?;
            } else {
                walk_mod_directories(&path, mods_root, out)?;
            }
        }
        Ok(())
    }

    let mut files = HashMap::default();
    if assets_root.is_dir() {
        walk_assets(assets_root, assets_root, "", false, &mut files)
            .map_err(|e| format!("{}: {e}", assets_root.display()))?;
    }

    if mods_root.is_dir() {
        walk_mod_directories(mods_root, mods_root, &mut files)
            .map_err(|e| format!("{}: {e}", mods_root.display()))?;
    }
    Ok(files)
}

fn is_client_asset_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "fxm" | "wgsl" | "png" | "xml" | "json" | "glb"
            )
        })
}

fn snapshot_files(
    files: &HashMap<String, PathBuf>,
) -> std::io::Result<HashMap<String, (u64, Option<SystemTime>)>> {
    let mut out = HashMap::with_capacity_and_hasher(files.len(), Default::default());
    for (logical_path, path) in files {
        let metadata = fs::metadata(path)?;
        out.insert(
            logical_path.clone(),
            (metadata.len(), metadata.modified().ok()),
        );
    }
    Ok(out)
}

fn disk_snapshot(
    assets_root: &Path,
    mods_root: &Path,
) -> std::io::Result<HashMap<String, (u64, Option<SystemTime>)>> {
    let files = discover_client_assets(assets_root, mods_root).map_err(std::io::Error::other)?;
    snapshot_files(&files)
}

fn temp_pak_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "exsolis-{label}-{}-{}.pak",
        std::process::id(),
        rand::random::<u64>()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_cache_key_is_order_independent() {
        let a = AssetHash {
            path: "a.png".to_owned(),
            checksum: 1,
        };
        let b = AssetHash {
            path: "b.glb".to_owned(),
            checksum: 2,
        };
        assert_eq!(
            delta_cache_key(&[a.clone(), b.clone()]),
            delta_cache_key(&[b, a])
        );
    }

    #[test]
    fn make_delta_rejects_asset_missing_from_catalog() {
        let catalog = AssetCatalog {
            assets: HashMap::default(),
            files: HashMap::default(),
            disk_state: HashMap::default(),
            last_scan: Instant::now(),
            delta_cache: RwLock::new(HashMap::default()),
        };
        let requested = AssetHash {
            path: "missing.png".to_owned(),
            checksum: 123,
        };
        assert!(
            catalog
                .make_delta(std::slice::from_ref(&requested))
                .is_err()
        );
    }

    #[test]
    fn make_delta_builds_and_caches_requested_assets() {
        let root = std::env::temp_dir().join(format!(
            "exsolis-asset-delta-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("hello.txt");
        fs::write(&file, b"hello").unwrap();
        let checksum = {
            let mut builder = PakBuilder::new();
            builder.intent(Intent::Fast);
            builder.add_file("hello.txt", &file).unwrap();
            let pak = root.join("probe.pak");
            builder.build(&pak).unwrap();
            let pak = Pak::open(&pak).unwrap();
            pak.info(pak.find("hello.txt").unwrap()).unwrap().checksum
        };

        let requested = AssetHash {
            path: "hello.txt".to_owned(),
            checksum,
        };
        let catalog = AssetCatalog {
            assets: [(requested.path.clone(), requested.clone())]
                .into_iter()
                .collect(),
            files: [(requested.path.clone(), file)].into_iter().collect(),
            disk_state: HashMap::default(),
            last_scan: Instant::now(),
            delta_cache: RwLock::new(HashMap::default()),
        };

        let (bytes1, included1) = catalog
            .make_delta(std::slice::from_ref(&requested))
            .unwrap();
        let (bytes2, included2) = catalog
            .make_delta(std::slice::from_ref(&requested))
            .unwrap();
        assert_eq!(included1, vec![requested.clone()]);
        assert_eq!(included2, vec![requested]);
        assert_eq!(bytes1, bytes2);

        let pak_path = root.join("out.pak");
        fs::write(&pak_path, &bytes1).unwrap();
        let pak = Pak::open(&pak_path).unwrap();
        assert_eq!(pak.get("hello.txt").unwrap().as_ref(), b"hello");
        let _ = fs::remove_dir_all(root);
    }
}
