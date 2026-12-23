# Glossary

Project terms used in docs, specs, ADRs, and discussions. Keep entries short and factual.

| Term | Meaning |
|---|---|
| Cell | Smallest block unit in the world grid. |
| Chunk | 32³ block container; the unit of world storage/meshing/streaming. |
| Block | Registered block type (data-driven; e.g. `exsolis:stone`) with id/properties. |
| Block entity | Extra per-block data/behavior attached to a placed block. |
| Mod | Server-side extension (Lua or TypeScript/tesjit) that registers content/behavior. |
| TesJIT | Project's Cranelift-based TypeScript-to-native JIT used for TS mods. |
| Fastpak | Project's memory-mapped `.pak` asset archive format/tooling. |
| Types DB (`types.tdb`) | Exported DWARF-derived type layout DB used for typed mod/ECS access. |
| Server-driven UI | UI described by server-sent XML/templates, rendered by client. |

Add terms when a name is ambiguous or used across subsystems.
