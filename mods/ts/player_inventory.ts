// Canonical TS mod: owns inventory/creative/hotbar UI flow.
// Engine provides generic SDUI + inventory/container primitives; this mod owns game UX.

declare function log(x: f64): void;
declare function register_keybind(id: string, key: string, description: string): void;
declare function ui_mount(player_id: string, id: string, xml: string, state_json: string): void;
declare function ui_patch_replace(player_id: string, id: string, state_json: string): void;
declare function ui_hide(player_id: string, id: string): void;
declare function ui_is_open(player_id: string, id: string): boolean;
declare function give_block_name(player_id: string, name: string, count: i32): void;
declare function stash_held(player_id: string): void;
declare function inventory_click(player_id: string, index: i32, right: boolean): void;
declare function ui_action_arg(data: string): string;
declare function ui_action_is_right(data: string): boolean;
declare function inventory_hud_state_json(player_id: string): string;
declare function inventory_ui_state_json(player_id: string): string;
declare function inventory_ui_state_json_limited(player_id: string, rows: i32): string;
declare function inventory_ui_patch_dynamic(player_id: string, id: string): void;
declare function parse_i32(s: string): i32;

function hud_xml(): string {
  return "<div anchor=\"bottom\" layout=\"column\" align=\"center\" gap=\"4\" padding=\"0 0 10\"><div layout=\"row\" gap=\"6\" padding=\"6\" bg=\"#0f1220cc\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"12\"><div v-for=\"s in slots\" key=\"s.index\" bg=\"{{s.bg}}\" border=\"1\" border-color=\"{{s.border}}\" width=\"46\" height=\"46\" align=\"center\" justify=\"center\" radius=\"10\"><img v-if=\"s.img\" src=\"{{s.img}}\" alt=\"?\" width=\"36\" height=\"36\"/><label v-if=\"s.img\" position=\"absolute\" right=\"3\" bottom=\"1\" font-size=\"11\" color=\"#ffffff\">{{s.count}}</label></div></div></div>";
}

function inv_xml(): string {
  // Creative list is virtualized by row (48px cell + 4px gap = 52px item height).
  return "<div id=\"inv\" modal=\"true\" cache=\"true\" layout=\"column\" anchor=\"center\" bg=\"#0f1220cc\" padding=\"16\" gap=\"10\" radius=\"14\" border=\"1\" border-color=\"#4a5a8a55\"><div layout=\"column\" bg=\"#1a1f33ee\" border=\"1\" border-color=\"#6b7aa855\" padding=\"12\" gap=\"10\" radius=\"12\"><div layout=\"row\" align=\"center\" justify=\"between\" width=\"100%\"><label font-size=\"20\" color=\"#e6ecff\" font-weight=\"bold\">{{title}}</label><button id=\"close\" on-click=\"inventory:close\" bg=\"#ff4d6d\" hover-bg=\"#ff6b87\" pressed-bg=\"#d93b59\" border=\"0\" padding=\"4 12\" radius=\"8\"><label font-size=\"16\" color=\"#ffffff\">✕</label></button></div><div layout=\"grid\" cols=\"9\" gap=\"6\" padding=\"10\" bg=\"#0f1426\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"10\"><div v-for=\"s in slots\" key=\"s.index\" id=\"slot_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" bg=\"#1e2440\" border=\"1\" border-color=\"#3a4670\" width=\"44\" height=\"44\" align=\"center\" justify=\"center\" radius=\"8\"><div v-if=\"s.item\" id=\"item_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" z-index=\"10\" bg=\"{{s.item.color}}\" border=\"1\" border-color=\"#b8c4ff88\" width=\"38\" height=\"38\" align=\"center\" justify=\"center\" radius=\"6\"><img v-if=\"s.item.img\" src=\"{{s.item.img}}\" alt=\"?\" width=\"30\" height=\"30\"/><label font-size=\"11\" color=\"#ffffff\">{{s.item.short}}</label><label position=\"absolute\" right=\"3\" bottom=\"1\" font-size=\"10\" color=\"#ffffff\">{{s.item.count}}</label></div></div></div><label font-size=\"13\" color=\"#a8b4e0\">Hotbar</label><div layout=\"row\" gap=\"6\" padding=\"8\" bg=\"#0f1426\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"10\"><div v-for=\"s in slots2\" key=\"s.index\" id=\"slot_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" bg=\"{{s.selected_bg}}\" border=\"1\" border-color=\"#4a5a8a55\" width=\"44\" height=\"44\" align=\"center\" justify=\"center\" radius=\"8\"><div v-if=\"s.item\" id=\"item_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" bg=\"{{s.item.color}}\" border=\"1\" border-color=\"#b8c4ff88\" width=\"38\" height=\"38\" align=\"center\" justify=\"center\" radius=\"6\"><img v-if=\"s.item.img\" src=\"{{s.item.img}}\" alt=\"?\" width=\"30\" height=\"30\"/><label position=\"absolute\" right=\"3\" bottom=\"1\" font-size=\"10\" color=\"#ffffff\">{{s.item.count}}</label></div></div></div><label font-size=\"13\" color=\"#a8b4e0\">Creative (scroll)</label><div layout=\"column\" gap=\"4\" padding=\"6\" bg=\"#0f1426\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"10\" overflow=\"scroll-y\" height=\"320\" virtual=\"true\" item-height=\"52\" overscan=\"2\"><div v-for=\"r in creative\" key=\"r.i\" layout=\"row\" gap=\"4\"><div v-for=\"c in r.cells\" key=\"c.name\" on-click=\"inventory:creative\" data=\"{{c.name}}\" width=\"48\" height=\"48\" radius=\"8\" bg=\"#1e2440\" align=\"center\" justify=\"center\"><img src=\"{{c.img}}\" alt=\"?\" width=\"40\" height=\"40\"/></div></div></div></div><cursor v-if=\"held_item\" width=\"44\" height=\"44\" layout=\"column\" bg=\"{{held_item.color}}\" border=\"1\" border-color=\"#ffffff\" padding=\"4\" align=\"center\" justify=\"center\" radius=\"8\"><img v-if=\"held_item.img\" src=\"{{held_item.img}}\" alt=\"?\" width=\"34\" height=\"34\"/><label font-size=\"11\" color=\"#ffffff\">{{held_item.short}}</label><label font-size=\"9\" color=\"#ffffff\">{{held_item.count}}</label></cursor></div>";
}
// A/B test template: identical to inv_xml except the creative list is a plain
// (non-virtual, non-scrolling) column over `creative_first` (first 10 rows).
function inv_plain_xml(): string {
  return "<div id=\"inv\" modal=\"true\" cache=\"true\" layout=\"column\" anchor=\"center\" bg=\"#0f1220cc\" padding=\"16\" gap=\"10\" radius=\"14\" border=\"1\" border-color=\"#4a5a8a55\"><div layout=\"column\" bg=\"#1a1f33ee\" border=\"1\" border-color=\"#6b7aa855\" padding=\"12\" gap=\"10\" radius=\"12\"><div layout=\"row\" align=\"center\" justify=\"between\" width=\"100%\"><label font-size=\"20\" color=\"#e6ecff\" font-weight=\"bold\">{{title}}</label><button id=\"close\" on-click=\"inventory:close\" bg=\"#ff4d6d\" hover-bg=\"#ff6b87\" pressed-bg=\"#d93b59\" border=\"0\" padding=\"4 12\" radius=\"8\"><label font-size=\"16\" color=\"#ffffff\">✕</label></button></div><div layout=\"grid\" cols=\"9\" gap=\"6\" padding=\"10\" bg=\"#0f1426\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"10\"><div v-for=\"s in slots\" key=\"s.index\" id=\"slot_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" bg=\"#1e2440\" border=\"1\" border-color=\"#3a4670\" width=\"44\" height=\"44\" align=\"center\" justify=\"center\" radius=\"8\"><div v-if=\"s.item\" id=\"item_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" z-index=\"10\" bg=\"{{s.item.color}}\" border=\"1\" border-color=\"#b8c4ff88\" width=\"38\" height=\"38\" align=\"center\" justify=\"center\" radius=\"6\"><img v-if=\"s.item.img\" src=\"{{s.item.img}}\" alt=\"?\" width=\"30\" height=\"30\"/><label font-size=\"11\" color=\"#ffffff\">{{s.item.short}}</label><label position=\"absolute\" right=\"3\" bottom=\"1\" font-size=\"10\" color=\"#ffffff\">{{s.item.count}}</label></div></div></div><label font-size=\"13\" color=\"#a8b4e0\">Hotbar</label><div layout=\"row\" gap=\"6\" padding=\"8\" bg=\"#0f1426\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"10\"><div v-for=\"s in slots2\" key=\"s.index\" id=\"slot_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" bg=\"{{s.selected_bg}}\" border=\"1\" border-color=\"#4a5a8a55\" width=\"44\" height=\"44\" align=\"center\" justify=\"center\" radius=\"8\"><div v-if=\"s.item\" id=\"item_{{s.index}}\" on-click=\"inventory:click\" on-secondary-click=\"inventory:click\" data=\"{{s.index}}\" bg=\"{{s.item.color}}\" border=\"1\" border-color=\"#b8c4ff88\" width=\"38\" height=\"38\" align=\"center\" justify=\"center\" radius=\"6\"><img v-if=\"s.item.img\" src=\"{{s.item.img}}\" alt=\"?\" width=\"30\" height=\"30\"/><label position=\"absolute\" right=\"3\" bottom=\"1\" font-size=\"10\" color=\"#ffffff\">{{s.item.count}}</label></div></div></div><label font-size=\"13\" color=\"#a8b4e0\">Creative (scroll)</label><div layout=\"column\" gap=\"4\" padding=\"6\" bg=\"#0f1426\" border=\"1\" border-color=\"#4a5a8a55\" radius=\"10\" overflow=\"hidden\" height=\"320\"><div v-for=\"r in creative_first\" key=\"r.i\" layout=\"row\" gap=\"4\"><div v-for=\"c in r.cells\" key=\"c.name\" on-click=\"inventory:creative\" data=\"{{c.name}}\" width=\"48\" height=\"48\" radius=\"8\" bg=\"#1e2440\" align=\"center\" justify=\"center\"><img src=\"{{c.img}}\" alt=\"?\" width=\"40\" height=\"40\"/></div></div></div></div><cursor v-if=\"held_item\" width=\"44\" height=\"44\" layout=\"column\" bg=\"{{held_item.color}}\" border=\"1\" border-color=\"#ffffff\" padding=\"4\" align=\"center\" justify=\"center\" radius=\"8\"><img v-if=\"held_item.img\" src=\"{{held_item.img}}\" alt=\"?\" width=\"34\" height=\"34\"/><label font-size=\"11\" color=\"#ffffff\">{{held_item.short}}</label><label font-size=\"9\" color=\"#ffffff\">{{held_item.count}}</label></cursor></div>";
}


function mount_hud(player_id: string): void {
  ui_mount(player_id, "hud", hud_xml(), inventory_hud_state_json(player_id));
}

function refresh_hud(player_id: string): void {
  if (ui_is_open(player_id, "hud")) {
    ui_patch_replace(player_id, "hud", inventory_hud_state_json(player_id));
  } else {
    mount_hud(player_id);
  }
}

function mount_inv(player_id: string): void {
  ui_mount(player_id, "inv", inv_xml(), inventory_ui_state_json(player_id));
}

// A/B test inventories (KeyV/KeyB): same visible first 10 creative rows as
// the virtualized `inv`, but a plain non-scrolling template.
// inv2 ships state truncated to those rows; inv3 ships the full catalog
// state (template renders only `creative_first`). Compare `ui.perf` mount
// lines + wire times in the logs to split payload vs virtualization cost.
function mount_inv2(player_id: string): void {
  ui_mount(player_id, "inv2", inv_plain_xml(), inventory_ui_state_json_limited(player_id, 10));
}

function mount_inv3(player_id: string): void {
  ui_mount(player_id, "inv3", inv_plain_xml(), inventory_ui_state_json(player_id));
}

function refresh_inv(player_id: string): void {
  // Patch only dynamic fields to avoid rebuilding/sending the full creative catalog.
  if (ui_is_open(player_id, "inv")) {
    inventory_ui_patch_dynamic(player_id, "inv");
  }
  if (ui_is_open(player_id, "inv2")) {
    inventory_ui_patch_dynamic(player_id, "inv2");
  }
  if (ui_is_open(player_id, "inv3")) {
    inventory_ui_patch_dynamic(player_id, "inv3");
  }
}

export function on_player_join(player_id: string): void {
  // Register on each join so newly connected clients receive the binding.
  register_keybind("inv:toggle", "KeyE", "Toggle Inventory");
  register_keybind("inv:test_plain", "KeyV", "Toggle Test Inventory (plain, truncated state)");
  register_keybind("inv:test_plain_full", "KeyB", "Toggle Test Inventory (plain, full state)");
  mount_hud(player_id);
}

export function on_inventory_changed(player_id: string): void {
  refresh_hud(player_id);
  refresh_inv(player_id);
}

export function on_keybind_action(player_id: string, id: string, pressed: boolean): void {
  // Toggle on release.
  if (pressed) {
    return;
  }
  if (id == "inv:toggle") {
    if (ui_is_open(player_id, "inv")) {
      stash_held(player_id);
      ui_hide(player_id, "inv");
    } else {
      mount_inv(player_id);
    }
  } else if (id == "inv:test_plain") {
    if (ui_is_open(player_id, "inv2")) {
      stash_held(player_id);
      ui_hide(player_id, "inv2");
    } else {
      mount_inv2(player_id);
    }
  } else if (id == "inv:test_plain_full") {
    if (ui_is_open(player_id, "inv3")) {
      stash_held(player_id);
      ui_hide(player_id, "inv3");
    } else {
      mount_inv3(player_id);
    }
  }
}

export function on_ui_action(player_id: string, ui_id: string, _element_id: string, action: string, data: string): void {
  if (action == "inventory:close" || action == "ui:closed") {
    if (ui_id == "inv" || ui_id == "inv2" || ui_id == "inv3") {
      stash_held(player_id);
      ui_hide(player_id, ui_id);
    }
    return;
  }
  if (action == "inventory:click") {
    let idx: i32 = parse_i32(ui_action_arg(data));
    if (idx >= 0) {
      inventory_click(player_id, idx, ui_action_is_right(data));
    }
    return;
  }
  if (action == "inventory:creative") {
    let name: string = ui_action_arg(data);
    if (name != "") {
      give_block_name(player_id, name, 1);
    }
  }
}
