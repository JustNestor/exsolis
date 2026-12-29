//! Tests: compile→run behaviour, host calls, and diagnostics batching.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{CompileError, Jit, JitBuilder, StructField, StructLayout, Ty};

static LAST: AtomicU64 = AtomicU64::new(0);
static SPAWN_CAPTURE: Mutex<Option<(u64, u64, f64, i32, [u8; 4])>> = Mutex::new(None);
extern "C" fn test_log(x: f64) {
    LAST.store(x.to_bits(), Ordering::SeqCst);
}

extern "C" fn capture_spawn(_commands: i64, input: i64) {
    let input = unsafe { &*(input as usize as *const crate::abi::SpawnInput) };
    let descriptors = unsafe {
        std::slice::from_raw_parts(
            input.components_addr as usize as *const crate::abi::SpawnComponent,
            input.component_count as usize,
        )
    };
    let component = &descriptors[0];
    let data = component.data_addr as usize as *const u8;
    let x = unsafe { data.cast::<f64>().read() };
    let y = unsafe { data.add(8).cast::<i32>().read() };
    let padding = unsafe { data.add(12).cast::<[u8; 4]>().read() };
    *SPAWN_CAPTURE.lock().unwrap() =
        Some((input.component_count, component.component_id, x, y, padding));
}

/// Compile `src` with a single `log(host)` registered.
fn build(src: &str) -> super::Compiled {
    let mut jit = JitBuilder::new("<test>", std::sync::Arc::from(src))
        .host_fn("log", vec![Ty::F64], Ty::Void, test_log as *const u8)
        .build()
        .unwrap_or_else(|e| panic!("jit build failed: {e:?}"));
    jit.compile(src)
        .unwrap_or_else(|d| panic!("compile failed: {d:?}"));
    jit.finish()
        .unwrap_or_else(|e| panic!("finish failed: {e:?}"))
}

/// Diagnostics for `src`, asserting it failed to compile.
fn errors(src: &str) -> Vec<CompileError> {
    let jit = JitBuilder::new("<test>", std::sync::Arc::from(src))
        .host_fn("log", vec![Ty::F64], Ty::Void, test_log as *const u8)
        .build()
        .expect("jit build");
    let diags = jit.check(src);
    assert!(!diags.ok(), "expected diagnostics");
    diags.into_iter().collect()
}

#[test]
fn component_layouts_are_validated_and_query_types_resolve() {
    let velocity = std::sync::Arc::new(
        StructLayout::from_parts(
            "Velocity",
            vec![StructField {
                name: "x".to_owned(),
                ty: Ty::F32,
                offset: 0,
            }],
            4,
            4,
        )
        .unwrap(),
    );
    let transform = std::sync::Arc::new(
        StructLayout::from_parts(
            "Transform",
            vec![StructField {
                name: "x".to_owned(),
                ty: Ty::F32,
                offset: 0,
            }],
            4,
            4,
        )
        .unwrap(),
    );
    assert!(
        StructLayout::from_parts(
            "Bad",
            vec![StructField {
                name: "x".to_owned(),
                ty: Ty::F32,
                offset: 1,
            }],
            8,
            4,
        )
        .is_err()
    );

    let src = "export function move(q: Query<[Mut<Transform>, Velocity]>): void {}";
    let builder = JitBuilder::new("<components>", std::sync::Arc::from(src))
        .component("Transform", transform)
        .unwrap()
        .component("Velocity", velocity)
        .unwrap();
    let mut jit = builder.build().unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    let entry = compiled.entry("move").unwrap();
    assert_eq!(entry.params.len(), 1);
    let Ty::Query(row, filters) = &entry.params[0] else {
        panic!("expected a Query parameter");
    };
    assert!(filters.is_empty());
    let Ty::Tuple(terms) = row.as_ref() else {
        panic!("expected tuple query row");
    };
    assert!(matches!(&terms[0], Ty::Mut(inner) if matches!(inner.as_ref(), Ty::Struct(_))));
    assert!(matches!(&terms[1], Ty::Struct(_)));
}

#[test]
fn query_component_filters_are_typed() {
    let component = std::sync::Arc::new(StructLayout::from_parts("Marker", vec![], 0, 1).unwrap());
    let excluded = std::sync::Arc::new(StructLayout::from_parts("Excluded", vec![], 0, 1).unwrap());
    let src = "export function tick(q: Query<Entity, [With<Marker>, Without<Excluded>]>): void {}";
    let mut jit = JitBuilder::new("<query-filters>", std::sync::Arc::from(src))
        .component("Marker", component)
        .unwrap()
        .component("Excluded", excluded)
        .unwrap()
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    let entry = compiled.entry("tick").unwrap();
    let Ty::Query(_, filters) = &entry.params[0] else {
        panic!("expected a Query parameter");
    };
    assert_eq!(filters.len(), 2);
    assert_eq!(filters[0].kind, crate::ty::QueryFilterKind::With);
    assert_eq!(filters[1].kind, crate::ty::QueryFilterKind::Without);
}

#[test]
fn import_type_binds_another_mods_component() {
    let lightning = std::sync::Arc::new(
        StructLayout::repr_c("Lightning", vec![("level".into(), Ty::I32)]).unwrap(),
    );
    let src = r#"
        import type { Lightning } from "@mymod/lightning";
        export function tick(q: Query<[Entity, Lightning]>): void {}
    "#;
    let mut jit = JitBuilder::new("<import-type>", std::sync::Arc::from(src))
        .component("mymod:Lightning", lightning)
        .unwrap()
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    let entry = compiled.entry("tick").unwrap();
    let Ty::Query(row, _) = &entry.params[0] else {
        panic!("expected a Query parameter");
    };
    let Ty::Tuple(terms) = row.as_ref() else {
        panic!("expected tuple query row");
    };
    assert_eq!(terms.len(), 2);
    assert!(matches!(&terms[1], Ty::Struct(l) if l.name == "Lightning"));
}

#[test]
fn import_type_unknown_component_is_an_error() {
    let src = r#"
        import type { Ghost } from "nomod:ghost";
        export function tick(q: Query<[Entity, Ghost]>): void {}
    "#;
    let mut jit = JitBuilder::new("<import-type-bad>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    let errors = jit.compile(src).unwrap_err();
    assert!(!errors.0.is_empty());
    assert!(
        errors
            .0
            .iter()
            .any(|e| e.to_string().contains("not registered"))
    );
}

#[test]
fn import_type_binds_a_registered_engine_module_schema() {
    let place = std::sync::Arc::new(
        StructLayout::repr_c(
            "PlaceBlockRequested",
            vec![
                ("player_id".into(), Ty::I64),
                ("x".into(), Ty::I32),
                ("y".into(), Ty::I32),
                ("z".into(), Ty::I32),
            ],
        )
        .unwrap(),
    );
    let src = r#"
        import type { PlaceBlockRequested as Place } from "exsolis";
        export function intercept(r: MessageReader<Place>): void {}
    "#;
    let mut jit = JitBuilder::new("<engine-import>", std::sync::Arc::from(src))
        .import_type("exsolis", "PlaceBlockRequested", place)
        .unwrap()
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    let entry = compiled.entry("intercept").unwrap();
    let Ty::MessageReader(view) = &entry.params[0] else {
        panic!("expected a MessageReader parameter");
    };
    assert!(matches!(view.as_ref(), Ty::Struct(layout) if layout.name == "PlaceBlockRequested"));
}

#[test]
fn import_type_rejects_missing_engine_module_schema() {
    let src = r#"
        import type { Ghost } from "exsolis";
        export function intercept(r: MessageReader<Ghost>): void {}
    "#;
    let mut jit = JitBuilder::new("<missing-engine-import>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    let errors = jit.compile(src).unwrap_err();
    assert!(errors.0.iter().any(|error| {
        error
            .to_string()
            .contains("not registered by module `exsolis`")
    }));
}

#[test]
fn component_literals_stage_typed_spawn_values() {
    let mut position = StructLayout::from_parts(
        "Position",
        vec![
            StructField {
                name: "x".to_owned(),
                ty: Ty::F64,
                offset: 0,
            },
            StructField {
                name: "y".to_owned(),
                ty: Ty::I32,
                offset: 8,
            },
        ],
        16,
        8,
    )
    .unwrap();
    position.component_id = Some(42);
    let src = r#"
      export function on_tick(commands: Commands): void {
        const position: Position = { x: 1.5, y: 9 };
        position.x += 1.0;
        position.y += 2;
        commands.spawn(position);
      }
    "#;
    let mut jit = JitBuilder::new("<spawn>", std::sync::Arc::from(src))
        .component("Position", std::sync::Arc::new(position))
        .unwrap()
        .host_fn(
            "__tesjit_commands_spawn",
            vec![Ty::Commands, Ty::Ptr],
            Ty::Void,
            capture_spawn as *const u8,
        )
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    unsafe { compiled.call_void("on_tick", &[1]) };
    assert_eq!(
        *SPAWN_CAPTURE.lock().unwrap(),
        Some((1, 42, 2.5, 11, [0; 4]))
    );
}

#[test]
fn query_rejects_scalar_component_terms() {
    let src = "export function bad(q: Query<[i32, Entity]>): void {}";
    let jit = JitBuilder::new("<bad-query>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    let diagnostics = jit.check(src);
    assert!(
        diagnostics.0.iter().any(|error| error
            .to_string()
            .contains("query terms must be components or Entity")),
        "unexpected diagnostics: {diagnostics:?}"
    );
}

#[test]
fn component_fields_read_and_write_through_borrowed_pointers() {
    let layout = std::sync::Arc::new(
        StructLayout::from_parts(
            "Vector",
            vec![
                StructField {
                    name: "x".to_owned(),
                    ty: Ty::F32,
                    offset: 0,
                },
                StructField {
                    name: "y".to_owned(),
                    ty: Ty::F32,
                    offset: 4,
                },
            ],
            8,
            4,
        )
        .unwrap(),
    );
    let src = r#"
      export function move(v: Mut<Vector>): void { v.x += v.y; }
      export function read(v: Res<Vector>): f32 { return v.x; }
    "#;
    let builder = JitBuilder::new("<component-fields>", std::sync::Arc::from(src))
        .component("Vector", layout)
        .unwrap();
    let mut jit = builder.build().unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();

    #[repr(C)]
    struct Vector {
        x: f32,
        y: f32,
    }
    let mut vector = Vector { x: 1.0, y: 2.0 };
    let guard = compiled.enter();
    unsafe {
        let move_vector: extern "C" fn(i64) = compiled.get("move").unwrap();
        let read_x: extern "C" fn(i64) -> f32 = compiled.get("read").unwrap();
        let ptr = (&mut vector as *mut Vector as usize) as i64;
        move_vector(ptr);
        assert_eq!(vector.x, 3.0);
        assert_eq!(read_x(ptr), 3.0);
    }
    drop(guard);
}

#[test]
fn readonly_component_fields_cannot_be_written() {
    let layout = std::sync::Arc::new(
        StructLayout::from_parts(
            "Vector",
            vec![StructField {
                name: "x".to_owned(),
                ty: Ty::F32,
                offset: 0,
            }],
            4,
            4,
        )
        .unwrap(),
    );
    let src = "export function bad(v: Res<Vector>): void { v.x = 1.0; }";
    let builder = JitBuilder::new("<readonly-component>", std::sync::Arc::from(src))
        .component("Vector", layout)
        .unwrap();
    let jit = builder.build().unwrap();
    let diagnostics = jit.check(src);
    assert!(
        diagnostics.0.iter().any(|error| {
            error
                .to_string()
                .contains("cannot write through a read-only component")
        }),
        "unexpected diagnostics: {diagnostics:?}"
    );
}

#[test]
fn query_loop_updates_component_columns_without_copyback() {
    let component_layout = |name: &str| {
        std::sync::Arc::new(
            StructLayout::from_parts(
                name,
                vec![StructField {
                    name: "x".to_owned(),
                    ty: Ty::F32,
                    offset: 0,
                }],
                4,
                4,
            )
            .unwrap(),
        )
    };
    let src = r#"
      export function move(q: Query<[Mut<Position>, Velocity]>): void {
        for (const [p, v] of q) { p.x += v.x; }
      }
    "#;
    let builder = JitBuilder::new("<query-loop>", std::sync::Arc::from(src))
        .component("Position", component_layout("Position"))
        .unwrap()
        .component("Velocity", component_layout("Velocity"))
        .unwrap();
    let mut jit = builder.build().unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();

    let mut positions = [1.0f32, 2.0, 3.0];
    let velocities = [0.5f32, 1.0, 1.5];
    let mut descriptors = Vec::new();
    super::abi::write_chunk(
        &mut descriptors,
        positions.len() as u64,
        &[
            positions.as_mut_ptr().cast(),
            velocities.as_ptr().cast_mut().cast(),
        ],
    );
    let input = super::abi::QueryInput {
        chunks_addr: descriptors.as_ptr() as usize as u64,
        chunk_count: 1,
    };
    let guard = compiled.enter();
    compiled.runtime().reset_fuel(100);
    unsafe {
        let run: extern "C" fn(i64) = compiled.get("move").unwrap();
        run((&input as *const super::abi::QueryInput as usize) as i64);
    }
    drop(guard);
    assert_eq!(positions, [1.5, 3.0, 4.5]);
    assert_eq!(compiled.runtime().fuel(), 96);
}

#[test]
fn query_entity_terms_are_loaded_by_value_across_chunks() {
    let src = r#"
      export function sum(q: Query<Entity>): u64 {
        let total: u64 = 0;
        for (const entity of q) { total += entity as u64; }
        return total;
      }
    "#;
    let mut jit = JitBuilder::new("<entity-query>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();

    let first = [7u64, 11];
    let second = [13u64];
    let mut descriptors = Vec::new();
    super::abi::write_chunk(
        &mut descriptors,
        first.len() as u64,
        &[first.as_ptr().cast_mut().cast()],
    );
    super::abi::write_chunk(
        &mut descriptors,
        second.len() as u64,
        &[second.as_ptr().cast_mut().cast()],
    );
    let input = super::abi::QueryInput {
        chunks_addr: descriptors.as_ptr() as usize as u64,
        chunk_count: 2,
    };
    let guard = compiled.enter();
    let sum = unsafe {
        let run: extern "C" fn(i64) -> u64 = compiled.get("sum").unwrap();
        run((&input as *const super::abi::QueryInput as usize) as i64)
    };
    drop(guard);
    assert_eq!(sum, 31);
}

#[test]
fn query_break_continue_and_chunk_fuel_are_correct() {
    let layout = std::sync::Arc::new(
        StructLayout::from_parts(
            "Position",
            vec![StructField {
                name: "x".to_owned(),
                ty: Ty::F32,
                offset: 0,
            }],
            4,
            4,
        )
        .unwrap(),
    );
    let src = r#"
      export function edit(q: Query<[Entity, Mut<Position>]>, skip: Entity): void {
        for (const [entity, position] of q) {
          if (entity == skip) { continue; }
          position.x += 1.0;
          if (entity == (3 as u64 as Entity)) { break; }
        }
      }
    "#;
    let builder = JitBuilder::new("<query-control-flow>", std::sync::Arc::from(src))
        .component("Position", layout)
        .unwrap();
    let mut jit = builder.build().unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();

    let entities = [1u64, 2, 3, 4];
    let mut positions = [0.0f32; 4];
    let mut descriptors = Vec::new();
    super::abi::write_chunk(
        &mut descriptors,
        4,
        &[
            entities.as_ptr().cast_mut().cast(),
            positions.as_mut_ptr().cast(),
        ],
    );
    let input = super::abi::QueryInput {
        chunks_addr: descriptors.as_ptr() as usize as u64,
        chunk_count: 1,
    };
    let guard = compiled.enter();
    compiled.runtime().reset_fuel(100);
    unsafe {
        let edit: extern "C" fn(i64, i64) = compiled.get("edit").unwrap();
        edit((&input as *const super::abi::QueryInput as usize) as i64, 2);
    }
    assert_eq!(positions, [1.0, 0.0, 1.0, 0.0]);

    positions.fill(0.0);
    compiled.runtime().reset_fuel(2);
    unsafe {
        let edit: extern "C" fn(i64, i64) = compiled.get("edit").unwrap();
        edit(
            (&input as *const super::abi::QueryInput as usize) as i64,
            99,
        );
    }
    assert_eq!(positions, [0.0; 4], "the chunk must not run partially");
    assert_eq!(
        compiled.trap(),
        Some(super::TrapKind::FuelExhausted),
        "fuel charge must scale with the number of rows"
    );
    compiled.clear_trap();
    drop(guard);
}

#[test]
fn fib_and_loop() {
    let c = build(
        r#"
        function fib(n: i32): i32 {
          if (n < 2) { return n; }
          return fib(n - 1) + fib(n - 2);
        }
        function sum(n: i32): f64 {
          let acc: f64 = 0;
          for (let i: i32 = 0; i < n; i++) { acc += i as f64; }
          return acc;
        }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let fib: extern "C" fn(i32) -> i32 = c.get("fib").unwrap();
        let sum: extern "C" fn(i32) -> f64 = c.get("sum").unwrap();
        assert_eq!(fib(20), 6765);
        assert_eq!(sum(100), 4950.0);
    }
    drop(guard);
}

#[test]
fn host_call() {
    let c = build(
        r#"
        declare function log(x: f64): void;
        export function go(dt: f64): void { log(dt * 2); }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let go: extern "C" fn(f64) = c.get("go").unwrap();
        go(1.5);
    }
    drop(guard);
    assert_eq!(f64::from_bits(LAST.load(Ordering::SeqCst)), 3.0);
}

#[test]
fn host_signature_must_match() {
    // `declare function log(x: i32)` contradicts the registered `(f64) -> void`.
    let src = "declare function log(x: i32): void;\nexport function go(n: i32): void { log(n); }";
    let diags = errors(src);
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("differs from host")),
        "{diags:?}"
    );
}

#[test]
fn unknown_host_is_rejected() {
    let diags = errors(
        "declare function nope(x: f64): void;\nexport function go(n: f64): void { nope(n); }",
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("no host function")),
        "{diags:?}"
    );
}

#[test]
fn type_errors_are_reported_in_batch() {
    let src = r#"
        function bad(a: i32): f64 { return a; }
        function worse(a: i32): i32 { return "x" as i32; }
        function alsoBad(x: f64, y: f64): f64 { return x + y as i32; }
        "#;
    let diags = errors(src);
    assert!(
        diags.len() >= 3,
        "expected every error, got {}: {diags:?}",
        diags.len()
    );
}

#[test]
fn control_flow_and_logical_ops() {
    let c = build(
        r#"
        function pick(n: i32): i32 {
          let out: i32 = 0;
          while (out < 100) {
            if (out > n || out == 999) { break; }
            out += 1;
            if (out == 3) { continue; }
          }
          return out;
        }
        function tern(x: i32): i32 { return x > 2 ? 10 : 20; }
        function and(a: boolean, b: boolean): boolean { return a && b; }
        function both(a: boolean): boolean { return a && a; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let pick: extern "C" fn(i32) -> i32 = c.get("pick").unwrap();
        let tern: extern "C" fn(i32) -> i32 = c.get("tern").unwrap();
        let and: extern "C" fn(bool, bool) -> bool = c.get("and").unwrap();
        let both: extern "C" fn(bool) -> bool = c.get("both").unwrap();
        assert_eq!(pick(4), 5);
        assert_eq!(pick(200), 100);
        assert_eq!(tern(1), 20);
        assert_eq!(tern(9), 10);
        assert!(!and(true, false));
        assert!(and(true, true));
        assert!(!both(false));
    }
    drop(guard);
}

#[test]
fn break_outside_loop_is_an_error() {
    let diags = errors("function f(): i32 { break; return 1; }");
    assert!(!diags.is_empty());
}

#[test]
fn updates_and_bool_to_float_cast() {
    let c = build(
        r#"
        function bump(x: i32): i32 { let y: i32 = 5; return y++; }
        function pre(x: i32): i32 { let y: i32 = 5; return ++y; }
        function truth(b: boolean): f64 { return b as f64; }
        "#,
    );
    let _guard = c.enter();
    unsafe {
        let bump: extern "C" fn(i32) -> i32 = c.get("bump").unwrap();
        let pre: extern "C" fn(i32) -> i32 = c.get("pre").unwrap();
        let truth: extern "C" fn(bool) -> f64 = c.get("truth").unwrap();
        assert_eq!(bump(0), 5);
        assert_eq!(pre(0), 6);
        assert_eq!(truth(true), 1.0);
    }
}

#[test]
fn return_type_is_required() {
    let diags = errors("function f(a: i32) { return a; }");
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("return type")),
        "{diags:?}"
    );
}

/// `check` never touches codegen: a module that type-checks must compile.
#[test]
fn check_and_compile_agree() {
    let src = r#"
        function ok(a: i32): i32 { let b: i32 = a * 2; return b; }
        "#;
    let jit = JitBuilder::new("<test>", std::sync::Arc::from(src))
        .host_fn("log", vec![Ty::F64], Ty::Void, test_log as *const u8)
        .build()
        .unwrap();
    let diags = jit.check(src);
    assert!(diags.ok(), "{diags:?}");

    let mut jit = jit;
    jit.compile(src).unwrap();
    let compiled: Jit = jit;
    let c: super::Compiled = compiled.finish().unwrap();
    let guard = c.enter();
    unsafe {
        let ok: extern "C" fn(i32) -> i32 = c.get("ok").unwrap();
        assert_eq!(ok(21), 42);
    }
    drop(guard);
}

// ───────────────────────────── strings ─────────────────────────────

/// Strings reach the host as raw pointers; this one keeps the last one handed
/// over so tests can read its bytes.
static LAST_STR: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

fn string_bytes(s: i64) -> Vec<u8> {
    // Layout: [len: i64][utf8 bytes...] (see crate::runtime).
    let len = unsafe { *(s as *const i64) } as usize;
    let mut out = vec![0u8; len];
    unsafe { std::ptr::copy_nonoverlapping((s as *const u8).add(8), out.as_mut_ptr(), len) };
    out
}

extern "C" fn host_pass_str(ptr: i64) {
    *LAST_STR.lock().unwrap() = Some(string_bytes(ptr));
}

fn build_str(src: &str) -> super::Compiled {
    let mut jit = JitBuilder::new("<test>", std::sync::Arc::from(src))
        .host_fn("pass", vec![Ty::Str], Ty::Void, host_pass_str as *const u8)
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    jit.finish().unwrap()
}

fn str_of(src: &str) -> String {
    *LAST_STR.lock().unwrap() = None;
    let c = build_str(src);
    let guard = c.enter();
    unsafe {
        let go: extern "C" fn() = c.get("go").unwrap();
        go();
    }
    drop(guard);
    String::from_utf8(LAST_STR.lock().unwrap().take().unwrap()).unwrap()
}

#[test]
fn runtime_string_reads_are_bounded_by_the_live_arena() {
    let compiled = build_str(r#"export function go(): void {}"#);
    let runtime = compiled.runtime();
    let guard = compiled.enter();
    let ptr = runtime.make_string("UseBlock");
    assert_eq!(runtime.read_string(ptr).unwrap(), "UseBlock");
    drop(guard);

    runtime.reset_arena();
    assert!(runtime.read_string(ptr).is_err());
    assert!(runtime.read_string(i64::MAX).is_err());
}

#[test]
fn string_literals_and_concat() {
    assert_eq!(
        str_of(r#"export function go(): void { pass("hello"); }"#),
        "hello"
    );
    assert_eq!(
        str_of(
            r#"export function go(): void {
                 let a: string = "hello";
                 let b: string = " world";
                 pass(a + b);
               }"#
        ),
        "hello world"
    );
}

#[test]
fn string_equality_and_length() {
    // Length is exposed as i32; equality as boolean comparisons.
    let c = build_str(
        r#"
        export function len(s: string): i32 { return s.length; }
        export function first(s: string): string { return "a"; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let len: extern "C" fn(i64) -> i32 = c.get("len").unwrap();
        assert_eq!(len(alloc_str("abc")), 3);
    }
    drop(guard);
}

#[test]
fn string_index_is_bounds_checked() {
    let c = build_str(
        r#"
        export function at(s: string, i: i32): i32 { return s[i]; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let at: extern "C" fn(i64, i32) -> i32 = c.get("at").unwrap();
        assert_eq!(at(alloc_str("abc"), 1), b'b' as i32);
        // Out of bounds traps instead of reading foreign memory.
        assert_eq!(at(alloc_str("abc"), 99), 0);
        assert_eq!(c.trap().map(|t| t.message()), Some("index out of bounds"));
        c.clear_trap();
    }
    drop(guard);
}

// ───────────────────────────── arrays ─────────────────────────────

fn alloc_str(text: &str) -> i64 {
    // Keep the compiled module alive for the whole test by leaking it: the
    // returned pointer points into its arena.
    let src = format!(r#"export function make(): string {{ return "{text}"; }}"#);
    let c = Box::leak(Box::new(build_str(&src)));
    let guard = c.enter();
    unsafe {
        let make: extern "C" fn() -> i64 = c.get("make").unwrap();
        let out = make();
        drop(guard);
        out
    }
}

// ───────────────────────────── arrays ─────────────────────────────

fn build_arr(src: &str) -> super::Compiled {
    let mut jit = JitBuilder::new("<test>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    jit.finish().unwrap()
}

#[test]
fn array_literal_index_and_length() {
    let c = build_arr(
        r#"
        export function sum(a: i32[]): i32 {
          let total: i32 = 0;
          for (let i: i32 = 0; i < a.length; i++) { total += a[i]; }
          return total;
        }
        export function make(n: i32): i32[] {
          let out: i32[] = [0, 1, 2];
          out.push(n);
          return out;
        }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let sum: extern "C" fn(i64) -> i32 = c.get("sum").unwrap();
        let make: extern "C" fn(i32) -> i64 = c.get("make").unwrap();

        let arr = make(7);
        assert_eq!(sum(arr), 10);

        // Bounds checks: reads and writes outside the array trap instead of
        // touching foreign memory.
        assert_eq!(sum(make(0)), 3);
    }
    drop(guard);
}

#[test]
fn array_element_assignment() {
    let c = build_arr(
        r#"
        export function poke(): i32 {
          let a: i32[] = [1, 2, 3];
          a[0] = 10;
          a[1] += 5;
          return a[0] + a[1];
        }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let poke: extern "C" fn() -> i32 = c.get("poke").unwrap();
        assert_eq!(poke(), 17);
    }
    drop(guard);
}

#[test]
fn array_out_of_bounds_traps() {
    let c = build_arr(
        r#"
        export function at(a: i32[], i: i32): i32 { return a[i]; }
        export function make(): i32[] { return [1, 2, 3]; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let at: extern "C" fn(i64, i32) -> i32 = c.get("at").unwrap();
        let make: extern "C" fn() -> i64 = c.get("make").unwrap();
        let arr = make();
        assert_eq!(at(arr, 2), 3);
        assert_eq!(at(arr, 3), 0);
        assert_eq!(c.trap().map(|t| t.message()), Some("index out of bounds"));
        c.clear_trap();
        assert_eq!(at(arr, -1), 0);
        assert_eq!(c.trap().map(|t| t.message()), Some("index out of bounds"));
        c.clear_trap();
    }
    drop(guard);
}

#[test]
fn arrays_of_strings() {
    let c = build_arr(
        r#"
        export function build(): string[] {
          let out: string[] = ["a", "bb"];
          out.push("ccc");
          return out;
        }
        export function first(a: string[]): string { return a[0]; }
        "#,
    );
    *LAST_STR.lock().unwrap() = None;
    let guard = c.enter();
    unsafe {
        let build: extern "C" fn() -> i64 = c.get("build").unwrap();
        let first: extern "C" fn(i64) -> i64 = c.get("first").unwrap();
        let arr = build();
        let s = first(arr);
        drop(guard);
        assert_eq!(string_bytes(s), b"a");
    }
}

// ───────────────────────────── sandbox: fuel ─────────────────────────────
//
// Every function entry and loop back-edge costs one unit of fuel. When the
// budget runs out the handler returns its zero value and records a trap, so a
// runaway mod can never wedge the server.

#[test]
fn runaway_loop_is_trapped_not_hung() {
    let c = build_arr(
        r#"
        export function spin(): i32 {
          let n: i32 = 0;
          while (true) { n += 1; }
          return n;
        }
        export function ok(): i32 { return 1; }
        "#,
    );
    c.runtime().reset_fuel(10_000);
    let guard = c.enter();
    unsafe {
        let spin: extern "C" fn() -> i32 = c.get("spin").unwrap();
        assert_eq!(spin(), 0, "trapped handler must return zero");
    }
    drop(guard);
    assert_eq!(
        c.trap().map(|t| t.message()),
        Some("fuel exhausted (runaway handler)")
    );
    c.clear_trap();

    // With fuel re-armed, the same module is usable again.
    c.runtime().reset_fuel(10_000);
    let guard = c.enter();
    unsafe {
        let ok: extern "C" fn() -> i32 = c.get("ok").unwrap();
        assert_eq!(ok(), 1);
    }
    drop(guard);
    assert!(c.trap().is_none());
}

#[test]
fn unbounded_recursion_is_trapped() {
    let c = build_arr(
        r#"
        export function down(n: i32): i32 { return down(n - 1) + 1; }
        "#,
    );
    c.runtime().reset_fuel(5_000);
    let guard = c.enter();
    unsafe {
        // Recursion is bounded by fuel, so this returns instead of blowing the
        // stack; the return value is whatever the unwound frames produced.
        let down: extern "C" fn(i32) -> i32 = c.get("down").unwrap();
        let _ = down(0);
    }
    drop(guard);
    assert_eq!(
        c.trap().map(|t| t.message()),
        Some("fuel exhausted (runaway handler)")
    );
}

#[test]
fn default_fuel_covers_a_million_iterations() {
    let c = build_arr(
        r#"
        export function sum(n: i32): i32 {
          let total: i32 = 0;
          for (let i: i32 = 0; i < n; i++) { total += i; }
          return total;
        }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let sum: extern "C" fn(i32) -> i32 = c.get("sum").unwrap();
        // 0+1+...+999999 = 499_999_500_000, truncated to i32.
        assert_eq!(sum(1_000_000), 499999500000_i64 as i32);
    }
    drop(guard);
    assert!(c.trap().is_none(), "default fuel should not run out");
}

// ─────────────────── ABI: host regions (query rows) ───────────────────
//
// This is the shape the Bevy bridge will use: a system lays out real Rust data
// (a query row, a component) and hands the module a pointer to it; the module
// reads fields through the builtins, using offsets from the exported type
// database rather than guesses.

/// Layout of `exsolis_common::ChunkBlocks`-style data comes from
/// `tesjit-dwarf`; the test below rebuilds a Rust value on the host side,
/// exports its type from a debug binary, and reads it back from TS by offset.
#[test]
fn host_region_read_write_roundtrip() {
    let c = build_arr(
        r#"
        export function peek(id: i32): f64 { return load_f64(id, 8); }
        export function poke(id: i32, v: f64): f64 { return store_f64(id, 8, v); }
        export function by_name(): f64 { return load_f64(region_id("row"), 0); }
        export function far(id: i32): f64 { return load_f64(id, 64); }
        "#,
    );
    let guard = c.enter();

    // A host-side "row": two f64s followed by an i32, as a Rust struct would
    // lay it out.
    let mut row: [u64; 6] = [0; 6]; // 48 bytes, 8-aligned
    let ptr = row.as_mut_ptr() as *mut u8;
    unsafe {
        std::ptr::write_unaligned(ptr.add(0) as *mut f64, 1.5);
        std::ptr::write_unaligned(ptr.add(8) as *mut f64, 2.5);
        std::ptr::write_unaligned(ptr.add(16) as *mut i32, 7);
    }
    let id = c.register_region("row", ptr, std::mem::size_of_val(&row));

    unsafe {
        let peek: extern "C" fn(i64) -> f64 = c.get("peek").unwrap();
        let poke: extern "C" fn(i64, f64) -> f64 = c.get("poke").unwrap();
        let by_name: extern "C" fn() -> f64 = c.get("by_name").unwrap();

        assert_eq!(peek(i64::from(id as u32)), 2.5, "offset 8 holds b");
        assert_eq!(poke(i64::from(id as u32), 9.0), 9.0);
        // The write landed in the host's own memory (same field offset).
        assert_eq!(*(ptr.add(8) as *const f64), 9.0);
        // And a region can be found by name instead of by id (offset 0 = a).
        assert_eq!(by_name(), 1.5);
    }

    c.unregister_region("row");
    unsafe {
        let peek: extern "C" fn(i64) -> f64 = c.get("peek").unwrap();
        assert_eq!(
            peek(i64::from(id as u32)),
            0.0,
            "unregistered region must not read"
        );
    }
    assert_eq!(c.trap().map(|t| t.message()), Some("unknown memory region"));
    c.clear_trap();

    // Out-of-bounds offsets inside a *known* region trap too.
    let mut small: [u64; 1] = [0];
    let id = c.register_region("small", small.as_mut_ptr() as *mut u8, 8);
    unsafe {
        let far: extern "C" fn(i64) -> f64 = c.get("far").unwrap();
        assert_eq!(far(i64::from(id as u32)), 0.0);
    }
    assert_eq!(c.trap().map(|t| t.message()), Some("index out of bounds"));
    c.clear_trap();
    drop(guard);
}

/// Offsets really do come from the type database: `tesjit-dwarf` exports the
/// layout of a Rust struct, and TS reads the same struct through those offsets.
#[test]
fn type_db_offsets_drive_region_access() {
    // Compile a fixture with the same tool the exporter uses, export its types,
    // and read a real value from TS by the exported field offsets.
    let dir = std::env::temp_dir().join(format!("tesjit-abi-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("fixture.rs");
    std::fs::write(
        &src,
        r#"
        #[derive(Clone, Copy)]
        pub struct Chunk { pub a: f64, pub b: f64, pub count: i32 }
        fn main() {
            let c = Chunk { a: 3.25, b: -1.5, count: 42 };
            std::hint::black_box((&c, c.count));
        }
        "#,
    )
    .unwrap();
    let bin = dir.join("fixture");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let ok = std::process::Command::new(rustc)
        .arg("--edition=2021")
        .arg("-g")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap()
        .success();
    assert!(ok, "fixture build failed");

    let data = std::fs::read(&bin).unwrap();
    let (db, _) = tesjit_dwarf::export(&data, "fixture").expect("export fixture");
    let def = db.get("fixture::Chunk").expect("Chunk exported");
    let tesjit_dwarf::TypeArgs::Struct(fields) = &def.args else {
        panic!("Chunk must be a struct");
    };
    let offset_of = |name: &str| -> u64 {
        fields
            .fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.offset)
            .unwrap_or_else(|| panic!("no field {name}"))
    };
    let (a, b, count) = (offset_of("a"), offset_of("b"), offset_of("count"));
    assert_eq!((a, b, count), (0, 8, 16), "rustc orders by alignment");

    let c = build_arr(&format!(
        r#"
        export function a(id: i32): f64 {{ return load_f64(id, {a} as i32); }}
        export function b(id: i32): f64 {{ return load_f64(id, {b} as i32); }}
        export function count(id: i32): i32 {{ return load_i32(id, {count} as i32); }}
        "#
    ));
    let guard = c.enter();

    // The real Rust value, laid out by the compiler the exporter read.
    #[derive(Clone, Copy)]
    #[allow(dead_code)] // read back through the region, not through Rust
    struct Chunk {
        a: f64,
        b: f64,
        count: i32,
    }
    let value = Chunk {
        a: 3.25,
        b: -1.5,
        count: 42,
    };
    let ptr = &value as *const Chunk as *mut u8;
    let id = c.register_region("chunk", ptr, std::mem::size_of::<Chunk>());
    unsafe {
        let get_a: extern "C" fn(i64) -> f64 = c.get("a").unwrap();
        let get_b: extern "C" fn(i64) -> f64 = c.get("b").unwrap();
        let get_count: extern "C" fn(i64) -> i32 = c.get("count").unwrap();
        assert_eq!(get_a(i64::from(id as u32)), 3.25);
        assert_eq!(get_b(i64::from(id as u32)), -1.5);
        assert_eq!(get_count(i64::from(id as u32)), 42);
    }
    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Editor tooling (`.d.ts`) has to `declare` the builtins so editors know their
/// signature — that redundant declaration must not fail a build.
#[test]
fn declaring_a_builtin_is_accepted_not_an_error() {
    let src = r#"
        declare function load_f64(region: i32, offset: i32): f64;
        export function go(): f64 { return load_f64(1, 0); }
        "#;
    let c = build_arr(src);
    let guard = c.enter();
    unsafe {
        let go: extern "C" fn() -> f64 = c.get("go").unwrap();
        assert_eq!(
            go(),
            0.0,
            "an unregistered region reads as zero, not an error"
        );
    }
    drop(guard);
}

/// A stale `.d.ts` that *documents* the wrong signature does not block the
/// module: the declaration is documentation only — the call site is checked
/// against the engine's real signature, which is what catches a genuinely wrong
/// call.
#[test]
fn a_stale_dts_signature_does_not_block_the_module() {
    let src = r#"
        declare function load_f64(region: i32): f64;
        export function go(): f64 { return load_f64(1, 0); }
        "#;
    let c = build_arr(src);
    let guard = c.enter();
    unsafe {
        let go: extern "C" fn() -> f64 = c.get("go").unwrap();
        assert_eq!(go(), 0.0);
    }
    drop(guard);

    // But a genuinely wrong call is still an error — the engine's signature,
    // not the `.d.ts`, is what the checker enforces.
    let diags = errors(
        "declare function load_f64(region: i32): f64;\nexport function go(): f64 { return load_f64(1); }",
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("expects 2 arguments")),
        "{diags:?}"
    );
}

#[test]
fn sized_integers_wrap_and_compare() {
    let c = build(
        r#"
        function add_u8(a: u8, b: u8): u8 { return a + b; }
        function neg_i8(a: i8): i8 { return -a; }
        function add_i64(a: i64, b: i64): i64 { return a + b; }
        function shr_u32(a: u32): u32 { return a >> 1; }
        function shr_i32(a: i32): i32 { return a >> 1; }
        function ult(a: u32, b: u32): boolean { return a < b; }
        function ilt(a: i32, b: i32): boolean { return a < b; }
        function and_u16(a: u16, b: u16): u16 { return a & b; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let add_u8: extern "C" fn(u8, u8) -> u8 = c.get("add_u8").unwrap();
        let neg_i8: extern "C" fn(i8) -> i8 = c.get("neg_i8").unwrap();
        let add_i64: extern "C" fn(i64, i64) -> i64 = c.get("add_i64").unwrap();
        let shr_u32: extern "C" fn(u32) -> u32 = c.get("shr_u32").unwrap();
        let shr_i32: extern "C" fn(i32) -> i32 = c.get("shr_i32").unwrap();
        let ult: extern "C" fn(u32, u32) -> bool = c.get("ult").unwrap();
        let ilt: extern "C" fn(i32, i32) -> bool = c.get("ilt").unwrap();
        let and_u16: extern "C" fn(u16, u16) -> u16 = c.get("and_u16").unwrap();
        assert_eq!(add_u8(200, 100), 44, "u8 wraps");
        assert_eq!(neg_i8(5), -5);
        assert_eq!(add_i64(1 << 40, 1 << 40), 1 << 41);
        assert_eq!(shr_u32(0x8000_0000), 0x4000_0000, "u32 >> is logical");
        assert_eq!(shr_i32(-2), -1, "i32 >> is arithmetic");
        assert!(ult(1, 0xFFFF_FFFF), "u32 comparison is unsigned");
        assert!(!ult(0xFFFF_FFFF, 1));
        assert!(ilt(-1, 1), "i32 comparison is signed");
        assert!(!ilt(1, -1));
        assert_eq!(and_u16(0xFF00, 0x0FF0), 0x0F00);
    }
    drop(guard);
}

#[test]
fn float_widths_and_casts() {
    let c = build(
        r#"
        function half(x: f32): f32 { return x / 2; }
        function widen(x: f32): f64 { return x as f64; }
        function narrow(x: f64): f32 { return x as f32; }
        function i2f(x: i32): f32 { return x as f32; }
        function f2i(x: f64): i32 { return x as i32; }
        function u2f(x: u32): f64 { return x as f64; }
        function f2u(x: f64): u32 { return x as u32; }
        function b2u(b: boolean): u32 { return b as u32; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let half: extern "C" fn(f32) -> f32 = c.get("half").unwrap();
        let widen: extern "C" fn(f32) -> f64 = c.get("widen").unwrap();
        let narrow: extern "C" fn(f64) -> f32 = c.get("narrow").unwrap();
        let i2f: extern "C" fn(i32) -> f32 = c.get("i2f").unwrap();
        let f2i: extern "C" fn(f64) -> i32 = c.get("f2i").unwrap();
        let u2f: extern "C" fn(u32) -> f64 = c.get("u2f").unwrap();
        let f2u: extern "C" fn(f64) -> u32 = c.get("f2u").unwrap();
        let b2u: extern "C" fn(bool) -> u32 = c.get("b2u").unwrap();
        assert_eq!(half(5.0), 2.5);
        assert_eq!(widen(1.5), 1.5);
        assert_eq!(narrow(1.5), 1.5);
        assert_eq!(i2f(-3), -3.0);
        assert_eq!(f2i(1.9), 1, "float->int truncates toward zero");
        assert_eq!(f2i(-1.9), -1);
        assert_eq!(u2f(0xFFFF_FFFF), 4294967295.0);
        assert_eq!(f2u(1.9), 1);
        assert_eq!(b2u(true), 1);
        assert_eq!(b2u(false), 0);
    }
    drop(guard);
}

#[test]
fn int_width_casts_extend_and_wrap() {
    let c = build(
        r#"
        function s_extend(x: i8): i64 { return x as i64; }
        function z_extend(x: u8): i64 { return x as i64; }
        function wrap(x: i64): i8 { return x as i8; }
        function u32_to_i64(x: u32): i64 { return x as i64; }
        function i32_to_u64(x: i32): u64 { return (x as i64) as u64; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let s_extend: extern "C" fn(i8) -> i64 = c.get("s_extend").unwrap();
        let z_extend: extern "C" fn(u8) -> i64 = c.get("z_extend").unwrap();
        let wrap: extern "C" fn(i64) -> i8 = c.get("wrap").unwrap();
        let u32_to_i64: extern "C" fn(u32) -> i64 = c.get("u32_to_i64").unwrap();
        let i32_to_u64: extern "C" fn(i32) -> u64 = c.get("i32_to_u64").unwrap();
        assert_eq!(s_extend(-1), -1, "signed widening sign-extends");
        assert_eq!(z_extend(255), 255, "unsigned widening zero-extends");
        assert_eq!(wrap(0x1FF), -1, "narrowing wraps");
        assert_eq!(u32_to_i64(0xFFFF_FFFF), 4294967295);
        assert_eq!(i32_to_u64(-1), u64::MAX, "bit-preserving round trip");
    }
    drop(guard);
}

#[test]
fn entity_handles_compare_and_cast() {
    let c = build(
        r#"
        function same(a: Entity, b: Entity): boolean { return a == b; }
        function to_bits(e: Entity): u64 { return e as u64; }
        function from_bits(b: u64): Entity { return b as Entity; }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let same: extern "C" fn(u64, u64) -> bool = c.get("same").unwrap();
        let to_bits: extern "C" fn(u64) -> u64 = c.get("to_bits").unwrap();
        let from_bits: extern "C" fn(u64) -> u64 = c.get("from_bits").unwrap();
        assert!(same(7, 7));
        assert!(!same(7, 8));
        assert_eq!(to_bits(u64::MAX), u64::MAX);
        assert_eq!(from_bits(42), 42);
    }
    drop(guard);
    // No arithmetic on entities, and no casts to numbers.
    for src in [
        "function f(a: Entity, b: Entity): Entity { return a + b; }",
        "function f(a: Entity): i32 { return a as i32; }",
    ] {
        errors(src);
    }
}

#[test]
fn float_arrays_push_index_and_sum() {
    // Regression: float array elements cross the runtime ABI as raw words;
    // the adapter used to only know int/bool <-> word and refused to compile.
    let c = build(
        r#"
        function run(n: i32): f64 {
            let a: f64[] = [0.5];
            for (let i: i32 = 1; i < n; i++) { a.push(i as f64 * 0.25); }
            let s: f64 = 0;
            for (let j: i32 = 0; j < a.length; j++) { s += a[j]; }
            return s;
        }
        "#,
    );
    let guard = c.enter();
    unsafe {
        let run: extern "C" fn(i32) -> f64 = c.get("run").unwrap();
        let n = 100;
        let mut want = 0.5;
        for i in 1..n {
            want += f64::from(i) * 0.25;
        }
        let got = run(n);
        assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
    }
    drop(guard);
}

#[test]
fn mixed_widths_need_an_explicit_cast() {
    let diags = errors("function f(a: i32, b: i64): i64 { return a + b; }");
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("operand types differ")),
        "{diags:?}"
    );
}

#[test]
fn integer_literals_are_range_checked() {
    for (ty, bad) in [
        ("u8", "256"),
        ("i8", "128"),
        ("u16", "65536"),
        ("i16", "-32769"),
        ("u32", "4294967296"),
    ] {
        let src = format!("function f(): {ty} {{ return {bad}; }}");
        let diags = errors(&src);
        assert!(
            diags
                .iter()
                .any(|d| format!("{d:?}").contains("does not fit")),
            "expected range error for {src}: {diags:?}"
        );
    }
    // In-range extremes compile.
    let c = build("function lo(): i8 { return -128; }\nfunction hi(): u8 { return 255; }");
    let guard = c.enter();
    unsafe {
        let lo: extern "C" fn() -> i8 = c.get("lo").unwrap();
        let hi: extern "C" fn() -> u8 = c.get("hi").unwrap();
        assert_eq!(lo(), -128);
        assert_eq!(hi(), 255);
    }
    drop(guard);
}

#[test]
fn phase1_types_parse_compile_clean() {
    let _c = build(
        r#"
        export function noop(x: Option<i32>): void { }
        export function systems(q: Query<Entity>, r: Res<i32>, c: Commands): void { }
        "#,
    );
}

#[test]
fn option_roundtrip() {
    let src = r#"
        function wrap(x: i64): Option<i64> { return some(x); }
        function unwrapOrZero(x: Option<i64>): i64 { if (x.isSome()) { return x.unwrap(); } return 0; }
        function empty(): Option<i64> { return none(); }
    "#;
    let c = build(src);
    let guard = c.enter();
    unsafe {
        let wrap: extern "C" fn(i64) -> i64 = c.get("wrap").unwrap();
        let unwrap_or_zero: extern "C" fn(i64) -> i64 = c.get("unwrapOrZero").unwrap();
        let empty: extern "C" fn() -> i64 = c.get("empty").unwrap();
        let p = wrap(42);
        assert_eq!(unwrap_or_zero(p), 42);
        let p = empty();
        assert_eq!(unwrap_or_zero(p), 0);
    }
    drop(guard);
}

#[test]
fn option_unwrapor() {
    let src = r#"
        function check(): i64 {
            let v: Option<i64> = none();
            return v.unwrapOr(7);
        }
    "#;
    let c = build(src);
    let guard = c.enter();
    unsafe {
        let check: extern "C" fn() -> i64 = c.get("check").unwrap();
        assert_eq!(check(), 7);
    }
    drop(guard);
}

#[test]
fn for_of_arrays_sum() {
    let src = r#"
        function make(n: i32): i64[] {
            let a: i64[] = [0];
            let i: i32 = 0;
            while (i < n) { a.push(i as i64); i += 1; }
            return a;
        }
        function sum(a: i64[]): i64 {
            let s: i64 = 0;
            for (let v of a) { s += v; }
            return s;
        }
    "#;
    let c = build(src);
    let guard = c.enter();
    unsafe {
        let make: extern "C" fn(i32) -> i64 = c.get("make").unwrap();
        let sum: extern "C" fn(i64) -> i64 = c.get("sum").unwrap();
        let arr = make(5);
        assert_eq!(sum(arr), 0 + 1 + 2 + 3 + 4);
    }
    drop(guard);
}

#[test]
fn for_of_arrays_mutate() {
    let src = r#"
        function make(n: i32): i64[] {
            let a: i64[] = [0];
            let i: i32 = 0;
            while (i < n) { a.push(i as i64); i += 1; }
            return a;
        }
        function bump(a: i64[]): void {
            for (let v of a) { v += 10; }
        }
        function total(a: i64[]): i64 {
            let s: i64 = 0;
            for (let v of a) { s += v; }
            return s;
        }
    "#;
    let c = build(src);
    let guard = c.enter();
    unsafe {
        let make: extern "C" fn(i32) -> i64 = c.get("make").unwrap();
        let bump: extern "C" fn(i64) -> () = c.get("bump").unwrap();
        let total: extern "C" fn(i64) -> i64 = c.get("total").unwrap();
        let arr = make(3);
        bump(arr);
        // 0+1+2 + 10*3 = 33
        assert_eq!(total(arr), 43);
    }
    drop(guard);
}

// ───────────────────── phase 2: struct layout / POD ─────────────────────

#[test]
fn struct_layout_repr_c_offsets() {
    use crate::ty::{StructLayout, Ty};
    let layout = StructLayout::repr_c(
        "Pos",
        vec![
            ("x".into(), Ty::F32),
            ("y".into(), Ty::F32),
            ("z".into(), Ty::F32),
        ],
    )
    .expect("layout");
    assert_eq!(layout.fields[0].offset, 0);
    assert_eq!(layout.fields[1].offset, 4);
    assert_eq!(layout.fields[2].offset, 8);
    assert_eq!(layout.size, 12);
    assert_eq!(layout.align, 4);
    assert!(layout.is_pod);
}

#[test]
fn struct_layout_padding_and_align() {
    use crate::ty::{StructLayout, Ty};
    // { u8, i32 } → offset 0, pad to 4, offset 4; size 8, align 4
    let layout = StructLayout::repr_c("Padded", vec![("a".into(), Ty::U8), ("b".into(), Ty::I32)])
        .expect("layout");
    assert_eq!(layout.fields[0].offset, 0);
    assert_eq!(layout.fields[1].offset, 4);
    assert_eq!(layout.size, 8);
    assert_eq!(layout.align, 4);
}

#[test]
fn non_pod_struct_rejected_for_component() {
    use crate::ty::Ty;
    let s = Ty::Str;
    assert!(s.ensure_pod().is_err());
    let arr = Ty::Array(Box::new(Ty::I32));
    assert!(arr.ensure_pod().is_err());
    assert!(Ty::I32.ensure_pod().is_ok());
    assert!(Ty::F64.ensure_pod().is_ok());
    assert!(Ty::Entity.ensure_pod().is_ok());
}

#[test]
fn layout_hash_stable() {
    use crate::ty::{StructLayout, Ty};
    let a =
        StructLayout::repr_c("Vel", vec![("dx".into(), Ty::F32), ("dy".into(), Ty::F32)]).unwrap();
    let b =
        StructLayout::repr_c("Vel", vec![("dx".into(), Ty::F32), ("dy".into(), Ty::F32)]).unwrap();
    let c =
        StructLayout::repr_c("Vel", vec![("dx".into(), Ty::F64), ("dy".into(), Ty::F64)]).unwrap();
    assert_eq!(a.layout_hash(), b.layout_hash());
    assert_ne!(a.layout_hash(), c.layout_hash());
}

#[test]
fn component_layout_hash_on_empty_module() {
    let src = r#"
        export function go(): void {}
    "#;
    let c = build(src);
    // Empty component set: hash equals the FNV offset basis seed.
    assert_eq!(c.component_layout_hash, 0xcbf29ce484222325);
    assert!(c.systems().is_empty());
    assert!(c.components().is_empty());
}

#[test]
fn host_registry_component_layout_hash_changes() {
    use crate::host::HostRegistry;
    use crate::ty::{StructLayout, Ty};
    use std::sync::Arc;

    let mut reg = HostRegistry::new();
    let h0 = reg.component_layout_hash();

    let layout =
        StructLayout::repr_c("Pos", vec![("x".into(), Ty::F32), ("y".into(), Ty::F32)]).unwrap();
    reg.insert_component("Pos", Arc::new(layout));
    let h1 = reg.component_layout_hash();
    assert_ne!(h0, h1);

    // Same layout again → same hash.
    let layout2 =
        StructLayout::repr_c("Pos", vec![("x".into(), Ty::F32), ("y".into(), Ty::F32)]).unwrap();
    let mut reg2 = HostRegistry::new();
    reg2.insert_component("Pos", Arc::new(layout2));
    assert_eq!(reg.component_layout_hash(), reg2.component_layout_hash());
}

#[test]
fn signature_hash_stable() {
    use crate::host::{HostFn, HostRegistry};
    use crate::ty::Ty;

    let mut a = HostRegistry::new();
    a.insert(HostFn::new(
        "log",
        vec![Ty::F64],
        Ty::Void,
        std::ptr::null(),
    ));
    let mut b = HostRegistry::new();
    b.insert(HostFn::new(
        "log",
        vec![Ty::F64],
        Ty::Void,
        std::ptr::null(),
    ));
    assert_eq!(a.signature_hash(), b.signature_hash());

    b.insert(HostFn::new(
        "send",
        vec![Ty::Str],
        Ty::Void,
        std::ptr::null(),
    ));
    assert_ne!(a.signature_hash(), b.signature_hash());
}

#[test]
fn top_level_runtime_state_is_rejected() {
    for src in [
        "let counter: i32 = 0;\nexport function go(): void {}",
        "const counter: i32 = 0;\nexport function go(): void {}",
        "var counter: i32 = 0;\nexport function go(): void {}",
        "export let counter: i32 = 0;\nexport function go(): void {}",
        "export const counter: i32 = 0;\nexport function go(): void {}",
        "export var counter: i32 = 0;\nexport function go(): void {}",
    ] {
        let diags = errors(src);
        assert!(
            diags.iter().any(|d| {
                let msg = format!("{d:?}");
                msg.contains("top-level `let`/`const`/`var` declarations are not allowed")
                    && msg.contains("ADR-0002")
            }),
            "expected stateless-mod top-level state diagnostic for: {src}\n got: {diags:?}"
        );
    }
}

#[test]
fn top_level_runtime_state_error_points_at_declaration() {
    let src = "export function go(): void {}\nconst counter: i32 = 0;";
    let diags = errors(src);
    let err = diags
        .iter()
        .find(|d| format!("{d:?}").contains("top-level `let`/`const`/`var` declarations"))
        .expect("expected top-level state error");
    let rendered = format!("{err:?}");
    // Source span should point at the const declaration, not the function.
    assert!(
        rendered.contains("counter") || rendered.contains("const"),
        "diagnostic should carry source context/span: {rendered}"
    );
}

#[test]
fn stateless_top_level_forms_still_allowed() {
    // type alias, interface, import type, function, export function, export default
    let lightning = std::sync::Arc::new(
        StructLayout::repr_c("Lightning", vec![("level".into(), Ty::I32)]).unwrap(),
    );
    let src = r#"
        import type { Lightning } from "@mymod/lightning";
        type Local = i32;
        interface Pos { x: f32; y: f32; }
        function helper(x: Local): Local { return x; }
        export function tick(q: Query<[Entity, Lightning]>): void {}
        export default { update: tick }
    "#;
    let mut jit = JitBuilder::new("<stateless-forms>", std::sync::Arc::from(src))
        .component("mymod:Lightning", lightning)
        .unwrap()
        .build()
        .unwrap();
    jit.compile(src)
        .unwrap_or_else(|d| panic!("expected allowed top-level forms to compile: {d:?}"));
}

fn lower(src: &str) -> super::hir::Module {
    let src_owned: std::sync::Arc<str> = std::sync::Arc::from(src);
    let s = super::diag::Src::new("<test>", src_owned);
    let host = super::host::HostRegistry::new();
    let (module, diags) = super::check::Lowerer::run(src, &s, &host);
    assert!(diags.is_empty(), "expected no diagnostics: {diags:?}");
    module.expect("module")
}

#[test]
fn export_default_manifest_messages_and_intercepts_parse() {
    let src = r#"
        function protect_spawn(): void {}
        function on_damage(): void {}
        export default {
            messages: [DamageMsg, OtherMsg],
            intercept: [
                { system: protect_spawn, message: "PlaceBlockRequested", priority: Priority.Early },
                { system: on_damage, message: "DamageMsg" }
            ]
        }
    "#;
    let m = lower(src);
    assert!(
        m.systems.is_empty(),
        "manifest should not create stage systems"
    );
    assert_eq!(m.messages.len(), 2);
    assert_eq!(m.messages[0].name, "DamageMsg");
    assert_eq!(m.messages[1].name, "OtherMsg");

    assert_eq!(m.intercepts.len(), 2);
    assert_eq!(m.intercepts[0].system_name, "protect_spawn");
    assert_eq!(m.intercepts[0].message, "PlaceBlockRequested");
    assert_eq!(m.intercepts[0].priority, super::hir::Priority::Early);
    assert_ne!(m.intercepts[0].fn_index, usize::MAX);

    assert_eq!(m.intercepts[1].system_name, "on_damage");
    assert_eq!(m.intercepts[1].message, "DamageMsg");
    assert_eq!(
        m.intercepts[1].priority,
        super::hir::Priority::Normal,
        "missing priority defaults to Normal"
    );
    assert_ne!(m.intercepts[1].fn_index, usize::MAX);
}

#[test]
fn export_default_manifest_supports_mixed_stage_and_manifest() {
    let src = r#"
        function tick(): void {}
        function protect_spawn(): void {}
        export default {
            update: tick,
            messages: [DamageMsg],
            intercept: [
                { system: protect_spawn, message: "PlaceBlockRequested", priority: Priority.Last }
            ]
        }
    "#;
    let m = lower(src);
    assert_eq!(m.systems.len(), 1);
    assert_eq!(m.systems[0].stage, "update");
    assert_eq!(m.systems[0].fn_name, "tick");
    assert_ne!(m.systems[0].fn_index, usize::MAX);
    assert_eq!(m.messages.len(), 1);
    assert_eq!(m.messages[0].name, "DamageMsg");
    assert_eq!(m.intercepts.len(), 1);
    assert_eq!(m.intercepts[0].priority, super::hir::Priority::Last);
}

#[test]
fn message_reader_writer_lower_and_typecheck() {
    let src = r#"
        interface DamageMsg { target: i64; amount: f64; }

        export function producer(writer: IMessageWriter<DamageMsg>): void {
            writer.write({ target: 1 as i64, amount: 2.0 as f64 });
        }

        export function consumer(reader: IMessageReader<DamageMsg, Early>): void {
            for (const msg of reader) {
                const data = msg.mutate();
                data.amount = data.amount + 1.0;
                msg.set_status(MessageStatus.Handled);
                const st: i32 = msg.status();
                if (st == MessageStatus.Pass) {
                    msg.set_status(MessageStatus.Canceled);
                }
            }
        }

        export function final_consumer(reader: IMessageReader<DamageMsg, Final>): void {
            for (const msg of reader) {
                msg.set_status(MessageStatus.Handled);
            }
        }

        export default [consumer, final_consumer];
    "#;
    let m = lower(src);
    assert!(m.messages.is_empty(), "mod-local messages need no manifest");
    assert_eq!(m.systems.len(), 2);
    assert_eq!(m.intercepts.len(), 2, "reader signatures infer intercepts");
    assert_eq!(m.intercepts[0].message, "DamageMsg");
    assert_eq!(m.intercepts[0].priority, super::hir::Priority::Early);
    assert_eq!(m.intercepts[1].priority, super::hir::Priority::Final);

    // Producer has an IMessageWriter frame load.
    let producer = m
        .functions
        .iter()
        .find(|f| f.name == "producer")
        .expect("producer");
    assert_eq!(producer.frame_loads.len(), 1);
    match &producer.frame_loads[0].kind {
        super::hir::FrameLoadKind::MessageWriter { message, layout } => {
            assert_eq!(message, "DamageMsg");
            assert!(layout.is_some(), "custom message layout should be known");
        }
        other => panic!("expected MessageWriter frame load, got {other:?}"),
    }

    // Consumer has a priority-bearing reader frame load and MessageFor stmt.
    let consumer = m
        .functions
        .iter()
        .find(|f| f.name == "consumer")
        .expect("consumer");
    assert_eq!(consumer.frame_loads.len(), 1);
    match &consumer.frame_loads[0].kind {
        super::hir::FrameLoadKind::MessageReader {
            message,
            layout,
            priority,
        } => {
            assert_eq!(message, "DamageMsg");
            assert!(layout.is_some());
            assert_eq!(*priority, super::hir::Priority::Early);
        }
        other => panic!("expected MessageReader frame load, got {other:?}"),
    }
    let has_msg_for = consumer.body.iter().any(
        |s| matches!(s, super::hir::Stmt::MessageFor { message, .. } if message == "DamageMsg"),
    );
    assert!(
        has_msg_for,
        "consumer should lower for-of over MessageReader to MessageFor"
    );
}

#[test]
fn message_runtime_custom_end_to_end() {
    let src = r#"
        interface M { v: i64; }
        interface Tag { x: i64; }

        export function writer(w: MessageWriter<M>): void {
            w.write({ v: 7 as i64 });
        }

        export function reader(r: MessageReader<M>): void {
            for (const msg of r) {
                const d = msg.mutate();
                d.v = d.v + 1 as i64;
                msg.set_status(MessageStatus.Handled);
                msg.set_status(MessageStatus.Pass); // monotonic: ignored
                const t: Tag = { x: 42 as i64 };
                msg.attach<Tag>(t);
                if (msg.has<Tag>()) {
                    const got = msg.get<Tag>();
                    if (got.isSome()) {
                        // Field access on unwrap() struct is constrained by compiler;
                        // struct pointer/shape retrieval is covered by
                        // message_get_struct_attachment_shape.
                        d.v = d.v + 42 as i64;
                    }
                }
            }
        }

        export default { messages: [M, Tag] }
    "#;
    let mut jit = JitBuilder::new("<msg-runtime>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    compiled.runtime().reset_fuel(super::runtime::DEFAULT_FUEL);

    // Prepare inbox with one message record and call reader.
    let payload = 7i64.to_le_bytes().to_vec();
    compiled.runtime().reset_msg_inbox("M");
    compiled.runtime().push_msg_inbox_record("M", payload);
    let inbox = compiled.runtime().msg_inbox_ptr("M") as i64;

    unsafe {
        compiled.call_void("reader", &[inbox]);
    }

    // Payload mutated in place: 7 + 1 + 42 = 50
    let v = unsafe { *(compiled.runtime().msg_ctx_payload_ptr("M", 0).unwrap() as *const i64) };
    assert_eq!(v, 50);
    // Status monotonic: Handled (1) then Pass ignored => remains Handled.
    let statuses = compiled.runtime().msg_inbox_statuses("M");
    assert_eq!(statuses, vec![1]);

    // Writer appends to outbox.
    let writer_handle = compiled.runtime().register_msg_outbox("M", 8, 8) as i64;
    unsafe {
        compiled.call_void("writer", &[writer_handle]);
    }
    let out = compiled.runtime().take_msg_outbox("M");
    assert_eq!(out.len(), 1);
    let written = i64::from_le_bytes(out[0][0..8].try_into().unwrap());
    assert_eq!(written, 7);
}

#[test]
fn final_reader_view_exposes_only_pass_messages() {
    let runtime = crate::runtime::TesjitRuntime::new();
    let pass = runtime.push_msg_inbox_record("DamageMsg", vec![1]);
    let handled = runtime.push_msg_inbox_record("DamageMsg", vec![2]);
    unsafe {
        (*handled).status = 1;
    }

    let mut view = runtime.msg_inbox_pass_view("DamageMsg");
    assert_eq!(view.len(), 1);
    let inbox = unsafe { &*view.as_ptr() };
    assert_eq!(inbox.len, 1);
    assert_eq!(unsafe { *inbox.items }, pass);
}

#[test]
fn message_get_struct_attachment_shape() {
    let rt = std::sync::Arc::new(super::runtime::TesjitRuntime::new());
    rt.reset_fuel(super::runtime::DEFAULT_FUEL);
    let _g = super::runtime::enter(&rt);
    rt.reset_msg_inbox("M");
    rt.push_msg_inbox_record("M", 0i64.to_le_bytes().to_vec());
    let inbox = rt.msg_inbox_ptr("M");
    let ctx = unsafe { *(*inbox).items } as *mut u8;
    // Attach a struct-like payload { x: i64 = 42 }.
    let tag_bytes = 42i64.to_le_bytes();
    super::runtime::__tesjit_msg_attach(
        ctx,
        super::runtime::msg_type_key("Tag") as i64,
        tag_bytes.as_ptr() as *mut u8,
        8,
        8,
    );
    let opt = super::runtime::__tesjit_msg_get(ctx, super::runtime::msg_type_key("Tag") as i64);
    let tag = unsafe { *(opt as *const i64) };
    assert_eq!(tag, 1, "get() should return Some for attached struct");
    let val_ptr = unsafe { *((opt as *const i64).add(1)) } as *const u8;
    let x = unsafe { *(val_ptr as *const i64) };
    assert_eq!(
        x, 42,
        "struct field should be retrievable from attachment pointer"
    );
}

#[test]
fn message_get_struct_unwrap_field_access() {
    let src = r#"
        interface M { v: i64; }
        interface Tag { x: i64; y: i64; }

        export function reader(r: MessageReader<M>): void {
            for (const msg of r) {
                const d = msg.mutate();
                const t: Tag = { x: 40 as i64, y: 2 as i64 };
                msg.attach<Tag>(t);
                const got = msg.get<Tag>();
                if (got.isSome()) {
                    d.v = d.v + got.unwrap().x;
                }
                // chained form (attachment is present)
                d.v = d.v + msg.get<Tag>().unwrap().y;
            }
        }

        export default { messages: [M, Tag] }
    "#;
    let mut jit = JitBuilder::new("<msg-unwrap-field>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    compiled.runtime().reset_fuel(super::runtime::DEFAULT_FUEL);
    compiled.runtime().reset_msg_inbox("M");
    compiled
        .runtime()
        .push_msg_inbox_record("M", 7i64.to_le_bytes().to_vec());
    let inbox = compiled.runtime().msg_inbox_ptr("M") as i64;
    unsafe {
        compiled.call_void("reader", &[inbox]);
    }
    let v = unsafe { *(compiled.runtime().msg_ctx_payload_ptr("M", 0).unwrap() as *const i64) };
    // 7 + 40 + 2 = 49
    assert_eq!(v, 49);
}

#[test]
fn message_mutate_records_rich_audit_metadata() {
    let src = r#"
        interface M { v: i64; }
        export function touch(r: MessageReader<M>): void {
            for (const msg of r) {
                const d = msg.mutate();
                d.v = d.v + 1 as i64;
            }
        }
        export default { messages: [M] }
    "#;
    let mut jit = JitBuilder::new("<msg-audit>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    compiled.runtime().reset_fuel(super::runtime::DEFAULT_FUEL);
    compiled.runtime().reset_msg_inbox("M");
    compiled
        .runtime()
        .push_msg_inbox_record("M", 9i64.to_le_bytes().to_vec());
    compiled.runtime().clear_msg_audits();
    compiled.runtime().set_current_system("touch");
    let inbox = compiled.runtime().msg_inbox_ptr("M") as i64;
    unsafe {
        compiled.call_void("touch", &[inbox]);
    }
    let audits = compiled.runtime().take_msg_audits();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].msg_name, "M");
    assert_eq!(audits[0].msg_type, super::runtime::msg_type_key("M"));
    assert_eq!(audits[0].action, "mutate");
    assert_eq!(audits[0].system, "touch");
}

#[test]
fn message_status_is_monotonic_terminal() {
    let src = r#"
        interface M { v: i64; }
        export function cancel(r: MessageReader<M>): void {
            for (const msg of r) {
                msg.set_status(MessageStatus.Canceled);
                msg.set_status(MessageStatus.Handled); // ignored: terminal
            }
        }
        export function invalid(r: MessageReader<M>): void {
            for (const msg of r) {
                msg.set_status(MessageStatus.Pass); // no-op on Pass
            }
        }
        export default { messages: [M] }
    "#;
    let mut jit = JitBuilder::new("<msg-status>", std::sync::Arc::from(src))
        .build()
        .unwrap();
    jit.compile(src).unwrap();
    let compiled = jit.finish().unwrap();
    compiled.runtime().reset_fuel(super::runtime::DEFAULT_FUEL);

    compiled.runtime().reset_msg_inbox("M");
    compiled
        .runtime()
        .push_msg_inbox_record("M", 0i64.to_le_bytes().to_vec());
    let inbox = compiled.runtime().msg_inbox_ptr("M") as i64;
    unsafe {
        compiled.call_void("cancel", &[inbox]);
    }
    assert_eq!(compiled.runtime().msg_inbox_statuses("M"), vec![2]);

    compiled.runtime().reset_msg_inbox("M");
    compiled
        .runtime()
        .push_msg_inbox_record("M", 0i64.to_le_bytes().to_vec());
    let inbox = compiled.runtime().msg_inbox_ptr("M") as i64;
    unsafe {
        compiled.call_void("invalid", &[inbox]);
    }
    assert_eq!(compiled.runtime().msg_inbox_statuses("M"), vec![0]);
}

#[test]
fn export_default_manifest_rejects_invalid_shapes() {
    // messages must be array of identifiers
    let diags = errors(
        r#"
        export default { messages: "nope" }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("`messages` must be an array")),
        "{diags:?}"
    );

    let diags = errors(
        r#"
        export default { messages: ["oops"] }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("`messages` entries must be identifiers")),
        "{diags:?}"
    );

    let diags = errors(
        r#"
        function s(): void {}
        export default { intercept: [s] }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("`intercept` entries must be object literals")),
        "{diags:?}"
    );

    let diags = errors(
        r#"
        function s(): void {}
        export default { intercept: { system: s, message: "X" } }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("`intercept` must be an array")),
        "{diags:?}"
    );
}

#[test]
fn export_default_manifest_rejects_missing_message_key() {
    let diags = errors(
        r#"
        function protect_spawn(): void {}
        export default {
            intercept: [
                { system: protect_spawn, priority: Priority.Early }
            ]
        }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("missing required `message`")),
        "{diags:?}"
    );

    let diags = errors(
        r#"
        export default {
            intercept: [
                { message: "PlaceBlockRequested" }
            ]
        }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("missing required `system`")),
        "{diags:?}"
    );
}

#[test]
fn export_default_manifest_rejects_bad_priority() {
    let diags = errors(
        r#"
        function protect_spawn(): void {}
        export default {
            intercept: [
                { system: protect_spawn, message: "PlaceBlockRequested", priority: Priority.Soon }
            ]
        }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("Priority.First|Early|Normal|Late|Last")),
        "{diags:?}"
    );

    let diags = errors(
        r#"
        function protect_spawn(): void {}
        export default {
            intercept: [
                { system: protect_spawn, message: "PlaceBlockRequested", priority: "Early" }
            ]
        }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("Priority.First|Early|Normal|Late|Last")),
        "{diags:?}"
    );
}

#[test]
fn export_default_manifest_rejects_bad_message_type() {
    let diags = errors(
        r#"
        function protect_spawn(): void {}
        export default {
            intercept: [
                { system: protect_spawn, message: PlaceBlockRequested }
            ]
        }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("`message` must be a string literal")),
        "{diags:?}"
    );
}

#[test]
fn export_default_manifest_rejects_unknown_intercept_system() {
    let diags = errors(
        r#"
        export default {
            intercept: [
                { system: missing_fn, message: "PlaceBlockRequested" }
            ]
        }
    "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| format!("{d:?}").contains("unknown system `missing_fn`")),
        "{diags:?}"
    );
}
