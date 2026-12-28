//! `ParsedUi` -> `bevy_ui` entity subtree.
//!
//! Every mounted screen looks like:
//!
//! ```text
//! UiRoot (full-screen wrapper, click-through, anchors the content)
//! └── XML root widget
//!     └── ...
//! ```
//!
//! `color` and `font-size` are inherited down the tree like CSS.

use bevy_color::Color;
use bevy_ecs::observer::On;
use bevy_ecs::prelude::*;
use bevy_log::warn;
use bevy_math::Vec2;
use bevy_picking::events::{Pointer, Scroll};
use bevy_picking::prelude::*;
use bevy_text::{TextColor, TextFont};
use bevy_ui::prelude::*;
use bevy_ui::{GlobalZIndex, Interaction};
use bevy_window::{PrimaryWindow, Window};

use crate::ui::events::{on_ui_pointer_enter, on_ui_pointer_leave};

use super::drag::{
    DragGroup, Draggable, Droppable, on_drag_drop, on_drag_end, on_drag_move, on_drag_start,
};
use super::events::on_ui_click;
use super::img_assets;
use super::parse::{ParsedUi, WidgetDef, WidgetKind};
use super::style::{self, ResolvedStyle};

const DEFAULT_TEXT_COLOR: Color = Color::srgb(1.0, 1.0, 1.0);
const DEFAULT_FONT_SIZE: f32 = 16.0;
/// Above the world, below any future debug overlay.
const UI_Z: i32 = 100;

/// Marks the wrapper entity of one mounted screen.
#[derive(Component, Debug, Clone)]
pub struct UiRoot {
    pub ui_id: String,
}

/// Attached to every widget: which screen and which element it is.
#[derive(Component, Debug, Clone)]
pub struct UiElement {
    pub ui_id: String,
    pub element_id: String,
    /// Stable identity for reactive reconciliation.
    pub runtime_key: String,
}

/// From `on-click` / `data`.
#[derive(Component, Debug, Clone)]
pub struct UiClickAction {
    pub primary: Option<String>,
    pub secondary: Option<String>,
    pub data: Option<String>,
}

#[derive(Component, Debug, Clone)]
pub struct UiPointerEnterAction {
    pub action: String,
    pub data: Option<String>,
}

/// From `on-pointer-leave` (or `on-pointer-left`) / `data`.
#[derive(Component, Debug, Clone)]
pub struct UiPointerLeaveAction {
    pub action: String,
    pub data: Option<String>,
}

/// Button background per interaction state (see `events::update_hover_styles`).
#[derive(Component, Debug, Clone, Copy)]
pub struct UiHoverStyle {
    pub normal: Color,
    pub hover: Color,
    pub pressed: Color,
}

/// On `<img>` widgets whose file was found: which `assets/ui/` file to draw.
/// `render_bridge` uploads it to the GPU once per distinct `src`.
#[derive(Component, Debug, Clone)]
pub struct UiImageSrc {
    pub src: String,
}

#[derive(Component, Debug, Clone, Copy)]
pub struct UiScrollArea;

/// Marker for scroll areas that window their children (virtual list).
#[derive(Component, Copy, Clone, Debug, PartialEq)]
pub struct UiVirtualList {
    pub item_count: usize,
    pub item_height: f32,
    pub overscan: usize,
    pub viewport_items: usize,
    pub visible_start: usize,
    pub visible_end: usize,
}

impl Default for UiVirtualList {
    fn default() -> Self {
        Self {
            item_count: 0,
            item_height: 0.0,
            overscan: 2,
            viewport_items: 0,
            visible_start: 0,
            visible_end: 0,
        }
    }
}

/// Windowed child defs for a virtualized scroll container (Option A).
/// `defs` contains only the currently materialized window; spacers preserve extent.
#[derive(Component, Clone, Debug)]
pub struct UiVirtualChildren {
    pub ui_id: String,
    pub defs: Vec<WidgetDef>,
    pub total_count: usize,
    pub window_start: usize,
    pub window_end: usize,
    pub inherited_color: Color,
    pub inherited_font_size: f32,
    /// Bumped when defs/content are refreshed so window sync can detect stale rows.
    pub generation: u64,
}

/// Tracks last materialized window to avoid rebuilding every frame.
#[derive(Component, Clone, Debug, Default, PartialEq, Eq)]
pub struct UiVirtualWindowState {
    pub start: usize,
    pub end: usize,
    pub total: usize,
    pub generation: u64,
}

/// Stable-ish content fingerprint for virtualized defs so row refreshes can
/// detect changes even when the visible range/total is unchanged.
pub fn virtual_defs_generation(defs: &[WidgetDef]) -> u64 {
    use std::hash::{Hash, Hasher};
    fn hash_def<H: Hasher>(h: &mut H, def: &WidgetDef) {
        std::mem::discriminant(&def.kind).hash(h);
        for f in [
            &def.id,
            &def.on_click,
            &def.on_secondary_click,
            &def.on_pointer_enter,
            &def.on_pointer_leave,
            &def.data,
            &def.src,
            &def.alt,
            &def.text,
            &def.v_if,
            &def.v_for,
            &def.key_expr,
            &def.runtime_key,
        ] {
            f.hash(h);
        }
        if let Some(m) = &def.virtual_window {
            (m.total_count, m.window_start, m.window_end).hash(h);
        }
        // Attrs is a HashMap (iteration order is randomized): sort keys so
        // equal content hashes equal.
        let mut keys: Vec<&String> = def.attrs.keys().collect();
        keys.sort();
        keys.len().hash(h);
        for k in keys {
            k.hash(h);
            def.attrs[k.as_str()].hash(h);
        }
        def.children.len().hash(h);
        for child in &def.children {
            hash_def(h, child);
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    defs.len().hash(&mut hasher);
    for def in defs {
        hash_def(&mut hasher, def);
    }
    hasher.finish()
}

#[derive(Component, Clone, Copy, Debug)]
pub struct UiVirtualSpacer {
    pub top: bool,
}

#[derive(Component, Clone, Copy, Debug)]
pub struct UiVirtualItem;

/// Pure helper for computing the visible item index window with overscan.
pub fn compute_virtual_range(
    item_count: usize,
    item_height: f32,
    viewport_size: f32,
    scroll_offset: f32,
    overscan: usize,
) -> (usize, usize, usize) {
    crate::ui::runtime::compute_virtual_range(
        item_count,
        item_height,
        viewport_size,
        scroll_offset,
        overscan,
    )
}

pub fn update_virtual_lists(
    mut lists: Query<(
        &Node,
        &ComputedNode,
        &bevy_ui::ScrollPosition,
        &Children,
        &mut UiVirtualList,
        Option<&UiVirtualChildren>,
    )>,
    child_nodes: Query<(
        &ComputedNode,
        Option<&UiScrollbarRail>,
        Option<&UiVirtualSpacer>,
    )>,
) {
    for (node, computed, scroll_pos, children, mut virt, virtual_children) in &mut lists {
        // For real windowed lists, item count comes from metadata (Option A).
        let mut item_count = virtual_children.map(|v| v.total_count).unwrap_or(0usize);
        let mut first_item_height = 0.0;
        let mut first_item_width = 0.0;

        if virtual_children.is_none() {
            item_count = 0;
            for &child in children {
                if let Ok((child_comp, rail, spacer)) = child_nodes.get(child) {
                    if rail.is_none() && spacer.is_none() {
                        item_count += 1;
                        if first_item_height <= 0.0 {
                            let h = child_comp.size().y * child_comp.inverse_scale_factor;
                            if h > 0.0 {
                                first_item_height = h;
                            }
                        }
                        if first_item_width <= 0.0 {
                            let w = child_comp.size().x * child_comp.inverse_scale_factor;
                            if w > 0.0 {
                                first_item_width = w;
                            }
                        }
                    }
                }
            }
        }

        let mut next = *virt;
        next.item_count = item_count;
        if item_count == 0 {
            next.viewport_items = 0;
            next.visible_start = 0;
            next.visible_end = 0;
            if *virt != next {
                *virt = next;
            }
            continue;
        }

        let is_horizontal =
            node.overflow.x == OverflowAxis::Scroll && node.overflow.y != OverflowAxis::Scroll;

        if is_horizontal {
            let col_gap = match node.column_gap {
                Val::Px(g) => g,
                _ => 0.0,
            };
            if next.item_height <= 0.0 && first_item_width > 0.0 {
                next.item_height = first_item_width + col_gap;
            }

            let viewport_w = computed.size().x * computed.inverse_scale_factor;
            let (vp_items, v_start, v_end) = compute_virtual_range(
                item_count,
                next.item_height,
                viewport_w,
                scroll_pos.x,
                next.overscan,
            );
            next.viewport_items = vp_items;
            next.visible_start = v_start;
            next.visible_end = v_end;
        } else {
            let row_gap = match node.row_gap {
                Val::Px(g) => g,
                _ => 0.0,
            };
            if next.item_height <= 0.0 && first_item_height > 0.0 {
                next.item_height = first_item_height + row_gap;
            }

            let viewport_h = computed.size().y * computed.inverse_scale_factor;
            let (vp_items, v_start, v_end) = compute_virtual_range(
                item_count,
                next.item_height,
                viewport_h,
                scroll_pos.y,
                next.overscan,
            );
            next.viewport_items = vp_items;
            next.visible_start = v_start;
            next.visible_end = v_end;
        }

        // Edge-triggered: only mutate when real range/size inputs changed.
        if *virt != next {
            *virt = next;
        }
    }
}

fn spawn_virtual_spacer(commands: &mut Commands, height: f32, top: bool) -> Entity {
    commands
        .spawn((
            Node {
                width: Val::Percent(100.0),
                height: Val::Px(height.max(0.0)),
                flex_shrink: 0.0,
                ..Default::default()
            },
            UiVirtualSpacer { top },
            Pickable::IGNORE,
            Name::new(if top {
                "ui-virtual-spacer-top"
            } else {
                "ui-virtual-spacer-bottom"
            }),
        ))
        .id()
}

fn despawn_recursive(commands: &mut Commands, entity: Entity, children_q: &Query<&Children>) {
    // Bevy despawn() is recursive in this project; keep helper as a single
    // place to despawn virtualized subtrees.
    let _ = children_q;
    commands.entity(entity).despawn();
}

pub fn sync_virtual_list_windows(
    mut commands: Commands,
    mut lists: Query<(
        Entity,
        &UiElement,
        &UiVirtualList,
        &UiVirtualChildren,
        &mut UiVirtualWindowState,
        Option<&Children>,
    )>,
    mut spacer_nodes: Query<&mut Node, With<UiVirtualSpacer>>,
    child_meta: Query<(
        Option<&UiVirtualSpacer>,
        Option<&UiScrollbarRail>,
        Option<&UiVirtualItem>,
    )>,
    children_q: Query<&Children>,
) {
    for (entity, element, virt, vchildren, mut state, children) in &mut lists {
        let _materialize_started = std::time::Instant::now();
        if virt.item_height <= 0.0 {
            continue;
        }
        let total = vchildren.total_count;
        let start = vchildren.window_start.min(total);
        let end = vchildren.window_end.min(total).max(start);
        let desired = UiVirtualWindowState {
            start,
            end,
            total,
            generation: vchildren.generation,
        };
        if *state == desired {
            let mut item_count = 0usize;
            let mut top_spacer_seen = false;
            let mut bottom_spacer_seen = false;
            if let Some(children) = children {
                for child in children.iter() {
                    if let Ok((spacer, _, item)) = child_meta.get(child) {
                        if item.is_some() {
                            item_count += 1;
                        }
                        if let Some(spacer) = spacer {
                            if spacer.top {
                                top_spacer_seen = true;
                            } else {
                                bottom_spacer_seen = true;
                            }
                        }
                    }
                }
            }
            let missing_materialized = item_count != vchildren.defs.len()
                || !top_spacer_seen
                || !bottom_spacer_seen;
            if !missing_materialized {
                // Keep spacer heights accurate even when range unchanged.
                if let Some(children) = children {
                    let top_h = (start as f32) * virt.item_height;
                    let bottom_h = ((total.saturating_sub(end)) as f32) * virt.item_height;
                    for child in children.iter() {
                        if let Ok((spacer, _, _)) = child_meta.get(child) {
                            if let Some(spacer) = spacer {
                                let h =
                                    Val::Px(if spacer.top { top_h } else { bottom_h }.max(0.0));
                                if let Ok(mut node) = spacer_nodes.get_mut(child) {
                                    if node.height != h {
                                        node.height = h;
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            // State says "up to date" but materialized rows/spacers are missing
            // (can happen after reconcile paths that preserve state). Rebuild below.
        }

        // Remove previous virtualized content (spacers + virtual items), keep scrollbars.
        if let Some(children) = children {
            for child in children.iter() {
                if let Ok((spacer, rail, item)) = child_meta.get(child) {
                    if rail.is_none() && (spacer.is_some() || item.is_some()) {
                        despawn_recursive(&mut commands, child, &children_q);
                    }
                }
            }
        }

        let top_h = (start as f32) * virt.item_height;
        let bottom_h = ((total.saturating_sub(end)) as f32) * virt.item_height;
        let top_spacer = spawn_virtual_spacer(&mut commands, top_h, true);
        let bottom_spacer = spawn_virtual_spacer(&mut commands, bottom_h, false);

        // Option A: defs are window-only; spawn as-is.
        let mut spawned: Vec<Entity> = Vec::with_capacity(vchildren.defs.len() + 2);
        spawned.push(top_spacer);
        let inherited = Inherited {
            color: vchildren.inherited_color,
            font_size: vchildren.inherited_font_size,
        };
        for def in &vchildren.defs {
            let mut warnings = Vec::new();
            let mut cursor_overlays = Vec::new();
            let key = def.runtime_key.clone().unwrap_or_default();
            let child = spawn_widget(
                &mut commands,
                &vchildren.ui_id,
                def,
                &key,
                inherited,
                &mut warnings,
                &mut cursor_overlays,
                false,
            );
            commands.entity(child).insert(UiVirtualItem);
            spawned.push(child);
            // Cursor overlays are rare in virtualized rows; if present, attach as normal children.
            for ov in cursor_overlays {
                commands.entity(ov).insert(UiVirtualItem);
                spawned.push(ov);
            }
            for w in warnings {
                warn!("ui `{}`: {w}", vchildren.ui_id);
            }
        }
        spawned.push(bottom_spacer);

        // Insert before scrollbars so rails remain last (they were kept).
        commands.entity(entity).insert_children(0, &spawned);
        let changed = state.start != desired.start
            || state.end != desired.end
            || state.total != desired.total
            || state.generation != desired.generation;
        *state = desired;
        if changed {
            tracing::debug!(
                target: "ui.perf",
                screen = %element.ui_id,
                start = state.start,
                end = state.end,
                total = state.total,
                generation = state.generation,
                defs = vchildren.defs.len(),
                materialize_ms = _materialize_started.elapsed().as_secs_f64() * 1000.0,
                at_ms = exsolis_common::epoch_ms(),
                "ui virtual window materialized"
            );
        }
    }
}

#[derive(Component, Debug, Clone, Copy)]
pub struct UiCursorWidget;

pub fn update_cursor_widgets(
    windows: Query<&Window, With<PrimaryWindow>>,
    mut cursors: Query<&mut Node, With<UiCursorWidget>>,
) {
    let Ok(window) = windows.single() else {
        return;
    };
    let Some(position) = window.cursor_position() else {
        return;
    };
    for mut node in &mut cursors {
        let (x, y) = (Val::Px(position.x), Val::Px(position.y));
        if node.left != x || node.top != y {
            node.left = x;
            node.top = y;
        }
    }
}

#[derive(Component, Debug, Clone, Copy)]
pub struct UiScrollbarThumb {
    pub area: Entity,
    pub horizontal: bool,
}

#[derive(Component, Debug, Clone, Copy)]
pub struct UiScrollbarRail {
    pub area: Entity,
}

pub fn update_scrollbar_thumbs(
    mut bars: Query<(
        &mut Node,
        Option<&UiScrollbarThumb>,
        Option<&UiScrollbarRail>,
    )>,
    areas: Query<(&ComputedNode, &bevy_ui::ScrollPosition)>,
) {
    for (mut node, thumb, rail) in &mut bars {
        let Some(area) = thumb
            .map(|thumb| thumb.area)
            .or_else(|| rail.map(|rail| rail.area))
        else {
            continue;
        };
        let Ok((computed, position)) = areas.get(area) else {
            continue;
        };
        if rail.is_some() {
            // The parent scroll offset moves every child; offset the rail by
            // the same amount so it stays pinned to the viewport edge.
            if node.right == Val::Auto {
                node.left = Val::Px(position.x);
            }
            node.top = Val::Px(position.y);
            continue;
        }
        let Some(thumb) = thumb else { continue };
        let visible_size = computed.size() * computed.inverse_scale_factor;
        let content = computed.content_size() * computed.inverse_scale_factor;
        let (visible, content, offset) = if thumb.horizontal {
            (visible_size.x, content.x, position.x)
        } else {
            (visible_size.y, content.y, position.y)
        };
        let range = (content - visible).max(0.0);
        let ratio = if content > 0.0 {
            (visible / content).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let track = visible;
        let length = (track * ratio).max(18.0).min(track);
        let travel = (track - length).max(0.0);
        let offset = if range > 0.0 {
            offset / range * travel
        } else {
            0.0
        };
        if thumb.horizontal {
            node.width = Val::Px(length);
            node.left = Val::Px(offset);
        } else {
            node.height = Val::Px(length);
            node.top = Val::Px(offset);
        }
    }
}

fn spawn_scrollbar(
    commands: &mut Commands,
    area: Entity,
    horizontal: bool,
    thumb_color: Color,
    track_color: Color,
) -> Entity {
    let rail = if horizontal {
        Node {
            position_type: PositionType::Absolute,
            left: Val::Px(0.0),
            top: Val::Px(0.0),
            width: Val::Percent(100.0),
            height: Val::Px(6.0),
            ..Default::default()
        }
    } else {
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(0.0),
            right: Val::Px(0.0),
            width: Val::Px(6.0),
            height: Val::Percent(100.0),
            ..Default::default()
        }
    };
    let rail_id = commands
        .spawn((
            rail,
            BackgroundColor(track_color),
            ZIndex(100),
            UiScrollbarRail { area },
        ))
        .id();
    let thumb = if horizontal {
        Node {
            position_type: PositionType::Absolute,
            left: Val::Px(0.0),
            width: Val::Px(24.0),
            height: Val::Percent(100.0),
            ..Default::default()
        }
    } else {
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(0.0),
            width: Val::Percent(100.0),
            height: Val::Px(24.0),
            ..Default::default()
        }
    };
    let thumb_id = commands
        .spawn((
            thumb,
            BackgroundColor(thumb_color),
            ZIndex(101),
            UiScrollbarThumb { area, horizontal },
        ))
        .id();
    commands.entity(rail_id).add_child(thumb_id);
    rail_id
}

pub fn on_scroll(
    mut event: On<Pointer<Scroll>>,
    mut areas: Query<(&Node, &ComputedNode, &mut ScrollPosition), With<UiScrollArea>>,
) {
    if let Ok((node, computed, mut position)) = areas.get_mut(event.entity) {
        event.propagate(false);
        let factor = match event.event().unit {
            bevy_input::mouse::MouseScrollUnit::Line => {
                bevy_input::mouse::MouseScrollUnit::SCROLL_UNIT_CONVERSION_FACTOR
            }
            bevy_input::mouse::MouseScrollUnit::Pixel => 1.0,
        };
        let visible = computed.size() * computed.inverse_scale_factor;
        let content = computed.content_size() * computed.inverse_scale_factor;
        let range = (content - visible).max(Vec2::ZERO);
        if node.overflow.x == OverflowAxis::Scroll {
            position.x = (position.x - event.event().x * factor).clamp(0.0, range.x);
        }
        if node.overflow.y == OverflowAxis::Scroll {
            position.y = (position.y - event.event().y * factor).clamp(0.0, range.y);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Inherited {
    pub(crate) color: Color,
    pub(crate) font_size: f32,
}

/// Spawns the whole screen and returns the wrapper entity.
pub fn spawn_ui(commands: &mut Commands, ui_id: &str, parsed: &ParsedUi) -> Entity {
    let mut warnings = parsed.warnings.clone();

    let wrapper_node = style::root_wrapper(
        parsed.root.attrs.get("anchor").map(String::as_str),
        &mut warnings,
    );
    let inherited = Inherited {
        color: DEFAULT_TEXT_COLOR,
        font_size: DEFAULT_FONT_SIZE,
    };
    let wrapper = commands
        .spawn((
            Name::new(format!("ui:{ui_id}")),
            UiRoot {
                ui_id: ui_id.to_owned(),
            },
            wrapper_node,
            GlobalZIndex(UI_Z),
            // The wrapper covers the screen but must not eat world clicks.
            Pickable::IGNORE,
        ))
        .id();
    let mut cursor_overlays = Vec::new();
    let content = spawn_widget(
        commands,
        ui_id,
        &parsed.root,
        "0",
        inherited,
        &mut warnings,
        &mut cursor_overlays,
        false,
    );
    commands.entity(wrapper).add_child(content);
    // The custom renderer walks child order and does not apply Bevy's ZIndex
    // stack, so pointer-following overlays must come after the screen tree.
    commands.entity(wrapper).add_children(&cursor_overlays);

    for w in warnings {
        warn!("ui `{ui_id}`: {w}");
    }
    wrapper
}

pub(crate) fn spawn_widget(
    commands: &mut Commands,
    ui_id: &str,
    def: &WidgetDef,
    path: &str,
    inherited: Inherited,
    warnings: &mut Vec<String>,
    cursor_overlays: &mut Vec<Entity>,
    inside_cursor: bool,
) -> Entity {
    let ResolvedStyle {
        mut node,
        bg,
        border_color,
        color,
        font_size,
        hover_bg,
        pressed_bg,
        drag,
        z_index,
        background_image,
        scrollbar,
        scrollbar_color,
        scrollbar_track,
        virtual_enabled,
        virtual_item_height,
        virtual_overscan,
    } = style::resolve(def.kind, &def.attrs, warnings);
    let is_scroll_area =
        node.overflow.x == OverflowAxis::Scroll || node.overflow.y == OverflowAxis::Scroll;
    let scrolls_x = node.overflow.x == OverflowAxis::Scroll;
    let scrolls_y = node.overflow.y == OverflowAxis::Scroll;
    let inh = Inherited {
        color: color.unwrap_or(inherited.color),
        font_size: font_size.unwrap_or(inherited.font_size),
    };
    let cursor_defs: Vec<(usize, &WidgetDef)> = def
        .children
        .iter()
        .enumerate()
        .filter(|(_, child)| child.kind == WidgetKind::Cursor)
        .collect();
    for (i, child) in cursor_defs {
        spawn_widget(
            commands,
            ui_id,
            child,
            &format!("{path}.cursor{i}"),
            inh,
            warnings,
            cursor_overlays,
            true,
        );
    }

    // `<img>`: size is resolved before spawning (`node` is moved into the
    // spawn below). Unreadable file => `image_src` is None and the widget
    // falls back to its `alt` text.
    let image_src: Option<&str> = if def.kind == WidgetKind::Image {
        match def.src.as_deref() {
            Some(src) if super::parse::is_valid_img_src(src) => {
                match img_assets::probe_size(src) {
                    Some((w, h)) => {
                        let (w, h) = (w as f32, h as f32);
                        node.aspect_ratio = Some(w / h);
                        if node.width == Val::Auto && node.height == Val::Auto {
                            node.width = Val::Px(w);
                            node.height = Val::Px(h);
                        }
                        Some(src)
                    }
                    None => {
                        warnings.push(format!(
                            "<img>: cannot load {src:?} from assets/ui; showing alt text"
                        ));
                        None
                    }
                }
            }
            Some(src) => {
                warnings.push(format!(
                    "<img>: invalid or unresolved `src` {src:?}; showing alt text"
                ));
                None
            }
            None => None,
        }
    } else {
        None
    };
    let background_image = background_image.filter(|src| {
        if super::parse::is_valid_img_src(src) && img_assets::probe_size(src).is_some() {
            true
        } else {
            warnings.push(format!("invalid or unreadable `background-image` {src:?}"));
            false
        }
    });

    // Auto ids are structural paths ("#0.1.2"): stable as long as the XML
    // shape is, so servers can still route un-id'd widgets if they must.
    let element_id = def.id.clone().unwrap_or_else(|| format!("#{path}"));
    let runtime_key = def
        .runtime_key
        .clone()
        .unwrap_or_else(|| format!("#{path}"));
    if def.kind == WidgetKind::Cursor {
        node.position_type = PositionType::Absolute;
    }

    let virtual_item_height_px = virtual_item_height.unwrap_or(0.0);
    let virtualize = is_scroll_area
        && virtual_enabled
        && virtual_item_height_px > 0.0
        && scrolls_y
        && def
            .children
            .iter()
            .any(|child| child.kind != WidgetKind::Cursor);

    let mut e = commands.spawn((
        Name::new(format!("ui:{ui_id}/{element_id}")),
        node,
        UiElement {
            ui_id: ui_id.to_owned(),
            element_id,
            runtime_key,
        },
    ));
    if def.kind == WidgetKind::Cursor {
        e.insert((UiCursorWidget, GlobalZIndex(200), Pickable::IGNORE));
    }
    if inside_cursor {
        e.insert(Pickable::IGNORE);
    }
    if let Some(z) = z_index {
        e.insert(ZIndex(z));
    }
    if is_scroll_area {
        e.insert((UiScrollArea, bevy_ui::ScrollPosition::default()));
        if virtualize {
            e.insert(UiVirtualList {
                item_height: virtual_item_height_px,
                overscan: virtual_overscan.unwrap_or(2),
                ..Default::default()
            });
        }
    }

    match def.kind {
        WidgetKind::Div | WidgetKind::Cursor => {}
        WidgetKind::Label => {
            e.insert((
                Text::new(def.text.clone().unwrap_or_default()),
                TextFont {
                    font_size: inh.font_size.into(),
                    ..Default::default()
                },
                TextColor(inh.color),
                Pickable::IGNORE,
            ));
        }
        WidgetKind::Image => {
            // Non-interactive icons let pointer events fall through to the
            // parent (slot, button, ...), same as labels do.
            let interactive = def.on_click.is_some()
                || def.on_secondary_click.is_some()
                || def.on_pointer_enter.is_some()
                || def.on_pointer_leave.is_some()
                || drag.draggable
                || drag.droppable;
            if !interactive {
                e.insert(Pickable::IGNORE);
            }
            match image_src {
                Some(src) => {
                    e.insert(UiImageSrc {
                        src: src.to_owned(),
                    });
                }
                None => {
                    e.insert((
                        Text::new(def.alt.clone().unwrap_or_default()),
                        TextFont {
                            font_size: inh.font_size.into(),
                            ..Default::default()
                        },
                        TextColor(inh.color),
                    ));
                }
            }
        }
        WidgetKind::Progress => {
            e.insert(Pickable::IGNORE);
        }
        WidgetKind::Button => {
            // `Button` requires `Interaction`, which drives hover styling.
            e.insert(Button);
            if let Some(normal) = bg {
                e.insert(UiHoverStyle {
                    normal,
                    hover: hover_bg.unwrap_or(normal),
                    pressed: pressed_bg.or(hover_bg).unwrap_or(normal),
                });
            }
        }
    }
    if let Some(c) = bg {
        e.insert(BackgroundColor(c));
    }
    if def.kind != WidgetKind::Image {
        if let Some(src) = background_image {
            e.insert(UiImageSrc { src });
        }
    }
    if let Some(c) = border_color {
        // ASSUMPTION: Bevy >= 0.17 per-side `BorderColor`; on older
        // versions this is `BorderColor(c)`.
        e.insert(BorderColor::all(c));
    }
    if def.on_click.is_some() || def.on_secondary_click.is_some() {
        e.insert(UiClickAction {
            primary: def.on_click.clone(),
            secondary: def.on_secondary_click.clone(),
            data: def.data.clone(),
        });
        e.observe(on_ui_click);
    }
    if let Some(action) = &def.on_pointer_enter {
        e.insert(UiPointerEnterAction {
            action: action.clone(),
            data: def.data.clone(),
        });
        e.observe(on_ui_pointer_enter);
    }
    if let Some(action) = &def.on_pointer_leave {
        e.insert(UiPointerLeaveAction {
            action: action.clone(),
            data: def.data.clone(),
        });
        e.observe(on_ui_pointer_leave);
    }

    // Drag source: any widget with `draggable="true"`, regardless of kind
    // (a div slot, a label, a button — inventory slots are usually plain
    // divs with a background icon, not buttons).
    if drag.draggable {
        e.insert((
            Draggable {
                data: def.data.clone(),
                ghost_bg: drag.ghost_bg.or(bg),
            },
            DragGroup(drag.group.clone()),
        ));
        e.observe(on_drag_start);
        e.observe(on_drag_move);
        e.observe(on_drag_end);
    }
    // Drop target: separate flag so a widget can be *both* (e.g. reordering
    // a hotbar — every slot is drag source and drop target at once).
    if drag.droppable {
        e.insert(Droppable);
        // Only insert DragGroup once; draggable+droppable widgets already
        // have it from the block above.
        if !drag.draggable {
            e.insert(DragGroup(drag.group.clone()));
        }
        e.observe(on_drag_drop);
    }

    let id = e.id();

    if virtualize {
        let window_defs: Vec<WidgetDef> = def
            .children
            .iter()
            .filter(|child| child.kind != WidgetKind::Cursor)
            .cloned()
            .collect();
        let (total, window_start, window_end) = if let Some(meta) = &def.virtual_window {
            (meta.total_count, meta.window_start, meta.window_end)
        } else {
            // Fallback: no window metadata (non-windowed eval path) => treat as full list.
            let total = window_defs.len();
            (total, 0, total)
        };
        let generation = virtual_defs_generation(&window_defs);

        let top_h = (window_start as f32) * virtual_item_height_px;
        let bottom_h = ((total.saturating_sub(window_end)) as f32) * virtual_item_height_px;
        let mut kids: Vec<Entity> = Vec::new();
        kids.push(spawn_virtual_spacer(commands, top_h, true));
        for child in &window_defs {
            let key = child.runtime_key.clone().unwrap_or_default();
            let child_e = spawn_widget(
                commands,
                ui_id,
                child,
                &key,
                inh,
                warnings,
                cursor_overlays,
                inside_cursor,
            );
            commands.entity(child_e).insert(UiVirtualItem);
            kids.push(child_e);
        }
        kids.push(spawn_virtual_spacer(commands, bottom_h, false));
        commands.entity(id).add_children(&kids);
        // Insert after spawning (deferred commands make order irrelevant) so
        // the window defs move into the component instead of cloning.
        commands.entity(id).insert((
            UiVirtualChildren {
                ui_id: ui_id.to_owned(),
                defs: window_defs,
                total_count: total,
                window_start,
                window_end,
                inherited_color: inh.color,
                inherited_font_size: inh.font_size,
                generation,
            },
            UiVirtualWindowState {
                start: window_start,
                end: window_end,
                total,
                generation,
            },
        ));
    } else {
        let kids: Vec<Entity> = def
            .children
            .iter()
            .enumerate()
            .filter(|(_, child)| child.kind != WidgetKind::Cursor)
            .map(|(i, child)| {
                spawn_widget(
                    commands,
                    ui_id,
                    child,
                    &format!("{path}.{i}"),
                    inh,
                    warnings,
                    cursor_overlays,
                    inside_cursor,
                )
            })
            .collect();
        if !kids.is_empty() {
            commands.entity(id).add_children(&kids);
        }
    }
    if def.kind == WidgetKind::Cursor {
        cursor_overlays.push(id);
    }
    if is_scroll_area && scrollbar {
        let mut bars = Vec::new();
        let thumb_color = scrollbar_color.unwrap_or(Color::srgba(0.86, 0.89, 0.94, 0.8));
        let track_color = scrollbar_track.unwrap_or(Color::srgba(0.0, 0.0, 0.0, 0.24));
        if scrolls_x {
            bars.push(spawn_scrollbar(
                commands,
                id,
                true,
                thumb_color,
                track_color,
            ));
        }
        if scrolls_y {
            bars.push(spawn_scrollbar(
                commands,
                id,
                false,
                thumb_color,
                track_color,
            ));
        }
        if !bars.is_empty() {
            commands.entity(id).add_children(&bars);
        }
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::parse::{WidgetDef, WidgetKind};

    fn label_def(text: &str, key: &str) -> WidgetDef {
        WidgetDef {
            kind: WidgetKind::Label,
            id: None,
            on_click: None,
            on_secondary_click: None,
            on_pointer_enter: None,
            on_pointer_leave: None,
            data: None,
            src: None,
            alt: None,
            attrs: Default::default(),
            text: Some(text.to_owned()),
            children: vec![],
            v_if: None,
            v_for: None,
            key_expr: None,
            runtime_key: Some(key.to_owned()),
            virtual_window: None,
        }
    }

    #[test]
    fn test_compute_virtual_range_empty() {
        assert_eq!(compute_virtual_range(0, 52.0, 320.0, 0.0, 2), (0, 0, 0));
    }

    #[test]
    fn test_compute_virtual_range_zero_height() {
        assert_eq!(
            compute_virtual_range(100, 0.0, 320.0, 0.0, 2),
            (100, 0, 100)
        );
    }

    #[test]
    fn test_compute_virtual_range_top() {
        // item_height = 52.0, viewport = 320.0, scroll = 0.0, overscan = 2, total = 100 items
        // ceil(320 / 52) = 7 items in viewport
        // start_idx = 0 -> visible_start = 0, visible_end = (0 + 7 + 2 + 1) = 10
        let (vp_items, start, end) = compute_virtual_range(100, 52.0, 320.0, 0.0, 2);
        assert_eq!(vp_items, 7);
        assert_eq!(start, 0);
        assert_eq!(end, 10);
    }

    #[test]
    fn test_compute_virtual_range_scrolled() {
        // scroll = 260.0 (5 rows down)
        // start_idx = 5
        // visible_start = 5 - 2 = 3
        // visible_end = 5 + 7 + 2 + 1 = 15
        let (vp_items, start, end) = compute_virtual_range(100, 52.0, 320.0, 260.0, 2);
        assert_eq!(vp_items, 7);
        assert_eq!(start, 3);
        assert_eq!(end, 15);
    }

    #[test]
    fn test_compute_virtual_range_clamped_bottom() {
        // total 20 items, scroll = 1000.0 (way past bottom)
        let (vp_items, start, end) = compute_virtual_range(20, 52.0, 320.0, 1000.0, 2);
        assert_eq!(vp_items, 7);
        assert_eq!(start, 17); // 19 - 2 = 17
        assert_eq!(end, 20); // clamped to total items
    }

    #[test]
    fn sync_virtual_window_rebuilds_when_defs_change_but_range_unchanged() {
        use bevy_app::prelude::*;

        let mut app = App::new();
        app.add_systems(Update, sync_virtual_list_windows);

        let old_item = app
            .world_mut()
            .spawn((
                UiVirtualItem,
                UiElement {
                    ui_id: "inv".into(),
                    element_id: String::new(),
                    runtime_key: "old0".into(),
                },
            ))
            .id();
        let old_spacer_top = app
            .world_mut()
            .spawn((UiVirtualSpacer { top: true }, Node::default()))
            .id();
        let old_spacer_bottom = app
            .world_mut()
            .spawn((UiVirtualSpacer { top: false }, Node::default()))
            .id();

        let defs_v1 = vec![label_def("A", "row0")];
        let gen_v1 = virtual_defs_generation(&defs_v1);
        let container = app
            .world_mut()
            .spawn((
                UiElement {
                    ui_id: "inv".into(),
                    element_id: "list".into(),
                    runtime_key: "list".into(),
                },
                UiVirtualList {
                    item_count: 1,
                    item_height: 20.0,
                    overscan: 1,
                    viewport_items: 1,
                    visible_start: 0,
                    visible_end: 1,
                },
                UiVirtualChildren {
                    ui_id: "inv".into(),
                    defs: defs_v1,
                    total_count: 1,
                    window_start: 0,
                    window_end: 1,
                    inherited_color: Color::WHITE,
                    inherited_font_size: 16.0,
                    generation: gen_v1,
                },
                UiVirtualWindowState {
                    start: 0,
                    end: 1,
                    total: 1,
                    generation: gen_v1,
                },
            ))
            .id();
        app.world_mut().entity_mut(container).add_children(&[
            old_spacer_top,
            old_item,
            old_spacer_bottom,
        ]);

        // Same range/total, different visible row content.
        let defs_v2 = vec![label_def("B", "row0")];
        let gen_v2 = virtual_defs_generation(&defs_v2);
        assert_ne!(
            gen_v1, gen_v2,
            "test precondition: content generation must change"
        );
        {
            let world = app.world_mut();
            let mut vchildren = world.get_mut::<UiVirtualChildren>(container).unwrap();
            vchildren.defs = defs_v2;
            vchildren.generation = gen_v2;
        }

        app.update();

        // Old virtual item must be replaced.
        assert!(app.world().get_entity(old_item).is_err());

        // New spawned row should exist with updated text.
        let mut texts = Vec::new();
        let mut q = app
            .world_mut()
            .query_filtered::<&bevy_ui::prelude::Text, With<UiVirtualItem>>();
        for text in q.iter(app.world()) {
            texts.push(text.0.clone());
        }
        assert_eq!(texts, vec!["B".to_string()]);

        // State should be updated to the new generation.
        let state = app.world().get::<UiVirtualWindowState>(container).unwrap();
        assert_eq!(state.generation, gen_v2);
        assert_eq!((state.start, state.end, state.total), (0, 1, 1));
    }
}
