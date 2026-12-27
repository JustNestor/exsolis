// Port of mods/fly/server.lua (Lua removed): keybind-driven effects.
// Keeps per-player aura toggle for a single active player (simple example).

declare function register_keybind(id: string, key: string, description: string): void;
declare function broadcast_action(id: string, payload_json: string): void;
declare function player_x(id: string): f64;
declare function player_y(id: string): f64;
declare function player_z(id: string): f64;
declare function f64_to_str(v: f64): string;

let aura_player: string = "";
let aura_active: boolean = false;

export function on_player_join(_player_id: string): void {
  register_keybind("example:fly", "Space", "Fly burst");
  register_keybind("example:aura", "KeyF", "Toggle aura");
  register_keybind("example:aura_boost", "KeyQ", "Boost aura");
}

export function on_keybind_action(player_id: string, id: string, pressed: boolean): void {
  if (!pressed) {
    return;
  }

  if (id == "example:fly") {
    let x: string = f64_to_str(player_x(player_id));
    let y: string = f64_to_str(player_y(player_id));
    let z: string = f64_to_str(player_z(player_id));
    broadcast_action(
      "example:player_fly",
      "{\"player_id\":\"" + player_id + "\",\"position\":{\"x\":" + x + ",\"y\":" + y + ",\"z\":" + z + "},\"strength\":1.0}",
    );
    return;
  }

  if (id == "example:aura") {
    if (aura_active && aura_player == player_id) {
      aura_active = false;
      aura_player = "";
      broadcast_action("example:aura_stop", "{\"player_id\":\"" + player_id + "\"}");
    } else {
      aura_active = true;
      aura_player = player_id;
      broadcast_action("example:aura_start", "{\"player_id\":\"" + player_id + "\",\"intensity\":1.0}");
    }
    return;
  }

  if (id == "example:aura_boost") {
    if (aura_active && aura_player == player_id) {
      broadcast_action("example:aura_update", "{\"player_id\":\"" + player_id + "\",\"intensity\":2.0}");
    }
  }
}
