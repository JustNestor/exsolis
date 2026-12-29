import type { PlaceBlockRequested, BreakBlockRequested } from "exsolis";

function in_spawn_chunk(x: i32, z: i32): boolean {
  // Protect spawn chunk (chunk 0,0): blocks with x/z in [0, 16).
  return x >= 0 && x < 16 && z >= 0 && z < 16;
}

function deny_fx(x: i32, y: i32, z: i32): void {
  // Client-side FXM effect: red rotating particle wave at the denied block.
  broadcast_action(
    "exsolis:spawn_protect_denied",
    "{\"position\":{\"x\":" + i32_to_str(x) + ",\"y\":" + i32_to_str(y) + ",\"z\":" + i32_to_str(z) + "}}",
  );
}

export function protect_spawn(
  place: MessageReader<PlaceBlockRequested>,
  break_req: MessageReader<BreakBlockRequested>,
): void {
  for (const msg of place) {
    const d = msg.mutate();
    if (in_spawn_chunk(d.x, d.z)) {
      msg.set_status(MessageStatus.Canceled);
      deny_fx(d.x, d.y, d.z);
    }
  }
  for (const bmsg of break_req) {
    const bd = bmsg.mutate();
    if (in_spawn_chunk(bd.x, bd.z)) {
      bmsg.set_status(MessageStatus.Canceled);
      deny_fx(bd.x, bd.y, bd.z);
    }
  }
}

export default {
  messages: [PlaceBlockRequested, BreakBlockRequested],
  update: protect_spawn,
  intercept: [
    { system: protect_spawn, message: "PlaceBlockRequested", priority: Priority.Normal },
    { system: protect_spawn, message: "BreakBlockRequested", priority: Priority.Normal }
  ]
}
