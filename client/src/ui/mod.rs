// Server-driven UI (reactive SDUI).
//
// Server sends `UiMount { id, xml, state }` / `UiPatch { id, patches }` /
// `UiHide { id }`. The client parses the XML template (`parse`), evaluates it
// against state (`runtime`), spawns the entity tree (`spawn`), and applies
// incremental patches with keyed reconciliation. Clicks/drags are reported back
// as `UiAction` / `UiDrag` (`events`).
//
// Requires `crate::net::NetPlugin` to be added (uses `GameplaySet`).
// Input code (mouse look, movement) should check
// [`UiManager::captures_input`] and release the cursor while it is true.
//
// Reserved: action `client:close` closes the screen locally.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_input::{ButtonInput, keyboard::KeyCode, mouse::MouseButton};
use bevy_log::{info, warn};
use bevy_ui::Interaction;
use bevy_window::{CursorGrabMode, CursorOptions, PrimaryWindow};
use exsolis_common::{ClientMessage, ServerMessage, UI_MAX_ID_LEN, UI_MAX_OPEN};

use crate::net::{GameplaySet, IncomingPacket, NetConnected, OutgoingPacket};

pub const LOOPBACK_UI_PREFIX: &str = "clientui:";

pub mod block_preview;
pub mod client_ui;
#[cfg(debug_assertions)]
pub mod dev_reload;
pub mod drag;
pub mod events;
pub mod parse;
pub mod render_bridge;
pub mod spawn;
pub mod style;

pub mod img_assets;
pub mod runtime;

pub use spawn::UiRoot;

const UI_CACHE_MAX: usize = 4;

#[derive(Clone, Debug)]
struct CachedScreen {
    root: Entity,
    runtime: runtime::ScreenRuntime,
    xml: String,
}

/// Tracks which named screens are mounted.
#[derive(Resource, Default)]
pub struct UiManager {
    roots: HashMap<String, Entity>,
    /// Screens whose root has `modal="true"`.
    modal: HashSet<String>,
    /// Scroll offsets remembered per screen, so a re-mounted screen
    /// keeps its scroll instead of jumping to the top.
    scroll_memory: HashMap<String, bevy_math::Vec2>,
    /// Per-screen reactive runtime (template + state + evaluated tree).
    runtimes: HashMap<String, runtime::ScreenRuntime>,
    /// Original template XML for active screens (used for cache validation).
    mounted_xml: HashMap<String, String>,
    /// Hidden but kept-alive screens for fast reopen (LRU, bounded).
    cached: HashMap<String, CachedScreen>,
    cache_order: VecDeque<String>,
}

impl UiManager {
    pub fn is_open(&self, ui_id: &str) -> bool {
        self.roots.contains_key(ui_id)
    }

    /// True while any `modal="true"` screen is mounted. Gameplay input
    /// (camera, block break/place) should back off while this holds.
    pub fn captures_input(&self) -> bool {
        !self.modal.is_empty()
    }

    pub fn has_client_modal(&self) -> bool {
        self.modal
            .iter()
            .any(|id| id.starts_with(LOOPBACK_UI_PREFIX))
    }

    pub fn has_remote_modal(&self) -> bool {
        self.modal
            .iter()
            .any(|id| !id.starts_with(LOOPBACK_UI_PREFIX))
    }

    /// Closes every server-owned modal screen. Returns true if any was closed.
    pub fn close_remote_modals(&mut self, commands: &mut Commands) -> bool {
        let ids: Vec<String> = self
            .modal
            .iter()
            .filter(|id| !id.starts_with(LOOPBACK_UI_PREFIX))
            .cloned()
            .collect();
        let any = !ids.is_empty();
        for id in ids {
            self.hide(commands, &id);
        }
        any
    }

    fn is_cacheable_template(template: &parse::WidgetDef) -> bool {
        template
            .attrs
            .get("cache")
            .is_some_and(|v| v == "true" || v == "lru")
    }

    fn touch_cache_order(&mut self, ui_id: &str) {
        if let Some(pos) = self.cache_order.iter().position(|id| id == ui_id) {
            self.cache_order.remove(pos);
        }
        self.cache_order.push_back(ui_id.to_owned());
    }

    fn remove_cache_entry(&mut self, ui_id: &str) -> Option<CachedScreen> {
        if let Some(pos) = self.cache_order.iter().position(|id| id == ui_id) {
            self.cache_order.remove(pos);
        }
        self.cached.remove(ui_id)
    }

    fn evict_cache_entry(&mut self, commands: &mut Commands, ui_id: &str) {
        if let Some(entry) = self.remove_cache_entry(ui_id) {
            commands.entity(entry.root).despawn();
        }
    }

    fn evict_cache_if_needed(&mut self, commands: &mut Commands) {
        while self.cached.len() > UI_CACHE_MAX {
            let Some(oldest) = self.cache_order.pop_front() else {
                break;
            };
            if let Some(entry) = self.cached.remove(&oldest) {
                info!(target: "ui.perf", screen = %oldest, "ui cache evicted (lru)");
                commands.entity(entry.root).despawn();
            }
        }
    }

    /// Drops all cached hidden screens. Used for disconnect/invalidation.
    pub fn clear_cache(&mut self, commands: &mut Commands) {
        let ids: Vec<String> = self.cache_order.drain(..).collect();
        for id in ids {
            if let Some(entry) = self.cached.remove(&id) {
                commands.entity(entry.root).despawn();
            }
        }
        self.cached.clear();
        self.cache_order.clear();
    }

    fn despawn_active(&mut self, commands: &mut Commands, ui_id: &str) {
        self.modal.remove(ui_id);
        self.runtimes.remove(ui_id);
        self.mounted_xml.remove(ui_id);
        if let Some(root) = self.roots.remove(ui_id) {
            commands.entity(root).despawn();
        }
    }

    /// Legacy compat for local/dev tools.
    pub fn show(&mut self, commands: &mut Commands, ui_id: &str, xml: &str) {
        self.mount(commands, ui_id, xml, exsolis_common::UiValue::object());
    }

    pub fn cached_xml(&self, ui_id: &str) -> Option<&str> {
        self.cached.get(ui_id).map(|c| c.xml.as_str())
    }

    fn take_cached_for_restore(
        &mut self,
        commands: &mut Commands,
        ui_id: &str,
    ) -> Option<CachedScreen> {
        let cached = self.remove_cache_entry(ui_id)?;
        // If an active screen somehow exists, replace it without caching.
        self.despawn_active(commands, ui_id);
        commands
            .entity(cached.root)
            .insert(bevy_camera::visibility::Visibility::Inherited);
        Some(cached)
    }

    fn activate_restored(
        &mut self,
        ui_id: &str,
        xml: &str,
        mut cached: CachedScreen,
        eval_root: parse::WidgetDef,
    ) {
        cached.runtime.eval_root = Some(eval_root);
        cached.runtime.root_entity = Some(cached.root);
        let modal = cached
            .runtime
            .template
            .attrs
            .get("modal")
            .is_some_and(|v| v == "true");
        self.roots.insert(ui_id.to_owned(), cached.root);
        if modal {
            self.modal.insert(ui_id.to_owned());
        }
        self.mounted_xml.insert(ui_id.to_owned(), xml.to_owned());
        self.runtimes.insert(ui_id.to_owned(), cached.runtime);
    }

    /// Mount a reactive SDUI screen (template + initial state).
    pub fn mount(
        &mut self,
        commands: &mut Commands,
        ui_id: &str,
        xml: &str,
        state: exsolis_common::UiValue,
    ) {
        if ui_id.is_empty() || ui_id.len() > UI_MAX_ID_LEN {
            warn!("ui: rejecting mount with bad id length ({})", ui_id.len());
            return;
        }
        if !self.roots.contains_key(ui_id) && self.roots.len() >= UI_MAX_OPEN {
            warn!("ui: too many open screens, ignoring `{ui_id}`");
            return;
        }
        // XML changed or no cache: drop stale cache, then do full mount.
        if self.cached.contains_key(ui_id) && self.cached_xml(ui_id) != Some(xml) {
            self.evict_cache_entry(commands, ui_id);
        }
        // Cache-hit restore is handled by handle_ui_packets (needs query access for reconcile).
        // If a cache remains here with matching XML, drop it and do a safe fresh mount.
        if self.cached.contains_key(ui_id) {
            self.evict_cache_entry(commands, ui_id);
        }
        self.mount_fresh_with_state(commands, ui_id, xml, state, 0);
    }

    fn mount_fresh_with_state(
        &mut self,
        commands: &mut Commands,
        ui_id: &str,
        xml: &str,
        state: exsolis_common::UiValue,
        version: u64,
    ) {
        let total_started = Instant::now();
        let xml_bytes = xml.len();
        let (state_nodes, state_arrays, state_maps) = runtime::ui_value_stats(&state);

        let parse_started = Instant::now();
        let parsed = match parse::parse_ui(xml) {
            Ok(p) => p,
            Err(e) => {
                warn!("ui `{ui_id}`: {e}; keeping previous version");
                return;
            }
        };
        let parse_ms = parse_started.elapsed().as_secs_f64() * 1000.0;

        let mut rt = runtime::ScreenRuntime::new(parsed.root.clone(), state);
        rt.version = version;
        let eval_started = Instant::now();
        let eval_root = match rt.evaluate() {
            Ok(r) => r,
            Err(e) => {
                warn!("ui `{ui_id}` eval failed: {e}; keeping previous version");
                return;
            }
        };
        let eval_ms = eval_started.elapsed().as_secs_f64() * 1000.0;
        let eval_nodes = runtime::count_widget_nodes(&eval_root);

        self.despawn_active(commands, ui_id);
        let eval_parsed = parse::ParsedUi {
            root: eval_root.clone(),
            warnings: Vec::new(),
        };
        let spawn_started = Instant::now();
        let root = spawn::spawn_ui(commands, ui_id, &eval_parsed);
        let spawn_ms = spawn_started.elapsed().as_secs_f64() * 1000.0;
        rt.eval_root = Some(eval_root);
        rt.root_entity = Some(root);
        self.roots.insert(ui_id.to_owned(), root);
        self.mounted_xml.insert(ui_id.to_owned(), xml.to_owned());
        self.runtimes.insert(ui_id.to_owned(), rt);
        if parsed.root.attrs.get("modal").is_some_and(|v| v == "true") {
            self.modal.insert(ui_id.to_owned());
        }
        info!(
            target: "ui.perf",
            screen = %ui_id,
            xml_bytes,
            state_nodes,
            state_arrays,
            state_maps,
            parse_ms,
            eval_ms,
            spawn_ms,
            total_ms = total_started.elapsed().as_secs_f64() * 1000.0,
            eval_nodes,
            cache_hit = false,
            at_ms = exsolis_common::epoch_ms(),
            "ui mounted"
        );
    }

    pub fn hide_remote(&mut self, commands: &mut Commands) {
        let ids: Vec<String> = self
            .roots
            .keys()
            .filter(|id| !id.starts_with(LOOPBACK_UI_PREFIX))
            .cloned()
            .collect();
        for id in &ids {
            // Disconnect/remote hide invalidates cache to avoid stale state leaks.
            self.evict_cache_entry(commands, id);
            self.despawn_active(commands, id);
        }
        let cached_ids: Vec<String> = self
            .cache_order
            .iter()
            .filter(|id| !id.starts_with(LOOPBACK_UI_PREFIX))
            .cloned()
            .collect();
        for id in cached_ids {
            self.evict_cache_entry(commands, &id);
        }
    }

    pub fn hide(&mut self, commands: &mut Commands, ui_id: &str) {
        // Cache-eligible screens are hidden (kept alive) for fast reopen.
        if let Some(root) = self.roots.get(ui_id).copied() {
            let runtime = self.runtimes.get(ui_id);
            let cacheable = runtime.is_some_and(|rt| Self::is_cacheable_template(&rt.template));
            if cacheable {
                if let Some(runtime) = self.runtimes.remove(ui_id) {
                    let xml = self.mounted_xml.remove(ui_id).unwrap_or_default();
                    self.modal.remove(ui_id);
                    self.roots.remove(ui_id);
                    commands
                        .entity(root)
                        .insert(bevy_camera::visibility::Visibility::Hidden);
                    // Drop stale copy if any, then insert as MRU.
                    self.remove_cache_entry(ui_id);
                    self.cached
                        .insert(ui_id.to_owned(), CachedScreen { root, runtime, xml });
                    self.touch_cache_order(ui_id);
                    self.evict_cache_if_needed(commands);
                    info!(target: "ui.perf", screen = %ui_id, "ui hidden (cached)");
                    return;
                }
            }
        }
        self.despawn_active(commands, ui_id);
        // A non-cacheable hide also invalidates any stale cached copy.
        self.evict_cache_entry(commands, ui_id);
    }

    pub fn hide_all(&mut self, commands: &mut Commands) {
        let ids: Vec<String> = self.roots.keys().cloned().collect();
        for id in ids {
            self.despawn_active(commands, &id);
        }
        self.clear_cache(commands);
    }
}

pub fn gameplay_input_allowed(
    ui: Res<UiManager>,
    windows: Query<&CursorOptions, With<PrimaryWindow>>,
    mut prev_ok: Local<bool>,
) -> bool {
    let grabbed = windows
        .single()
        .map(|c| c.grab_mode != CursorGrabMode::None)
        .unwrap_or(false);
    let ok_now = grabbed && !ui.captures_input();
    let allowed = ok_now && *prev_ok;
    *prev_ok = ok_now;
    allowed
}

fn grab(c: &mut CursorOptions) {
    c.grab_mode = CursorGrabMode::Locked;
    c.visible = false;
}

fn release(c: &mut CursorOptions) {
    c.grab_mode = CursorGrabMode::None;
    c.visible = true;
}

/// Owns Esc handling and cursor grab state (replaces `toggle_cursor_grab`).
fn escape_and_cursor(
    keys: Res<ButtonInput<KeyCode>>,
    mouse: Res<ButtonInput<MouseButton>>,
    ui_interactions: Query<&Interaction>,
    mut windows: Query<&mut CursorOptions, With<PrimaryWindow>>,
    mut ui: ResMut<UiManager>,
    mut commands: Commands,
    mut out: MessageWriter<IncomingPacket>,
    mut had_modal: Local<bool>,
    mut net_out: MessageWriter<OutgoingPacket>,
) {
    let Ok(mut cursor) = windows.single_mut() else {
        return;
    };

    if keys.just_pressed(KeyCode::Escape) {
        if ui.has_client_modal() {
            client_ui::mount_main_menu(&mut out);
        } else if ui.has_remote_modal() {
            for id in ui
                .modal
                .iter()
                .filter(|id| !id.starts_with(LOOPBACK_UI_PREFIX))
            {
                net_out.write(OutgoingPacket::reliable(ClientMessage::UiAction {
                    ui_id: id.clone(),
                    element_id: String::new(),
                    action: "ui:closed".to_owned(),
                    data: None,
                }));
            }
            ui.close_remote_modals(&mut commands);
        } else if cursor.grab_mode != CursorGrabMode::None {
            release(&mut cursor);
        } else {
            grab(&mut cursor);
        }
    }

    let modal = ui.captures_input();
    if modal {
        if cursor.grab_mode != CursorGrabMode::None || !cursor.visible {
            release(&mut cursor);
        }
    } else if *had_modal {
        grab(&mut cursor);
    } else if mouse.just_pressed(MouseButton::Left)
        && cursor.grab_mode == CursorGrabMode::None
        && !ui_interactions.iter().any(|i| *i != Interaction::None)
    {
        grab(&mut cursor);
    }
    *had_modal = modal;
}

pub struct UiPlugin;

pub(crate) const CONNECTION_STATUS_ID: &str = "clientui:connection_status";

impl Plugin for UiPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<UiManager>()
            .add_observer(spawn::on_scroll)
            .add_systems(
                Update,
                (
                    handle_ui_packets.in_set(GameplaySet),
                    escape_and_cursor
                        .in_set(GameplaySet)
                        .before(handle_ui_packets),
                    hide_on_disconnect,
                    arrow_key_scroll,
                    remember_scroll.after(restore_scroll),
                    restore_scroll,
                    events::update_hover_styles,
                    spawn::update_virtual_lists,
                    handle_virtual_scroll_range_changes.after(spawn::update_virtual_lists),
                    spawn::sync_virtual_list_windows
                        .after(spawn::update_virtual_lists)
                        .after(handle_virtual_scroll_range_changes),
                    spawn::update_scrollbar_thumbs,
                    spawn::update_cursor_widgets,
                ),
            )
            .add_plugins(render_bridge::UiRenderBridgePlugin)
            .add_plugins(drag::UiDragPlugin)
            .add_message::<events::LocalUiAction>()
            .add_plugins(client_ui::ClientUiPlugin);

        #[cfg(debug_assertions)]
        app.add_plugins(dev_reload::UiDevReloadPlugin);
    }
}

/// Keyboard scrolling for scrollable panels (creative grid): ArrowUp/Down
/// move every visible scroll area. Covers touchpads that never emit a
/// `Pointer<Scroll>` the picker can route, and anyone who prefers keys.
/// Only while a modal screen is open, so arrows never fight gameplay.
fn arrow_key_scroll(
    keys: Res<ButtonInput<KeyCode>>,
    ui: Res<UiManager>,
    mut areas: Query<
        (&bevy_ui::ComputedNode, &mut bevy_ui::ScrollPosition),
        With<spawn::UiScrollArea>,
    >,
) {
    if !ui.captures_input() {
        return;
    }
    let mut dy = 0.0;
    if keys.pressed(KeyCode::ArrowDown) {
        dy += 1.0;
    }
    if keys.pressed(KeyCode::ArrowUp) {
        dy -= 1.0;
    }
    if dy == 0.0 {
        return;
    }
    // ~2 rows per frame while held; matches wheel-step feel.
    let step = 88.0 * dy;
    for (computed, mut position) in &mut areas {
        let visible = computed.size() * computed.inverse_scale_factor;
        let content = computed.content_size() * computed.inverse_scale_factor;
        let range = (content - visible).max(bevy_math::Vec2::ZERO);
        position.y = (position.y + step).clamp(0.0, range.y);
    }
}

/// Remember scroll offsets per screen every frame, so re-mounted screens
/// (inventory re-renders on each click) restore them instead of jumping.
fn remember_scroll(
    mut ui: ResMut<UiManager>,
    roots: Query<(Entity, &spawn::UiRoot)>,
    children: Query<&Children>,
    areas: Query<&bevy_ui::ScrollPosition, With<spawn::UiScrollArea>>,
) {
    for (entity, root) in &roots {
        let mut found = None;
        let mut stack: Vec<Entity> = children.get(entity).map(|c| c.to_vec()).unwrap_or_default();
        while let Some(entity) = stack.pop() {
            if let Ok(pos) = areas.get(entity) {
                found = Some(bevy_math::Vec2::new(pos.x, pos.y));
                break;
            }
            if let Ok(kids) = children.get(entity) {
                for k in kids.iter() {
                    stack.push(k);
                }
            }
        }
        if let Some(offset) = found {
            ui.scroll_memory.insert(root.ui_id.clone(), offset);
        }
    }
}

/// Fresh scroll areas start at 0,0; restore the remembered offset for
/// their screen (if any) on spawn.
fn restore_scroll(
    ui: ResMut<UiManager>,
    mut areas: Query<(&mut bevy_ui::ScrollPosition, &ChildOf), Added<spawn::UiScrollArea>>,
    parents: Query<&ChildOf>,
    roots: Query<&spawn::UiRoot>,
) {
    for (mut pos, parent) in &mut areas {
        let mut entity = parent.0;
        let ui_id = loop {
            if let Ok(root) = roots.get(entity) {
                break Some(root.ui_id.clone());
            }
            let Ok(next) = parents.get(entity) else {
                break None;
            };
            entity = next.0;
        };
        if let Some(id) = ui_id
            && let Some(offset) = ui.scroll_memory.get(&id)
        {
            pos.x = offset.x;
            pos.y = offset.y;
        }
    }
}

fn collect_subtree(
    entity: Entity,
    children_q: &Query<&bevy_ecs::hierarchy::Children>,
    out: &mut HashSet<Entity>,
) {
    if !out.insert(entity) {
        return;
    }
    if let Ok(children) = children_q.get(entity) {
        for child in children.iter() {
            collect_subtree(child, children_q, out);
        }
    }
}

fn collect_entities_by_key(
    root: Entity,
    ui_id: &str,
    elements: &Query<(Entity, &spawn::UiElement)>,
    children_q: &Query<&bevy_ecs::hierarchy::Children>,
    out: &mut HashMap<String, Entity>,
) {
    if let Ok((e, el)) = elements.get(root) {
        if el.ui_id == ui_id {
            out.insert(el.runtime_key.clone(), e);
        }
    }
    if let Ok(children) = children_q.get(root) {
        for child in children.iter() {
            collect_entities_by_key(child, ui_id, elements, children_q, out);
        }
    }
}

fn find_def_by_runtime_key<'a>(
    node: &'a parse::WidgetDef,
    key: &str,
) -> Option<&'a parse::WidgetDef> {
    if node.runtime_key.as_deref() == Some(key) {
        return Some(node);
    }
    for c in &node.children {
        if let Some(found) = find_def_by_runtime_key(c, key) {
            return Some(found);
        }
    }
    None
}

fn parent_template_path(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(p, _)| p)
}

fn can_realize_in_place(
    entity: Entity,
    def: &parse::WidgetDef,
    old_def: &parse::WidgetDef,
    click_actions: &Query<&spawn::UiClickAction>,
    enter_actions: &Query<&spawn::UiPointerEnterAction>,
    leave_actions: &Query<&spawn::UiPointerLeaveAction>,
    draggables: &Query<&drag::Draggable>,
    droppables: &Query<&drag::Droppable>,
) -> bool {
    if old_def.kind != def.kind {
        return false;
    }
    let mut warnings = Vec::new();
    let resolved = style::resolve(def.kind, &def.attrs, &mut warnings);
    let mut old_warnings = Vec::new();
    let old_resolved = style::resolve(old_def.kind, &old_def.attrs, &mut old_warnings);
    let wants_click = def.on_click.is_some() || def.on_secondary_click.is_some();
    let wants_enter = def.on_pointer_enter.is_some();
    let wants_leave = def.on_pointer_leave.is_some();
    let wants_draggable = resolved.drag.draggable;
    let wants_droppable = resolved.drag.droppable;
    let has_click = click_actions.get(entity).is_ok();
    let has_enter = enter_actions.get(entity).is_ok();
    let has_leave = leave_actions.get(entity).is_ok();
    let has_draggable = draggables.get(entity).is_ok();
    let has_droppable = droppables.get(entity).is_ok();
    let interaction_shape_changed = wants_click != has_click
        || wants_enter != has_enter
        || wants_leave != has_leave
        || wants_draggable != has_draggable
        || wants_droppable != has_droppable;
    let scroll_shape_changed = (resolved.node.overflow.x == bevy_ui::OverflowAxis::Scroll)
        != (old_resolved.node.overflow.x == bevy_ui::OverflowAxis::Scroll)
        || (resolved.node.overflow.y == bevy_ui::OverflowAxis::Scroll)
            != (old_resolved.node.overflow.y == bevy_ui::OverflowAxis::Scroll)
        || resolved.scrollbar != old_resolved.scrollbar
        || resolved.scrollbar_color != old_resolved.scrollbar_color
        || resolved.scrollbar_track != old_resolved.scrollbar_track
        || resolved.virtual_enabled != old_resolved.virtual_enabled
        || resolved.virtual_item_height != old_resolved.virtual_item_height
        || resolved.virtual_overscan != old_resolved.virtual_overscan
        || resolved.background_image != old_resolved.background_image;
    !interaction_shape_changed && !scroll_shape_changed
}

fn flatten_defs_by_runtime_key<'a>(
    node: &'a parse::WidgetDef,
    out: &mut HashMap<String, &'a parse::WidgetDef>,
) {
    if let Some(k) = &node.runtime_key {
        out.insert(k.clone(), node);
    }
    for c in &node.children {
        flatten_defs_by_runtime_key(c, out);
    }
}

fn natural_display(def: &parse::WidgetDef) -> bevy_ui::Display {
    let is_grid = def.attrs.get("layout").is_some_and(|v| v.trim() == "grid")
        || def.attrs.contains_key("cols")
        || def.attrs.contains_key("rows")
        || def.attrs.contains_key("grid-flow");
    if is_grid {
        bevy_ui::Display::Grid
    } else {
        bevy_ui::Display::Flex
    }
}

fn update_entity_visuals(
    entity: Entity,
    def: &parse::WidgetDef,
    texts: &mut Query<(
        &mut bevy_ui::prelude::Text,
        &mut bevy_text::TextColor,
        &mut bevy_text::TextFont,
    )>,
    images: &mut Query<&mut spawn::UiImageSrc>,
    bgs: &mut Query<&mut bevy_ui::BackgroundColor>,
    borders: &mut Query<&mut bevy_ui::BorderColor>,
    nodes: &mut Query<&mut bevy_ui::Node>,
) {
    if let Ok((mut t, mut c, mut f)) = texts.get_mut(entity) {
        if let Some(text) = &def.text {
            **t = text.clone();
        }
        if let Some(color) = def.attrs.get("color").and_then(|v| style::parse_color(v)) {
            c.0 = color;
        }
        if let Some(fs) = def
            .attrs
            .get("font-size")
            .and_then(|v| v.parse::<f32>().ok())
        {
            f.font_size = fs.into();
        }
    }
    if let Ok(mut img) = images.get_mut(entity) {
        if let Some(src) = &def.src {
            img.src = src.clone();
        }
    }
    if let Ok(mut bg) = bgs.get_mut(entity) {
        if let Some(color) = def.attrs.get("bg").and_then(|v| style::parse_color(v)) {
            bg.0 = color;
        }
    }
    if let Ok(mut bc) = borders.get_mut(entity) {
        if let Some(color) = def
            .attrs
            .get("border-color")
            .or_else(|| def.attrs.get("border"))
            .and_then(|v| style::parse_color(v))
        {
            *bc = bevy_ui::BorderColor::all(color);
        }
    }
    if let Ok(mut node) = nodes.get_mut(entity) {
        let hidden = def.attrs.get("hidden").is_some_and(|v| v == "true");
        node.display = if hidden {
            bevy_ui::Display::None
        } else {
            natural_display(def)
        };
    }
}

fn refresh_entity_components(
    commands: &mut Commands,
    entity: Entity,
    def: &parse::WidgetDef,
    resolved: &style::ResolvedStyle,
    elements: &Query<(Entity, &spawn::UiElement)>,
    hover_styles: &Query<&spawn::UiHoverStyle>,
    has_click: bool,
    has_enter: bool,
    has_leave: bool,
    has_draggable: bool,
    has_droppable: bool,
) {
    // Update action/hover/drag/data components on reused nodes.
    // Presence changes are handled by respawn in realize_node (to avoid observer mismatches).
    if has_click {
        commands.entity(entity).insert(spawn::UiClickAction {
            primary: def.on_click.clone(),
            secondary: def.on_secondary_click.clone(),
            data: def.data.clone(),
        });
    }

    if has_enter {
        if let Some(action) = &def.on_pointer_enter {
            commands.entity(entity).insert(spawn::UiPointerEnterAction {
                action: action.clone(),
                data: def.data.clone(),
            });
        }
    }

    if has_leave {
        if let Some(action) = &def.on_pointer_leave {
            commands.entity(entity).insert(spawn::UiPointerLeaveAction {
                action: action.clone(),
                data: def.data.clone(),
            });
        }
    }

    // Hover style is only meaningful for buttons (spawn inserts Button + optional UiHoverStyle).
    if def.kind == parse::WidgetKind::Button {
        if let Some(normal) = resolved.bg {
            commands.entity(entity).insert(spawn::UiHoverStyle {
                normal,
                hover: resolved.hover_bg.unwrap_or(normal),
                pressed: resolved.pressed_bg.or(resolved.hover_bg).unwrap_or(normal),
            });
        } else if hover_styles.get(entity).is_ok() {
            commands.entity(entity).remove::<spawn::UiHoverStyle>();
        }
    }

    let drag = &resolved.drag;
    if has_draggable {
        commands.entity(entity).insert((
            drag::Draggable {
                data: def.data.clone(),
                ghost_bg: drag.ghost_bg.or(resolved.bg),
            },
            drag::DragGroup(drag.group.clone()),
        ));
    }

    if has_droppable {
        commands.entity(entity).insert(drag::Droppable);
        if !has_draggable {
            commands
                .entity(entity)
                .insert(drag::DragGroup(drag.group.clone()));
        }
    }

    // Keep UiElement id/data-bearing fields accurate for action/drag payloads.
    // runtime_key is the reconciliation identity (unchanged for reused nodes).
    if let Ok((_, old_el)) = elements.get(entity) {
        let element_id = def.id.clone().unwrap_or_else(|| {
            def.runtime_key
                .clone()
                .unwrap_or_else(|| "#unknown".to_owned())
        });
        let runtime_key = def
            .runtime_key
            .clone()
            .unwrap_or_else(|| old_el.runtime_key.clone());
        if old_el.element_id != element_id || old_el.runtime_key != runtime_key {
            commands.entity(entity).insert(spawn::UiElement {
                ui_id: old_el.ui_id.clone(),
                element_id,
                runtime_key,
            });
        }
    }
}

fn realize_node(
    commands: &mut Commands,
    ui_id: &str,
    def: &parse::WidgetDef,
    inherited: spawn::Inherited,
    existing: &HashMap<String, Entity>,
    old_defs: &HashMap<String, &parse::WidgetDef>,
    used: &mut HashSet<Entity>,
    texts: &mut Query<(
        &mut bevy_ui::prelude::Text,
        &mut bevy_text::TextColor,
        &mut bevy_text::TextFont,
    )>,
    images: &mut Query<&mut spawn::UiImageSrc>,
    bgs: &mut Query<&mut bevy_ui::BackgroundColor>,
    borders: &mut Query<&mut bevy_ui::BorderColor>,
    nodes_q: &mut Query<&mut bevy_ui::Node>,
    elements: &Query<(Entity, &spawn::UiElement)>,
    click_actions: &Query<&spawn::UiClickAction>,
    enter_actions: &Query<&spawn::UiPointerEnterAction>,
    leave_actions: &Query<&spawn::UiPointerLeaveAction>,
    hover_styles: &Query<&spawn::UiHoverStyle>,
    draggables: &Query<&drag::Draggable>,
    droppables: &Query<&drag::Droppable>,
    virtual_lists: &Query<&spawn::UiVirtualList>,
    children_q: &Query<&bevy_ecs::hierarchy::Children>,
) -> Entity {
    let key = def.runtime_key.clone().unwrap_or_default();
    if let Some(&entity) = existing.get(&key) {
        if let Some(old_def) = old_defs.get(&key) {
            if old_def.kind == def.kind {
                let mut warnings = Vec::new();
                let resolved = style::resolve(def.kind, &def.attrs, &mut warnings);
                let mut old_warnings = Vec::new();
                let old_resolved = style::resolve(old_def.kind, &old_def.attrs, &mut old_warnings);
                let wants_click = def.on_click.is_some() || def.on_secondary_click.is_some();
                let wants_enter = def.on_pointer_enter.is_some();
                let wants_leave = def.on_pointer_leave.is_some();
                let wants_draggable = resolved.drag.draggable;
                let wants_droppable = resolved.drag.droppable;
                let has_click = click_actions.get(entity).is_ok();
                let has_enter = enter_actions.get(entity).is_ok();
                let has_leave = leave_actions.get(entity).is_ok();
                let has_draggable = draggables.get(entity).is_ok();
                let has_droppable = droppables.get(entity).is_ok();
                let interaction_shape_changed = wants_click != has_click
                    || wants_enter != has_enter
                    || wants_leave != has_leave
                    || wants_draggable != has_draggable
                    || wants_droppable != has_droppable;
                let scroll_shape_changed = (resolved.node.overflow.x
                    == bevy_ui::OverflowAxis::Scroll)
                    != (old_resolved.node.overflow.x == bevy_ui::OverflowAxis::Scroll)
                    || (resolved.node.overflow.y == bevy_ui::OverflowAxis::Scroll)
                        != (old_resolved.node.overflow.y == bevy_ui::OverflowAxis::Scroll)
                    || resolved.scrollbar != old_resolved.scrollbar
                    || resolved.scrollbar_color != old_resolved.scrollbar_color
                    || resolved.scrollbar_track != old_resolved.scrollbar_track
                    || resolved.virtual_enabled != old_resolved.virtual_enabled
                    || resolved.virtual_item_height != old_resolved.virtual_item_height
                    || resolved.virtual_overscan != old_resolved.virtual_overscan
                    || resolved.background_image != old_resolved.background_image;

                if !interaction_shape_changed && !scroll_shape_changed {
                    used.insert(entity);
                    update_entity_visuals(entity, def, texts, images, bgs, borders, nodes_q);
                    // Apply resolved layout/style on reused nodes (zj1) while preserving
                    // scroll position component.
                    commands.entity(entity).insert(resolved.node.clone());
                    if let Some(z) = resolved.z_index {
                        commands.entity(entity).insert(bevy_ui::ZIndex(z));
                    } else {
                        commands.entity(entity).remove::<bevy_ui::ZIndex>();
                    }
                    if let Some(c) = resolved.bg {
                        commands.entity(entity).insert(bevy_ui::BackgroundColor(c));
                    } else {
                        commands.entity(entity).remove::<bevy_ui::BackgroundColor>();
                    }
                    if let Some(c) = resolved.border_color {
                        commands.entity(entity).insert(bevy_ui::BorderColor::all(c));
                    } else {
                        commands.entity(entity).remove::<bevy_ui::BorderColor>();
                    }
                    refresh_entity_components(
                        commands,
                        entity,
                        def,
                        &resolved,
                        elements,
                        hover_styles,
                        has_click,
                        has_enter,
                        has_leave,
                        has_draggable,
                        has_droppable,
                    );

                    let is_scroll_area = resolved.node.overflow.x == bevy_ui::OverflowAxis::Scroll
                        || resolved.node.overflow.y == bevy_ui::OverflowAxis::Scroll;
                    let virtual_item_height_px = resolved.virtual_item_height.unwrap_or(0.0);
                    let virtualize = is_scroll_area
                        && resolved.virtual_enabled
                        && virtual_item_height_px > 0.0
                        && resolved.node.overflow.y == bevy_ui::OverflowAxis::Scroll;

                    if virtualize {
                        let new_window_defs: Vec<parse::WidgetDef> = def
                            .children
                            .iter()
                            .filter(|child| child.kind != parse::WidgetKind::Cursor)
                            .cloned()
                            .collect();
                        let old_window_defs: Vec<&parse::WidgetDef> = old_def
                            .children
                            .iter()
                            .filter(|child| child.kind != parse::WidgetKind::Cursor)
                            .collect();
                        let (total, window_start, window_end) =
                            if let Some(meta) = &def.virtual_window {
                                (meta.total_count, meta.window_start, meta.window_end)
                            } else {
                                // Fallback: treat defs as full list.
                                let t = new_window_defs.len();
                                (t, 0, t)
                            };
                        let old_meta = old_def.virtual_window.as_ref();
                        let content_unchanged = old_meta.is_some_and(|m| {
                            m.total_count == total
                                && m.window_start == window_start
                                && m.window_end == window_end
                        }) && old_window_defs.len()
                            == new_window_defs.len()
                            && old_window_defs
                                .iter()
                                .zip(new_window_defs.iter())
                                .all(|(a, b)| *a == b);

                        let (visible_start, visible_end, viewport_items) =
                            virtual_lists.get(entity).map_or((0, 0, 0), |v| {
                                (v.visible_start, v.visible_end, v.viewport_items)
                            });
                        let new_virtual_list = spawn::UiVirtualList {
                            item_count: total,
                            item_height: virtual_item_height_px,
                            overscan: resolved.virtual_overscan.unwrap_or(2),
                            viewport_items,
                            visible_start,
                            visible_end,
                        };
                        if virtual_lists
                            .get(entity)
                            .map(|v| *v != new_virtual_list)
                            .unwrap_or(true)
                        {
                            commands.entity(entity).insert(new_virtual_list);
                        }
                        if !content_unchanged {
                            let generation = spawn::virtual_defs_generation(&new_window_defs);
                            commands.entity(entity).insert(spawn::UiVirtualChildren {
                                ui_id: ui_id.to_owned(),
                                defs: new_window_defs,
                                total_count: total,
                                window_start,
                                window_end,
                                inherited_color: inherited.color,
                                inherited_font_size: inherited.font_size,
                                generation,
                            });
                        } else {
                            // Full reconcile can leave materialized virtual rows missing while
                            // UiVirtualWindowState still matches the desired window. Force a
                            // rematerialize pass; sync_virtual_list_windows will rebuild rows.
                            commands.entity(entity).insert(spawn::UiVirtualWindowState {
                                generation: u64::MAX,
                                ..Default::default()
                            });
                        }
                        // Keep existing windowed children/spacers/scrollbars; sync system updates window.
                        collect_subtree(entity, children_q, used);
                        return entity;
                    }

                    // Reconcile normal (non-cursor) children by runtime_key.
                    let mut desired: Vec<Entity> = Vec::new();
                    for child_def in &def.children {
                        if child_def.kind == parse::WidgetKind::Cursor {
                            // Cursor nodes are handled as wrapper overlays by caller.
                            continue;
                        }
                        let child_e = realize_node(
                            commands,
                            ui_id,
                            child_def,
                            inherited,
                            existing,
                            old_defs,
                            used,
                            texts,
                            images,
                            bgs,
                            borders,
                            nodes_q,
                            elements,
                            click_actions,
                            enter_actions,
                            leave_actions,
                            hover_styles,
                            draggables,
                            droppables,
                            virtual_lists,
                            children_q,
                        );
                        desired.push(child_e);
                    }
                    // Scrollbar rails have no UiElement and are not part of the XML
                    // tree: keep them, or they become orphaned root nodes.
                    if let Ok(kids) = children_q.get(entity) {
                        desired.extend(kids.iter().filter(|c| elements.get(*c).is_err()));
                    }
                    commands.entity(entity).replace_children(&desired);
                    return entity;
                }
                // Interaction shape changed (action/drag observer presence would mismatch):
                // respawn this node to keep observer/component wiring correct.
            }
        }
    }

    // Spawn fresh subtree (no cursor overlays collected here; caller handles root cursors).
    let mut warnings = Vec::new();
    let mut ov = Vec::new();
    let e = spawn::spawn_widget(
        commands,
        ui_id,
        def,
        def.runtime_key.as_deref().unwrap_or(&key),
        inherited,
        &mut warnings,
        &mut ov,
        false,
    );
    // Overlay entities (cursors inside non-root nodes) are rare; attach to e for now.
    if !ov.is_empty() {
        commands.entity(e).add_children(&ov);
    }
    e
}

fn remount_screen(
    commands: &mut Commands,
    ui: &mut UiManager,
    ui_id: &str,
    new_eval: parse::WidgetDef,
    mut rt: runtime::ScreenRuntime,
) {
    let old_modal =
        ui.modal.contains(ui_id) || new_eval.attrs.get("modal").is_some_and(|v| v == "true");
    // Remount replaces the live tree; do not cache the broken/old instance.
    ui.despawn_active(commands, ui_id);
    ui.evict_cache_entry(commands, ui_id);
    // Spawned scroll containers start at offset 0; drop stale virtual-window hints
    // so the rebuilt tree matches the actual scroll position.
    rt.virtual_window_hints.clear();
    let eval = match rt.evaluate() {
        Ok(r) => r,
        Err(_) => new_eval,
    };
    let parsed = parse::ParsedUi {
        root: eval.clone(),
        warnings: Vec::new(),
    };
    let root = spawn::spawn_ui(commands, ui_id, &parsed);
    rt.eval_root = Some(eval);
    rt.root_entity = Some(root);
    ui.roots.insert(ui_id.to_owned(), root);
    ui.runtimes.insert(ui_id.to_owned(), rt);
    if old_modal {
        ui.modal.insert(ui_id.to_owned());
    }
}

#[derive(bevy_ecs::system::SystemParam)]
struct DragQueries<'w, 's> {
    draggables: Query<'w, 's, &'static drag::Draggable>,
    droppables: Query<'w, 's, &'static drag::Droppable>,
}

/// Bundled so `handle_ui_packets` stays under Bevy's system-param limit.
#[derive(bevy_ecs::system::SystemParam)]
struct UiVisualQueries<'w, 's> {
    texts: Query<
        'w,
        's,
        (
            &'static mut bevy_ui::prelude::Text,
            &'static mut bevy_text::TextColor,
            &'static mut bevy_text::TextFont,
        ),
    >,
    images: Query<'w, 's, &'static mut spawn::UiImageSrc>,
    bgs: Query<'w, 's, &'static mut bevy_ui::BackgroundColor>,
    borders: Query<'w, 's, &'static mut bevy_ui::BorderColor>,
    nodes: Query<'w, 's, &'static mut bevy_ui::Node>,
}

fn handle_ui_packets(
    mut incoming: MessageReader<IncomingPacket>,
    mut outgoing: MessageWriter<crate::net::OutgoingPacket>,
    mut ui: ResMut<UiManager>,
    mut commands: Commands,
    visual: UiVisualQueries,
    elements: Query<(Entity, &spawn::UiElement)>,
    click_actions: Query<&spawn::UiClickAction>,
    enter_actions: Query<&spawn::UiPointerEnterAction>,
    leave_actions: Query<&spawn::UiPointerLeaveAction>,
    hover_styles: Query<&spawn::UiHoverStyle>,
    drag_q: DragQueries,
    virtual_lists: Query<&spawn::UiVirtualList>,
    children_q: Query<&bevy_ecs::hierarchy::Children>,
) {
    let UiVisualQueries {
        mut texts,
        mut images,
        mut bgs,
        mut borders,
        mut nodes,
    } = visual;
    for IncomingPacket(msg) in incoming.read() {
        match msg {
            ServerMessage::UiMount {
                id,
                xml,
                state,
                version,
            } => {
                let version = *version;
                let _span = tracing::info_span!("ui.packet.mount", screen = %id).entered();
                let total_started = Instant::now();
                let xml_bytes = xml.len();
                let stats_started = Instant::now();
                let (state_nodes, state_arrays, state_maps) = runtime::ui_value_stats(state);
                let stats_ms = stats_started.elapsed().as_secs_f64() * 1000.0;
                // The cache-hit equality below also walks the full state
                // (2000+ creative items); time both walks so a slow reopen
                // is attributable instead of blamed on eval.
                let _ = stats_ms;

                if ui.cached_xml(id) == Some(xml.as_str()) {
                    if !ui.roots.contains_key(id) && ui.roots.len() >= UI_MAX_OPEN {
                        warn!("ui: too many open screens, ignoring cached reopen `{id}`");
                        continue;
                    }
                    if let Some(mut cached) = ui.take_cached_for_restore(&mut commands, id) {
                        let eq_started = Instant::now();
                        let state_equal = cached.runtime.state == *state;
                        let state_eq_ms = eq_started.elapsed().as_secs_f64() * 1000.0;
                        if state_equal {
                            if let Some(old_eval) = cached.runtime.eval_root.clone() {
                                ui.activate_restored(id, xml, cached, old_eval);
                                info!(target: "ui.perf", screen = %id, xml_bytes, state_nodes, state_arrays, state_maps, stats_ms, state_eq_ms, eval_ms = 0.0, reconcile_ms = 0.0, total_ms = total_started.elapsed().as_secs_f64() * 1000.0, eval_nodes = 0, cache_hit = true, at_ms = exsolis_common::epoch_ms(), "ui mounted (cache hit, state unchanged)");
                                continue;
                            }
                        }
                        cached.runtime.state = state.clone();
                        let eval_started = Instant::now();
                        let new_eval = match cached.runtime.evaluate() {
                            Ok(r) => r,
                            Err(e) => {
                                warn!("ui `{id}` cached reopen eval failed: {e}; remounting fresh");
                                commands.entity(cached.root).despawn();
                                ui.mount_fresh_with_state(
                                    &mut commands,
                                    id,
                                    xml,
                                    cached.runtime.state,
                                    version,
                                );
                                continue;
                            }
                        };
                        let eval_ms = eval_started.elapsed().as_secs_f64() * 1000.0;
                        let eval_nodes = runtime::count_widget_nodes(&new_eval);
                        let old_eval = cached.runtime.eval_root.clone();
                        let wrapper = cached.root;

                        if let Some(old_eval) = old_eval {
                            if old_eval == new_eval {
                                ui.activate_restored(id, xml, cached, new_eval);
                                info!(target: "ui.perf", screen = %id, xml_bytes, state_nodes, state_arrays, state_maps, stats_ms, eval_ms, reconcile_ms = 0.0, total_ms = total_started.elapsed().as_secs_f64() * 1000.0, eval_nodes, cache_hit = true, at_ms = exsolis_common::epoch_ms(), "ui mounted (cache hit, no-op)");
                                continue;
                            }

                            let reconcile_started = Instant::now();
                            let mut existing: HashMap<String, Entity> = HashMap::default();
                            collect_entities_by_key(
                                wrapper,
                                id,
                                &elements,
                                &children_q,
                                &mut existing,
                            );
                            let mut old_defs: HashMap<String, &parse::WidgetDef> =
                                HashMap::default();
                            flatten_defs_by_runtime_key(&old_eval, &mut old_defs);
                            let mut used: HashSet<Entity> = HashSet::new();
                            let content_key = old_eval.runtime_key.clone().unwrap_or_default();
                            let content_entity = existing.get(&content_key).copied();

                            if let Some(content_entity) = content_entity {
                                let new_content_entity = realize_node(
                                    &mut commands,
                                    id,
                                    &new_eval,
                                    spawn::Inherited {
                                        color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                                        font_size: 16.0,
                                    },
                                    &existing,
                                    &old_defs,
                                    &mut used,
                                    &mut texts,
                                    &mut images,
                                    &mut bgs,
                                    &mut borders,
                                    &mut nodes,
                                    &elements,
                                    &click_actions,
                                    &enter_actions,
                                    &leave_actions,
                                    &hover_styles,
                                    &drag_q.draggables,
                                    &drag_q.droppables,
                                    &virtual_lists,
                                    &children_q,
                                );
                                let mut despawned: HashSet<Entity> = HashSet::new();
                                if new_content_entity != content_entity {
                                    collect_subtree(content_entity, &children_q, &mut despawned);
                                    commands.entity(content_entity).despawn();
                                    commands
                                        .entity(wrapper)
                                        .insert_children(0, &[new_content_entity]);
                                }
                                used.insert(new_content_entity);

                                if let Ok(wrapper_children) = children_q.get(wrapper) {
                                    for child in wrapper_children.iter() {
                                        if child == new_content_entity || despawned.contains(&child)
                                        {
                                            continue;
                                        }
                                        collect_subtree(child, &children_q, &mut despawned);
                                        commands.entity(child).despawn();
                                    }
                                }

                                let mut cursor_overlays: Vec<Entity> = Vec::new();
                                for (i, child_def) in new_eval.children.iter().enumerate() {
                                    if child_def.kind == parse::WidgetKind::Cursor {
                                        let mut warnings = Vec::new();
                                        let mut ov = Vec::new();
                                        let e = spawn::spawn_widget(
                                            &mut commands,
                                            id,
                                            child_def,
                                            child_def
                                                .runtime_key
                                                .as_deref()
                                                .unwrap_or(&format!("#cursor{i}")),
                                            spawn::Inherited {
                                                color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                                                font_size: 16.0,
                                            },
                                            &mut warnings,
                                            &mut ov,
                                            true,
                                        );
                                        cursor_overlays.push(e);
                                        cursor_overlays.extend(ov);
                                    }
                                }
                                if !cursor_overlays.is_empty() {
                                    commands.entity(wrapper).add_children(&cursor_overlays);
                                }

                                for (k, e) in &existing {
                                    if *e == wrapper || used.contains(e) || despawned.contains(e) {
                                        continue;
                                    }
                                    if old_defs.contains_key(k) {
                                        collect_subtree(*e, &children_q, &mut despawned);
                                        commands.entity(*e).despawn();
                                    }
                                }

                                ui.activate_restored(id, xml, cached, new_eval);
                                info!(
                                    target: "ui.perf",
                                    screen = %id,
                                    xml_bytes,
                                    state_nodes,
                                    state_arrays,
                                    state_maps,
                                    eval_ms,
                                    reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0,
                                    total_ms = total_started.elapsed().as_secs_f64() * 1000.0,
                                    eval_nodes,
                                    cache_hit = true,
                                    at_ms = exsolis_common::epoch_ms(),
                                    "ui mounted (cache hit)"
                                );
                                continue;
                            }

                            warn!(
                                "ui `{id}`: cache restore could not locate content root, remounting fresh"
                            );
                            commands.entity(wrapper).despawn();
                            ui.mount_fresh_with_state(
                                &mut commands,
                                id,
                                xml,
                                cached.runtime.state,
                                version,
                            );
                            continue;
                        }

                        // No previous eval root; safest is fresh mount.
                        commands.entity(wrapper).despawn();
                        ui.mount_fresh_with_state(
                            &mut commands,
                            id,
                            xml,
                            cached.runtime.state,
                            version,
                        );
                        continue;
                    }
                }

                // Cache miss or template changed: invalidate stale cache then fresh mount.
                if ui.cached_xml(id).is_some() {
                    ui.evict_cache_entry(&mut commands, id);
                }
                ui.mount_fresh_with_state(&mut commands, id, &xml, state.clone(), version);
            }
            ServerMessage::UiPatch {
                id,
                patches,
                version,
            } => {
                let version = *version;
                let _span = tracing::debug_span!("ui.packet.patch", screen = %id).entered();
                let started = Instant::now();
                let patch_count = patches.len();
                let Some(mut rt) = ui.runtimes.remove(id) else {
                    warn!("ui `{id}`: patch for unknown screen");
                    continue;
                };
                if version != 0 && rt.version != 0 && version < rt.version {
                    tracing::debug!(target: "ui.perf", screen = %id, got=version, have=rt.version, "ui patch ignored (stale version)");
                    ui.runtimes.insert(id.clone(), rt);
                    continue;
                }
                if version != 0 {
                    rt.version = version;
                }
                let old_eval = match rt.eval_root.clone() {
                    Some(e) => e,
                    None => {
                        warn!("ui `{id}`: patch for screen without eval root");
                        ui.runtimes.insert(id.clone(), rt);
                        continue;
                    }
                };
                let apply_started = Instant::now();
                for p in patches.iter() {
                    runtime::apply_patch(&mut rt.state, p);
                }
                let apply_ms = apply_started.elapsed().as_secs_f64() * 1000.0;
                let eval_started = Instant::now();
                let (new_eval, eval_reason, full_eval) = match rt.evaluate_patch(patches.as_slice())
                {
                    Ok(r) => r,
                    Err(e) => {
                        warn!("ui `{id}` patch eval failed: {e}; hiding");
                        ui.despawn_active(&mut commands, id);
                        ui.evict_cache_entry(&mut commands, id);
                        continue;
                    }
                };
                let eval_ms = eval_started.elapsed().as_secs_f64() * 1000.0;

                let Some(wrapper) = ui.roots.get(id).copied() else {
                    // No mounted root; fall back to remount.
                    tracing::debug!(
                        target: "ui.perf",
                        screen = %id,
                        patch_count,
                        apply_ms,
                        eval_ms,
                        "ui patch remounting (missing wrapper)"
                    );
                    remount_screen(&mut commands, &mut ui, id, new_eval, rt);
                    continue;
                };

                if new_eval == old_eval {
                    let dirty_paths = rt.last_eval_dirty_count;
                    let windowed_vfor_cache_hits = rt.last_eval_stats.windowed_vfor_cache_hits;
                    let windowed_vfor_cache_misses = rt.last_eval_stats.windowed_vfor_cache_misses;
                    rt.eval_root = Some(new_eval);
                    ui.roots.insert(id.clone(), wrapper);
                    ui.runtimes.insert(id.clone(), rt);
                    tracing::debug!(
                        target: "ui.perf",
                        screen = %id,
                        patch_count,
                        apply_ms,
                        eval_ms,
                        total_ms = started.elapsed().as_secs_f64() * 1000.0,
                        full_eval,
                        dirty_paths,
                        windowed_vfor_cache_hits,
                        windowed_vfor_cache_misses,
                        reason = eval_reason,
                        "ui patch no-op (eval unchanged)"
                    );
                    continue;
                }

                let reconcile_started = Instant::now();
                // Collect existing entities for this screen.
                let mut existing: HashMap<String, Entity> = HashMap::default();
                collect_entities_by_key(wrapper, id, &elements, &children_q, &mut existing);
                let mut old_defs: HashMap<String, &parse::WidgetDef> = HashMap::default();
                flatten_defs_by_runtime_key(&old_eval, &mut old_defs);
                let mut used: HashSet<Entity> = HashSet::new();
                let existing_count = existing.len();
                let old_nodes = runtime::count_widget_nodes(&old_eval);
                let new_nodes = runtime::count_widget_nodes(&new_eval);

                // Partial reconcile: only affected subtree(s) when patch eval was partial.
                // Transactional preflight: resolve/validate everything before mutating ECS.
                if !full_eval && !rt.last_dirty_template_paths.is_empty() {
                    let mut parent_paths: Vec<String> = Vec::new();
                    let mut can_partial = true;
                    for dp in &rt.last_dirty_template_paths {
                        let Some(pp) = parent_template_path(dp) else {
                            can_partial = false;
                            break;
                        };
                        if !parent_paths.iter().any(|p| p == pp) {
                            parent_paths.push(pp.to_owned());
                        }
                    }
                    // If parent is content root, the normal full path is fine and simple.
                    let content_key_probe = old_eval.runtime_key.clone().unwrap_or_default();
                    if parent_paths
                        .iter()
                        .any(|p| p == &content_key_probe || p == "root")
                    {
                        can_partial = false;
                    }
                    struct PartialParent<'a> {
                        parent_entity: Entity,
                        new_def: &'a parse::WidgetDef,
                        old_def: &'a parse::WidgetDef,
                    }
                    let mut partial_parents: Vec<PartialParent<'_>> = Vec::new();
                    if can_partial {
                        for pp in &parent_paths {
                            let Some(parent_entity) = existing.get(pp).copied() else {
                                can_partial = false;
                                break;
                            };
                            if parent_entity == wrapper {
                                can_partial = false;
                                break;
                            }
                            let Some(new_def) = find_def_by_runtime_key(&new_eval, pp) else {
                                can_partial = false;
                                break;
                            };
                            let Some(old_def) = find_def_by_runtime_key(&old_eval, pp) else {
                                can_partial = false;
                                break;
                            };
                            // Cursor overlays / structural mismatches are unsafe for partial in-place reconcile.
                            if new_def.kind == parse::WidgetKind::Cursor
                                || old_def.kind == parse::WidgetKind::Cursor
                            {
                                can_partial = false;
                                break;
                            }
                            if !can_realize_in_place(
                                parent_entity,
                                new_def,
                                old_def,
                                &click_actions,
                                &enter_actions,
                                &leave_actions,
                                &drag_q.draggables,
                                &drag_q.droppables,
                            ) {
                                can_partial = false;
                                break;
                            }
                            partial_parents.push(PartialParent {
                                parent_entity,
                                new_def,
                                old_def,
                            });
                        }
                    }
                    if can_partial && !partial_parents.is_empty() {
                        let mut despawned: HashSet<Entity> = HashSet::new();
                        let mut partial_abort_remount = false;
                        for p in &partial_parents {
                            let mut old_subdefs: HashMap<String, &parse::WidgetDef> =
                                HashMap::default();
                            flatten_defs_by_runtime_key(p.old_def, &mut old_subdefs);
                            let mut existing_sub: HashMap<String, Entity> = HashMap::default();
                            collect_entities_by_key(
                                p.parent_entity,
                                id,
                                &elements,
                                &children_q,
                                &mut existing_sub,
                            );
                            let mut local_used: HashSet<Entity> = HashSet::new();
                            let realized_entity = realize_node(
                                &mut commands,
                                id,
                                p.new_def,
                                spawn::Inherited {
                                    color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                                    font_size: 16.0,
                                },
                                &existing_sub,
                                &old_subdefs,
                                &mut local_used,
                                &mut texts,
                                &mut images,
                                &mut bgs,
                                &mut borders,
                                &mut nodes,
                                &elements,
                                &click_actions,
                                &enter_actions,
                                &leave_actions,
                                &hover_styles,
                                &drag_q.draggables,
                                &drag_q.droppables,
                                &virtual_lists,
                                &children_q,
                            );
                            // Preflight should guarantee in-place realization. If not, do NOT fall
                            // back to full reconcile (earlier parents may already be mutated).
                            // Remount is the safe recovery.
                            if realized_entity != p.parent_entity {
                                warn!(
                                    "ui `{id}`: partial reconcile invariant violated (entity replaced after preflight); remounting"
                                );
                                collect_subtree(realized_entity, &children_q, &mut despawned);
                                commands.entity(realized_entity).despawn();
                                partial_abort_remount = true;
                                can_partial = false;
                                break;
                            }
                            // Despawn old entities in this parent subtree that are no longer used.
                            // NOTE: do not blanket-mark the whole subtree as used; removed nodes must despawn.
                            for (k, e) in &existing_sub {
                                if *e == p.parent_entity
                                    || local_used.contains(e)
                                    || despawned.contains(e)
                                {
                                    continue;
                                }
                                if old_subdefs.contains_key(k) {
                                    collect_subtree(*e, &children_q, &mut despawned);
                                    commands.entity(*e).despawn();
                                }
                            }
                            used.extend(local_used);
                        }
                        if partial_abort_remount {
                            remount_screen(&mut commands, &mut ui, id, new_eval, rt);
                            continue;
                        }
                        if can_partial {
                            let dirty_paths = rt.last_eval_dirty_count;
                            let windowed_vfor_cache_hits =
                                rt.last_eval_stats.windowed_vfor_cache_hits;
                            let windowed_vfor_cache_misses =
                                rt.last_eval_stats.windowed_vfor_cache_misses;
                            rt.eval_root = Some(new_eval);
                            rt.root_entity = Some(wrapper);
                            ui.roots.insert(id.clone(), wrapper);
                            ui.runtimes.insert(id.clone(), rt);
                            tracing::debug!(
                                target: "ui.perf",
                                screen = %id,
                                patch_count,
                                apply_ms,
                                eval_ms,
                                reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0,
                                total_ms = started.elapsed().as_secs_f64() * 1000.0,
                                existing_count,
                                used_count = used.len(),
                                old_nodes,
                                new_nodes,
                                reason = eval_reason,
                                full_eval,
                                dirty_paths,
                                windowed_vfor_cache_hits,
                                windowed_vfor_cache_misses,
                                "ui patch reconciled (partial subtree)"
                            );
                            continue;
                        }
                        // Preflight failed before mutation: safe to fall back to full reconcile.
                    }
                }

                // Find content root entity (child of wrapper that is not cursor overlay).
                // The content root is the one whose runtime_key matches old_eval.runtime_key.
                let content_key = old_eval.runtime_key.clone().unwrap_or_default();
                let content_entity = existing.get(&content_key).copied();

                if let Some(content_entity) = content_entity {
                    // Realize content root with keyed reconciliation.
                    let new_content_entity = realize_node(
                        &mut commands,
                        id,
                        &new_eval,
                        spawn::Inherited {
                            color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                            font_size: 16.0,
                        },
                        &existing,
                        &old_defs,
                        &mut used,
                        &mut texts,
                        &mut images,
                        &mut bgs,
                        &mut borders,
                        &mut nodes,
                        &elements,
                        &click_actions,
                        &enter_actions,
                        &leave_actions,
                        &hover_styles,
                        &drag_q.draggables,
                        &drag_q.droppables,
                        &virtual_lists,
                        &children_q,
                    );
                    let mut despawned: HashSet<Entity> = HashSet::new();
                    // If root entity changed (kind mismatch), replace under wrapper.
                    if new_content_entity != content_entity {
                        // Despawn old content entity tree once (recursive).
                        collect_subtree(content_entity, &children_q, &mut despawned);
                        commands.entity(content_entity).despawn();
                        // Insert as first child of wrapper.
                        commands
                            .entity(wrapper)
                            .insert_children(0, &[new_content_entity]);
                    }
                    used.insert(new_content_entity);

                    // Handle cursor overlays: respawn only cursor overlays, not whole screen.
                    // Remove old cursor overlay entities (wrapper children other than content root).
                    if let Ok(wrapper_children) = children_q.get(wrapper) {
                        for child in wrapper_children.iter() {
                            if child == new_content_entity || despawned.contains(&child) {
                                continue;
                            }
                            // Keep only content entity; old cursor overlays are removed once.
                            collect_subtree(child, &children_q, &mut despawned);
                            commands.entity(child).despawn();
                        }
                    }

                    // Spawn fresh cursor overlays from new eval.
                    let mut cursor_overlays: Vec<Entity> = Vec::new();
                    for (i, child_def) in new_eval.children.iter().enumerate() {
                        if child_def.kind == parse::WidgetKind::Cursor {
                            let mut warnings = Vec::new();
                            let mut ov = Vec::new();
                            let e = spawn::spawn_widget(
                                &mut commands,
                                id,
                                child_def,
                                child_def
                                    .runtime_key
                                    .as_deref()
                                    .unwrap_or(&format!("#cursor{i}")),
                                spawn::Inherited {
                                    color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                                    font_size: 16.0,
                                },
                                &mut warnings,
                                &mut ov,
                                true,
                            );
                            cursor_overlays.push(e);
                            cursor_overlays.extend(ov);
                        }
                    }
                    if !cursor_overlays.is_empty() {
                        commands.entity(wrapper).add_children(&cursor_overlays);
                    }

                    // Despawn unused old entities (except wrapper/new content/despawned descendants).
                    for (k, e) in &existing {
                        if *e == wrapper || used.contains(e) || despawned.contains(e) {
                            continue;
                        }
                        // if it was part of old tree but not reused, despawn once
                        if old_defs.contains_key(k) {
                            collect_subtree(*e, &children_q, &mut despawned);
                            commands.entity(*e).despawn();
                        }
                    }

                    let dirty_paths = rt.last_eval_dirty_count;
                    let windowed_vfor_cache_hits = rt.last_eval_stats.windowed_vfor_cache_hits;
                    let windowed_vfor_cache_misses = rt.last_eval_stats.windowed_vfor_cache_misses;
                    rt.eval_root = Some(new_eval);
                    rt.root_entity = Some(wrapper);
                    ui.roots.insert(id.clone(), wrapper);
                    ui.runtimes.insert(id.clone(), rt);
                    tracing::debug!(
                        target: "ui.perf",
                        screen = %id,
                        patch_count,
                        apply_ms,
                        eval_ms,
                        reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0,
                        total_ms = started.elapsed().as_secs_f64() * 1000.0,
                        existing_count,
                        used_count = used.len(),
                        old_nodes,
                        new_nodes,
                        reason = eval_reason,
                        full_eval,
                        dirty_paths,
                        windowed_vfor_cache_hits,
                        windowed_vfor_cache_misses,
                        "ui patch reconciled"
                    );
                } else {
                    // Could not locate content root; fall back to remount.
                    tracing::debug!(
                        target: "ui.perf",
                        screen = %id,
                        patch_count,
                        apply_ms,
                        eval_ms,
                        existing_count,
                        old_nodes,
                        new_nodes,
                        "ui patch falling back to remount"
                    );
                    remount_screen(&mut commands, &mut ui, id, new_eval, rt);
                }
            }
            ServerMessage::UiHide { id } => ui.hide(&mut commands, id),
            ServerMessage::UiShow { id, version } => {
                let version = *version;
                // Server guarantees xml+state unchanged since we last got
                // them: restore the cached copy when we have one, else ask
                // for a full resync (cache evicted / never mounted here).
                let show_started = Instant::now();
                if ui.roots.contains_key(id) {
                    tracing::debug!(
                        target: "ui.perf",
                        screen = %id,
                        "ui show ignored (already open)"
                    );
                    continue;
                }
                if !ui.roots.contains_key(id) && ui.roots.len() >= UI_MAX_OPEN {
                    warn!("ui: too many open screens, ignoring ui_show `{id}`");
                    continue;
                }
                let restored = ui
                    .cached_xml(id)
                    .is_some()
                    .then(|| ui.take_cached_for_restore(&mut commands, id));
                match restored.flatten() {
                    Some(mut cached) => {
                        let xml = cached.xml.clone();
                        if version != 0
                            && cached.runtime.version != 0
                            && cached.runtime.version != version
                        {
                            tracing::debug!(target: "ui.perf", screen = %id, cached_version=cached.runtime.version, expected=version, "ui show version mismatch, requesting resync");
                            // keep cache entry? no, it's stale/untrusted; drop active handle and resync
                            ui.cached.insert(id.clone(), cached);
                            ui.evict_cache_entry(&mut commands, id);
                            outgoing.write(crate::net::OutgoingPacket::reliable(
                                exsolis_common::ClientMessage::UiResyncRequest { id: id.clone() },
                            ));
                            continue;
                        }
                        match cached.runtime.eval_root.clone() {
                            Some(old_eval) => {
                                if version != 0 {
                                    cached.runtime.version = version;
                                }
                                ui.activate_restored(id, &xml, cached, old_eval);
                                info!(
                                    target: "ui.perf",
                                    screen = %id,
                                    version,
                                    total_ms = show_started.elapsed().as_secs_f64() * 1000.0,
                                    cache_hit = true,
                                    at_ms = exsolis_common::epoch_ms(),
                                    "ui mounted (UiShow cache restore)"
                                );
                            }
                            None => {
                                commands.entity(cached.root).despawn();
                                outgoing.write(crate::net::OutgoingPacket::reliable(
                                    exsolis_common::ClientMessage::UiResyncRequest {
                                        id: id.clone(),
                                    },
                                ));
                            }
                        }
                    }
                    None => {
                        tracing::debug!(
                            target: "ui.perf",
                            screen = %id,
                            at_ms = exsolis_common::epoch_ms(),
                            "ui show without cached copy, requesting resync"
                        );
                        outgoing.write(crate::net::OutgoingPacket::reliable(
                            exsolis_common::ClientMessage::UiResyncRequest { id: id.clone() },
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}

fn handle_virtual_scroll_range_changes(
    changed: Query<
        (
            &spawn::UiElement,
            &spawn::UiVirtualList,
            &bevy_ui::ComputedNode,
            &bevy_ui::ScrollPosition,
        ),
        (
            Changed<spawn::UiVirtualList>,
            With<spawn::UiVirtualChildren>,
        ),
    >,
    mut ui: ResMut<UiManager>,
    mut commands: Commands,
    mut texts: Query<(
        &mut bevy_ui::prelude::Text,
        &mut bevy_text::TextColor,
        &mut bevy_text::TextFont,
    )>,
    mut images: Query<&mut spawn::UiImageSrc>,
    mut bgs: Query<&mut bevy_ui::BackgroundColor>,
    mut borders: Query<&mut bevy_ui::BorderColor>,
    mut nodes: Query<&mut bevy_ui::Node>,
    elements: Query<(Entity, &spawn::UiElement)>,
    click_actions: Query<&spawn::UiClickAction>,
    enter_actions: Query<&spawn::UiPointerEnterAction>,
    leave_actions: Query<&spawn::UiPointerLeaveAction>,
    hover_styles: Query<&spawn::UiHoverStyle>,
    drag_q: DragQueries,
    virtual_lists: Query<&spawn::UiVirtualList>,
    children_q: Query<&bevy_ecs::hierarchy::Children>,
) {
    // Collect affected screens (edge-triggered by Changed<UiVirtualList>).
    let mut affected: HashMap<String, Vec<(String, runtime::VirtualWindowHint)>> =
        HashMap::default();
    for (el, virt, computed, scroll_pos) in &changed {
        if !ui.runtimes.contains_key(&el.ui_id) {
            continue;
        }
        let viewport_h = computed.size().y * computed.inverse_scale_factor;
        let scroll_y = scroll_pos.y.max(0.0);
        tracing::debug!(
            target: "ui.perf",
            screen = %el.ui_id,
            start = virt.visible_start,
            end = virt.visible_end,
            total = virt.item_count,
            scroll_y,
            viewport_h,
            elapsed_ms = 0.0f64,
            "ui virtual window range changed"
        );
        let hint = runtime::VirtualWindowHint {
            scroll_y,
            viewport_h,
        };
        affected
            .entry(el.ui_id.clone())
            .or_default()
            .push((el.runtime_key.clone(), hint));
    }
    if affected.is_empty() {
        return;
    }

    for (ui_id, hints) in affected {
        let Some(mut rt) = ui.runtimes.remove(&ui_id) else {
            continue;
        };
        for (key, hint) in hints {
            rt.set_virtual_window_hint(key, hint);
        }

        let old_eval = match rt.eval_root.clone() {
            Some(e) => e,
            None => {
                ui.runtimes.insert(ui_id, rt);
                continue;
            }
        };
        let eval_started = Instant::now();
        let new_eval = match rt.evaluate() {
            Ok(r) => r,
            Err(e) => {
                warn!("ui `{ui_id}` scroll-range eval failed: {e}; hiding");
                ui.despawn_active(&mut commands, &ui_id);
                ui.evict_cache_entry(&mut commands, &ui_id);
                continue;
            }
        };
        let eval_ms = eval_started.elapsed().as_secs_f64() * 1000.0;

        let Some(wrapper) = ui.roots.get(&ui_id).copied() else {
            remount_screen(&mut commands, &mut ui, &ui_id, new_eval, rt);
            continue;
        };

        if new_eval == old_eval {
            rt.eval_root = Some(new_eval);
            ui.roots.insert(ui_id.clone(), wrapper);
            ui.runtimes.insert(ui_id.clone(), rt);
            continue;
        }

        let reconcile_started = Instant::now();
        let mut existing: HashMap<String, Entity> = HashMap::default();
        collect_entities_by_key(wrapper, &ui_id, &elements, &children_q, &mut existing);
        let mut old_defs: HashMap<String, &parse::WidgetDef> = HashMap::default();
        flatten_defs_by_runtime_key(&old_eval, &mut old_defs);
        let mut used: HashSet<Entity> = HashSet::new();
        let content_key = old_eval.runtime_key.clone().unwrap_or_default();
        let content_entity = existing.get(&content_key).copied();

        if let Some(content_entity) = content_entity {
            let new_content_entity = realize_node(
                &mut commands,
                &ui_id,
                &new_eval,
                spawn::Inherited {
                    color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                    font_size: 16.0,
                },
                &existing,
                &old_defs,
                &mut used,
                &mut texts,
                &mut images,
                &mut bgs,
                &mut borders,
                &mut nodes,
                &elements,
                &click_actions,
                &enter_actions,
                &leave_actions,
                &hover_styles,
                &drag_q.draggables,
                &drag_q.droppables,
                &virtual_lists,
                &children_q,
            );
            let mut despawned: HashSet<Entity> = HashSet::new();
            if new_content_entity != content_entity {
                collect_subtree(content_entity, &children_q, &mut despawned);
                commands.entity(content_entity).despawn();
                commands
                    .entity(wrapper)
                    .insert_children(0, &[new_content_entity]);
            }
            used.insert(new_content_entity);

            if let Ok(wrapper_children) = children_q.get(wrapper) {
                for child in wrapper_children.iter() {
                    if child == new_content_entity || despawned.contains(&child) {
                        continue;
                    }
                    collect_subtree(child, &children_q, &mut despawned);
                    commands.entity(child).despawn();
                }
            }

            let mut cursor_overlays: Vec<Entity> = Vec::new();
            for (i, child_def) in new_eval.children.iter().enumerate() {
                if child_def.kind == parse::WidgetKind::Cursor {
                    let mut warnings = Vec::new();
                    let mut ov = Vec::new();
                    let e = spawn::spawn_widget(
                        &mut commands,
                        &ui_id,
                        child_def,
                        child_def
                            .runtime_key
                            .as_deref()
                            .unwrap_or(&format!("#cursor{i}")),
                        spawn::Inherited {
                            color: bevy_color::Color::srgb(1.0, 1.0, 1.0),
                            font_size: 16.0,
                        },
                        &mut warnings,
                        &mut ov,
                        true,
                    );
                    cursor_overlays.push(e);
                    cursor_overlays.extend(ov);
                }
            }
            if !cursor_overlays.is_empty() {
                commands.entity(wrapper).add_children(&cursor_overlays);
            }

            for (k, e) in &existing {
                if *e == wrapper || used.contains(e) || despawned.contains(e) {
                    continue;
                }
                if old_defs.contains_key(k) {
                    collect_subtree(*e, &children_q, &mut despawned);
                    commands.entity(*e).despawn();
                }
            }

            let windowed_vfor_cache_hits = rt.last_eval_stats.windowed_vfor_cache_hits;
            let windowed_vfor_cache_misses = rt.last_eval_stats.windowed_vfor_cache_misses;
            rt.eval_root = Some(new_eval);
            rt.root_entity = Some(wrapper);
            ui.roots.insert(ui_id.clone(), wrapper);
            ui.runtimes.insert(ui_id.clone(), rt);
            tracing::debug!(
                target: "ui.perf",
                screen = %ui_id,
                eval_ms,
                reconcile_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0,
                reason = "scroll_range",
                full_eval = true,
                dirty_paths = 0usize,
                windowed_vfor_cache_hits,
                windowed_vfor_cache_misses,
                at_ms = exsolis_common::epoch_ms(),
                "ui virtual window reconciled"
            );
        } else {
            warn!("ui `{ui_id}`: scroll-range reconcile could not locate content root, remounting");
            remount_screen(&mut commands, &mut ui, &ui_id, new_eval, rt);
        }
    }
}

fn hide_on_disconnect(
    connected: Res<NetConnected>,
    mut ui: ResMut<UiManager>,
    mut commands: Commands,
) {
    if connected.is_changed() && !connected.get() {
        // hide_remote() clears non-loopback active/cached screens; preserve loopback dev UI.
        ui.hide_remote(&mut commands);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_node_layout_attr_resolution_changes_for_width() {
        // zj1 guard: style resolution reflects changed layout attrs; reconcile reapplies Node.
        let mut old_attrs = parse::Attrs::default();
        old_attrs.insert("width".into(), "10".into());
        old_attrs.insert("height".into(), "12".into());
        let mut new_attrs = parse::Attrs::default();
        new_attrs.insert("width".into(), "20".into());
        new_attrs.insert("height".into(), "12".into());
        let mut warnings = Vec::new();
        let old = style::resolve(parse::WidgetKind::Div, &old_attrs, &mut warnings);
        let new = style::resolve(parse::WidgetKind::Div, &new_attrs, &mut warnings);
        assert_eq!(old.node.width, bevy_ui::Val::Px(10.0));
        assert_eq!(new.node.width, bevy_ui::Val::Px(20.0));
        assert_eq!(new.node.height, bevy_ui::Val::Px(12.0));
    }

    #[test]
    fn cache_opt_in_attr_is_detected() {
        let parsed = parse::parse_ui(r#"<div cache="true"></div>"#).unwrap();
        assert!(UiManager::is_cacheable_template(&parsed.root));
        let parsed_lru = parse::parse_ui(r#"<div cache="lru"></div>"#).unwrap();
        assert!(UiManager::is_cacheable_template(&parsed_lru.root));
        let parsed_no = parse::parse_ui(r#"<div></div>"#).unwrap();
        assert!(!UiManager::is_cacheable_template(&parsed_no.root));
    }

    #[test]
    fn cache_order_tracks_lru() {
        let mut ui = UiManager::default();
        ui.touch_cache_order("a");
        ui.touch_cache_order("b");
        ui.touch_cache_order("a");
        assert_eq!(
            ui.cache_order,
            std::collections::VecDeque::from(vec!["b".to_owned(), "a".to_owned()])
        );
        let removed = ui.remove_cache_entry("b");
        assert!(removed.is_none());
        assert_eq!(
            ui.cache_order,
            std::collections::VecDeque::from(vec!["a".to_owned()])
        );
    }
}
