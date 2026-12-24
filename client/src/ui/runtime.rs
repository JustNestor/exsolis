use std::collections::{BTreeMap, HashMap};

use exsolis_common::{UiPatchOp, UiValue};

use super::parse::{WidgetDef, WidgetKind};

#[derive(Clone, Debug)]
pub struct ScreenRuntime {
    pub template: WidgetDef,
    pub state: UiValue,
    pub eval_root: Option<WidgetDef>,
    /// Root entity for mounted screen (set by spawn/mount).
    pub root_entity: Option<bevy_ecs::entity::Entity>,
    /// Map of structural path -> entity for targeted updates.
    pub entities: HashMap<String, bevy_ecs::entity::Entity>,
}

impl ScreenRuntime {
    pub fn new(template: WidgetDef, state: UiValue) -> Self {
        Self {
            template,
            state,
            eval_root: None,
            root_entity: None,
            entities: HashMap::new(),
        }
    }

    pub fn evaluate(&self) -> Result<WidgetDef, String> {
        let mut ctx = EvalCtx {
            root: &self.state,
            locals: Vec::new(),
        };
        let nodes = eval_node(&self.template, &mut ctx, "root")?;
        nodes
            .into_iter()
            .next()
            .ok_or_else(|| "template root evaluated to nothing".to_owned())
    }
}

struct EvalCtx<'a> {
    root: &'a UiValue,
    locals: Vec<(String, UiValue)>,
}

impl EvalCtx<'_> {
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

fn eval_node(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
) -> Result<Vec<WidgetDef>, String> {
    if let Some(spec) = &node.v_for {
        let (var, list_path) = parse_v_for(spec)?;
        let key_expr = node
            .key_expr
            .clone()
            .ok_or_else(|| format!("v-for at {path} requires key attribute"))?;
        let list = ctx.resolve(list_path);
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
            let mut concrete = eval_one(node, ctx, &child_path, true)?;
            concrete.key_expr = Some(key);
            ctx.locals.pop();
            out.push(concrete);
        }
        return Ok(out);
    }
    eval_one_no_for(node, ctx, path)
}

fn eval_one_no_for(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
) -> Result<Vec<WidgetDef>, String> {
    if let Some(cond) = &node.v_if {
        if !is_truthy(&ctx.resolve(cond)) {
            return Ok(Vec::new());
        }
    }
    Ok(vec![eval_one(node, ctx, path, false)?])
}

fn eval_one(
    node: &WidgetDef,
    ctx: &mut EvalCtx<'_>,
    path: &str,
    _from_for: bool,
) -> Result<WidgetDef, String> {
    let mut keys: Vec<_> = node.attrs.keys().cloned().collect();
    keys.sort();
    let mut out_attrs = super::parse::Attrs::new();
    for k in keys {
        if let Some(v) = node.attrs.get(&k) {
            out_attrs.insert(k, interpolate(v, ctx));
        }
    }
    let mut children = Vec::new();
    for (i, child) in node.children.iter().enumerate() {
        let child_path = format!("{path}/{i}");
        children.extend(eval_node(child, ctx, &child_path)?);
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
    })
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
        let rt = ScreenRuntime::new(
            parsed.root.clone(),
            obj(&[
                ("show", UiValue::Bool(true)),
                ("name", UiValue::from("World")),
            ]),
        );
        let eval = rt.evaluate().unwrap();
        assert_eq!(eval.children.len(), 1);
        assert_eq!(eval.children[0].text.as_deref(), Some("Hello World"));

        let rt2 = ScreenRuntime::new(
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
        let rt = ScreenRuntime::new(parsed.root.clone(), state);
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
        let rt2 = ScreenRuntime::new(parsed.root, state2);
        let eval2 = rt2.evaluate().unwrap();
        assert_eq!(eval2.children[0].runtime_key.as_deref(), Some("root/0[b]"));
        assert_eq!(eval2.children[0].children[0].text.as_deref(), Some("B2"));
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
        let rt = ScreenRuntime::new(parsed.root, state);
        let eval = rt.evaluate().unwrap();
        assert_eq!(eval.children.len(), 2);
        assert_eq!(eval.children[0].runtime_key.as_deref(), Some("root/0[a]"));
        assert_eq!(eval.children[1].runtime_key.as_deref(), Some("root/0[c]"));
        assert_eq!(eval.children[0].children[0].text.as_deref(), Some("A"));
        assert_eq!(eval.children[1].children[0].text.as_deref(), Some("C"));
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
