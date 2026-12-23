//! Keeps the selected row of a list or table on screen.
//!
//! A widget says which row matters ([`super::super::native_diff::record_keep_in_view`]);
//! only the terminal knows how much of the list fits, so the scroll offset is
//! worked out here, from the layout it reports.

use std::collections::HashMap;

use ultty_protocol::{AppMessage, ComputedRegionLayout, OverflowAxis, RegionId};

use super::super::native_diff::RetainedTree;

type Layouts = HashMap<RegionId, ComputedRegionLayout>;
type Offsets = HashMap<RegionId, f32>;

/// The scroll offset of every region holding a row to keep in view: its
/// offset in `current`, moved as little as puts the row on screen. A region
/// that is not laid out yet keeps the offset it has.
pub(super) fn offsets(tree: &RetainedTree, layouts: &Layouts, current: &Offsets) -> Offsets {
    let mut offsets = Offsets::new();
    for (&row, region) in &tree.regions {
        if !region.keep_in_view {
            continue;
        }
        let Some(container) = scroll_container(tree, row) else {
            continue;
        };
        let from = current.get(&container).copied().unwrap_or(0.0);
        let offset = offset_showing(tree, layouts, container, row, from).unwrap_or(from);
        if offset > 0.0 {
            offsets.insert(container, offset);
        }
    }
    offsets
}

/// The messages that take the terminal from offsets `current` to `next`. A
/// region no longer kept goes back to the top, unless its view now sets its
/// scroll.
pub(super) fn scrolls(tree: &RetainedTree, current: &Offsets, next: &Offsets) -> Vec<AppMessage> {
    let mut changed: Vec<(RegionId, f32)> = next
        .iter()
        .filter(|(id, offset)| current.get(id) != Some(offset))
        .map(|(id, offset)| (*id, *offset))
        .chain(
            current
                .keys()
                .filter(|id| !next.contains_key(id))
                .filter(|id| tree.regions.get(id).is_some_and(|r| r.scroll.is_none()))
                .map(|id| (*id, 0.0)),
        )
        .collect();
    changed.sort_by_key(|(id, _)| id.0);
    changed
        .into_iter()
        .map(|(id, y)| AppMessage::Scroll {
            id,
            x: 0.0,
            y,
            animate: false,
        })
        .collect()
}

/// How far the ancestors of `id` have scrolled it, left and up.
pub(super) fn scrolled_by_ancestors(
    tree: &RetainedTree,
    kept: &Offsets,
    id: RegionId,
) -> (f32, f32) {
    let mut total = (0.0, 0.0);
    let mut ancestor = tree.regions.get(&id).map(|region| region.parent);
    while let Some((id, region)) = ancestor.and_then(|id| Some((id, tree.regions.get(&id)?))) {
        let (x, y) = match region.scroll {
            Some((x, y, _)) => (x, y),
            None => (0.0, kept.get(&id).copied().unwrap_or(0.0)),
        };
        if region.constraints.overflow.x == OverflowAxis::Scroll {
            total.0 += x;
        }
        if region.constraints.overflow.y == OverflowAxis::Scroll {
            total.1 += y;
        }
        ancestor = Some(region.parent);
    }
    total
}

/// The nearest ancestor of `row` that scrolls vertically, unless its view
/// sets the scroll itself.
fn scroll_container(tree: &RetainedTree, row: RegionId) -> Option<RegionId> {
    let mut id = tree.regions.get(&row)?.parent;
    loop {
        let region = tree.regions.get(&id)?;
        if region.constraints.overflow.y == OverflowAxis::Scroll {
            return region.scroll.is_none().then_some(id);
        }
        id = region.parent;
    }
}

/// The offset nearest `from` that shows all of `row` in `container` without
/// scrolling past the last of its children. A row taller than the container
/// shows its top.
fn offset_showing(
    tree: &RetainedTree,
    layouts: &Layouts,
    container: RegionId,
    row: RegionId,
    from: f32,
) -> Option<f32> {
    let view = layouts.get(&container)?;
    let row = layouts.get(&row)?;
    if view.content_height <= 0.0 {
        return None;
    }
    let top = row.y - view.content_y;
    let bottom = top + row.height;
    let end = tree
        .children_of(container)
        .iter()
        .filter_map(|child| layouts.get(child))
        .map(|child| child.y + child.height - view.content_y)
        .fold(bottom, f32::max);
    let shown = from.max(bottom - view.content_height).min(top);
    Some(shown.min(end - view.content_height).max(0.0))
}
