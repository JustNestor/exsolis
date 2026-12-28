interface PlaceBlockRequested {
  player_id: i64;
  x: i32;
  y: i32;
  z: i32;
  face: i32;
  kind_id: i32;
  _pad: i32;
}

interface BreakBlockRequested {
  player_id: i64;
  x: i32;
  y: i32;
  z: i32;
}

function in_spawn_chunk(x: i32, z: i32): boolean {
  // Protect spawn chunk (chunk 0,0): blocks with x/z in [0, 16).
  return x >= 0 && x < 16 && z >= 0 && z < 16;
}

export function protect_spawn(
  place: MessageReader<PlaceBlockRequested>,
  break_req: MessageReader<BreakBlockRequested>,
): void {
  for (const msg of place) {
    const d = msg.mutate();
    if (in_spawn_chunk(d.x, d.z)) {
      msg.set_status(MessageStatus.Canceled);
    }
  }
  for (const bmsg of break_req) {
    const bd = bmsg.mutate();
    if (in_spawn_chunk(bd.x, bd.z)) {
      bmsg.set_status(MessageStatus.Canceled);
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
