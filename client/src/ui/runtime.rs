use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use exsolis_common::{UiPatchOp, UiValue};

use super::parse::{VirtualWindowMeta, WidgetDef, WidgetKind};

#[derive(Clone, Debug)]
struct VForCacheEntry {
    spec: String,
    key_expr: String,
    list: UiValue,
    nodes: Vec<WidgetDef>,
}

#[derive(Clone, Debug, Default)]
pub struct VirtualWindowHint {
    pub scroll_y: f32,
    pub viewport_h: f32,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct EvalStats {
    pub windowed_vfor_nodes_materialized: usize,
    pub windowed_vfor_total_items: usize,
}

#[derive(Clone, Debug)]
pub struct ScreenRuntime {
    pub template: WidgetDef,
    pub state: UiValue,
    pub eval_root: Option<WidgetDef>,
    /// Root entity for mounted screen (set by spawn/mount).
    pub root_entity: Option<bevy_ecs::entity::Entity>,
    /// Map of structural path -> entity for targeted updates.
    pub entities: HashMap<String, bevy_ecs::entity::Entity>,
    /// Cached v-for expansions keyed by template path. Reused only when the
    /// list value is unchanged and the v-for body does not read external state.
    vfor_cache: HashMap<String, VForCacheEntry>,
    /// Per-container scroll/viewport hints for windowed virtual v-for eval.
    /// Keyed by evaluated runtime path of the virtualized scroll container.
    pub virtual_window_hints: HashMap<String, VirtualWindowHint>,
}

impl ScreenRuntime {
    pub fn new(template: WidgetDef, state: UiValue) -> Self {
        Self {
            template,
            state,
            eval_root: None,
            root_entity: None,
            entities: HashMap::new(),
            vfor_cache: HashMap::new(),
            virtual_window_hints: HashMap::new(),
        }
    }

    pub fn set_virtual_window_hint(&mut self, container_key: String, hint: VirtualWindowHint) {
        self.virtual_window_hints.insert(container_key, hint);
    }

    pub fn evaluate(&mut self) -> Result<WidgetDef, String> {
        let _span = tracing::debug_span!("ui.evaluate").entered();
        let started = Instant::now();
        let mut ctx = EvalCtx {
            root: &self.state,
            locals: Vec::new(),
        };
        let mut next_cache = HashMap::new();
        let mut stats = EvalStats::default();
        let nodes = eval_node(
            &self.template,
            &mut ctx,
            "root",
            &self.vfor_cache,
            &mut next_cache,
            &self.virtual_window_hints,
            &mut stats,
        )?;
        self.vfor_cache = next_cache;
        let root = nodes
            .into_iter()
            .next()
            .ok_or_else(|| "template root evaluated to nothing".to_owned())?;
        tracing::debug!(
            target: "ui.perf",
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            nodes = count_widget_nodes(&root),
            vfor_cache_entries = self.vfor_cache.len(),
            windowed_vfor_nodes_materialized = stats.windowed_vfor_nodes_materialized,
            windowed_vfor_total_items = stats.windowed_vfor_total_items,
            at_ms = exsolis_common::epoch_ms(),
            "ui evaluate"
        );
        Ok(root)
    }
}

pub fn ui_value_stats(value: &UiValue) -> (usize, usize, usize) {
    // (nodes, arrays, maps)
    match value {
        UiValue::Array(items) => {
            let mut nodes = 1usize;
            let mut arrays = 1usize;
            let mut maps = 0usize;
            for item in items {
                let (n, a, m) = ui_value_stats(item);
                nodes += n;
                arrays += a;
                maps += m;
            }
            (nodes, arrays, maps)
        }
        UiValue::Map(items) => {
            let mut nodes = 1usize;
            let mut arrays = 0usize;
            let mut maps = 1usize;
            for item in items.values() {
                let (n, a, m) = ui_value_stats(item);
                nodes += n;
                arrays += a;
                maps += m;
            }
            (nodes, arrays, maps)
        }
        _ => (1, 0, 0),
    }
}

pub fn count_widget_nodes(node: &WidgetDef) -> usize {
    1 + node.children.iter().map(count_widget_nodes).sum::<usize>()
}

struct EvalCtx<'a> {
    root: &'a UiValue,
    locals: Vec<(String, UiValue)>,
}

impl EvalCtx<'_> {
    fn resolve_ref(&self, path: &str) -> Option<&UiValue> {
        let path = path.trim();
        if path.is_empty() {
            return Some(self.root);
        }
        let mut parts = path.split('.');
        let first = parts.next()?;
        let mut cur = self
            .locals
            .iter()
            .rev()
            .find(|(name, _)| name == first)
            .map(|(_, value)| value)
            .or_else(|| get_path(self.root, first))?;
        for part in parts {
            cur = get_path(cur, part)?;
        }
        Some(cur)
    }

    fn resolve(&self, path: &str) -> UiValue {
        let path = path.trim();
        if path.is_empty() {
            return UiValue::Null;
        }
        let mut parts = path.split('.');
        let first = parts.next().unwrap_or("");
        let mut cur = self
            .locals
            .iter()
            .rev()
            .find(|(name, _)| name == first)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| get_path(self.root, first).cloned().unwrap_or(UiValue::Null));
        for part in parts {
            cur = get_path(&cur, part).cloned().unwrap_or(UiValue::Null);
        }
        cur
    }
}

fn is_truthy(v: &UiValue) -> bool {
    match v {
        UiValue::Null => false,
        UiValue::Bool(b) => *b,
        UiValue::I64(i) => *i != 0,
        UiValue::F64(f) => *f != 0.0 && !f.is_nan(),
        UiValue::String(s) => !s.is_empty(),
        UiValue::Array(a) => !a.is_empty(),
        UiValue::Map(m) => !m.is_empty(),
        _ => false,
    }
}

fn display(v: &UiValue) -> String {
    match v {
        UiValue::Null => String::new(),
        UiValue::Bool(b) => b.to_string(),
        UiValue::I64(i) => i.to_string(),
        UiValue::F64(f) => {
            if f.fract() == 0.0 && f.abs() < (i64::MAX as f64) {
                (*f as i64).to_string()
            } else {
                f.to_string()
            }
        }
        UiValue::String(s) => s.clone(),
        UiValue::Array(_) | UiValue::Map(_) => String::new(),
        _ => String::new(),
    }
}

fn interpolate(s: &str, ctx: &EvalCtx<'_>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("}}") {
            let expr = after[..end].trim();
            out.push_str(&display(&ctx.resolve(expr)));
            rest = &after[end + 2..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn is_vertical_virtual_container(node: &WidgetDef) -> Option<(f32, usize)> {
    let is_virtual = node
        .attrs
        .get("virtual")
        .is_some_and(|v| matches!(v.trim(), "true" | "1" | "yes"));
    if !is_virtual {
        return None;
    }
    let item_h = node
        .attrs
        .get("item-height")
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| *v > 0.0)?;
    let overflow = node.attrs.get("overflow").map(|s| s.trim()).unwrap_or("");
    let scrolls_y = matches!(overflow, "scroll" | "scroll-y" | "auto-y");
    let scrolls_x_only = matches!(overflow, "scroll-x");
    if !scrolls_y || scrolls_x_only {
        return None;
    }
    let overscan = node
        .attrs
        .get("overscan")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(2);
    Some((item_h, overscan))
}

fn virtual_fallback_viewport_h(container: &WidgetDef, item_h: f32, overscan: usize) -> f32 {
    if let Some(h) = container.attrs.get("height") {
        let h = h.trim().strip_suffix("px").unwrap_or(h.trim());
        if let Ok(v) = h.parse::<f32>() {
            if v > 0.0 {
                return v;
            }
        }
    }
    // Last fallback: matches previous initial_end = overscan + 24.
    ((overscan + 24) as f32) * item_h
}

fn eval_node(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
    vfor_cache: &HashMap<String, VForCacheEntry>,
    next_cache: &mut HashMap<String, VForCacheEntry>,
    window_hints: &HashMap<String, VirtualWindowHint>,
    stats: &mut EvalStats,
) -> Result<Vec<WidgetDef>, String> {
    if let Some(spec) = &node.v_for {
        let (var, list_path) = parse_v_for(spec)?;
        let key_expr = node
            .key_expr
            .clone()
            .ok_or_else(|| format!("v-for at {path} requires key attribute"))?;
        let list = ctx.resolve(list_path);

        // Fast path: reuse previous expansion when the source list is unchanged and
        // the v-for body does not read external (non-loop-local) state. This avoids
        // re-expanding large static/virtualized lists on unrelated patch updates.
        if !template_has_external_refs(node, var) {
            if let Some(prev) = vfor_cache.get(path) {
                if prev.spec == *spec && prev.key_expr == key_expr && prev.list == list {
                    let nodes = prev.nodes.clone();
                    next_cache.insert(
                        path.to_owned(),
                        VForCacheEntry {
                            spec: spec.clone(),
                            key_expr,
                            list,
                            nodes: nodes.clone(),
                        },
                    );
                    return Ok(nodes);
                }
            }
        }

        let items = list
            .as_array()
            .ok_or_else(|| format!("v-for `{list_path}` is not an array at {path}"))?;
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            ctx.locals.push((var.to_owned(), item.clone()));
            // v-for + v-if on the same node: v-if is evaluated per item (after binding loop var).
            if let Some(cond) = &node.v_if {
                if !is_truthy(&ctx.resolve(cond)) {
                    ctx.locals.pop();
                    continue;
                }
            }
            let key_val = display(&ctx.resolve(&key_expr));
            let key = if key_val.is_empty() {
                format!("{i}")
            } else {
                key_val
            };
            let child_path = format!("{path}[{key}]");
            let mut concrete = eval_one(
                node,
                ctx,
                &child_path,
                true,
                vfor_cache,
                next_cache,
                window_hints,
                stats,
            )?;
            concrete.key_expr = Some(key);
            ctx.locals.pop();
            out.push(concrete);
        }
        next_cache.insert(
            path.to_owned(),
            VForCacheEntry {
                spec: spec.clone(),
                key_expr,
                list,
                nodes: out.clone(),
            },
        );
        return Ok(out);
    }
    eval_one_no_for(node, ctx, path, vfor_cache, next_cache, window_hints, stats)
}

fn eval_windowed_vfor(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
    container: &WidgetDef,
    container_path: &str,
    item_h: f32,
    overscan: usize,
    window_hints: &HashMap<String, VirtualWindowHint>,
    stats: &mut EvalStats,
) -> Result<(Vec<WidgetDef>, VirtualWindowMeta), String> {
    let spec = node
        .v_for
        .as_ref()
        .ok_or_else(|| format!("internal: expected v-for at {path}"))?;
    let (var, list_path) = parse_v_for(spec)?;
    let key_expr = node
        .key_expr
        .clone()
        .ok_or_else(|| format!("v-for at {path} requires key attribute"))?;
    // Borrow the backing list so a virtual window does not clone all items
    // before selecting its small visible slice.
    let items = ctx
        .resolve_ref(list_path)
        .and_then(UiValue::as_array)
        .ok_or_else(|| format!("v-for `{list_path}` is not an array at {path}"))?;
    let total = items.len();

    let hint = window_hints.get(container_path);
    let scroll_y = hint.map(|h| h.scroll_y.max(0.0)).unwrap_or(0.0);
    let viewport_h = hint
        .map(|h| h.viewport_h)
        .filter(|h| *h > 0.0)
        .unwrap_or_else(|| virtual_fallback_viewport_h(container, item_h, overscan));
    let (_viewport_items, start, end) =
        compute_virtual_range(total, item_h, viewport_h, scroll_y, overscan);
    let start = start.min(total);
    let end = end.min(total).max(start);

    let mut out = Vec::new();
    let base_locals = ctx.locals.clone();
    // Slice before iterating: `Iterator::skip(start)` still walks every entry
    // before the viewport, making a deep scroll O(start) even though only the
    // visible window is materialized.
    for (offset, item) in items[start..end].iter().enumerate() {
        let i = start + offset;
        let mut item_ctx = EvalCtx {
            root: ctx.root,
            locals: base_locals.clone(),
        };
        item_ctx.locals.push((var.to_owned(), item.clone()));
        if let Some(cond) = &node.v_if {
            if !is_truthy(&item_ctx.resolve(cond)) {
                continue;
            }
        }
        let key_val = display(&item_ctx.resolve(&key_expr));
        let key = if key_val.is_empty() {
            format!("{i}")
        } else {
            key_val
        };
        let child_path = format!("{path}[{key}]");
        let mut concrete = eval_one(
            node,
            &mut item_ctx,
            &child_path,
            true,
            vfor_cache_unused(),
            &mut HashMap::new(),
            window_hints,
            stats,
        )?;
        concrete.key_expr = Some(key);
        out.push(concrete);
    }

    stats.windowed_vfor_nodes_materialized += out.len();
    stats.windowed_vfor_total_items += total;

    Ok((
        out,
        VirtualWindowMeta {
            total_count: total,
            window_start: start,
            window_end: end,
        },
    ))
}

fn vfor_cache_unused() -> &'static HashMap<String, VForCacheEntry> {
    // Windowed virtual v-for bypasses cache in MVP: window is small and
    // window-aware caching is not worth stale-window risk.
    static EMPTY: std::sync::OnceLock<HashMap<String, VForCacheEntry>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(HashMap::new)
}

fn eval_one_no_for(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
    vfor_cache: &HashMap<String, VForCacheEntry>,
    next_cache: &mut HashMap<String, VForCacheEntry>,
    window_hints: &HashMap<String, VirtualWindowHint>,
    stats: &mut EvalStats,
) -> Result<Vec<WidgetDef>, String> {
    if let Some(cond) = &node.v_if {
        if !is_truthy(&ctx.resolve(cond)) {
            return Ok(Vec::new());
        }
    }
    Ok(vec![eval_one(
        node,
        ctx,
        path,
        false,
        vfor_cache,
        next_cache,
        window_hints,
        stats,
    )?])
}

fn eval_one(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
    _from_for: bool,
    vfor_cache: &HashMap<String, VForCacheEntry>,
    next_cache: &mut HashMap<String, VForCacheEntry>,
    window_hints: &HashMap<String, VirtualWindowHint>,
    stats: &mut EvalStats,
) -> Result<WidgetDef, String> {
    let mut keys: Vec<_> = node.attrs.keys().cloned().collect();
    keys.sort();
    let mut out_attrs = super::parse::Attrs::new();
    for k in keys {
        if let Some(v) = node.attrs.get(&k) {
            out_attrs.insert(k, interpolate(v, ctx));
        }
    }

    let virtual_cfg = is_vertical_virtual_container(node);
    let mut virtual_meta: Option<VirtualWindowMeta> = None;
    let mut children = Vec::new();
    for (i, child) in node.children.iter().enumerate() {
        let child_path = format!("{path}/{i}");
        if let Some((item_h, overscan)) = virtual_cfg {
            if child.v_for.is_some() {
                let (nodes, meta) = eval_windowed_vfor(
                    child,
                    ctx,
                    &child_path,
                    node,
                    path,
                    item_h,
                    overscan,
                    window_hints,
                    stats,
                )?;
                // If multiple direct v-for children are windowed (unusual),
                // keep the last meta but sum totals by using max/counts from stats.
                virtual_meta = Some(meta);
                children.extend(nodes);
                continue;
            }
        }
        children.extend(eval_node(
            child,
            ctx,
            &child_path,
            vfor_cache,
            next_cache,
            window_hints,
            stats,
        )?);
    }
    Ok(WidgetDef {
        kind: node.kind,
        id: node.id.as_ref().map(|s| interpolate(s, ctx)),
        on_click: node.on_click.clone(),
        on_secondary_click: node.on_secondary_click.clone(),
        on_pointer_enter: node.on_pointer_enter.clone(),
        on_pointer_leave: node.on_pointer_leave.clone(),
        data: node.data.as_ref().map(|s| interpolate(s, ctx)),
        src: node.src.as_ref().map(|s| interpolate(s, ctx)),
        alt: node.alt.as_ref().map(|s| interpolate(s, ctx)),
        attrs: out_attrs,
        text: node.text.as_ref().map(|s| interpolate(s, ctx)),
        children,
        v_if: None,
        v_for: None,
        key_expr: None,
        runtime_key: Some(path.to_owned()),
        virtual_window: virtual_meta,
    })
}

fn template_has_external_refs(node: &WidgetDef, loop_var: &str) -> bool {
    // Conservative: if any expression reads non-loop-local state, do not reuse cached expansion.
    let locals = [loop_var];
    if let Some(cond) = &node.v_if {
        if expr_has_external_ref(cond, &locals) {
            return true;
        }
    }
    if let Some(key_expr) = &node.key_expr {
        if expr_has_external_ref(key_expr, &locals) {
            return true;
        }
    }
    for v in node.attrs.values() {
        if template_string_has_external_ref(v, &locals) {
            return true;
        }
    }
    for v in [&node.id, &node.data, &node.src, &node.alt, &node.text]
        .into_iter()
        .flatten()
    {
        if template_string_has_external_ref(v, &locals) {
            return true;
        }
    }
    for child in &node.children {
        if child.v_for.is_some() {
            // Nested v-for introduces its own scope; only the list expr must be local-safe here.
            if let Some(spec) = &child.v_for {
                if let Ok((nested_var, list_path)) = parse_v_for(spec) {
                    if expr_has_external_ref(list_path, &locals) {
                        return true;
                    }
                    if template_has_external_refs(child, nested_var) {
                        return true;
                    }
                } else {
                    return true;
                }
            } else {
                return true;
            }
            continue;
        }
        if template_node_has_external_ref_no_vfor(child, &locals) {
            return true;
        }
    }
    false
}

fn template_node_has_external_ref_no_vfor(node: &WidgetDef, locals: &[&str]) -> bool {
    if let Some(cond) = &node.v_if {
        if expr_has_external_ref(cond, locals) {
            return true;
        }
    }
    for v in node.attrs.values() {
        if template_string_has_external_ref(v, locals) {
            return true;
        }
    }
    for v in [&node.id, &node.data, &node.src, &node.alt, &node.text]
        .into_iter()
        .flatten()
    {
        if template_string_has_external_ref(v, locals) {
            return true;
        }
    }
    for child in &node.children {
        if let Some(spec) = &child.v_for {
            if let Ok((nested_var, list_path)) = parse_v_for(spec) {
                if expr_has_external_ref(list_path, locals) {
                    return true;
                }
                if template_has_external_refs(child, nested_var) {
                    return true;
                }
            } else {
                return true;
            }
        } else if template_node_has_external_ref_no_vfor(child, locals) {
            return true;
        }
    }
    false
}

fn template_string_has_external_ref(s: &str, locals: &[&str]) -> bool {
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return true;
        };
        let expr = after[..end].trim();
        if expr_has_external_ref(expr, locals) {
            return true;
        }
        rest = &after[end + 2..];
    }
    false
}

fn expr_has_external_ref(expr: &str, locals: &[&str]) -> bool {
    let expr = expr.trim();
    if expr.is_empty() {
        return false;
    }
    let first = expr.split('.').next().unwrap_or("");
    !locals.iter().any(|l| *l == first)
}

/// Pure helper for computing the visible item index window with overscan.
pub fn compute_virtual_range(
    item_count: usize,
    item_height: f32,
    viewport_size: f32,
    scroll_offset: f32,
    overscan: usize,
) -> (usize, usize, usize) {
    if item_count == 0 {
        return (0, 0, 0);
    }
    if item_height <= 0.0 {
        return (item_count, 0, item_count);
    }
    let viewport_items = (viewport_size / item_height).ceil() as usize;
    let offset = scroll_offset.max(0.0);
    let start_idx = (offset / item_height).floor() as usize;
    let visible_start = start_idx.saturating_sub(overscan);
    let visible_end = (start_idx + viewport_items + overscan + 1).min(item_count);
    (viewport_items, visible_start, visible_end)
}

fn parse_v_for(spec: &str) -> Result<(&str, &str), String> {
    let parts: Vec<&str> = spec.splitn(2, " in ").collect();
    if parts.len() != 2 {
        return Err(format!("invalid v-for `{spec}` (expected `name in path`)"));
    }
    let var = parts[0].trim();
    let list = parts[1].trim();
    if var.is_empty() || list.is_empty() {
        return Err(format!("invalid v-for `{spec}`"));
    }
    Ok((var, list))
}

pub fn apply_patch(state: &mut UiValue, patch: &UiPatchOp) {
    match patch {
        UiPatchOp::Set { path, value } => set_path(state, path, value.clone()),
        UiPatchOp::Remove { path } => remove_path(state, path),
        UiPatchOp::Replace { state: new_state } => *state = new_state.clone(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::parse::parse_ui;
    use std::collections::BTreeMap;

    fn obj(pairs: &[(&str, UiValue)]) -> UiValue {
        let mut m = BTreeMap::new();
        for (k, v) in pairs {
            m.insert((*k).to_owned(), v.clone());
        }
        UiValue::Map(m)
    }

    #[test]
    fn v_if_toggles_and_interpolates() {
        let xml = r#"<div><label v-if="show">Hello {{name}}</label></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let mut rt = ScreenRuntime::new(
            parsed.root.clone(),
            obj(&[
                ("show", UiValue::Bool(true)),
                ("name", UiValue::from("World")),
            ]),
        );
        let eval = rt.evaluate().unwrap();
        assert_eq!(eval.children.len(), 1);
        assert_eq!(eval.children[0].text.as_deref(), Some("Hello World"));

        let mut rt2 = ScreenRuntime::new(
            parsed.root,
            obj(&[
                ("show", UiValue::Bool(false)),
                ("name", UiValue::from("World")),
            ]),
        );
        let eval2 = rt2.evaluate().unwrap();
        assert_eq!(eval2.children.len(), 0);
    }

    #[test]
    fn v_for_keyed_and_stable_runtime_keys() {
        let xml =
            r#"<div><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let state = obj(&[(
            "items",
            UiValue::Array(vec![
                obj(&[("id", UiValue::from("a")), ("name", UiValue::from("A"))]),
                obj(&[("id", UiValue::from("b")), ("name", UiValue::from("B"))]),
            ]),
        )]);
        let mut rt = ScreenRuntime::new(parsed.root.clone(), state);
        let eval = rt.evaluate().unwrap();
        assert_eq!(eval.children.len(), 2);
        assert_eq!(eval.children[0].runtime_key.as_deref(), Some("root/0[a]"));
        assert_eq!(eval.children[1].runtime_key.as_deref(), Some("root/0[b]"));
        assert_eq!(eval.children[0].children[0].text.as_deref(), Some("A"));

        // reorder: keys follow items
        let state2 = obj(&[(
            "items",
            UiValue::Array(vec![
                obj(&[("id", UiValue::from("b")), ("name", UiValue::from("B2"))]),
                obj(&[("id", UiValue::from("a")), ("name", UiValue::from("A"))]),
            ]),
        )]);
        let mut rt2 = ScreenRuntime::new(parsed.root, state2);
        let eval2 = rt2.evaluate().unwrap();
        assert_eq!(eval2.children[0].runtime_key.as_deref(), Some("root/0[b]"));
        assert_eq!(eval2.children[0].children[0].text.as_deref(), Some("B2"));
    }

    #[test]
    fn v_for_reuses_cached_nodes_when_list_unchanged_and_body_is_local_only() {
        let xml = r#"<div><label>{{selected}}</label><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items = UiValue::Array(vec![
            obj(&[("id", UiValue::from("a")), ("name", UiValue::from("A"))]),
            obj(&[("id", UiValue::from("b")), ("name", UiValue::from("B"))]),
        ]);
        let mut rt = ScreenRuntime::new(
            parsed.root,
            obj(&[("selected", UiValue::from("a")), ("items", items.clone())]),
        );
        let eval1 = rt.evaluate().unwrap();
        let eval2_ptr = eval1.children[1].runtime_key.clone();
        assert_eq!(eval2_ptr.as_deref(), Some("root/1[a]"));

        // Patch-like state update: selected changes, list stays deep-equal.
        rt.state = obj(&[("selected", UiValue::from("b")), ("items", items)]);
        let eval2 = rt.evaluate().unwrap();
        assert_eq!(eval2.children[0].text.as_deref(), Some("b"));
        // Reused cached expansion keeps same runtime keys/content for list items.
        assert_eq!(eval2.children[1].runtime_key, eval1.children[1].runtime_key);
        assert_eq!(eval2.children[2].runtime_key, eval1.children[2].runtime_key);
        assert_eq!(eval2.children[1].children[0].text.as_deref(), Some("A"));

        // Now change list: cache must not be reused.
        rt.state = obj(&[
            ("selected", UiValue::from("b")),
            (
                "items",
                UiValue::Array(vec![obj(&[
                    ("id", UiValue::from("a")),
                    ("name", UiValue::from("A2")),
                ])]),
            ),
        ]);
        let eval3 = rt.evaluate().unwrap();
        assert_eq!(eval3.children.len(), 2); // selected label + 1 item
        assert_eq!(eval3.children[1].children[0].text.as_deref(), Some("A2"));
    }

    #[test]
    fn patch_set_remove_replace() {
        let mut state = obj(&[("a", UiValue::from(1i64))]);
        apply_patch(
            &mut state,
            &UiPatchOp::Set {
                path: "b.c".into(),
                value: UiValue::from(2i64),
            },
        );
        assert_eq!(get_path(&state, "b.c"), Some(&UiValue::from(2i64)));
        apply_patch(&mut state, &UiPatchOp::Remove { path: "a".into() });
        assert_eq!(get_path(&state, "a"), None);
        apply_patch(
            &mut state,
            &UiPatchOp::Replace {
                state: UiValue::Null,
            },
        );
        assert_eq!(state, UiValue::Null);
    }

    #[test]
    fn v_for_with_v_if_filters_per_item() {
        // v-for + v-if on same node: v-if is evaluated per item (loop var in scope).
        let xml = r#"<div><div v-for="it in items" key="it.id" v-if="it.show"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let state = obj(&[(
            "items",
            UiValue::Array(vec![
                obj(&[
                    ("id", UiValue::from("a")),
                    ("name", UiValue::from("A")),
                    ("show", UiValue::Bool(true)),
                ]),
                obj(&[
                    ("id", UiValue::from("b")),
                    ("name", UiValue::from("B")),
                    ("show", UiValue::Bool(false)),
                ]),
                obj(&[
                    ("id", UiValue::from("c")),
                    ("name", UiValue::from("C")),
                    ("show", UiValue::Bool(true)),
                ]),
            ]),
        )]);
        let mut rt = ScreenRuntime::new(parsed.root, state);
        let eval = rt.evaluate().unwrap();
        assert_eq!(eval.children.len(), 2);
        assert_eq!(eval.children[0].runtime_key.as_deref(), Some("root/0[a]"));
        assert_eq!(eval.children[1].runtime_key.as_deref(), Some("root/0[c]"));
        assert_eq!(eval.children[0].children[0].text.as_deref(), Some("A"));
        assert_eq!(eval.children[1].children[0].text.as_deref(), Some("C"));
    }

    #[test]
    fn windowed_vfor_evaluates_only_visible_window() {
        let xml = r#"<div overflow="scroll" virtual="true" item-height="20" height="100" overscan="2"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items: Vec<UiValue> = (0..200)
            .map(|i| obj(&[("id", UiValue::from(format!("id{i}"))), ("name", UiValue::from(format!("N{i}")))]))
            .collect();
        let state = obj(&[("items", UiValue::Array(items))]);
        let mut rt = ScreenRuntime::new(parsed.root, state);
        let eval = rt.evaluate().unwrap();

        // height=100, item=20 => 5 visible; overscan=2 => start 0 end 8
        assert_eq!(eval.children.len(), 8);
        assert_eq!(eval.children[0].runtime_key.as_deref(), Some("root/0[id0]"));
        assert_eq!(eval.children[7].runtime_key.as_deref(), Some("root/0[id7]"));
        let meta = eval.virtual_window.as_ref().expect("virtual window meta");
        assert_eq!(meta.total_count, 200);
        assert_eq!(meta.window_start, 0);
        assert_eq!(meta.window_end, 8);
    }

    #[test]
    fn windowed_vfor_uses_scroll_hint_and_stable_keys() {
        let xml = r#"<div id="list" overflow="scroll" virtual="true" item-height="20" height="100" overscan="1"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items: Vec<UiValue> = (0..100)
            .map(|i| obj(&[("id", UiValue::from(format!("id{i}"))), ("name", UiValue::from(format!("N{i}")))]))
            .collect();
        let state = obj(&[("items", UiValue::Array(items))]);
        let mut rt = ScreenRuntime::new(parsed.root, state);
        // scroll down by 5 rows (100px), viewport 100px, overscan 1 => start 4 end 11
        rt.set_virtual_window_hint(
            "root".to_owned(),
            VirtualWindowHint {
                scroll_y: 100.0,
                viewport_h: 100.0,
            },
        );
        let eval = rt.evaluate().unwrap();
        // start_idx=5, viewport=5, overscan=1 => range 4..12
        assert_eq!(eval.children.len(), 8);
        assert_eq!(eval.children[0].runtime_key.as_deref(), Some("root/0[id4]"));
        assert_eq!(eval.children[7].runtime_key.as_deref(), Some("root/0[id11]"));
        let meta = eval.virtual_window.as_ref().expect("virtual window meta");
        assert_eq!(meta.total_count, 100);
        assert_eq!(meta.window_start, 4);
        assert_eq!(meta.window_end, 12);
    }

    #[test]
    fn windowed_vfor_large_list_stays_windowed() {
        let xml = r#"<div overflow="scroll" virtual="true" item-height="20" height="100" overscan="2"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items: Vec<UiValue> = (0..2000)
            .map(|i| obj(&[("id", UiValue::from(format!("id{i}"))), ("name", UiValue::from(format!("N{i}")))]))
            .collect();
        let state = obj(&[("items", UiValue::Array(items))]);
        let mut rt = ScreenRuntime::new(parsed.root, state);
        let eval = rt.evaluate().unwrap();
        assert_eq!(eval.children.len(), 8); // 5 visible + overscan(2) + 1
        let meta = eval.virtual_window.as_ref().expect("virtual window meta");
        assert_eq!(meta.total_count, 2000);
        assert_eq!(meta.window_start, 0);
        assert_eq!(meta.window_end, 8);

        // Simulate scroll range change: move down.
        rt.set_virtual_window_hint(
            "root".to_owned(),
            VirtualWindowHint {
                scroll_y: 30_000.0,
                viewport_h: 100.0,
            },
        );
        rt.eval_root = Some(eval);
        let eval2 = rt.evaluate().unwrap();
        let meta2 = eval2.virtual_window.as_ref().expect("virtual window meta");
        assert_eq!(meta2.total_count, 2000);
        assert_eq!(meta2.window_start, 1498);
        assert!(eval2.children.len() <= 10);
        assert_eq!(
            eval2.children[0].runtime_key.as_deref(),
            Some(format!("root/0[id{}]", meta2.window_start).as_str())
        );
    }
}

pub fn get_path<'a>(root: &'a UiValue, path: &str) -> Option<&'a UiValue> {
    if path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for part in path.split('.') {
        match cur {
            UiValue::Map(m) => cur = m.get(part)?,
            UiValue::Array(a) => {
                let idx: usize = part.parse().ok()?;
                cur = a.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn set_path(root: &mut UiValue, path: &str, value: UiValue) {
    if path.is_empty() {
        *root = value;
        return;
    }
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if last {
            match cur {
                UiValue::Map(m) => {
                    m.insert((*part).to_owned(), value);
                }
                UiValue::Array(a) => {
                    if let Ok(idx) = part.parse::<usize>() {
                        if idx < a.len() {
                            a[idx] = value;
                        } else if idx == a.len() {
                            a.push(value);
                        }
                    }
                }
                _ => {
                    let mut m = BTreeMap::new();
                    m.insert((*part).to_owned(), value);
                    *cur = UiValue::Map(m);
                }
            }
            return;
        }
        let next_is_index = parts.get(i + 1).is_some_and(|p| p.parse::<usize>().is_ok());
        let need_replace = !matches!(cur, UiValue::Map(_) | UiValue::Array(_));
        if need_replace {
            *cur = if next_is_index {
                UiValue::Array(Vec::new())
            } else {
                UiValue::Map(BTreeMap::new())
            };
        }
        match cur {
            UiValue::Map(m) => {
                if !m.contains_key(*part) {
                    m.insert(
                        (*part).to_owned(),
                        if next_is_index {
                            UiValue::Array(Vec::new())
                        } else {
                            UiValue::Map(BTreeMap::new())
                        },
                    );
                }
                cur = m.get_mut(*part).unwrap();
            }
            UiValue::Array(a) => {
                let Ok(idx) = part.parse::<usize>() else {
                    return;
                };
                while a.len() <= idx {
                    a.push(UiValue::Null);
                }
                if matches!(a[idx], UiValue::Null) {
                    a[idx] = if next_is_index {
                        UiValue::Array(Vec::new())
                    } else {
                        UiValue::Map(BTreeMap::new())
                    };
                }
                cur = &mut a[idx];
            }
            _ => return,
        }
    }
}

fn remove_path(root: &mut UiValue, path: &str) {
    if path.is_empty() {
        *root = UiValue::Null;
        return;
    }
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() == 1 {
        match root {
            UiValue::Map(m) => {
                m.remove(parts[0]);
            }
            UiValue::Array(a) => {
                if let Ok(idx) = parts[0].parse::<usize>() {
                    if idx < a.len() {
                        a.remove(idx);
                    }
                }
            }
            _ => {}
        }
        return;
    }
    let parent = parts[..parts.len() - 1].join(".");
    if let Some(parent) = get_path_mut(root, &parent) {
        let last = *parts.last().unwrap();
        match parent {
            UiValue::Map(m) => {
                m.remove(last);
            }
            UiValue::Array(a) => {
                if let Ok(idx) = last.parse::<usize>() {
                    if idx < a.len() {
                        a.remove(idx);
                    }
                }
            }
            _ => {}
        }
    }
}

fn get_path_mut<'a>(root: &'a mut UiValue, path: &str) -> Option<&'a mut UiValue> {
    if path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for part in path.split('.') {
        match cur {
            UiValue::Map(m) => cur = m.get_mut(part)?,
            UiValue::Array(a) => {
                let idx: usize = part.parse().ok()?;
                cur = a.get_mut(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

pub fn flatten_by_element_id(root: &WidgetDef) -> HashMap<String, WidgetDef> {
    let mut out = HashMap::new();
    walk_flat(root, "0", &mut out);
    out
}

fn walk_flat(node: &WidgetDef, path: &str, out: &mut HashMap<String, WidgetDef>) {
    let element_id = node.id.clone().unwrap_or_else(|| format!("#{path}"));
    out.insert(element_id, node.clone());
    for (i, child) in node.children.iter().enumerate() {
        walk_flat(child, &format!("{path}.{i}"), out);
    }
}
