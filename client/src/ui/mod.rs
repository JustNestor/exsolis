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

use std::collections::{HashMap, HashSet};

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_input::{ButtonInput, keyboard::KeyCode, mouse::MouseButton};
use bevy_log::{info, warn};
use bevy_ui::Interaction;
use bevy_window::{CursorGrabMode, CursorOptions, PrimaryWindow};
use exsolis_common::{ServerMessage, UI_MAX_ID_LEN, UI_MAX_OPEN};

use crate::net::{GameplaySet, IncomingPacket, NetConnected};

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

    /// Legacy compat for local/dev tools.
    pub fn show(&mut self, commands: &mut Commands, ui_id: &str, xml: &str) {
        self.mount(commands, ui_id, xml, exsolis_common::UiValue::object());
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
        let parsed = match parse::parse_ui(xml) {
            Ok(p) => p,
            Err(e) => {
                warn!("ui `{ui_id}`: {e}; keeping previous version");
                return;
            }
        };

        let mut rt = runtime::ScreenRuntime::new(parsed.root.clone(), state);
        let eval_root = match rt.evaluate() {
            Ok(r) => r,
            Err(e) => {
                warn!("ui `{ui_id}` eval failed: {e}; keeping previous version");
                return;
            }
        };

        self.hide(commands, ui_id);
        let eval_parsed = parse::ParsedUi {
            root: eval_root.clone(),
            warnings: Vec::new(),
        };
        let root = spawn::spawn_ui(commands, ui_id, &eval_parsed);
        rt.eval_root = Some(eval_root);
        rt.root_entity = Some(root);
        self.roots.insert(ui_id.to_owned(), root);
        self.runtimes.insert(ui_id.to_owned(), rt);
        if parsed.root.attrs.get("modal").is_some_and(|v| v == "true") {
            self.modal.insert(ui_id.to_owned());
        }
        info!("ui `{ui_id}` mounted");
    }

    pub fn hide_remote(&mut self, commands: &mut Commands) {
        let ids: Vec<String> = self
            .roots
            .keys()
            .filter(|id| !id.starts_with(LOOPBACK_UI_PREFIX))
            .cloned()
            .collect();
        for id in ids {
            self.hide(commands, &id);
        }
    }

    pub fn hide(&mut self, commands: &mut Commands, ui_id: &str) {
        self.modal.remove(ui_id);
        self.runtimes.remove(ui_id);
        if let Some(root) = self.roots.remove(ui_id) {
            commands.entity(root).despawn();
        }
    }

    pub fn hide_all(&mut self, commands: &mut Commands) {
        self.modal.clear();
        self.runtimes.clear();
        for (_, root) in self.roots.drain() {
            commands.entity(root).despawn();
        }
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
) {
    let Ok(mut cursor) = windows.single_mut() else {
        return;
    };
    let mut closed_by_esc = false;

    if keys.just_pressed(KeyCode::Escape) {
        if ui.has_client_modal() {
            client_ui::mount_main_menu(&mut out);
        } else if ui.has_remote_modal() {
            ui.close_remote_modals(&mut commands);
            release(&mut cursor);
            closed_by_esc = true;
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
    } else if *had_modal && !closed_by_esc {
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
                    remember_scroll,
                    restore_scroll,
                    events::update_hover_styles,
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
    mut ui: ResMut<UiManager>,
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
    children_q: &Query<&bevy_ecs::hierarchy::Children>,
) -> Entity {
    let key = def.runtime_key.clone().unwrap_or_default();
    if let Some(&entity) = existing.get(&key) {
        if let Some(old_def) = old_defs.get(&key) {
            if old_def.kind == def.kind {
                let mut warnings = Vec::new();
                let resolved = style::resolve(def.kind, &def.attrs, &mut warnings);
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

                if !interaction_shape_changed {
                    used.insert(entity);
                    update_entity_visuals(entity, def, texts, images, bgs, borders, nodes_q);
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
                            children_q,
                        );
                        desired.push(child_e);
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
    ui.hide(commands, ui_id);
    let parsed = parse::ParsedUi {
        root: new_eval.clone(),
        warnings: Vec::new(),
    };
    let root = spawn::spawn_ui(commands, ui_id, &parsed);
    rt.eval_root = Some(new_eval);
    rt.root_entity = Some(root);
    ui.roots.insert(ui_id.to_owned(), root);
    ui.runtimes.insert(ui_id.to_owned(), rt);
    if old_modal {
        ui.modal.insert(ui_id.to_owned());
    }
}

fn handle_ui_packets(
    mut incoming: MessageReader<IncomingPacket>,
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
    draggables: Query<&drag::Draggable>,
    droppables: Query<&drag::Droppable>,
    children_q: Query<&bevy_ecs::hierarchy::Children>,
) {
    for IncomingPacket(msg) in incoming.read() {
        match msg {
            ServerMessage::UiMount { id, xml, state } => {
                ui.mount(&mut commands, id, xml, state.clone());
            }
            ServerMessage::UiPatch { id, patches } => {
                let Some(mut rt) = ui.runtimes.remove(id) else {
                    warn!("ui `{id}`: patch for unknown screen");
                    continue;
                };
                let old_eval = match rt.eval_root.clone() {
                    Some(e) => e,
                    None => {
                        warn!("ui `{id}`: patch for screen without eval root");
                        ui.runtimes.insert(id.clone(), rt);
                        continue;
                    }
                };
                for p in patches {
                    runtime::apply_patch(&mut rt.state, p);
                }
                let new_eval = match rt.evaluate() {
                    Ok(r) => r,
                    Err(e) => {
                        warn!("ui `{id}` patch eval failed: {e}; hiding");
                        ui.hide(&mut commands, id);
                        continue;
                    }
                };

                let Some(wrapper) = ui.roots.get(id).copied() else {
                    // No mounted root; fall back to remount.
                    remount_screen(&mut commands, &mut ui, id, new_eval, rt);
                    continue;
                };

                // Collect existing entities for this screen.
                let mut existing: HashMap<String, Entity> = HashMap::new();
                collect_entities_by_key(wrapper, id, &elements, &children_q, &mut existing);
                let mut old_defs: HashMap<String, &parse::WidgetDef> = HashMap::new();
                flatten_defs_by_runtime_key(&old_eval, &mut old_defs);
                let mut used: HashSet<Entity> = HashSet::new();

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
                        &draggables,
                        &droppables,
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

                    rt.eval_root = Some(new_eval);
                    rt.root_entity = Some(wrapper);
                    ui.roots.insert(id.clone(), wrapper);
                    ui.runtimes.insert(id.clone(), rt);
                } else {
                    // Could not locate content root; fall back to remount.
                    remount_screen(&mut commands, &mut ui, id, new_eval, rt);
                }
            }
            ServerMessage::UiHide { id } => ui.hide(&mut commands, id),
            _ => {}
        }
    }
}

fn hide_on_disconnect(
    connected: Res<NetConnected>,
    mut ui: ResMut<UiManager>,
    mut commands: Commands,
) {
    if connected.is_changed() && !connected.get() {
        ui.hide_remote(&mut commands);
    }
}
