// Generated from server component and engine-message schemas; do not edit.
interface PlayerLook {
  yaw: f32;
  pitch: f32;
}

interface PlayerPosition {
  position: Vec3;
}

interface Vec3 {
  x: f32;
  y: f32;
  z: f32;
}

declare module "exsolis" {
  export interface BreakBlockRequested {
    player_id: i64;
    x: i32;
    y: i32;
    z: i32;
    _pad: i32;
  }
  export interface PlaceBlockRequested {
    player_id: i64;
    x: i32;
    y: i32;
    z: i32;
    face: i32;
    kind_id: i32;
    _pad: i32;
  }
  export interface UseBlockRequested {
    player_id: i64;
    x: i32;
    y: i32;
    z: i32;
    _pad: i32;
    action: string;
  }
}

