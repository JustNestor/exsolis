use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use exsolis_common::{UiPatchOp, UiValue};

use super::parse::{VirtualWindowMeta, WidgetDef, WidgetKind};

#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowCacheKey {
    total: usize,
    start: usize,
    end: usize,
    item_h_bits: u32,
    overscan: usize,
}

#[derive(Clone, Debug)]
struct VForCacheEntry {
    spec: String,
    key_expr: String,
    list: UiValue,
    window: Option<WindowCacheKey>,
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
    pub windowed_vfor_cache_hits: usize,
    pub windowed_vfor_cache_misses: usize,
}

#[derive(Clone, Debug)]
pub struct ScreenRuntime {
    pub template: WidgetDef,
    pub state: UiValue,
    pub version: u64,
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
    /// Static dependency index (template eval path -> external state refs).
    dep_index: HashMap<String, TemplateDepNode>,
    dep_index_ready: bool,
    /// Stats from the last evaluation (full or partial).
    pub last_eval_stats: EvalStats,
    pub last_eval_full: bool,
    pub last_eval_dirty_count: usize,
    pub last_dirty_template_paths: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PatchEvalPlan {
    pub dirty_template_paths: Vec<String>,
    /// Human-readable reason for logs/tests.
    pub reason: &'static str,
}

impl ScreenRuntime {
    pub fn new(template: WidgetDef, state: UiValue) -> Self {
        Self {
            template,
            state,
            version: 0,
            eval_root: None,
            root_entity: None,
            entities: HashMap::default(),
            vfor_cache: HashMap::default(),
            virtual_window_hints: HashMap::default(),
            dep_index: HashMap::default(),
            dep_index_ready: false,
            last_eval_stats: EvalStats::default(),
            last_eval_full: true,
            last_eval_dirty_count: 0,
            last_dirty_template_paths: Vec::new(),
        }
    }

    pub fn set_virtual_window_hint(&mut self, container_key: String, hint: VirtualWindowHint) {
        self.virtual_window_hints.insert(container_key, hint);
    }

    fn ensure_dep_index(&mut self) {
        if self.dep_index_ready {
            return;
        }
        self.dep_index.clear();
        build_dep_index(&self.template, "root", None, &mut self.dep_index);
        self.dep_index_ready = true;
    }

    /// Plans a patch-driven evaluation. Returns None when full evaluation is required.
    pub fn plan_patch_eval(&mut self, patches: &[UiPatchOp]) -> Option<PatchEvalPlan> {
        self.ensure_dep_index();
        if patches.is_empty() {
            return Some(PatchEvalPlan {
                dirty_template_paths: Vec::new(),
                reason: "noop",
            });
        }
        let mut changed_paths: Vec<String> = Vec::new();
        for p in patches {
            match p {
                UiPatchOp::Set { path, .. } | UiPatchOp::Remove { path } => {
                    if path.trim().is_empty() {
                        return None; // ambiguous root mutation
                    }
                    changed_paths.push(path.clone());
                }
                UiPatchOp::Replace { .. } => return None,
                _ => return None, // unknown/forward-compat => safe full fallback
            }
        }

        let mut dirty: Vec<String> = Vec::new();
        for (tpl_path, info) in &self.dep_index {
            if info.unknown {
                // Unknown dep: only force full if it is not under a v-for scope we can
                // still reason about by ancestor. Keep conservative.
                // We can treat it as dirty; ancestor lifting may select a safe root.
                if template_path_is_relevant_for_dirty(tpl_path) {
                    dirty.push(tpl_path.clone());
                }
                continue;
            }
            let mut hit = false;
            for dep in &info.own_refs {
                for changed in &changed_paths {
                    if dep_overlaps_patch(dep, changed) {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    break;
                }
            }
            if hit {
                dirty.push(tpl_path.clone());
            }
        }

        if dirty.is_empty() {
            return Some(PatchEvalPlan {
                dirty_template_paths: Vec::new(),
                reason: "deps_clean",
            });
        }

        // Lift dirty nodes to re-evaluable roots:
        // - cannot re-eval inside a v-for scope (needs loop locals)
        // - lift to nearest ancestor that is not in v-for scope
        // - collapse to highest ancestors
        let mut roots: Vec<String> = Vec::new();
        for p in dirty {
            let Some(root) = lift_to_safe_eval_root(&self.dep_index, &p) else {
                return None;
            };
            if !roots.iter().any(|r| r == &root) {
                roots.push(root);
            }
        }
        // collapse descendants when ancestor is present
        roots.sort();
        let mut collapsed: Vec<String> = Vec::new();
        for r in roots {
            if collapsed.iter().any(|a| path_is_ancestor_template(a, &r)) {
                continue;
            }
            collapsed.push(r);
        }
        // Never partial-eval the whole root; that's just full eval with extra steps.
        if collapsed.iter().any(|r| r == "root") {
            return None;
        }
        Some(PatchEvalPlan {
            dirty_template_paths: collapsed,
            reason: "dirty_subtree",
        })
    }

    fn template_node_by_path(&self, path: &str) -> Option<&WidgetDef> {
        fn walk<'a>(node: &'a WidgetDef, cur: &str, target: &str) -> Option<&'a WidgetDef> {
            if cur == target {
                return Some(node);
            }
            if !target.starts_with(cur) {
                return None;
            }
            for (i, child) in node.children.iter().enumerate() {
                let child_path = format!("{cur}/{i}");
                if target == child_path || target.starts_with(&(child_path.clone() + "/")) {
                    return walk(child, &child_path, target);
                }
            }
            None
        }
        walk(&self.template, "root", path)
    }

    fn eval_template_node(
        &mut self,
        template_path: &str,
        next_cache: &mut HashMap<String, VForCacheEntry>,
        stats: &mut EvalStats,
    ) -> Result<Vec<WidgetDef>, String> {
        let node = self
            .template_node_by_path(template_path)
            .ok_or_else(|| format!("missing template node at {template_path}"))?
            .clone();
        let mut ctx = EvalCtx {
            root: &self.state,
            locals: Vec::new(),
        };
        eval_node(
            &node,
            &mut ctx,
            template_path,
            &self.vfor_cache,
            next_cache,
            &self.virtual_window_hints,
            stats,
        )
    }

    pub fn evaluate_patch(
        &mut self,
        patches: &[UiPatchOp],
    ) -> Result<(WidgetDef, &'static str, bool), String> {
        let plan = self.plan_patch_eval(patches);
        let Some(plan) = plan else {
            let root = self.evaluate()?;
            return Ok((root, "full_fallback", true));
        };
        if plan.dirty_template_paths.is_empty() {
            // State already patched by caller; eval tree unchanged.
            let root = self
                .eval_root
                .clone()
                .ok_or_else(|| "patch no-op without eval root".to_owned())?;
            self.last_eval_full = false;
            self.last_eval_dirty_count = 0;
            self.last_dirty_template_paths.clear();
            tracing::debug!(
                target: "ui.perf",
                elapsed_ms = 0.0f64,
                nodes = count_widget_nodes(&root),
                vfor_cache_entries = self.vfor_cache.len(),
                windowed_vfor_nodes_materialized = self.last_eval_stats.windowed_vfor_nodes_materialized,
                windowed_vfor_total_items = self.last_eval_stats.windowed_vfor_total_items,
                windowed_vfor_cache_hits = self.last_eval_stats.windowed_vfor_cache_hits,
                windowed_vfor_cache_misses = self.last_eval_stats.windowed_vfor_cache_misses,
                full_eval = false,
                dirty_paths = 0usize,
                reason = plan.reason,
                at_ms = exsolis_common::epoch_ms(),
                "ui evaluate skipped (patch deps clean)"
            );
            return Ok((root, plan.reason, false));
        }

        let Some(old_root) = self.eval_root.clone() else {
            let root = self.evaluate()?;
            return Ok((root, "full_no_prev", true));
        };

        let _span = tracing::debug_span!("ui.evaluate_patch").entered();
        let started = Instant::now();
        // Preserve untouched cache entries; dirty paths overwrite.
        let mut next_cache = self.vfor_cache.clone();
        for dirty in &plan.dirty_template_paths {
            // Drop stale cache entries under dirty subtree so removed v-for paths don't linger.
            let prefix = format!("{dirty}/");
            next_cache.retain(|k, _| k != dirty && !k.starts_with(&prefix));
        }
        let mut stats = EvalStats::default();
        // Keep previous window stats as baseline? No, set fresh for this eval.
        let mut new_root = old_root;
        for dirty in &plan.dirty_template_paths {
            let replacement = self.eval_template_node(dirty, &mut next_cache, &mut stats)?;
            if !splice_eval_subtree(&mut new_root, dirty, replacement) {
                // Structural mismatch => safe full fallback.
                let root = self.evaluate()?;
                return Ok((root, "full_splice_fallback", true));
            }
        }
        self.vfor_cache = next_cache;
        self.last_eval_stats = stats;
        self.last_eval_full = false;
        self.last_eval_dirty_count = plan.dirty_template_paths.len();
        self.last_dirty_template_paths = plan.dirty_template_paths.clone();
        self.eval_root = Some(new_root.clone());
        tracing::debug!(
            target: "ui.perf",
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            nodes = count_widget_nodes(&new_root),
            vfor_cache_entries = self.vfor_cache.len(),
            windowed_vfor_nodes_materialized = stats.windowed_vfor_nodes_materialized,
            windowed_vfor_total_items = stats.windowed_vfor_total_items,
            windowed_vfor_cache_hits = stats.windowed_vfor_cache_hits,
            windowed_vfor_cache_misses = stats.windowed_vfor_cache_misses,
            full_eval = false,
            dirty_paths = plan.dirty_template_paths.len(),
            reason = plan.reason,
            at_ms = exsolis_common::epoch_ms(),
            "ui evaluate (partial patch)"
        );
        Ok((new_root, plan.reason, false))
    }

    pub fn evaluate(&mut self) -> Result<WidgetDef, String> {
        let _span = tracing::debug_span!("ui.evaluate").entered();
        let started = Instant::now();
        let mut ctx = EvalCtx {
            root: &self.state,
            locals: Vec::new(),
        };
        let mut next_cache = HashMap::default();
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
        self.last_eval_stats = stats;
        self.last_eval_full = true;
        self.last_eval_dirty_count = 0;
        self.last_dirty_template_paths.clear();
        self.eval_root = Some(root.clone());
        tracing::debug!(
            target: "ui.perf",
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            nodes = count_widget_nodes(&root),
            vfor_cache_entries = self.vfor_cache.len(),
            windowed_vfor_nodes_materialized = stats.windowed_vfor_nodes_materialized,
            windowed_vfor_total_items = stats.windowed_vfor_total_items,
            windowed_vfor_cache_hits = stats.windowed_vfor_cache_hits,
            windowed_vfor_cache_misses = stats.windowed_vfor_cache_misses,
            full_eval = true,
            dirty_paths = 0usize,
            reason = "full",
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
                if prev.window.is_none()
                    && prev.spec == *spec
                    && prev.key_expr == key_expr
                    && prev.list == list
                {
                    let nodes = prev.nodes.clone();
                    next_cache.insert(
                        path.to_owned(),
                        VForCacheEntry {
                            spec: spec.clone(),
                            key_expr,
                            list,
                            window: None,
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
                window: None,
                nodes: out.clone(),
            },
        );
        return Ok(out);
    }
    eval_one_no_for(node, ctx, path, vfor_cache, next_cache, window_hints, stats)
}

fn window_cache_key(
    total: usize,
    start: usize,
    end: usize,
    item_h: f32,
    overscan: usize,
) -> WindowCacheKey {
    WindowCacheKey {
        total,
        start,
        end,
        item_h_bits: item_h.to_bits(),
        overscan,
    }
}

fn eval_windowed_vfor(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
    container: &WidgetDef,
    container_path: &str,
    item_h: f32,
    overscan: usize,
    vfor_cache: &HashMap<String, VForCacheEntry>,
    next_cache: &mut HashMap<String, VForCacheEntry>,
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

    let wkey = window_cache_key(total, start, end, item_h, overscan);
    // Window-aware cache: safe to reuse when the window/list/template identity is
    // unchanged and the v-for body has no external (non-loop-local) refs.
    // This keeps correctness conservative while avoiding full window rebuilds on
    // unrelated UiPatch updates (e.g. hotbar selected/held_item changes).
    if !template_has_external_refs(node, var) {
        if let Some(prev) = vfor_cache.get(path) {
            if prev.spec == *spec
                && prev.key_expr == key_expr
                && prev.window.as_ref() == Some(&wkey)
                && prev.list.as_array() == Some(items)
            {
                let nodes = prev.nodes.clone();
                next_cache.insert(
                    path.to_owned(),
                    VForCacheEntry {
                        spec: spec.clone(),
                        key_expr,
                        list: prev.list.clone(),
                        window: Some(wkey),
                        nodes: nodes.clone(),
                    },
                );
                stats.windowed_vfor_cache_hits += 1;
                stats.windowed_vfor_nodes_materialized += nodes.len();
                stats.windowed_vfor_total_items += total;
                return Ok((
                    nodes,
                    VirtualWindowMeta {
                        total_count: total,
                        window_start: start,
                        window_end: end,
                    },
                ));
            }
        }
    }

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
            vfor_cache,
            next_cache,
            window_hints,
            stats,
        )?;
        concrete.key_expr = Some(key);
        out.push(concrete);
    }

    stats.windowed_vfor_cache_misses += 1;
    stats.windowed_vfor_nodes_materialized += out.len();
    stats.windowed_vfor_total_items += total;
    // Cache only when body has no external refs (same guard as non-windowed v-for).
    if !template_has_external_refs(node, var) {
        // Store the full list value for identity/change guard (consistent with
        // non-windowed v-for cache). The window key prevents stale-window reuse.
        let list_value = ctx.resolve(list_path);
        next_cache.insert(
            path.to_owned(),
            VForCacheEntry {
                spec: spec.clone(),
                key_expr,
                list: list_value,
                window: Some(wkey),
                nodes: out.clone(),
            },
        );
    }

    Ok((
        out,
        VirtualWindowMeta {
            total_count: total,
            window_start: start,
            window_end: end,
        },
    ))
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
    let mut out_attrs = super::parse::Attrs::default();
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
                    vfor_cache,
                    next_cache,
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

fn collect_expr_ref(expr: &str, locals: &[&str], out: &mut Vec<String>) {
    let expr = expr.trim();
    if expr.is_empty() {
        return;
    }
    let first = expr.split('.').next().unwrap_or("");
    if !locals.iter().any(|l| *l == first) {
        out.push(expr.to_owned());
    }
}

fn collect_template_string_refs(s: &str, locals: &[&str], out: &mut Vec<String>) {
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // malformed template: treat as wildcard dependency
            out.push("*".to_owned());
            return;
        };
        let expr = after[..end].trim();
        collect_expr_ref(expr, locals, out);
        rest = &after[end + 2..];
    }
}

fn collect_node_own_refs(node: &WidgetDef, loop_var: Option<&str>, out: &mut Vec<String>) {
    let mut locals: Vec<&str> = Vec::new();
    if let Some(v) = loop_var {
        locals.push(v);
    }
    if let Some(cond) = &node.v_if {
        collect_expr_ref(cond, &locals, out);
    }
    if let Some(spec) = &node.v_for {
        if let Ok((_var, list_path)) = parse_v_for(spec) {
            collect_expr_ref(list_path, &locals, out);
        } else {
            out.push("*".to_owned());
        }
    }
    if let Some(key_expr) = &node.key_expr {
        collect_expr_ref(key_expr, &locals, out);
    }
    for v in node.attrs.values() {
        collect_template_string_refs(v, &locals, out);
    }
    for v in [&node.id, &node.data, &node.src, &node.alt, &node.text]
        .into_iter()
        .flatten()
    {
        collect_template_string_refs(v, &locals, out);
    }
}

#[derive(Clone, Debug, Default)]
struct TemplateDepNode {
    /// External state refs used by this template node itself (not children).
    own_refs: Vec<String>,
    /// Whether this node's own eval can depend on unknown/external factors.
    /// (Malformed expressions etc.)
    unknown: bool,
    /// True if this template node is a v-for (expands to multiple nodes).
    is_vfor: bool,
    /// True if this node is inside a v-for scope (has loop var in scope).
    in_vfor_scope: bool,
}

fn template_path_is_relevant_for_dirty(_tpl_path: &str) -> bool {
    true
}

fn path_is_ancestor_template(a: &str, b: &str) -> bool {
    if a == b {
        return false;
    }
    b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

fn lift_to_safe_eval_root(
    dep_index: &HashMap<String, TemplateDepNode>,
    path: &str,
) -> Option<String> {
    let mut cur = path.to_owned();
    loop {
        let info = dep_index.get(&cur)?;
        if !info.in_vfor_scope {
            return Some(cur);
        }
        // inside v-for scope: lift to parent
        let (parent, _) = cur.rsplit_once('/')?;
        cur = parent.to_owned();
    }
}

fn build_dep_index(
    node: &WidgetDef,
    path: &str,
    loop_var: Option<&str>,
    out: &mut HashMap<String, TemplateDepNode>,
) {
    let mut own_refs = Vec::new();
    collect_node_own_refs(node, loop_var, &mut own_refs);
    let unknown = own_refs.iter().any(|r| r == "*");
    out.insert(
        path.to_owned(),
        TemplateDepNode {
            own_refs,
            unknown,
            is_vfor: node.v_for.is_some(),
            in_vfor_scope: loop_var.is_some(),
        },
    );

    if let Some(spec) = &node.v_for {
        // Children of a v-for body are evaluated under loop scope.
        if let Ok((var, _)) = parse_v_for(spec) {
            for (i, child) in node.children.iter().enumerate() {
                let child_path = format!("{path}/{i}");
                build_dep_index(child, &child_path, Some(var), out);
            }
        } else {
            // malformed: mark children unknown by walking with wildcard marker
            for (i, child) in node.children.iter().enumerate() {
                let child_path = format!("{path}/{i}");
                build_dep_index(child, &child_path, loop_var, out);
                if let Some(e) = out.get_mut(&child_path) {
                    e.unknown = true;
                    e.own_refs.push("*".to_owned());
                }
            }
        }
        return;
    }

    for (i, child) in node.children.iter().enumerate() {
        let child_path = format!("{path}/{i}");
        // Nested v-for introduces its own scope; if current node is already in scope
        // keep that scope for non-vfor children, but vfor child will handle itself.
        if child.v_for.is_some() {
            build_dep_index(child, &child_path, loop_var, out);
        } else {
            build_dep_index(child, &child_path, loop_var, out);
        }
    }
}

fn path_overlaps(a: &str, b: &str) -> bool {
    // True if same path or one is ancestor/prefix of the other.
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if !long.starts_with(short) {
        return false;
    }
    matches!(long.as_bytes().get(short.len()), Some(b'.') | Some(b'['))
}

fn dep_overlaps_patch(dep: &str, patch_path: &str) -> bool {
    let dep = dep.trim();
    let patch_path = patch_path.trim();
    if dep.is_empty() || patch_path.is_empty() {
        return true;
    }
    if dep == "*" {
        return true;
    }
    path_overlaps(dep, patch_path)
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

fn runtime_key_belongs_to_template_path(runtime_key: &str, template_path: &str) -> bool {
    if runtime_key == template_path {
        return true;
    }
    runtime_key
        .strip_prefix(template_path)
        .is_some_and(|rest| rest.starts_with('['))
}

fn splice_eval_subtree(
    root: &mut WidgetDef,
    template_path: &str,
    replacement: Vec<WidgetDef>,
) -> bool {
    let Some((parent_path, child_idx_str)) = template_path.rsplit_once('/') else {
        // root replacement
        if template_path == "root" {
            if let Some(n) = replacement.into_iter().next() {
                *root = n;
                return true;
            }
        }
        return false;
    };
    let Ok(_child_idx) = child_idx_str.parse::<usize>() else {
        return false;
    };

    fn find_mut<'a>(node: &'a mut WidgetDef, target: &str) -> Option<&'a mut WidgetDef> {
        if node.runtime_key.as_deref() == Some(target) {
            return Some(node);
        }
        for child in &mut node.children {
            if let Some(found) = find_mut(child, target) {
                return Some(found);
            }
        }
        None
    }

    let Some(parent) = find_mut(root, parent_path) else {
        return false;
    };

    // Find contiguous range in parent's evaluated children belonging to this template path.
    let mut start: Option<usize> = None;
    let mut end: usize = 0;
    for (i, child) in parent.children.iter().enumerate() {
        let Some(rk) = child.runtime_key.as_deref() else {
            continue;
        };
        if runtime_key_belongs_to_template_path(rk, template_path) {
            if start.is_none() {
                start = Some(i);
            }
            end = i + 1;
        } else if start.is_some() {
            // contiguous range ended
            break;
        }
    }

    match start {
        Some(s) => {
            parent.children.splice(s..end, replacement);
            true
        }
        None => {
            // No existing evaluated nodes (e.g. previous v-if false / empty v-for).
            if replacement.is_empty() {
                return true;
            }
            // Try to insert at the position implied by template sibling order.
            let target_child = template_path
                .rsplit_once('/')
                .and_then(|(_, tail)| tail.split('[').next())
                .and_then(|n| n.parse::<usize>().ok());
            let Some(target_child) = target_child else {
                return false;
            };
            let mut insert_at = parent.children.len();
            for (i, child) in parent.children.iter().enumerate() {
                let Some(rk) = child.runtime_key.as_deref() else {
                    continue;
                };
                let Some((pfx, suffix)) = rk.rsplit_once('/') else {
                    continue;
                };
                if pfx != parent_path {
                    continue;
                }
                let sib = suffix
                    .split('[')
                    .next()
                    .and_then(|n| n.parse::<usize>().ok());
                let Some(sib) = sib else {
                    continue;
                };
                if sib > target_child {
                    insert_at = i;
                    break;
                }
            }
            parent.children.splice(insert_at..insert_at, replacement);
            true
        }
    }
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
            .map(|i| {
                obj(&[
                    ("id", UiValue::from(format!("id{i}"))),
                    ("name", UiValue::from(format!("N{i}"))),
                ])
            })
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
            .map(|i| {
                obj(&[
                    ("id", UiValue::from(format!("id{i}"))),
                    ("name", UiValue::from(format!("N{i}"))),
                ])
            })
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
        assert_eq!(
            eval.children[7].runtime_key.as_deref(),
            Some("root/0[id11]")
        );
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
            .map(|i| {
                obj(&[
                    ("id", UiValue::from(format!("id{i}"))),
                    ("name", UiValue::from(format!("N{i}"))),
                ])
            })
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

    #[test]
    fn windowed_vfor_cache_hit_on_unrelated_patch() {
        // Virtualized list depends on items only; selected is unrelated.
        let xml = r#"<div><label>{{selected}}</label><div virtual="true" item-height="20" overscan="1" overflow="scroll-y" height="40"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items = UiValue::Array(
            (0..20)
                .map(|i| {
                    obj(&[
                        ("id", UiValue::from(format!("id{i}"))),
                        ("name", UiValue::from(format!("N{i}"))),
                    ])
                })
                .collect(),
        );
        let mut rt = ScreenRuntime::new(
            parsed.root,
            obj(&[
                ("selected", UiValue::from("none")),
                ("items", items.clone()),
            ]),
        );
        let eval1 = rt.evaluate().unwrap();
        assert_eq!(rt.last_eval_full, true);
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_misses, 1);
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_hits, 0);
        let meta1 = eval1.children[1]
            .virtual_window
            .clone()
            .expect("virtual window meta");
        assert!(meta1.total_count == 20);

        // Unrelated patch: selected changes, items unchanged.
        let patches = vec![UiPatchOp::Set {
            path: "selected".into(),
            value: UiValue::from("id1"),
        }];
        for p in &patches {
            apply_patch(&mut rt.state, p);
        }
        let (eval2, reason, full_eval) = rt.evaluate_patch(&patches).unwrap();
        assert_eq!(reason, "dirty_subtree");
        assert_eq!(full_eval, false);
        // The windowed v-for subtree was not in the dirty set, so it was not
        // re-evaluated at all (no rebuild, no miss). Cache entry was preserved.
        assert_eq!(
            rt.last_eval_stats.windowed_vfor_cache_misses, 0,
            "windowed v-for should not be rebuilt"
        );
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_hits, 0);
        assert_eq!(
            rt.last_eval_stats.windowed_vfor_nodes_materialized, 0,
            "no window nodes materialized on unrelated patch"
        );
        // Selected label updated.
        assert_eq!(eval2.children[0].text.as_deref(), Some("id1"));
        // Window unchanged.
        let meta2 = eval2.children[1]
            .virtual_window
            .clone()
            .expect("virtual window meta");
        assert_eq!(meta1.window_start, meta2.window_start);
        assert_eq!(meta1.window_end, meta2.window_end);
        assert_eq!(meta1.total_count, meta2.total_count);
        // V-for item nodes unchanged.
        assert_eq!(
            eval1.children[1].children.len(),
            eval2.children[1].children.len()
        );
        assert_eq!(
            eval1.children[1].children[0].runtime_key,
            eval2.children[1].children[0].runtime_key
        );
    }

    #[test]
    fn patch_plan_skips_unrelated_windowed_vfor_dep() {
        let xml = r#"<div><label>{{selected}}</label><div virtual="true" item-height="20" overscan="1" overflow="scroll-y" height="40"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items = UiValue::Array(vec![obj(&[
            ("id", UiValue::from("id0")),
            ("name", UiValue::from("N0")),
        ])]);
        let mut rt = ScreenRuntime::new(
            parsed.root,
            obj(&[("selected", UiValue::from("none")), ("items", items)]),
        );
        let plan = rt
            .plan_patch_eval(&[UiPatchOp::Set {
                path: "selected".into(),
                value: UiValue::from("x"),
            }])
            .expect("plan");
        assert_eq!(plan.reason, "dirty_subtree");
        // Should not include the virtual container / v-for subtree (root/1 or root/1/0).
        assert!(
            plan.dirty_template_paths
                .iter()
                .all(|p| p != "root/1" && p != "root/1/0"),
            "dirty paths should not include windowed v-for: {:?}",
            plan.dirty_template_paths
        );
        // Should include the selected label path.
        assert!(
            plan.dirty_template_paths.iter().any(|p| p == "root/0"),
            "dirty paths should include selected label: {:?}",
            plan.dirty_template_paths
        );
    }

    #[test]
    fn patch_plan_marks_windowed_vfor_when_list_changes() {
        let xml = r#"<div><label>{{selected}}</label><div virtual="true" item-height="20" overscan="1" overflow="scroll-y" height="40"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items = UiValue::Array(vec![obj(&[
            ("id", UiValue::from("id0")),
            ("name", UiValue::from("N0")),
        ])]);
        let mut rt = ScreenRuntime::new(
            parsed.root,
            obj(&[("selected", UiValue::from("none")), ("items", items)]),
        );
        let plan = rt
            .plan_patch_eval(&[UiPatchOp::Set {
                path: "items".into(),
                value: UiValue::Array(vec![]),
            }])
            .expect("plan");
        assert_eq!(plan.reason, "dirty_subtree");
        assert!(
            plan.dirty_template_paths
                .iter()
                .any(|p| p == "root/1/0" || p == "root/1"),
            "dirty paths should include v-for/list container: {:?}",
            plan.dirty_template_paths
        );
    }

    #[test]
    fn patch_plan_replace_falls_back_to_full() {
        let xml = r#"<div><label>{{selected}}</label></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let mut rt = ScreenRuntime::new(parsed.root, obj(&[("selected", UiValue::from("none"))]));
        assert!(
            rt.plan_patch_eval(&[UiPatchOp::Replace {
                state: UiValue::Null
            }])
            .is_none()
        );
    }

    #[test]
    fn windowed_vfor_cache_hits_on_full_eval_when_window_unchanged() {
        let xml = r#"<div virtual="true" item-height="20" overscan="1" overflow="scroll-y" height="40"><div v-for="it in items" key="it.id"><label>{{it.name}}</label></div></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let items = UiValue::Array(
            (0..20)
                .map(|i| {
                    obj(&[
                        ("id", UiValue::from(format!("id{i}"))),
                        ("name", UiValue::from(format!("N{i}"))),
                    ])
                })
                .collect(),
        );
        let mut rt = ScreenRuntime::new(parsed.root, obj(&[("items", items.clone())]));
        let _ = rt.evaluate().unwrap();
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_misses, 1);
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_hits, 0);
        // Same state/hints => windowed cache hit on full eval.
        let _ = rt.evaluate().unwrap();
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_misses, 0);
        assert_eq!(rt.last_eval_stats.windowed_vfor_cache_hits, 1);
    }

    #[test]
    fn patch_vif_false_to_true_falls_back_safely() {
        // Node absent in old eval (v-if false). Dirty splice cannot place it safely,
        // so partial eval must fall back to full eval and produce correct tree.
        let xml = r#"<div><label v-if="show">Hello</label><label>{{other}}</label></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let mut rt = ScreenRuntime::new(
            parsed.root,
            obj(&[
                ("show", UiValue::Bool(false)),
                ("other", UiValue::from("x")),
            ]),
        );
        let eval1 = rt.evaluate().unwrap();
        assert_eq!(eval1.children.len(), 1);
        assert_eq!(eval1.children[0].text.as_deref(), Some("x"));

        let patches = vec![UiPatchOp::Set {
            path: "show".into(),
            value: UiValue::Bool(true),
        }];
        for p in &patches {
            apply_patch(&mut rt.state, p);
        }
        let (eval2, reason, full_eval) = rt.evaluate_patch(&patches).unwrap();
        assert_eq!(
            full_eval, true,
            "missing-range insertion must fall back to full eval"
        );
        assert!(
            reason == "full_splice_fallback"
                || reason == "full_fallback"
                || reason == "full_no_prev"
        );
        assert_eq!(eval2.children.len(), 2);
        assert_eq!(eval2.children[0].text.as_deref(), Some("Hello"));
        assert_eq!(eval2.children[1].text.as_deref(), Some("x"));
    }

    #[test]
    fn patch_vif_true_to_false_removes_node_via_partial_splice() {
        // Existing node becomes hidden: splice removes range safely.
        let xml = r#"<div><label v-if="show">Hello</label><label>{{other}}</label></div>"#;
        let parsed = parse_ui(xml).unwrap();
        let mut rt = ScreenRuntime::new(
            parsed.root,
            obj(&[("show", UiValue::Bool(true)), ("other", UiValue::from("x"))]),
        );
        let eval1 = rt.evaluate().unwrap();
        assert_eq!(eval1.children.len(), 2);

        let patches = vec![UiPatchOp::Set {
            path: "show".into(),
            value: UiValue::Bool(false),
        }];
        for p in &patches {
            apply_patch(&mut rt.state, p);
        }
        let (eval2, reason, full_eval) = rt.evaluate_patch(&patches).unwrap();
        assert_eq!(full_eval, false);
        assert_eq!(reason, "dirty_subtree");
        assert_eq!(eval2.children.len(), 1);
        assert_eq!(eval2.children[0].text.as_deref(), Some("x"));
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
    let mut out = HashMap::default();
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
