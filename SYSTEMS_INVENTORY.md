# exsolis — інвентаризація систем і механік

> **Дата інвентаризації:** 2026-12-22
> **Метод:** перегляд дерева репозиторію, `Cargo.toml`-маніфестів, усіх `*.rs` (плагіни, системи,
> enum-и протоколу, реєстри), Lua/TS-модів, XML-шаблонів, ассетів і документації.
> Кожне твердження нижче підтверджене посиланням `файл:рядок` або згенерованим додатком A.
> **Поза обсягом:** `target/`, `temp/` (чужий Bevy-чек-аут і референси), `.git/`, `.aider.*`,
> `graft/` (згенерований граф), `.exsolis/` (рантайм-кеш), `*.pak` всередині крейтів.
>
> **Масштаб коду (без temp/target):** 126 файлів `*.rs` — 55 876 рядків; 256 атрибутів `#[test]`
> (див. §22). Воркспейс: `common`, `server`, `client`, `crates/fastpak`, `crates/tesjit`,
> `crates/tesjit-dwarf`, `crates/tesjit-schema` (`Cargo.toml:2`); bench-крейти навколо Lua
> виключені з воркспейсу навмисно (`Cargo.toml:3-7`) — див. §19.

## Статусна легенда

| Позначка | Значення |
|---|---|
| ✅ **реалізовано** | код працює в основному бінарі (`exsolis` / `exsolis_server_bin`) |
| 🟡 **частково / feature-gated** | працює лише з фічею, лише для частини випадків, або є заглушки |
| 🎛️ **mod-only** | механіка існує тільки як мод/дані в `mods/` чи `assets/`, движок дає примітиви |
| 📐 **план** | є документ у `documentation/plans/`, коду під це немає або він частковий |
| 🧪 **bench/tool** | не входить у гру, лише вимірювання чи офлайн-інструменти |

---

## Зміст

1. [Архітектура одним екраном](#1-архітектура-одним-екраном)
2. [Воркспейс і крейти](#2-воркспейс-і-крейти)
3. [Спільний протокол (`common`)](#3-спільний-протокол-common)
4. [Світ: чанки, стрімінг, світогенерація](#4-світ-чанки-стрімінг-світогенерація)
5. [Блоки та реєстр](#5-блоки-та-реєстр)
6. [Гравець, камера, рух](#6-гравець-камера-рух)
7. [Взаємодія з світом](#7-взаємодія-з-світом)
8. [Інвентар і креатив](#8-інвентар-і-креатив)
9. [Сутності (entities)](#9-сутності-entities)
10. [Анімація](#10-анімація)
11. [Рендер: Vulkan, мешинг, текстури](#11-рендер-vulkan-мешинг-текстури)
12. [Завантажувачі моделей: glTF, MC-pack, Blockbench, OBJ](#12-завантажувачі-моделей-gltf-mc-pack-blockbench-obj)
13. [UI: серверно-керований XML (SDUI)](#13-ui-серверно-керований-xml-sdui)
14. [Кейбінди](#14-кейбінди)
15. [Скриптинг: Lua](#15-скриптинг-lua)
16. [Скриптинг: TypeScript + tesjit JIT](#16-скриптинг-typescript--tesjit-jit)
17. [Візуальні ефекти модів (GPU)](#17-візуальні-ефекти-модів-gpu)
18. [Асети та fastpak](#18-асети-та-fastpak)
19. [Мережа](#19-мережа)
20. [Інструменти та бенчмарки](#20-інструменти-та-бенчмарки)
21. [Контент: ассети, моди, XML](#21-контент-асети-моди-xml)
22. [Тести](#22-тести)
23. [Конфігурація та керування](#23-конфігурація-та-керування)
24. [Що НЕ працює / частково / розбіжності](#24-що-не-працює--частково--розбіжності)
25. [Документація та плани](#25-документація-та-плани)
26. [Додаток A: файл-індекс кожного `*.rs`](#додаток-a-файл-індекс-кожного-rs)
27. [Додаток B: Bevy-плагіни та системи — повний реєстр](#додаток-b-bevy-плагіни-та-системи--повний-реєстр)

---

## 1. Архітектура одним екраном

```text
┌─────────────────────────────┐   Renet UDP (netcode)    ┌─────────────────────────────┐
│ client  (бінарі exsolis)    │ ────────────────────────▶│ server (exsolis_server_bin) │
│  Vulkano task-graph рендер  │   ClientMessage/         │  Bevy ECS, авторитетний світ│
│  glTF + анімації            │ ◀────────────────────────│  чанки, сутності, інвентар  │
│  SDUI (парсинг XML)         │   ServerMessage          │  Lua (mlua) + TS (tesjit)   │
│  asset-кеш ~/.exso/         │                          └──────┬──────────────────────┘
└──────────────┬──────────────┘                                 │ HTTP :5001 (Axum)
               │ HTTP delta (.pak)                              ▼
               └────────────────────────────────────  assets/ + mods/ ──▶ fastpak .pak
                                                                    types.tdb (DWARF)
```

- **Сервер — авторитет:** володіє світом, ECS, інвентарем і обома VM модів;
  клієнт — «тонкий» рендер-стан, що шле лише наміри (`README.md:58`).
- **`exsolis_common`** — єдине джерело правди для протоколу, блоків, пакування чанків
  та формату інвентаря (`README.md:58`, `common/src/lib.rs:8-10`).
- **ECS:** Bevy 0.19 (`Cargo.toml:13-14` — `bevy_ecs` з фічами `bevy_debug_stepping`,
  `debug`, `trace`). Рендер Bevy **не** використовується — свій Vulkano-прохід.
- **Транспорт:** Renet 5.0 + netcode (`Cargo.toml:24`), два канали — ReliableOrdered
  та Unreliable (`server/src/net.rs:147-150`). **Ассети ніколи не їдуть UDP-каналом** —
  лише HTTP (`README.md:176`).

## 2. Воркспейс і крейти

| Крейт | Бінарі / роль | Ключова залежність |
|---|---|---|
| `common/` (`exsolis_common`) | бібліотека: протокол, блоки, чанки, інвентар | serde, bincode, bevy_ecs/reflect |
| `server/` (`exsolis_server_bin`) | авторитетна симуляція, порт UDP 5000 / HTTP 5001 | bevy_ecs, mlua (LuaJIT), axum, tesjit, tesjit-dwarf, fastpak |
| `client/` (`exsolis`) | вікно, Vulkan-рендер, glTF, SDUI | vulkano (git), vulkano-taskgraph, naga, gltf 0.16, winit |
| `crates/fastpak` | mmap-архів `.pak` з O(1) доступом | zrip (zstd), xxh3-64 хеші (`crates/fastpak/src/lib.rs:1-24`) |
| `crates/tesjit` | TS → Cranelift JIT, пісочниця, діагностика | cranelift, swc-подібний парсер в `check.rs`/`hir.rs` |
| `crates/tesjit-dwarf` | DWARF → `types.tdb` (реальні лейаути Rust-структур) | gimli/object; фічі в `crates/tesjit-dwarf/Cargo.toml` |
| `crates/tesjit-schema` | derive-макрос `TsSchema` для TS-компонентів | прок-макрос, використовується в `server/src/ts_backend.rs` |
| `crates/lua-bench-{luajit,luau,lua54}`, `crates/bms-bench` 🧪 | ізольовані Lua-бенчі | **поза воркспейсом** (`Cargo.toml:7`) |

Фічі: `server`: `standalone` (mimalloc), `advanced_worldgen` (opensimplex2) —
`server/Cargo.toml:64-67`; `client`: `tracy` (`tracing-tracy`) — `client/Cargo.toml:75-76`.

## 3. Спільний протокол (`common`)

✅ Реалізовано повністю в `common/src/lib.rs` (491 рядок).

### Константи та ідентифікатори

| Символ | Значення | Де |
|---|---|---|
| `PROTOCOL_ID` | `6` (бамп через entity-повідомлення, `EntityKind`) | `common/src/lib.rs:19` |
| `SERVER_ADDR` | `127.0.0.1:5000` | `common/src/lib.rs:20` |
| `TICK_RATE` | `20.0` Гц | `common/src/lib.rs:21` |
| `SPAWN_POS` | `[0.0, 28.0, 0.0]` — спільний сервер/клієнт | `common/src/lib.rs:24` |
| `HOTBAR_SIZE` | `9` | `common/src/lib.rs:445` |
| `PlayerId` / `EntityId` / `LevelId` | `u64` / `u64` / `u32` | `common/src/lib.rs:26,144` |
| `CHUNK_SIZE` / `CHUNK_VOLUME` | `32` / `32³ = 32768` | `common/src/chunk_blocks.rs:17-18` |
| SDUI-ліміти | XML ≤ 8 МБ, id ≤ 64, action/data ≤ 256, екранів ≤ 32 | `common/src/lib.rs:447-475` |
| Інші ліміти | mod-action id ≤ 128 B, payload ≤ 4096 B; model path ≤ 256; GLB ≤ 64 МБ; block-action ≤ 32 | `common/src/lib.rs:458-486` |

### Переліки

- **`Face`** (6 граней) + `normal()` — `common/src/lib.rs:81-102`.
- **`BlockAnimState`** — `Closed=0`, `Open=1`, `#[repr(u8)]`, парсинг `"closed"/"open"`
  (`common/src/lib.rs:115-141`). Нові стани — тільки append (wire-сумісність).
- **`EntityKind`** — `Player`, `Block`, `Item`, `Prop` (`common/src/lib.rs:148-164`).
- **`KeybindState`** — `Pressed`, `Released` (`common/src/lib.rs:440-443`).
- **`legacy_ids`** — заморожені числові id 11 вбудованих блоків (`common/src/lib.rs:69-79`).

### `ClientMessage` (14 варіантів, `common/src/lib.rs:197-278`) ✅

`MoveAndLook`, `Look`, `PlaceBlock{pos,kind,face}`, `BreakBlock`, `SelectHotbar(u8)`,
`SetRenderDistance(u8)`, `UiAction{ui_id,element_id,action,data}`,
`UiDrag{ui_id,source_id,target_id,data}`, `KeybindAction{id,state}`,
`AssetRequest{assets}`, `AssetSyncComplete`, `AssetLoadComplete{paths}`,
`CreativeGive{name}`, `UseBlock{pos,action}`.

> ⚠️ Усі рядкові поля (`ui_id`, `action`, `data`, `kind`, ім'я блока) — **ненадійний
> ввід**; сервер зобов'язаний валідувати довжину і вміст (коментарі `common/src/lib.rs:219-278`).

### `ServerMessage` (26 варіантів, `common/src/lib.rs:282-437`) ✅

`PlayerJoined`, `PlayerLeft`, `PlayerMoved`, `ChunkData`, `ChunkUnload`,
`BlockUpdate`, `YourPosition` (unreliable, повторюється кілька тіків),
`UiShow{id,xml}`, `UiHide{id}`, `RegisterKeybind`, `UnregisterKeybind`,
`AssetManifest`, `AssetDownload{url,assets}`, `AssetLoad{paths}`, `AssetUpdate`,
`AssetRemove`, `AssetDownloadFailed`, `ModAction{id,payload_json}`,
`YourPlayerId`, `SpawnEntity{entity_id,kind,state,model,scale,player_id}`,
`DespawnEntity`, `EntityStateUpdate`, `BlockList`, `InventorySync`,
`BlockAnimState`, `InventorySyncDiff`.

### Допоміжні типи

- `AssetHash{path,checksum}` (xxh3-64) — `common/src/lib.rs:30-35`; `ChunkCoord`,
  `BlockPos` — там же; `EntityState{x,y,z,yaw,pitch,speed,airborne}` — авторитетна
  швидкість для клієнтського вибору анімацій (`common/src/lib.rs:167-195`).
- `is_valid_mod_action_id()` — валідація `namespace:name` (`common/src/lib.rs:478-491`).

## 4. Світ: чанки, стрімінг, світогенерація

### Чанки ✅

- Кубічні `32³`, індексація `x + y*32 + z*32*32` (`common/src/chunk_blocks.rs:38`).
- **Палетне стиснення** `ChunkBlocks::pack/unpack`: ≤256 унікальних `BlockId` →
  палітра + упаковані індекси в `u64`-словах (`common/src/chunk_blocks.rs:39-148`);
  `set_block` повертає новий упакований чанк (`common/src/chunk_blocks.rs:149`);
  `is_uniform` — швидкий шлях одного блока (`common/src/chunk_blocks.rs:159`).
- Координати: `world_to_chunk` на сервері (`server/src/interaction.rs:137,150`).

### Стрімінг сервер → клієнт ✅ (`server/src/chunks.rs`, 418 рядків)

- `DEFAULT_RENDER_DISTANCE = 5`, `MAX_RENDER_DISTANCE = 32`, вертикальних шарів
  `VERTICAL_RENDER_DISTANCE = 2` (`server/src/chunks.rs:15-24`).
- Обмеження пропускної здатності: `MAX_CHUNK_SENDS_PER_PLAYER_PER_TICK = 16`,
  резерв каналу `RESERVE_BYTES = 512 КБ` (`server/src/chunks.rs:41,315`).
- Конвеєр систем (`server/src/chunks.rs:49-65`):
  `init_world_gen` (Startup) → `handle_render_distance_packets` →
  `init_player_render_state` → `compute_desired_chunks` → `queue_missing_chunks`
  (асинхронні таски в `GenerationTasks`, `server/src/chunks.rs:176`) →
  `poll_generation_tasks` → `stream_chunks_to_players` → `unload_out_of_range_chunks`.
- Ресурси: `ChunkWorld` (готові + в-генерації координати), `ChunkRenderState`
  (per-player радіус), `PlayerPosition` (`server/src/chunks.rs:137-176,418`).
- Клієнт: `receive_chunk_updates` (`client/src/streaming.rs:38`) + `ChunkRegistry`
  (`client/src/chunk_registry.rs:9-25`) + `Chunk::from_packed/set/get`
  (`client/src/chunk.rs:14-49`). Перший синк розрізняється через `FIRST_SYNC`
  (`client/src/streaming.rs:42,139`).

### Світогенерація 🟡

- **Простий режим (дефолт):** `SimpleWorldGen::generate_chunk` — плоский рельєф
  камінь/трава (`server/src/chunks.rs:95-135`).
- **Розширений режим** (`--features advanced_worldgen`, 🟡 feature-gated):
  `WorldGenerator` на OpenSimplex2 (`server/src/terrain.rs:258-294`) —
  шари continentalness / erosion / peaks-valleys / temperature / humidity,
  біоми за висотою і температурою (`server/src/terrain.rs:387-448`), поверхня/
  підповерхня/камінь за біомом (`server/src/terrain.rs:229-255,450-486`),
  3D-печери (cave/carver/large-cave) (`server/src/terrain.rs:499-527`),
  clamp висоти `0..255` (`server/src/terrain.rs:384`).
- Конфіг — **Lua-таблиця** `mods/worldgen.lua` (seed 12345, частоти fBm-шарів,
  `base_height=64`, `height_scale=64`), читається `WorldGen::from_lua`
  (`server/src/terrain.rs:529-553`); гарячий релоад — система `reload_worldgen_config`
  під `#[cfg(feature = "advanced_worldgen")]` (`server/src/chunks.rs:62`).

## 5. Блоки та реєстр

### `BlockRegistry` ✅ (`common/src/blocks.rs`, 930 рядків)

- `BlockDef{name, solid, transparent, block_entity, placeable, hidden, multiblock}`
  (`common/src/blocks.rs:23-36`). Реєстр — **дані, а не enum**: імена
  `namespace:name`, числові id призначаються при реєстрації.
- **11 вбудованих** (`common/src/blocks.rs:167-178`):
  `exsolis:air(0)`, `stone(1)`, `dirt(2)`, `grass(3)`, `sand(4)`, `water(5)`,
  `snow(6)`, `glass(7)`, `log(8)`, `leaves(9)`, `chest(10, block_entity=true)`.
- Реєстраційні API: `register_mod(name,solid,transparent,block_entity)` (183),
  `register_item()` — предмет: не-solid, не-placeable, поза чанками (208),
  `register_part()` — прихована частина мультиблока (226),
  `register_opart(name,master,...)` — орієнтована частина з фіксованим станом (244),
  `set_multiblock(master, layout)` (272), `master_for_part()` (286).
- Запити: `is_solid` (344), `is_transparent` (348), `is_placeable` (358),
  `is_air_like_name` (534 — air/barrier/...).
- `MultiblockLayout` + `orientation_parts` + `placement_pick(master,face,facing,eye_above)`:
  вибір конкретної частини за орієнтацією (двері, сходи, плити, стовпи).
  Використовується сервером при встановленні (`server/src/interaction.rs:491-502`).

### Зовнішні джерела блоків ✅/🟡

- **MC-pack (JSON-моделі Minecraft):** сервер сканує директорію
  (`server/src/blocks.rs:55-70,152-248`), клієнт бейкає моделі (`client/src/loader/`).
  Евристика solid/transparent `mc_flags` продубльована на сервері і клієнті —
  **має збігатися вручну** (`server/src/blocks.rs:249`, `client/src/blocks.rs:40`).
- **Thaumcraft bbmodel-пропи:** `scan_tc_block_names` — кожен `*.bbmodel` зі стебла
  папки стає блоком (`server/src/blocks.rs:80-91`).
- **Предмети з MC-pack:** `scan_item_names` + `mc_item_template`
  (`server/src/blocks.rs:112-136,188-205`).
- **Мультиблоки з MC-pack:** частини й орієнтовані частини додаються парою
  сервер/клієнт (`server/src/blocks.rs:136`, `client/src/loader/mod.rs:118-132`).

### Каталог анімацій блоків ✅

- `BlockAnimCatalog::from_json` (`common/src/blocks.rs:654-750`): набори станів,
  кліпи на стан (`BlockAnimClip{name,duration}`), переходи з масками
  `Full|Upper|Lower` і тривалістю (`BlockAnimTransition`, `common/src/blocks.rs:594-598`).
- Джерело на клієнті — `assets/animations/blocks.json` (шлях `client/src/blocks.rs:33`);
  на сервері — ресурс `ServerAnimCatalog` (`server/src/blocks.rs:21-27`).
- Поточний контент каталогу: лише `minecraft:oak_door` (closed/open, 0.2/0.4 с) —
  `assets/animations/blocks.json`.

## 6. Гравець, камера, рух

| Механіка | Статус | Де |
|---|---|---|
| Free-fly камера (WASD + Space вгору + Ctrl вниз, миша — огляд) | ✅ | `client/src/player.rs:182` (`fly_camera_look`), `README.md:102-105` |
| **Гравітації/колізій немає** — політ вільний | 🟡 | `README.md:102`; серверних колізій нема (`server/src/movement.rs` — лише швидкість) |
| Серверний рух: `SERVER_MOVE_SPEED = 8.0`, `apply_player_input` → `send_position_updates` (повтор пакета ×3) | ✅ | `server/src/movement.rs:7-8,38-50` |
| Авторитетна позиція себе: `YourPosition` unreliable + повтори | ✅ | `common/src/lib.rs:300-307` |
| Клієнтське згладжування: follow `FOLLOW_RATE=15`, телепорт при стрибку > `SNAP_DISTANCE=8` | ✅ | `client/src/player.rs:32-36` |
| Viewmodel-аватар від 1-ї особи: `VIEWMODEL_OFFSET`, `MODEL_VISUAL_LIFT`, згладжена швидкість `SPEED_SMOOTHING=8` | ✅ | `client/src/player.rs:422-439,379-414` |
| Спавн гравця, `Player`/`PlayerMap`/`Inventory`/`Container` компоненти | ✅ | `server/src/main.rs:55-66,94-95`; `spawn_joined_player` (`server/src/events.rs:117`), `attach_player_components` (195) |
| Дистанція рендеру від клієнта: `SetRenderDistance(u8)` клампиться до 32 | ✅ | `server/src/chunks.rs:182-189` |
| Приховування тіла локального гравця (`hide_local_player_body`) | ✅ | `client/src/entities.rs:119` |

## 7. Взаємодія з світом

### Клієнт ✅ (`client/src/interaction.rs`)

- DDA-рейкаст вокселів: `REACH = 8.0`, `RAYCAST_STEP_LIMIT = 64`
  (`client/src/interaction.rs:22-23,214,292-304`); ціль — `BlockTargeting`.
- ЛКМ — зламати, ПКМ — встановити (і `UseBlock` для block-entity, див. нижче);
  вибір слота цифрами 1–9 і колесом миші (`client/src/interaction.rs:98-181`).
- Підсвічування цілі відбувається шейдерно/мешингом (див. `client/src/render/`).

### Сервер ✅ (`server/src/interaction.rs`, 792 рядки) — авторитетна валідація

- `MAX_REACH = 8.0` продубльовано на сервері (`server/src/interaction.rs:40`);
  перевірка `within_reach` від **серверної** позиції гравця (150-159).
- `handle_place_block` (322): ціль не повітря; блок placeable; **предмет у руці
  береться з серверного інвентаря**, а не з пакета; мультиблок ставиться
  атомарно — всі клітини мають бути завантаженим повітрям, інакше нічого (419-479).
- `handle_break_block` (677): ціль не повітря; руйнує всі клітини мультиблока
  (`break_cells`, 559); вміст block-entity-контейнера віддається гравцю, решта
  дропається у інвентар/втрачається з логом (747-767).
- `handle_use_block` (165): ПКМ по block-entity → резолв анімації за action-рядком
  (довжина ≤32), broadcast `BlockAnimState` (221-270).
- `handle_select_hotbar` — вибір слота пушить `InventorySync(Diff)` назад.
- Усі операції: `apply_and_broadcast` — зміна чанка + пакет усім, чиї радіуси
  покривають координату.

## 8. Інвентар і креатив

### Ядро ✅ (`common/src/inventory.rs`, 292 рядки)

- `INVENTORY_SIZE = 36`, `MAX_STACK = 64` (`common/src/inventory.rs:13-18`).
- `Slot{id:BlockId, count}`, `Inventory{slots[36], selected}` (21-36).
- Операції: `add_item` (77 — стопування потім порожні слоти), `absorb` (116),
  `remove_one` (129), `click(index,right)` (147 — лівий повний/правий один предмет
  курсор), `stash_held` (216), `grab` (225), `select` (68).

### Серверна синхронізація ✅

- `InventorySyncPlugin`: `sync_new_inventories`, інкрементальний diff
  `InventorySyncDiff` через `hotbar_diff` + лог останнього стану
  (`server/src/inventory_sync.rs:27-155`); повний снапшот — на вході гравця.
- Креатив: `CreativeGiveRequested` → `give_stack()` (`server/src/creative.rs:63-107`),
  клік по інвентарю — `apply_inventory_clicks` (`server/src/creative.rs:142`),
  який стоїть **перед** Lua-форвардером UI-action — креативні кліки не доходять до модів.

### Lua-шар інвентаря 🎛️ (`mods/player_inventory.lua`, `mods/container.lua`)

- `Container` (нуль-індексний, `get/set/swap/each`), `PlayerInventory` (36 слотів,
  полісі стакування, `give/remove_one/selected_item`). Lua **не володіє** предметами —
  лише політики/рендер поверх Rust-авторитету (коментарі `mods/main.lua:1-60`).

## 9. Сутності (entities)

✅ Реалізовано (`server/src/entities.rs`, 480 рядків; клієнт — `client/src/entities.rs`).

- **Компоненти:** `EntityIdComponent`, `EntityKindComponent`, `EntityModel`,
  `EntityTransform(EntityState)`, `BlockEntity` (прив'язка до `BlockPos`).
- **`EntityRegistry`**: `records()` (сортовано за id), `get/entity_of/id_of/kind_of`,
  `at_block`, `anim_at_block/set_anim_at_block` (`server/src/entities.rs:90-181`).
- **Життєвий цикл:** `SpawnEntityRequest`/`DespawnEntityRequest` меседжі →
  `spawn_requested`/`despawn_requested`/`sync_player_entities` (chain, GameplaySet)
  (`server/src/entities.rs:181-218`). Моделі валідуються (`validate_model`, 224);
  гравці при спавні отримують аватар і `player_id`.
- **Види:** `Player` (аватар, стабільний id сесії), `Block` (block-entity, не рухається),
  `Item` (дроп), `Prop` (мод-проп без поведінки). 🟡 Коментар у коді прямо каже:
  «No gravity/ground query yet» для Item (`server/src/entities.rs:386`) — фізики падіння
  предметів фактично немає, хоча тип і документація її обіцяють.
- **Клієнт:** `receive_entity_messages` (spawn/despawn/state), інтерполяція до
  `EntityTarget` з телепортом при великому стрибку (`client/src/entities.rs:107-311`),
  `drive_block_animations` для block-entity (327-379).
- **Lua:** `api.spawn_entity/despawn_entity/set_entity_state/get_block_entity/
  list_entities` (див. §15); приклад — `mods/entities.lua` (качка-проп, сундук).

## 10. Анімація

### Скілетна (персонажі/пропи) ✅ (`client/src/anim.rs`, 1630 рядків + `client/src/anim/rig.rs`)

- `Animator`: відтворення, кросфейди `Transition` (easing, маски `Full|Upper|Lower`),
  `compose_palette` — палітра матриць для GPU (`client/src/anim.rs:657-902`).
- **Ролі кліпів** `ClipRole`: Rest, Idle, Walk, WalkSlow, Run, TailSway (адитивна),
  EmoteHands, Sit, SitAlt, RestAlt, `Unknown(i)`; локомоція — Walk/WalkSlow/Run
  (`client/src/anim.rs:40-114`). Класифікація автоматична за статистикою кліпу
  (root motion, рухомі суглоби) — `classify_clip` (433), ручні оверрайди для
  `girl.glb`/`girl2.glb` (`GIRL_CLIP_ROLES`, 970-996) + маніфест-файл.
- Локомоція обирається за **серверною швидкістю**: `speed > 3.2` → Run, інакше Walk,
  темп масштабується `natural_speed` (`client/src/anim.rs:754-768`).
- Ріг із glTF: `Rig::build` (скелет, суглоби, батьківські ланцюжки) —
  `client/src/anim/rig.rs:105`; `UseSwing` — замахи рукою (`client/src/anim.rs:608`).

### Блокові анімації ✅

- Серверно-авторитетний стан (`BlockAnimState`), клієнт грає кліп за ім'ям з каталогу
  (§5), перехід — із каталогу або дефолтний кросфейд (`client/src/entities.rs:316-379`).
- **Анімовані текстури блоків:** `tick_block_anims` + `BlockAnims` у
  `client/src/texture.rs:305,356` — покадрове прокручування атласів (mcmeta).

## 11. Рендер: Vulkan, мешинг, текстури

✅ Власна Vulkano-система, Bevy Render не використовується (`client/src/render/mod.rs:1-9`).

### Пла́гін і конвеєр (`client/src/render/mod.rs:29-55`)

`RendererPlugin` (chain в GameplaySet):
`setup_renderer` → `update_world_window` → `route_mod_actions` →
`prepare_gpu_effects` → `invalidate_stale_meshes` → `invalidate_for_asset_change` →
`queue_chunk_meshing` → `collect_finished_meshes` → `upload_ready_chunk_meshes` →
`cleanup_removed_chunk_meshes` → `upload_gltf_assets` → `sync_gltf_instances` →
`render_frame`. Плюс власні `TexturePlugin` (усередині) і ініціалізація `GltfModels`,
`WorldWindow`.

### GPU (`client/src/render/gpu.rs`, 1830 рядків)

- `VulkanContext` (створюється в `setup_vulkan`, `client/src/vulkan_prelude.rs:43-73`),
  vulkano-taskgraph: задачі `Chunks`, `Gltf`, `Effects`, `Ui` на Graphics-черзі
  (`client/src/render/gpu.rs:1169-1290`).
- **Bindless-текстури:** set 0 — bindless-глобалі (індекс `0xFFFFFFFF` = відсутня),
  set 1 — storage-буфери чанків/glTF (`client/src/render/gpu.rs:218,409,1412-1538`).
- Суб-алокатор вершин/індексів на `offset-allocator`
  (`client/src/render/allocator.rs`, `GpuMeshAllocation`).
- Зворотна сумісність кадру: `VulkanError::OutOfDate` відловлюється (1823);
  PresentMode — Mailbox, вікно 1920×1080 (`client/src/main.rs:96-104`).

### Мешинг ✅ (`client/src/mesh.rs` + `client/src/render/meshing.rs`)

- Видимість граней через 6 face-сусідніх чанків (снапшот); сусід «ще не завантажено»
  читається як повітря → пере-мешинг при прибутті сусіда
  (`client/src/render/meshing.rs:74-156`).
- Bindless per-face текстури: ім'я текстури печеться у вершину як `sampled_text`;
  фіксований per-face шейдинг `shade_for_normal` (верх світліший) —
  `client/src/mesh.rs:1-9,300`.
- Async 3-етапний мешинг: бюджети `MAX_MESH_TASKS_STARTED_PER_FRAME = 8`,
  `MAX_UPLOADS_PER_FRAME = 4` (`client/src/render/meshing.rs:30-35`).
- Air-like блоки (air, barrier) не малюються (`client/src/mesh.rs:230`).

### Текстури ✅

- `TextureManager` + `TextureMapping` (per-block face мапінг):
  `client/src/texture.rs:40-95`, `client/src/block_textures.rs:19-51` (🟡 TODO у коді:
  ключі «best guess» — `client/src/block_textures.rs:9`).
- Для вбудованих блоків — заміна на MC-імена, біомний тінт (`apply_biome_tint`,
  `client/src/loader/mod.rs:157`).

## 12. Завантажувачі моделей: glTF, MC-pack, Blockbench, OBJ

### glTF ✅ (`client/src/gltf.rs`, 2437 рядків)

- Власний декодер: документ, сітки, примітиви, матеріали (`AlphaMode`), текстури,
  анімації; GPU-форми `GltfGpuVertex/Mesh/Primitive/Material` (`client/src/gltf.rs:48-225`).
- Утиліти: конверсія координат (Y-up↔ігрова), MikkTSpace дотичні,
  вершинні атрибути, криві анімації (`client/src/gltf_utils/`: `convert_coordinates`,
  `mikktspace`, `vertex_attributes`, `animation/curves`).
- Завантаження на GPU та інстансинг: `upload_gltf_assets`, `sync_gltf_instances`,
  `GltfModelInstance` (scale/first_person/world_offset) — `client/src/gltf.rs:1210-1590`.
- **Серверна нормалізація:** `.gltf`→`.glb` конверсія (v1/v2) і перекодування
  WebP-текстур у PNG при побудові каталогу ассетів (`server/src/gltf_pack.rs:36-222`),
  кеш у `.exsolis/cache/gltf-pack/`; ліміт GLB 64 МБ (`common/src/lib.rs:473`).

### Block-моделі ✅ (`client/src/loader/`)

- `McPack` — JSON-моделі MC (blockstates+models+mcmeta), бакінг у `BakedModel`
  (квади/трикутники, RenderType: opaque/cutout/translucent), стаб-куби для
  нерозібраних блоків (`client/src/loader/mcmodel.rs:440-514`).
- `BbModel` — Blockbench-моделі (включно з анімаціями `BbAnimInfo`) —
  `client/src/loader/bbmodel.rs`; `ObjMesh` — мінімальний OBJ/MTL —
  `client/src/loader/obj.rs`; об'єднані під `BakedModel` (`client/src/loader/baked.rs`).
- Сканери імен блоків/пропрів/предметів: `scan_mc_block_names`, `scan_tc_block_names`,
  `scan_item_names` (`client/src/loader/mod.rs:39-132`) — дзеркалять серверні.

## 13. UI: серверно-керований XML (SDUI)

### Серверні шаблони ✅ (`server/src/ui_template.rs`, 566 рядків)

- Директиви: `{{path}}` інтерполяція, `v-if="path"`, `v-for="item in path"`
  (застосовується перед `v-if`; атрибути знімаються) (`server/src/ui_template.rs:3-17`).
- Дані: `DataValue` з Lua-таблиць (`data_from_lua`, 113), рендер `render()` /
  `render_file(name)` (478-510) — тільки з `assets/xml/`, без `..`.

### Клієнт ✅ (`client/src/ui/`, 11 файлів)

- **Парсер:** теги `div|label|button|img|cursor` (інші — помилка), атрибути
  стилів/подій (`client/src/ui/parse.rs:158-245`); ліміти глибини/розміру, валідація
  `src` для img, спец-прев'ю `block#name`/`item#name` (308-358).
- **Стилі:** `parse_val/parse_rect/parse_color`, `ResolvedStyle`, якірні обгортки
  (`client/src/ui/style.rs:16-386`).
- **Спавн у Bevy UI:** `spawn_ui`, компоненти кліку/ховера, скролбари
  (`UiScrollbarRail/Thumb`), віртуалізація списків `UiVirtualList`
  (`client/src/ui/spawn.rs:42-409`).
- **Drag&drop:** `Draggable/Droppable/DragGroup/ActiveDrag`,
  `cancel_drag_if_ui_hidden` (`client/src/ui/drag.rs:55-266`).
- **Події:** клік/pointer-enter/leave → `UiAction`, ховер-стилі
  (`client/src/ui/events.rs:26-232`); рендер-бридж — гліф-атласи, картинки,
  `extract_ui` у PostUpdate (`client/src/ui/render_bridge.rs:766-834`).
- **Менеджер:** `UiManager{show,hide,hide_remote,close_remote_modals}`,
  модальність і захоплення інпуту (`client/src/ui/mod.rs:44-165`); Esc закриває
  remote-модалки (`escape_and_cursor`), скрол пам'ятається між відкриттями.
- **Головне меню** — локальний клієнтський екран: `mount_main_menu`/`show_main_menu`
  (`client/src/ui/client_ui.rs:36-100`); **dev-reload на F5** — opt-in плагін,
  не підключений за замовчуванням (`client/src/ui/dev_reload.rs:39-84`).
- Серверна сторона: `dispatch_ui_packets` валідує, що екран відкритий саме цьому
  гравцю (`server/src/ui.rs:251-356`), `track_open_screens`, `send_hud`
  (`server/src/ui.rs:62`, викликається лише при зміні хотбара).
- Екрани в проді: `assets/xml/{hud,inventory,ui,ui2}.xml` (див. §21).

## 14. Кейбінди

✅ **Серверно-керовані:** моди реєструють `{id("ns:name"), key, description, category}`
через `api.register_keybind` / TS `register_keybind` → клієнт зберігає в
`KeybindRegistry`, шле `KeybindAction{id,state}` (Pressed/Released) →
сервер форвардить у Lua-подію `keybind` / TS-обробник. Код:
`common/src/lib.rs:325-334,440`, `client/src/keybinds.rs:9-102` (`parse_keycode`),
`server/src/scripting.rs:576-597,1238-1266`, `server/src/ts_backend.rs:1133`.
📐 Персистентний ремапінг на клієнті заявлено в README (`README.md:111`) —
окремого збереження в коді не знайдено, реєстр живе в пам'яті.

## 15. Скриптинг: Lua

✅ (`server/src/scripting.rs`, 1974 рядки; mlua + LuaJIT vendored, `Cargo.toml:49`).

### Події (`api.on(event, fn)`, `server/src/scripting.rs:440-458`)

`player_join`, `player_leave`, `place_block`, `break_block`, `select_hotbar`,
`ui_action`, `ui_drag`, `keybind` — форвардери в `server/src/scripting.rs:989-1266`.
Дискретні події пушаться; безперервний рух тягнеться пулом (`api.get_player_pos`
з `on_tick`, 20 Гц), а не пушем (коментар 30-34).

### API-поверхня (`api.*`)

| Функція | Призначення | Де |
|---|---|---|
| `on(event, fn)` / `on_tick(fn)` | підписка / щотікова | 440, 459 |
| `blocks()`, `block_id(name)`, `is_placeable(name)` | реєстр блоків | 473, 491, 506 |
| `get_inventory(player_id)`, `stash_held` | Rust-авторитетний інвентар (36 слотів, Lua 1-based) | 522, 544 |
| `send(player_id, kind, ...)` | сире `ServerMessage` одному | 557 |
| `broadcast`, `broadcast_except`, `broadcast_action[_unreliable]` | усім / крім / візуальні ModAction | 650-713, 669-675 |
| `set_block(x,y,z,name)` | світова правка (з валідацією) | 734 |
| `give_block(player_id,name,count?)` | креативна видача | 758 |
| `spawn_entity(kind,opts)`, `despawn_entity(id)`, `set_entity_state(id,opts)` | сутності | 792, 831, 844 |
| `get_player_pos`, `list_players`, `get_block`, `get_block_entity`, `list_entities` | pull-запити (tick-scope) | 1296-1364 |
| `register_keybind{...}` | кейбінди (§14) | 576 |
| `render_xml(name|tpl, data?)` | SDUI-шаблон (§13) | 630 |

Запити драняться щотік після усіх колбеків (`drain_script_requests`, 1375) і
перетворюються на реальні ECS-ефекти/пакети перед `flush_outgoing`.
**Хот-релоад:** `check_and_reload_mods`/`reload_mods` (304, 329) — битий мод
пропускається з логом, сервер не падає. Моди: `mods/**/*.lua` + `mods/fly/`.

## 16. Скриптинг: TypeScript + tesjit JIT

✅ Повноцінний другий бекенд: TS → анотації → HIR → Cranelift native (`crates/tesjit/`),
хост у `server/src/ts_backend.rs` (3580 рядків) + `server/src/ts_ecs.rs` (1191).

### Мова (підмножина v1) — `crates/tesjit/README.md`, `documentation/scripting/typescript-modding.md`

- Кожна межа функції анотована (`declare function log(x: f64): void;`), без
  неявних конверсій (`as` явний), локальний вивід типів.
- Типи: `i32`, `f64`, `boolean`, `void`, `string`, `i64`, масиви, `Option<T>`
  (тегований вказівник, `some/none/isSome/unwrap`), структурований ECS-доступ.
  Топ-левельні `let/const` **ще не підтримуються** (`mods/ts/example.ts:6-7`).

### Typed ECS ✅

- Системи: `export function on_tick(query: Query<[Entity, Mut<Position>], [With<PlayerTag>, Without<Disabled>]>, commands: Commands, config: Res<ModConfig>): void`
  — пакування колонок Bevy-таблиць напряму, без копіювання (`crates/tesjit/src/abi.rs:10-26`,
  `server/src/ts_ecs.rs:519,855,1042`).
- `Commands.spawn` з типізованими компонентами застосовується після всіх модів.
- Схеми компонентів: derive `TsSchema` (`crates/tesjit-schema`) або DWARF
  (`types.tdb`, `server/src/typedb.rs:28-90`) — сервер крос-чекне лейаути, розсинхрон = помилка.
- Хост-функції (declare, `server/src/ts_backend.rs:437-1133`): `log`, `world_token`,
  `player_count/player_id_at/player_x|y|z`, `get_block/set_block`, `send/broadcast`,
  `query_players/query_row_count/row_stride/row_offset/row_get_f32|i64/row_set_*`,
  `field_offset/type_size`, `component_access_id`, `render_xml`, `register_keybind`,
  команди `commands_set_block/despawn`.

### Пісочниця ✅ (`crates/tesjit/src/runtime.rs`)

- Fuel-бюджет на виклик (`runtime.rs:33,588-600`), bump-арена фіксованого розміру
  на модуль (120-193), bounds-check на пам'ять; порушення = **trap**
  (`IndexOutOfBounds|ArrayOverflow|OutOfMemory|FuelExhausted|RegionUnknown`, 38-58),
  а не паніка. Битий мод при релоаді зберігає останній робочий білд.
- Життєвий цикл: `ts_reload_system` → `ts_forward_*` (join/leave/place/break/select)
  → `ts_tick_system` → `ts_drain_system` (`server/src/ts_backend.rs:1838-1870,2095-2175`).
- Приклади в `mods/ts/`: `example.ts`, `demo_option.ts`, `typed_rows.ts`,
  `component_access.ts`, `phase2_smoke.ts`; `showcase_orbit.ts.off` — **вимкнений** (`.off`).

## 17. Візуальні ефекти модів (GPU)

✅ (`client/src/render/effects.rs` + `effects_gpu.rs`; сервер — `api.broadcast_action`).

- Маніфест пакета `.fxm` (JSON, `format_version=1`): маршрути дій
  (`ActionRoute{id, compute_pass, mode, fields, follow_model, lifetime}`),
  паси (compute/graphics, WGSL через naga → SPIR-V), буфери, зображення, текстури
  (`client/src/render/effects.rs:57-305`); валідація лімітів (315-340).
- Інстанс-пул: `spawn` (вільний або ключовий слот), `update`/`stop` за ключем,
  `linger`, per-instance буфери, frame-буфер 304+ байти (offsetи в `effects_gpu.rs:65-71`).
- WGSL-ассети валідуються при завантаженні (`WgslAsset`, `client/src/assets.rs:158-166`),
  entry points вибираються з маніфесту.
- Клієнт без хендлера тихо ігнорує екшени (`README.md:239`, `common/src/lib.rs:344-356`).
- Приклад: `mods/fly/` — `server.lua` (спейс-burst, аура на F, буст на Q) +
  `assets/{effect,aura}.fxm` + WGSL `fly.wgsl`, `aura.wgsl` (див. §21).

## 18. Асети та fastpak

### fastpak ✅ (`crates/fastpak/`, 10 файлів)

- Формат: магія `RPAK\r\n\x1a\n`, версія 1, хедер 128 B, запис 40 B
  (`crates/fastpak/src/format.rs:24-27`); on-disk хеш-таблиця xxh3-64 → O(1);
  per-asset zstd-кадри; групування за розширенням; zero-copy для raw
  (`crates/fastpak/src/lib.rs:1-24`).
- API: `PakBuilder/Intent`, `Pak::get/get_many/get_many_par/info/find/verify`,
  `merge` (overlay `LastWins`), `PackStats` (`crates/fastpak/src/lib.rs:46-51`).
- Харднинг: checksums хедера/індекса, bounds-check, guard від decompression bomb.

### Серверна роздача ✅ (`server/src/assets.rs`, 781 рядок)

- Сканування `assets/` + `mods/**/assets` (включно з `.fxm/.wgsl`), маніфест
  `{path,xxh3}` (`server/src/assets.rs:40-70`); на джойн — `AssetManifest`,
  дельта-паки лише зміненого (`make_delta`, 70-100), URL для HTTP.
- Axum HTTP на `0.0.0.0:5001` (`EXSOLIS_ASSET_BIND_ADDR`), публічний origin
  (`EXSOLIS_ASSET_BASE_URL`); слухач лінивий, самознищується після 30 с простою
  (`server/src/assets.rs:37,152-195`).
- **Хот-релоад:** поллінг метаданих (`refresh_and_push_updates`) → `AssetUpdate`
  підключеним клієнтам; GLB > здор. ліміту не потрапляють у маніфест (666).

### Клієнтський кеш ✅ (`client/src/assets.rs`, 1027 рядків)

- Персистентний кеш `~/.exso/downloaded/` (`EXSOLIS_ASSET_CACHE_DIR`), звірка
  маніфесту, завантаження лише відсутнього, верифікація чексум, мердж дельт,
  екстракт-оверлей (`client/src/assets.rs:94-120,744-967`); ліміт дельти 2 Гіб.
- Реєстр хендлерів за розширенням: `.png`, `.fxm` (effects), `.glb`, `.wgsl`,
  `.json` (анімації блоків)... (`AssetHandlerRegistry`, 33-61);
  воркери у фоні, подія `AssetCacheChanged` релоадить текстури/меші/UI.

## 19. Мережа

✅ (`server/src/net.rs`, `client/src/net.rs`, `server/src/network.rs`).

- Renet 5.0 + netcode: reliable-ordered (64 МБ пам'яті каналу) + unreliable
  (`client/src/main.rs:62-77`); `PROTOCOL_ID=6`.
- Сервер: `drain_incoming` (усі канали → `IncomingPacket{player_id,msg}`) →
  системи читають; `flush_outgoing` — один на фрейм (`OutgoingPacket{target,payload,channel}`),
  `broadcast/broadcast_except/to` (`server/src/net.rs:12-207`, `server/src/network.rs:1-46`).
- `NetSet::Receive/Send`, `GameplaySet` — порядок усередині кадру задокументовано в
  `documentation/networking.md`; пакети десеріалізуються `bincode` (serde derive).
- Анти-спуфінг вводу: `is_spoofed_loopback` на клієнті (`client/src/net.rs`).
- **Дисклеймер:** валідація вхідних дейти — на сервері (довжини, reach, відкриті UI).

## 20. Інструменти та бенчмарки

🧪 Не ігрові:

- `just bench-scripting` — BMS (LuaJIT/Luau/Lua54) vs native Rust vs tesjit vs Bevy
  на 10k сутностей `x += v*dt` (`justfile:18-44`, `README.md:211-218`).
- `crates/tesjit/benches/`: `scripting.rs`, `ecs_spike.rs`, `query_showcase.rs`,
  `bevy_app_tick.rs`; `crates/tesjit/bench/fixtures/`: fib на C/Java/Lua/Rust/TS.
- `crates/{lua-bench-*,bms-bench}` — ізольовані раннери (кожен лінкує свою Lua).
- `just export-types` — DWARF-експорт `types.tdb` (`justfile:9-13`).
- `tools/glb2bb.py`, `tools/bb_anim.py` — офлайн конвертери glTF↔Blockbench.
- `crates/tesjit-dwarf/examples/dump.rs` — утиліта дампу типів.

## 21. Контент: ассети, моди, XML

### Ассети (`assets/`)

| Група | Вміст |
|---|---|
| `assets/blocks/*.png` (15) | cherry_leaves/log/log_top/planks, cornflower, dirt, fern, glass, grass_side/top, sand, snow, stone, tall_grass, water |
| `assets/models/` | `avocado.glb`, `duck.glb`, `labs.glb` (47 МБ), `girl.glb`, `girl2.glb`, `AnimatedColorsCube.glb`, `girl/girl2 bbmodel`, `dragon/`, `player/girl_base.*`, `thaumcraft/*.bbmodel` (4 пропи) |
| `assets/xml/` (4) | `hud.xml`, `inventory.xml`, `ui.xml`, `ui2.xml` |
| `assets/animations/blocks.json` | каталог блокових анімацій: тільки `minecraft:oak_door` |
| `assets/ui/fastfetch.png` | картинка для UI |

### Моди (`mods/`)

| Мод | Що робить |
|---|---|
| `mods/main.lua` 🎛️ | інвентар-екран (E), HUD, креативна сітка з `api.blocks()` |
| `mods/container.lua`, `player_inventory.lua` 🎛️ | примітиви контейнерів і політика інвентаря (36 слотів) |
| `mods/worldgen.lua` 🎛️ | конфіг розширеної світогенерації (§4) |
| `mods/entities.lua` 🎛️ | приклад entity API (качка-проп, сундук) |
| `mods/fly/` 🎛️ | GPU-ефект «fly burst» + аура (`server.lua`, `.fxm`, WGSL) |
| `mods/ts/*.ts` | приклади TS-ему (див. §16); `showcase_orbit.ts.off` вимкнено |
| `mods/exsolis.d.ts`, `exsolis.generated.d.ts` | ambient-типи хост-API для IDE |
| `examples/mod-effects/fly/` | мінімальна копія fly-ефекту як пакет-приклад |

## 22. Тести

256 `#[test]` у 31 файлі. Найбільші: `crates/tesjit/src/tests.rs` (1583 рядки),
`client/src/anim.rs`, `client/src/gltf.rs`, `client/src/loader/mcmodel.rs`,
`server/src/ts_backend.rs`, `common/src/blocks.rs`, `server/src/gltf_pack.rs`.
Повний перелік файлів з `#[test]` — додаток A (колонка «тестів» > 0).
Бенчі не є тестами: `cargo bench -p tesjit --bench scripting` тощо (§20).

## 23. Конфігурація та керування

### Env-змінні

| Змінна | Дефолт | Де |
|---|---|---|
| `EXSOLIS_ASSET_DIR` | `assets/` | `server/src/assets.rs:480` |
| `EXSOLIS_ASSET_BIND_ADDR` | `0.0.0.0:5001` | `server/src/assets.rs:167` |
| `EXSOLIS_ASSET_BASE_URL` | `http://<хост>:5001` | `server/src/assets.rs:171` |
| `EXSOLIS_ASSET_CACHE_DIR` | `~/.exso/downloaded/` | `client/src/assets.rs:101-116` |
| `EXSOLIS_MODS_DIR` | `mods/` | `server/src/assets.rs:493` |
| `EXSOLIS_TYPES_DB` | `./types.tdb` | `server/src/typedb.rs:28-45` |
| MC-pack / TC-pack шляхи | env, дефолт `assets/models/thaumcraft` | `client/src/loader/mod.rs:28-69` |

### Керування гравцем

WASD рух, Space вгору, Ctrl вниз, миша — огляд, ЛКМ зламати, ПКМ поставити/
використати, 1–9 та колесо — слот хотбара, E — інвентар (Lua-кейбінд мода),
F5 — dev UI-reload (opt-in). Дивіться §6, §7, §14.

### Запуск

`just` (сервер у фоні + клієнт) або вручну:
`cargo run --bin exsolis_server_bin` і `cargo run --bin exsolis` (`README.md:72-83`).

## 24. Що НЕ працює / частково / розбіжності

1. 🟡 **Немає гравітації та колізій гравця** — free-fly (`README.md:102`); серверний рух —
   лише швидкість без світу (`server/src/movement.rs`).
2. 🟡 **Item-сутності без фізики падіння** — коментар «No gravity/ground query yet»
   (`server/src/entities.rs:386`), попри обіцянку«simple gravity» у типі `EntityKind::Item`.
3. 🟡 **Розширена світогенерація** вмикається лише `--features advanced_worldgen`;
   без неї — плоский `SimpleWorldGen` (`server/src/chunks.rs:62,95`).
4. 🟡 **`block_textures` ключі — «best guess»** (`client/src/block_textures.rs:9`, TODO):
   мапінг текстур вбудованих блоків може не збігатися з реальними ассетами.
5. 🟡 **TS:** топ-левел `let/const` не підтримується (`mods/ts/example.ts:7`);
   `showcase_orbit.ts.off` вимкнено суфіксом; плейсхолдер-колонки в старому шляху
   `QueryRows` (`server/src/ts_backend.rs:1614`).
6. 🟡 **Кейбінд-ремапінг** обіцяно в README, але реєстр неперсистентний (`client/src/keybinds.rs`).
7. 📐 **Плани без коду:** мультирівневий сервер (`documentation/plans/LEVEL_PARADIGM_PLAN.md`),
   предмети/зачарування/здібності (`ecs-items-and-abilities-plan.md`,
   `stage2-crossmod-items-plan.md`), інкрементальні оновлення UI
   (`ui_incremental_update_plan.md`), glTF-parity з Bevy (`GLTF_BEVY_PARITY_PLAN.md` —
   «no code changed yet»), golden-тести glTF (`GLTF_GOLDEN_TEST_PLAN.md`).
8. 🟡 **`mc_flags` евристика продубльована** в сервері та клієнті і має триматися в синку вручну
   (`server/src/blocks.rs:249`).
9. 🧪 `crates/fastpak/src/lib.rs` містить хардкодений тест-шлях `/home/nestor/Games/...`
   (`test_pack_and_fetch_goldclient`) — тест непов'язаний із грою.

## 25. Документація та плани

`documentation/README.md` — індекс. Ключові: `architecture.md`, `world-and-blocks.md`,
`networking.md`, `rendering.md`, `entities-and-animation.md`, `lua-modding.md`,
`assets.md`, `mod-effects.md`, `build-and-tooling.md`,
`scripting/{typescript-modding,typescript-runtime}.md`, `ui/{xml-ui,xml-ui-internals}.md`,
`blockbench/` (3 скіли), `plans/` (12 файлів — див. §24.7), `ideas-for-the-future.md`
(XML-дисплеї на предметах — брейншторм, не план реалізації).

---

## Додаток A: файл-індекс кожного `*.rs`

> Згенеровано скриптом під час інвентаризації (2026-12-22): шлях, рядки, кількість `#[test]`,
> перший doc-коментар або заголовок модуля. Файли поза воркспейсом (bench-крейти) — у кінці таблиці.

| Файл | Рядки | Тестів | Призначення (перший коментар) |
|---|---|---|---|
| `common/src/blocks.rs` | 930 | 9 | Data-driven block registry. Replaces the old hardcoded `BlockType` enum. |
| `common/src/chunk_blocks.rs` | 218 | 4 | Palette-compressed chunk block storage, shared by server and client. |
| `common/src/inventory.rs` | 292 | 4 | Server-authoritative player inventory: 9 hotbar slots + 27 main slots. |
| `common/src/lib.rs` | 491 | 0 | use serde::{Deserialize, Serialize}; |
| `server/src/assets.rs` | 781 | 0 | Asset catalog and on-demand HTTP(S) pak delivery. |
| `server/src/blocks.rs` | 272 | 0 | Server-side block registry resource. |
| `server/src/chunks.rs` | 418 | 0 | use super::*; |
| `server/src/creative.rs` | 210 | 0 | Game-layer inventory interactions: creative give + slot clicks. |
| `server/src/entities.rs` | 480 | 4 | Authoritative registry for everything in the world that is not a block. |
| `server/src/events.rs` | 333 | 0 | use crate::entities::{DespawnEntityRequest, SpawnEntityRequest, SpawnExtra}; |
| `server/src/gltf_pack.rs` | 865 | 6 | glTF → GLB conversion at catalog build time. |
| `server/src/interaction.rs` | 792 | 0 | Server-authoritative block placement/breaking + hotbar selection. |
| `server/src/inventory_sync.rs` | 216 | 4 | Authoritative hotbar/inventory wire sync — the protocol contract every |
| `server/src/lib.rs` | 26 | 0 | Shared server-side code used by both the server binary and the client. |
| `server/src/main.rs` | 162 | 0 | collections::HashMap, |
| `server/src/movement.rs` | 104 | 0 | use crate::net::{self, OutgoingPacket}; |
| `server/src/net.rs` | 207 | 0 | Single door for the Renet server. |
| `server/src/network.rs` | 46 | 0 | use super::*; |
| `server/src/scripting.rs` | 1974 | 3 | Scope, deliberately kept small for v1: |
| `server/src/terrain.rs` | 680 | 0 | use exsolis_common::{BlockId, ChunkCoord, CHUNK_SIZE}; |
| `server/src/ts_backend.rs` | 3580 | 20 | TypeScript mod runtime — the second scripting backend. |
| `server/src/ts_ecs.rs` | 1191 | 0 | Bevy table access for tesjit's zero-copy query ABI. |
| `server/src/typedb.rs` | 90 | 0 | Type database (`types.tdb`) loaded at server start. |
| `server/src/ui.rs` | 356 | 0 | Server-side handling of client-reported SDUI interactions. |
| `server/src/ui_template.rs` | 566 | 2 | Server-side UI XML templates. |
| `client/src/anim/rig.rs` | 1624 | 10 | Builds a [`Skeleton`] and joint-space geometry from a glTF document. |
| `client/src/anim.rs` | 1630 | 29 | glTF node-hierarchy animation: skeleton baking, clip sampling, clip-role |
| `client/src/assets.rs` | 1027 | 0 | Persistent, generic client asset cache and asset handlers. |
| `client/src/block_textures.rs` | 53 | 0 | Client-side texture knowledge about blocks. |
| `client/src/blocks.rs` | 177 | 0 | Client-side block registry resource. |
| `client/src/chunk.rs` | 78 | 0 | Client-side chunk storage. 32^3 cubic chunks (cubic, unlike the older |
| `client/src/chunk_registry.rs` | 25 | 0 | use bevy_ecs::prelude::*; |
| `client/src/entities.rs` | 381 | 0 | Client-side entity registry. |
| `client/src/gltf.rs` | 2437 | 14 | GLTF model loading support. |
| `client/src/gltf_utils/animation/curves.rs` | 486 | 0 | Animation curve implementations for all glTF interpolation modes. |
| `client/src/gltf_utils/animation/mod.rs` | 7 | 0 | Animation curve types and sampling from bevy_animation. |
| `client/src/gltf_utils/convert_coordinates.rs` | 84 | 0 | Coordinate system conversion from glTF (+Z forward) to engine coordinates. |
| `client/src/gltf_utils/gltf_ext/material.rs` | 74 | 0 | Material loading helpers from glTF. |
| `client/src/gltf_utils/gltf_ext/mesh.rs` | 35 | 0 | Mesh loading helpers from glTF. |
| `client/src/gltf_utils/gltf_ext/mod.rs` | 11 | 0 | GLTF extension helpers for materials, meshes, scenes, and textures. |
| `client/src/gltf_utils/gltf_ext/scene.rs` | 172 | 0 | Scene graph helpers from glTF. |
| `client/src/gltf_utils/gltf_ext/texture.rs` | 81 | 1 | Texture loading helpers from glTF. |
| `client/src/gltf_utils/mikktspace.rs` | 285 | 5 | Mikktspace tangent generation (adapted from bevy_mikktspace). |
| `client/src/gltf_utils/mod.rs` | 20 | 0 | Production-ready GLTF utilities adapted from bevy_gltf and bevy_animation. |
| `client/src/gltf_utils/tests/animation_test.rs` | 300 | 18 | Tests for animation curves (all interpolation modes) |
| `client/src/gltf_utils/tests/convert_coordinates_test.rs` | 140 | 10 | Tests for coordinate system conversion |
| `client/src/gltf_utils/tests/gltf_ext_test.rs` | 73 | 9 | Tests for glTF extension utilities |
| `client/src/gltf_utils/tests/mikktspace_test.rs` | 180 | 5 | Tests for mikktspace tangent generation |
| `client/src/gltf_utils/tests/mod.rs` | 12 | 0 | Test module for gltf_utils |
| `client/src/gltf_utils/tests/vertex_attributes_test.rs` | 58 | 3 | Tests for vertex attribute conversion |
| `client/src/gltf_utils/vertex_attributes.rs` | 500 | 0 | Vertex attribute conversion from glTF accessors to engine format. |
| `client/src/interaction.rs` | 496 | 0 | src/interaction.rs |
| `client/src/keybinds.rs` | 102 | 0 | use bevy_app::prelude::*; |
| `client/src/loader/baked.rs` | 166 | 0 | Baked block geometry shared by the mesher and all loader packs. |
| `client/src/loader/bbmodel.rs` | 784 | 3 | Blockbench `.bbmodel` loader (cubes + meshes + groups + textures). |
| `client/src/loader/mcmodel.rs` | 1178 | 6 | Latest-Minecraft JSON block loader: `blockstates/*.json` + |
| `client/src/loader/mod.rs` | 396 | 0 | Client-side voxel model loading (modular per-game packs). |
| `client/src/loader/obj.rs` | 196 | 2 | Minimal OBJ loader (positions + texcoords + normals + materials). |
| `client/src/main.rs` | 129 | 0 | unsafe_op_in_unsafe_fn, |
| `client/src/mesh.rs` | 354 | 0 | Chunk mesh building with bindless per-face textures and full 3D |
| `client/src/net.rs` | 174 | 0 | Single door for the Renet client. |
| `client/src/player.rs` | 444 | 0 | src/player.rs — client-side camera + input. |
| `client/src/render/allocator.rs` | 106 | 0 | Sub-allocation of the giant vertex/index buffers. |
| `client/src/render/effects.rs` | 944 | 0 | Client-side dispatch boundary for server-authored mod visual actions. |
| `client/src/render/effects_gpu.rs` | 1330 | 0 | Vulkano pipelines and task-graph execution for validated effect packages. |
| `client/src/render/gpu.rs` | 1830 | 0 | Vulkan resources, the task-graph draw, and buffer uploads. |
| `client/src/render/meshing.rs` | 392 | 0 | Async 3-stage chunk meshing: invalidate → queue → poll → budgeted upload. |
| `client/src/render/mod.rs` | 56 | 0 | Chunk mesh building + the Vulkano task-graph pipeline that draws them. |
| `client/src/render/ui_pass.rs` | 486 | 0 | UI pass: draws `bevy_ui`'s (real, `bevy_text`-computed) layout with our |
| `client/src/render/world_data.rs` | 312 | 0 | Read-only block data for effect shaders. |
| `client/src/streaming.rs` | 175 | 0 | use crate::chunk::CHUNK_SIZE_I32; |
| `client/src/texture.rs` | 812 | 0 | Bindless texture loading. Ported from the old project's `texture.rs`: |
| `client/src/ui/block_preview.rs` | 428 | 1 | CPU isometric previews for `<img src="block#namespace:name">`. |
| `client/src/ui/client_ui.rs` | 100 | 0 | src/ui/client_ui.rs |
| `client/src/ui/dev_reload.rs` | 84 | 0 | DEV-ONLY: load `assets/xml/ui.xml` straight off disk instead of waiting |
| `client/src/ui/drag.rs` | 268 | 0 | Drag & drop for SDUI widgets. |
| `client/src/ui/events.rs` | 232 | 0 | UI input -> `OutgoingPacket(UiAction)` for server screens, or |
| `client/src/ui/img_assets.rs` | 78 | 0 | Disk side of `<img>`: where files live and how they are decoded. |
| `client/src/ui/mod.rs` | 381 | 0 | Server-driven UI. |
| `client/src/ui/parse.rs` | 466 | 7 | Pure XML -> AST parser. No Bevy types in here, so it is trivially |
| `client/src/ui/render_bridge.rs` | 834 | 0 | Bridges `bevy_ui`'s own layout/text output to the Vulkan renderer. |
| `client/src/ui/spawn.rs` | 799 | 5 | `ParsedUi` -> `bevy_ui` entity subtree. |
| `client/src/ui/style.rs` | 515 | 4 | Attribute strings -> `bevy_ui` values. |
| `client/src/vulkan_prelude.rs` | 267 | 0 | Vulkan device/swapchain bring-up only. |
| `crates/fastpak/src/builder.rs` | 318 | 0 | use std::borrow::Cow; |
| `crates/fastpak/src/codec.rs` | 60 | 0 | The only file that touches zrip. To add another backend (dictionary zstd, |
| `crates/fastpak/src/error.rs` | 55 | 0 | use std::{fmt, io}; |
| `crates/fastpak/src/format.rs` | 138 | 0 | On-disk format. All integers are little-endian and every struct has |
| `crates/fastpak/src/lib.rs` | 107 | 1 | Memory-mapped asset archive for textures, models, shaders, animations, ... |
| `crates/fastpak/src/merge.rs` | 89 | 0 | use std::collections::hash_map::Entry as MapEntry; |
| `crates/fastpak/src/reader.rs` | 442 | 0 | use std::borrow::Cow; |
| `crates/fastpak/src/roundtrip.rs` | 179 | 5 | use std::collections::HashSet; |
| `crates/fastpak/src/util.rs` | 95 | 0 | use std::fs::{self, File}; |
| `crates/fastpak/src/writer.rs` | 212 | 0 | use std::cmp::Ordering; |
| `crates/tesjit/bench/fixtures/fib.rs` | 58 | 0 | use std::time::Instant; |
| `crates/tesjit/benches/bevy_app_tick.rs` | 434 | 0 | Idiomatic-bevy comparison: a real `bevy_app::App` with plain |
| `crates/tesjit/benches/ecs_spike.rs` | 370 | 0 | Step-2 spike (throwaway, feeds the design doc, not the product table): |
| `crates/tesjit/benches/query_showcase.rs` | 568 | 0 | Zero-copy TS-mod query kernel benchmarks |
| `crates/tesjit/benches/scripting.rs` | 563 | 0 | In-workspace scripting benchmarks (criterion): tesjit vs native Rust vs |
| `crates/tesjit/src/abi.rs` | 53 | 0 | Shared memory layouts for host-provided ECS query inputs. |
| `crates/tesjit/src/bin/tesjit.rs` | 108 | 0 | `tesjit` CLI — compile, type-check, or benchmark a `.ts` file through the |
| `crates/tesjit/src/check.rs` | 2643 | 0 | Lower oxc AST → typed HIR, collecting every diagnostic instead of stopping |
| `crates/tesjit/src/codegen.rs` | 1496 | 0 | Cranelift codegen for the typed HIR. |
| `crates/tesjit/src/diag.rs` | 176 | 0 | Diagnostics: one `CompileError` per problem, miette-rendered with rustc-style |
| `crates/tesjit/src/hir.rs` | 480 | 0 | The typed intermediate representation. |
| `crates/tesjit/src/host.rs` | 218 | 0 | Host function registration and lookup. |
| `crates/tesjit/src/jit.rs` | 525 | 0 | The embeddable compiler entry point. |
| `crates/tesjit/src/lib.rs` | 54 | 0 | tesjit — a minimal statically-typed TypeScript → Cranelift JIT. |
| `crates/tesjit/src/runtime.rs` | 856 | 0 | Runtime support for heap-shaped values (strings, arrays). |
| `crates/tesjit/src/tests.rs` | 1583 | 52 | Tests: compile→run behaviour, host calls, and diagnostics batching. |
| `crates/tesjit/src/ty.rs` | 626 | 0 | The type universe tesjit compiles today. |
| `crates/tesjit-dwarf/examples/dump.rs` | 14 | 0 | fn main() { |
| `crates/tesjit-dwarf/src/export.rs` | 946 | 0 | DWARF → [`TypeDb`] exporter. |
| `crates/tesjit-dwarf/src/lib.rs` | 20 | 0 | `tesjit-dwarf` — export Rust type layouts from DWARF into a loadable |
| `crates/tesjit-dwarf/src/main.rs` | 154 | 0 | `tesjit-dwarf` CLI. |
| `crates/tesjit-dwarf/src/schema.rs` | 491 | 0 | On-disk / in-memory format of an exported type database. |
| `crates/tesjit-dwarf/tests/export.rs` | 256 | 2 | Golden tests: compile a small Rust fixture with debug info, export its |
| `crates/tesjit-dwarf/tests/schema.rs` | 186 | 8 | Schema unit tests: round-trip through the on-disk format, aliasing and |
| `crates/tesjit-schema/src/lib.rs` | 84 | 0 | use proc_macro::TokenStream; |
| `crates/lua-bench-luajit/src/lib.rs` | 90 | 0 | Identical workload for every Lua backend crate: a recursive `fibonacci` |
| `crates/lua-bench-luajit/src/main.rs` | 53 | 0 | Timing runner: prints one JSON doc to stdout. |
| `crates/lua-bench-luau/src/lib.rs` | 90 | 0 | Identical workload for every Lua backend crate: a recursive `fibonacci` |
| `crates/lua-bench-luau/src/main.rs` | 53 | 0 | Timing runner: prints one JSON doc to stdout. |
| `crates/lua-bench-lua54/src/lib.rs` | 90 | 0 | Identical workload for every Lua backend crate: a recursive `fibonacci` |
| `crates/lua-bench-lua54/src/main.rs` | 53 | 0 | Timing runner: prints one JSON doc to stdout. |
| `crates/bms-bench/src/main.rs` | 246 | 0 | Focused comparison: native Bevy query vs BMS-driven `world.query` from a |

## Додаток B: Bevy-плагіни та системи — повний реєстр

> Згенеровано за `add_systems`/`impl Plugin` у коді (2026-12-22).

- `server/src/assets.rs:279` — `.add_systems( Update, ( handle_asset_packets, refresh_and_push_updates, maintain_http, ) .chain() .in_set(net::GameplaySet), ); } } pub fn handle_connected( client_id: PlayerId, catalog: &AssetCatalog,`
- `server/src/chunks.rs:49` — `.add_systems( Startup, init_world_gen.in_set(net::GameplaySet), ) .add_systems( Update, ( handle_render_distance_packets, init_player_render_state, compute_desired_chunks, queue_missing_chunks, poll_generation_tasks, stream_chunks_to_players, unload_out_of_range_chunks, #[cfg(feature = "advanced_worldgen")] reload_worldgen_config,`
- `server/src/chunks.rs:53` — `.add_systems( Update, ( handle_render_distance_packets, init_player_render_state, compute_desired_chunks, queue_missing_chunks, poll_generation_tasks, stream_chunks_to_players, unload_out_of_range_chunks, #[cfg(feature = "advanced_worldgen")] reload_worldgen_config, ) .chain() .in_set(net::GameplaySet), );`
- `server/src/creative.rs:26` — `app.add_message::<CreativeGiveRequested>().add_systems( Update, handle_creative_give .after(crate::events::dispatch_incoming) .in_set(net::GameplaySet), ); app.add_systems( Update, apply_inventory_clicks .after(crate::ui::dispatch_ui_packets) .before(crate::scripting::forward_ui_action) .in_set(net::GameplaySet), ); } } `
- `server/src/creative.rs:32` — `app.add_systems( Update, apply_inventory_clicks .after(crate::ui::dispatch_ui_packets) .before(crate::scripting::forward_ui_action) .in_set(net::GameplaySet), ); } } /// Bridged from `events.rs::dispatch_incoming`, same shape as /// `interaction::PlaceBlockRequested`. #[derive(Message)] pub struct CreativeGiveRequested { pub player_id: PlayerId, pub name: String,`
- `server/src/entities.rs:214` — `.add_systems( Update, (spawn_requested, despawn_requested, sync_player_entities) .chain() .in_set(GameplaySet), ); } } /// Reject model paths we would not be able to serve. The client also /// re-validates (it must, the value is untrusted) but refusing here keeps /// the broadcast from carrying junk. fn validate_model(path: &Option<String>) -> Option<String> { let path = path.as_ref()?; if !path.e`
- `server/src/events.rs:28` — `.add_systems( Update, (dispatch_incoming, handle_player_join) .chain() .in_set(net::GameplaySet), ) .add_observer(on_server_event); } } #[derive(Message)] pub struct PlayerMoved(pub Vec3); #[derive(Message)] pub struct PlayerJoined(pub PlayerId); `
- `server/src/interaction.rs:51` — `.add_systems( Update, ( handle_select_hotbar, (handle_place_block, handle_break_block), handle_use_block, ) .chain() .after(crate::events::dispatch_incoming) .in_set(net::GameplaySet), ); } } /// Bridged from `events.rs::dispatch_incoming`, same shape as /// `chunks::RenderDistanceRequested`.`
- `server/src/inventory_sync.rs:56` — `app.add_systems( Update, sync_new_inventories .after(crate::events::dispatch_incoming) .in_set(net::GameplaySet), ); } } /// Authoritative hotbar snapshot for one player: the first HOTBAR_SIZE /// slots as `(name, count)` plus the selected index. The client renders /// exactly this (HUD + hotbar row); the full 36 live in Lua snapshots. pub(crate) fn send_inventory_sync( player_id: PlayerId, invent`
- `server/src/movement.rs:40` — `app.add_systems( Update, ( apply_player_input .after(events::dispatch_incoming) .in_set(net::GameplaySet), send_position_updates .after(apply_player_input) .in_set(net::GameplaySet), ), ); } } fn apply_player_input( time: Res<bevy_time::Time>,`
- `server/src/net.rs:144` — `.add_systems(Update, drain_incoming.in_set(NetSet::Receive)) .add_systems(Update, flush_outgoing.in_set(NetSet::Send)); } } fn drain_incoming(mut server: ResMut<RenetServer>, mut incoming: MessageWriter<IncomingPacket>) { let channels: [u8; 2] = [ DefaultChannel::ReliableOrdered.into(), DefaultChannel::Unreliable.into(), ]; for client_id in server.clients_id() { for channel in channels { while let`
- `server/src/net.rs:145` — `.add_systems(Update, flush_outgoing.in_set(NetSet::Send)); } } fn drain_incoming(mut server: ResMut<RenetServer>, mut incoming: MessageWriter<IncomingPacket>) { let channels: [u8; 2] = [ DefaultChannel::ReliableOrdered.into(), DefaultChannel::Unreliable.into(), ]; for client_id in server.clients_id() { for channel in channels { while let Some(bytes) = server.receive_message(client_id, channel) { m`
- `server/src/scripting.rs:74` — `.add_systems( Update, ( reload_mods_system, publish_blocks_to_lua, forward_place_block, forward_break_block, forward_select_hotbar, forward_ui_action, forward_player_join, forward_player_leave, forward_ui_drag, forward_keybind_action, ) // `ui::dispatch_ui_packets` is what actually produces // `UiActionRequested`/`UiDragRequested`, not`
- `server/src/scripting.rs:104` — `.add_systems( Update, run_on_tick .after(forward_select_hotbar) .after(forward_ui_action) .after(forward_ui_drag), ) .add_message::<KeybindActionRequested>() // FIX: `drain_script_requests` writes `OutgoingPacket` (mod // `api.send`/`broadcast`/`UiShow`/`UiHide` all go through it), // but was only ordered `.after(run_on_tick)` — never anchored // to `net::GameplaySet`/`net::NetSet::Send`. `configu`
- `server/src/scripting.rs:123` — `.add_systems( Update, drain_script_requests .after(run_on_tick) .before(crate::net::flush_outgoing), ); } } // --------------------------------------------------------------------- // The runtime itself // --------------------------------------------------------------------- /// `Lua` (and therefore this) is `!Sync`, so it's a non-send resource — /// Bevy still schedules its systems on the main th`
- `server/src/ts_backend.rs:1841` — `.add_systems( Update, ( ts_reload_system, ts_forward_join, ts_forward_leave, ts_forward_place_block, ts_forward_break_block, ts_forward_select_hotbar, ), ) .add_systems( Update, ts_tick_system // Same event sources as the Lua forwarders, so a tick sees // everything that happened this frame for both backends.`
- `server/src/ts_backend.rs:1852` — `.add_systems( Update, ts_tick_system // Same event sources as the Lua forwarders, so a tick sees // everything that happened this frame for both backends. .after(crate::events::dispatch_incoming) .after(crate::ui::dispatch_ui_packets), ) .add_systems( Update, ts_drain_system .after(ts_tick_system) .before(crate::net::flush_outgoing), ); } }`
- `server/src/ts_backend.rs:1860` — `.add_systems( Update, ts_drain_system .after(ts_tick_system) .before(crate::net::flush_outgoing), ); } } /// Hot reload: recompile mods whose source changed, linking component types /// against the current world's registered table components. pub fn ts_reload_system(world: &mut World) { let Some(mut runtime) = world.remove_resource::<TsRuntime>() else { return; }; if !runtime.has_pending_reload() `
- `server/src/ui.rs:41` — `.add_systems(Update, dispatch_ui_packets.in_set(GameplaySet)) // Needs to observe this frame's `UiShow`/`UiHide` traffic // (queued by scripting's `drain_script_requests`) before // `net::flush_outgoing` drains the same queue. See the fix in // `scripting.rs::ScriptingPlugin` — `drain_script_requests` is // now explicitly `.before(net::flush_outgoing)`, so anchoring // to it here (rather than trus`
- `server/src/ui.rs:49` — `.add_systems( Update, track_open_screens .after(crate::scripting::drain_script_requests) .before(crate::net::flush_outgoing), ); } } /// Render `assets/xml/hud.xml` for one player and mount it as the /// non-modal `hud` screen. Called by the inventory wire-sync path only /// when the hotbar actually changed; presentation belongs here in the UI /// module, not in the protocol/inventory state module`
- `client/src/assets.rs:148` — `.add_systems( Update, (handle_server_asset_messages, poll_workers) .chain() .in_set(net::GameplaySet), ); } } /// Validated WGSL source retained as a CPU-side asset. Pipeline entry points /// and SPIR-V generation are selected later from the effect manifest. #[derive(Debug)] pub struct WgslAsset { pub source: String, pub entry_points: Vec<WgslEntryPoint>, }`
- `client/src/entities.rs:115` — `app.init_resource::<ClientEntities>().add_systems( Update, ( receive_entity_messages, hide_local_player_body, follow_entity_targets, drive_block_animations, ) .chain() .in_set(GameplaySet), ); } } /// Spawn, update and despawn entities from the server's messages. ///`
- `client/src/interaction.rs:98` — `.add_systems( Update, ( ensure_targeting_component, ( select_hotbar_by_number_input, select_hotbar_by_wheel, update_targeting, handle_break_input, handle_place_input, ) .run_if(gameplay_input_allowed), drive_use_swing.run_if(gameplay_input_allowed), ) .in_set(GameplaySet), );`
- `client/src/keybinds.rs:28` — `app.init_resource::<KeybindRegistry>().add_systems( Update, (handle_incoming_keybind_registration, process_keybind_input), ); } } fn parse_keycode(name: &str) -> Option<KeyCode> { // Basic mapping strategy or rely on serde/strum for KeyCode match name { "KeyF" => Some(KeyCode::KeyF), "KeyE" => Some(KeyCode::KeyE), "Space" => Some(KeyCode::Space), "ShiftLeft" => Some(KeyCode::ShiftLeft), _ => None,`
- `client/src/main.rs:120` — `.add_systems( Update, setup_vulkan.run_if(not(resource_exists::<VulkanContext>)), ) .run(); } fn log_netcode_error(error: On<NetcodeErrorEvent>) { warn!("netcode error: {}", *error); }`
- `client/src/net.rs:83` — `.add_systems( Update, (sync_connection_state, drain_incoming) .chain() .in_set(NetSet::Receive), ) .add_systems(Update, flush_outgoing.in_set(NetSet::Send)); } } fn sync_connection_state(client: Res<RenetClient>, mut connected: ResMut<NetConnected>) { connected.0 = client.is_connected(); } const INCOMING_CHANNELS: [u8; 3] = [0, 1, 2]; `
- `client/src/net.rs:89` — `.add_systems(Update, flush_outgoing.in_set(NetSet::Send)); } } fn sync_connection_state(client: Res<RenetClient>, mut connected: ResMut<NetConnected>) { connected.0 = client.is_connected(); } const INCOMING_CHANNELS: [u8; 3] = [0, 1, 2]; fn drain_incoming(mut client: ResMut<RenetClient>, mut incoming: MessageWriter<IncomingPacket>) { if !client.is_connected() { return; } for channel in INCOMING_CH`
- `client/src/player.rs:110` — `app.add_systems(Startup, spawn_local_player).add_systems( Update, ( fly_camera_look, send_movement_input, sync_ui_layout_camera, (receive_server_position, follow_server_position).chain(), drive_local_animator, ) .in_set(GameplaySet), ); } } fn spawn_local_player(mut commands: Commands) { commands.spawn((`
- `client/src/render/mod.rs:35` — `.add_systems( Update, ( gpu::setup_renderer, world_data::update_world_window, effects::route_mod_actions, effects_gpu::prepare_gpu_effects, meshing::invalidate_stale_meshes.run_if(resource_exists::<RenderState>), meshing::invalidate_for_asset_change, meshing::queue_chunk_meshing.run_if(resource_exists::<RenderState>), meshing::collect_finished_meshes.run_if(resource_exists::<RenderState>), meshing`
- `client/src/streaming.rs:38` — `.add_systems(Update, receive_chunk_updates.in_set(GameplaySet)); } } static FIRST_SYNC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false); fn receive_chunk_updates( mut commands: Commands, mut incoming: MessageReader<IncomingPacket>, mut registry: ResMut<ChunkRegistry>, blocks: Option<Res<ClientBlocks>>, mut block_list: ResMut<ServerBlockList>, mut inventory: Option<ResMut<`
- `client/src/texture.rs:304` — `.add_systems(Update, (request_texture_reload, setup_textures).chain()) .add_systems(Update, tick_block_anims); } } fn request_texture_reload( mut changes: MessageReader<crate::assets::AssetCacheChanged>, mut reload: ResMut<TextureReload>, ) { if changes.read().any(|change| { change .assets .iter() .any(|asset| asset.path.ends_with(".png")) }) { reload.0 = true;`
- `client/src/texture.rs:305` — `.add_systems(Update, tick_block_anims); } } fn request_texture_reload( mut changes: MessageReader<crate::assets::AssetCacheChanged>, mut reload: ResMut<TextureReload>, ) { if changes.read().any(|change| { change .assets .iter() .any(|asset| asset.path.ends_with(".png")) }) { reload.0 = true; }`
- `client/src/ui/client_ui.rs:38` — `app.add_systems(Startup, show_main_menu) .add_systems( Update, handle_actions .in_set(GameplaySet) .before(super::handle_ui_packets), ) .add_observer(menu_on_net_error); } } pub fn mount(out: &mut MessageWriter<IncomingPacket>, xml: &str) { out.write(IncomingPacket(ServerMessage::UiShow { id: MAIN_MENU.to_owned(), xml: xml.to_owned(), }));`
- `client/src/ui/client_ui.rs:39` — `.add_systems( Update, handle_actions .in_set(GameplaySet) .before(super::handle_ui_packets), ) .add_observer(menu_on_net_error); } } pub fn mount(out: &mut MessageWriter<IncomingPacket>, xml: &str) { out.write(IncomingPacket(ServerMessage::UiShow { id: MAIN_MENU.to_owned(), xml: xml.to_owned(), })); }`
- `client/src/ui/dev_reload.rs:41` — `app.add_systems(Update, reload_on_key); } } fn reload_on_key( keys: Res<ButtonInput<KeyCode>>, mut ui: ResMut<UiManager>, mut commands: Commands, ) { if !keys.just_pressed(KeyCode::F5) { return; } load_dev_ui(&mut ui, &mut commands); } /// Reads `assets/xml/ui.xml` and mounts it as `ui_id = "dev"`. Public so it`
- `client/src/ui/dev_reload.rs:78` — `// app.add_systems(Startup, |mut ui: ResMut<UiManager>, mut commands: Commands| { // load_dev_ui(&mut ui, &mut commands); // }); // // Left as a manual opt-in rather than the default: an always-loaded dev // screen is easy to forget about and mistake for real server content // while testing other things.`
- `client/src/ui/drag.rs:266` — `.add_systems(bevy_app::prelude::Update, cancel_drag_if_ui_hidden); } }`
- `client/src/ui/mod.rs:242` — `.add_systems( Update, ( handle_ui_packets.in_set(GameplaySet), escape_and_cursor .in_set(GameplaySet) .before(handle_ui_packets), hide_on_disconnect, arrow_key_scroll, remember_scroll, restore_scroll, events::update_hover_styles, spawn::update_scrollbar_thumbs, spawn::update_cursor_widgets, ), )`
- `client/src/ui/render_bridge.rs:771` — `.add_systems( PostUpdate, ( sync_glyph_atlases, //.run_if(resource_exists::<Assets<Image>>), sync_ui_images, super::spawn::update_virtual_lists, extract_ui, // force_ui_geometry, // debug_ui_layout, ) .chain() .after(bevy_ui::UiSystems::PostLayout), ); } } `
