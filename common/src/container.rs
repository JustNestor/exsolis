//! Generic authoritative container/item-stack primitives.
//!
//! This is engine plumbing: it stores opaque item ids in slots and exposes
//! deterministic operations. Game semantics (what an "inventory", "hotbar",
//! "equipment slot", or "crafting grid" means) belong in mods/schemas.

use serde::{Deserialize, Serialize};

/// Opaque item identifier. For block-backed items this is a `BlockId`.
pub type ItemId = u16;

/// A stack of one item type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemStack {
    pub item: ItemId,
    pub count: u8,
}

impl ItemStack {
    pub fn new(item: ItemId, count: u8) -> Self {
        Self { item, count }
    }
}

/// Generic fixed-size container.
///
/// `id` is an opaque caller-defined identifier (for example
/// `player:<id>:main` or a mod-defined container name). The engine does not
/// interpret it; it is carried for replication/routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    slots: Vec<Option<ItemStack>>,
    max_stack: u8,
}

impl Container {
    pub fn new(id: impl Into<String>, slot_count: usize, max_stack: u8) -> Self {
        Self {
            id: id.into(),
            slots: vec![None; slot_count],
            max_stack: max_stack.max(1),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    pub fn max_stack(&self) -> u8 {
        self.max_stack
    }

    pub fn slots(&self) -> &[Option<ItemStack>] {
        &self.slots
    }

    pub fn get(&self, index: usize) -> Option<ItemStack> {
        self.slots.get(index).copied().flatten()
    }

    /// Sets a slot directly. Counts above `max_stack` are clamped; count 0
    /// clears the slot. Returns false for out-of-range index.
    pub fn set(&mut self, index: usize, stack: Option<ItemStack>) -> bool {
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        *slot = sanitize_stack(stack, self.max_stack);
        true
    }

    /// Swaps two slots. Returns false if either index is out of range.
    pub fn swap(&mut self, a: usize, b: usize) -> bool {
        if a == b {
            return a < self.slots.len();
        }
        if a >= self.slots.len() || b >= self.slots.len() {
            return false;
        }
        self.slots.swap(a, b);
        true
    }

    /// Moves as much as possible from `from` to `to`.
    /// - empty source: no-op
    /// - empty target: moves whole stack
    /// - same item: merges up to max stack
    /// - different items: swaps whole stacks
    /// Returns false when out of range or no change was possible.
    pub fn move_stack(&mut self, from: usize, to: usize) -> bool {
        if from == to {
            return from < self.slots.len();
        }
        if from >= self.slots.len() || to >= self.slots.len() {
            return false;
        }
        let Some(src) = self.slots[from] else {
            return false;
        };
        match self.slots[to] {
            None => {
                self.slots[to] = Some(src);
                self.slots[from] = None;
                true
            }
            Some(dst) if dst.item == src.item => {
                let space = self.max_stack.saturating_sub(dst.count);
                if space == 0 {
                    return false;
                }
                let moved = space.min(src.count);
                self.slots[to] = Some(ItemStack::new(dst.item, dst.count + moved));
                let left = src.count - moved;
                self.slots[from] = (left > 0).then_some(ItemStack::new(src.item, left));
                true
            }
            Some(_) => self.swap(from, to),
        }
    }

    /// Splits a stack, moving `amount` (or half on `amount == None`) from
    /// `from` to `to`. Target must be empty or hold same item with space.
    /// Returns moved amount.
    pub fn split(&mut self, from: usize, to: usize, amount: Option<u8>) -> u8 {
        if from == to || from >= self.slots.len() || to >= self.slots.len() {
            return 0;
        }
        let Some(src) = self.slots[from] else {
            return 0;
        };
        let want = amount.unwrap_or_else(|| (src.count + 1) / 2).min(src.count);
        if want == 0 {
            return 0;
        }
        match self.slots[to] {
            None => {
                self.slots[to] = Some(ItemStack::new(src.item, want));
            }
            Some(dst) if dst.item == src.item => {
                let space = self.max_stack.saturating_sub(dst.count);
                let moved = want.min(space);
                if moved == 0 {
                    return 0;
                }
                self.slots[to] = Some(ItemStack::new(dst.item, dst.count + moved));
                let left = src.count - moved;
                self.slots[from] = (left > 0).then_some(ItemStack::new(src.item, left));
                return moved;
            }
            Some(_) => return 0,
        }
        let left = src.count - want;
        self.slots[from] = (left > 0).then_some(ItemStack::new(src.item, left));
        want
    }

    /// Merges as much as possible from `from` into `to` for same-item stacks.
    /// Returns moved amount. Different items / no space => 0.
    pub fn merge(&mut self, from: usize, to: usize) -> u8 {
        if from == to || from >= self.slots.len() || to >= self.slots.len() {
            return 0;
        }
        let (Some(src), Some(dst)) = (self.slots[from], self.slots[to]) else {
            return 0;
        };
        if src.item != dst.item {
            return 0;
        }
        let space = self.max_stack.saturating_sub(dst.count);
        let moved = space.min(src.count);
        if moved == 0 {
            return 0;
        }
        self.slots[to] = Some(ItemStack::new(dst.item, dst.count + moved));
        let left = src.count - moved;
        self.slots[from] = (left > 0).then_some(ItemStack::new(src.item, left));
        moved
    }

    /// Transfers as much as possible from `from` in this container to `to` in
    /// `dst`. Same-item merges up to dst max stack; empty target receives.
    /// Different items do not swap across containers. Returns moved amount.
    pub fn transfer_to(
        &mut self,
        from: usize,
        dst: &mut Container,
        to: usize,
        amount: Option<u8>,
    ) -> u8 {
        if from >= self.slots.len() || to >= dst.slots.len() {
            return 0;
        }
        let Some(src) = self.slots[from] else {
            return 0;
        };
        let want = amount.unwrap_or(src.count).min(src.count);
        if want == 0 {
            return 0;
        }
        let moved = match dst.slots[to] {
            None => {
                let moved = want.min(dst.max_stack);
                dst.slots[to] = Some(ItemStack::new(src.item, moved));
                moved
            }
            Some(target) if target.item == src.item => {
                let space = dst.max_stack.saturating_sub(target.count);
                let moved = want.min(space);
                if moved == 0 {
                    return 0;
                }
                dst.slots[to] = Some(ItemStack::new(target.item, target.count + moved));
                moved
            }
            Some(_) => return 0,
        };
        let left = src.count - moved;
        self.slots[from] = (left > 0).then_some(ItemStack::new(src.item, left));
        moved
    }

    /// Transfers within this container. Same-item merges up to max stack;
    /// empty target receives; different items do not swap. Returns moved.
    pub fn transfer_within(&mut self, from: usize, to: usize, amount: Option<u8>) -> u8 {
        if from == to || from >= self.slots.len() || to >= self.slots.len() {
            return 0;
        }
        let Some(src) = self.slots[from] else {
            return 0;
        };
        let want = amount.unwrap_or(src.count).min(src.count);
        if want == 0 {
            return 0;
        }
        let moved = match self.slots[to] {
            None => {
                let moved = want.min(self.max_stack);
                self.slots[to] = Some(ItemStack::new(src.item, moved));
                moved
            }
            Some(target) if target.item == src.item => {
                let space = self.max_stack.saturating_sub(target.count);
                let moved = want.min(space);
                if moved == 0 {
                    return 0;
                }
                self.slots[to] = Some(ItemStack::new(target.item, target.count + moved));
                moved
            }
            Some(_) => return 0,
        };
        let left = src.count - moved;
        self.slots[from] = (left > 0).then_some(ItemStack::new(src.item, left));
        moved
    }

    /// Adds items, filling existing same-item stacks before empty slots.
    /// Returns amount that did not fit.
    pub fn add_item(&mut self, item: ItemId, amount: u8) -> u8 {
        let mut remaining = amount;
        for slot in self.slots.iter_mut().flatten() {
            if remaining == 0 {
                break;
            }
            if slot.item == item && slot.count < self.max_stack {
                let space = self.max_stack - slot.count;
                let add = space.min(remaining);
                slot.count += add;
                remaining -= add;
            }
        }
        for slot in self.slots.iter_mut() {
            if remaining == 0 {
                break;
            }
            if slot.is_none() {
                let add = remaining.min(self.max_stack);
                *slot = Some(ItemStack::new(item, add));
                remaining -= add;
            }
        }
        remaining
    }

    /// Removes up to `amount` of `item` from a specific slot. Returns removed.
    pub fn remove_from_slot(&mut self, index: usize, item: ItemId, amount: u8) -> u8 {
        let Some(slot) = self.slots.get_mut(index) else {
            return 0;
        };
        let Some(stack) = slot.as_mut() else {
            return 0;
        };
        if stack.item != item || amount == 0 {
            return 0;
        }
        let removed = amount.min(stack.count);
        stack.count -= removed;
        if stack.count == 0 {
            *slot = None;
        }
        removed
    }

    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
    }
}

fn sanitize_stack(stack: Option<ItemStack>, max_stack: u8) -> Option<ItemStack> {
    let stack = stack?;
    if stack.count == 0 {
        return None;
    }
    Some(ItemStack::new(
        stack.item,
        stack.count.min(max_stack.max(1)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_get() {
        let mut c = Container::new("test", 4, 64);
        assert_eq!(c.add_item(7, 10), 0);
        assert_eq!(c.get(0), Some(ItemStack::new(7, 10)));
        assert_eq!(c.get(3), None);
    }

    #[test]
    fn set_clamps_and_clears() {
        let mut c = Container::new("test", 2, 64);
        assert!(c.set(0, Some(ItemStack::new(1, 99))));
        assert_eq!(c.get(0), Some(ItemStack::new(1, 64)));
        assert!(c.set(0, Some(ItemStack::new(1, 0))));
        assert_eq!(c.get(0), None);
        assert!(!c.set(9, None));
    }

    #[test]
    fn swap_and_move() {
        let mut c = Container::new("test", 3, 64);
        c.set(0, Some(ItemStack::new(1, 5)));
        c.set(1, Some(ItemStack::new(2, 7)));
        assert!(c.swap(0, 1));
        assert_eq!(c.get(0), Some(ItemStack::new(2, 7)));
        assert!(c.move_stack(0, 2));
        assert_eq!(c.get(0), None);
        assert_eq!(c.get(2), Some(ItemStack::new(2, 7)));
    }

    #[test]
    fn split_and_merge() {
        let mut c = Container::new("test", 3, 64);
        c.set(0, Some(ItemStack::new(1, 10)));
        assert_eq!(c.split(0, 1, None), 5);
        assert_eq!(c.get(0), Some(ItemStack::new(1, 5)));
        assert_eq!(c.get(1), Some(ItemStack::new(1, 5)));
        assert_eq!(c.merge(1, 0), 5);
        assert_eq!(c.get(0), Some(ItemStack::new(1, 10)));
        assert_eq!(c.get(1), None);
    }

    #[test]
    fn transfer_between_containers() {
        let mut a = Container::new("a", 2, 64);
        let mut b = Container::new("b", 2, 64);
        a.set(0, Some(ItemStack::new(9, 20)));
        assert_eq!(a.transfer_to(0, &mut b, 0, Some(5)), 5);
        assert_eq!(a.get(0), Some(ItemStack::new(9, 15)));
        assert_eq!(b.get(0), Some(ItemStack::new(9, 5)));
        // different items do not swap across containers
        b.set(0, Some(ItemStack::new(3, 1)));
        assert_eq!(a.transfer_to(0, &mut b, 0, Some(1)), 0);
        assert_eq!(a.get(0), Some(ItemStack::new(9, 15)));
    }

    #[test]
    fn transfer_within_same_container_moves_items() {
        let mut c = Container::new("main", 3, 64);
        c.set(0, Some(ItemStack::new(9, 20)));
        assert_eq!(c.transfer_within(0, 1, Some(5)), 5);
        assert_eq!(c.get(0), Some(ItemStack::new(9, 15)));
        assert_eq!(c.get(1), Some(ItemStack::new(9, 5)));
        // total preserved (regression: source must be decremented)
        assert_eq!(c.get(0).unwrap().count + c.get(1).unwrap().count, 20);
    }

    #[test]
    fn transfer_within_full_move_clears_source() {
        let mut c = Container::new("main", 2, 64);
        c.set(0, Some(ItemStack::new(2, 7)));
        assert_eq!(c.transfer_within(0, 1, None), 7);
        assert_eq!(c.get(0), None);
        assert_eq!(c.get(1), Some(ItemStack::new(2, 7)));
    }

    #[test]
    fn transfer_within_rejects_different_items() {
        let mut c = Container::new("main", 2, 64);
        c.set(0, Some(ItemStack::new(1, 5)));
        c.set(1, Some(ItemStack::new(2, 3)));
        assert_eq!(c.transfer_within(0, 1, Some(1)), 0);
        assert_eq!(c.get(0), Some(ItemStack::new(1, 5)));
        assert_eq!(c.get(1), Some(ItemStack::new(2, 3)));
    }

    #[test]
    fn add_respects_max_stack() {
        let mut c = Container::new("test", 1, 64);
        assert_eq!(c.add_item(1, 70), 6);
        assert_eq!(c.get(0), Some(ItemStack::new(1, 64)));
    }
}
