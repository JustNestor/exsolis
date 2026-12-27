# TypeScript scripting backend

`server/src/ts_backend.rs` runs `mods/**/*.ts` through `tesjit` as the project's only mod runtime.

## How it runs

1. `scan_mods` finds `*.ts` files under `EXSOLIS_MODS_DIR` (default `mods/`).
2. Each mod is compiled to native code and cached as `*.ts.native`.
3. `on_tick` / event handlers (`on_<event>`) are called by export name.
4. Host calls queue `ScriptRequest`s; `ts_drain_system` applies them through the shared `script_api` translator.

## Guards

- Fuel budget per handler call (spin loops trap).
- Bounds-checked array/string access.
- Trap -> logged, mod disabled for the tick; server keeps running.
- Recompile failure keeps the last good build.

## Current scope

- Typed primitives, arrays, strings, host calls, and ECS/row query helpers.
- Hot reload by file mtime.
