//! `ulttui` widgets as the terminal lays them out: the messages a view
//! sends (`render_view_messages`) applied to a scene and run through the
//! layout engine. Catches layouts that differ from the widget's ANSI
//! rendering, such as children drawn on a border.

use ulttui::widgets::{
    render_view_messages, Column, List, Modal, Row, ScrollView, Table, Text, View,
};
use ultty::scene::layout::LayoutEngine;
use ultty::scene::{Region, SceneTree};
use ultty_protocol::{AppMessage, ComputedRegionLayout, Content, RegionId};

/// Lay `view` out in a `cols` x `rows` viewport.
fn layout(view: &dyn View, cols: f32, rows: f32) -> (SceneTree, Vec<ComputedRegionLayout>) {
    let mut scene = SceneTree::new();
    for message in render_view_messages(view).unwrap() {
        match message {
            AppMessage::CreateRegion {
                id,
                parent,
                constraints,
                style,
                ..
            } => {
                let mut region = Region::new(id);
                region.parent = Some(parent);
                region.constraints = constraints;
                region.style = style;
                scene.insert(region);
            }
            AppMessage::SetContent { id, content } => {
                if let Some(region) = scene.get_mut(id) {
                    region.content = content;
                }
            }
            _ => {}
        }
    }
    let regions = LayoutEngine::new()
        .compute_scene_layout(&mut scene, cols, rows)
        .unwrap();
    (scene, regions)
}

/// The layout of the region whose text contains `needle`.
fn region_with_text(
    scene: &SceneTree,
    regions: &[ComputedRegionLayout],
    needle: &str,
) -> ComputedRegionLayout {
    regions
        .iter()
        .find(|r| {
            scene.get(r.id).is_some_and(
                |region| matches!(&region.content, Content::Text(t) if t.text.contains(needle)),
            )
        })
        .copied()
        .unwrap_or_else(|| panic!("no region with {needle:?}"))
}

fn first_child_of_root(
    scene: &SceneTree,
    regions: &[ComputedRegionLayout],
) -> ComputedRegionLayout {
    let id = scene.get(RegionId::ROOT).unwrap().children[0];
    *regions.iter().find(|r| r.id == id).unwrap()
}

/// A native border takes no room, so a bordered scroll view pads its child
/// inside the border, where the ANSI `Block` puts it.
#[test]
fn a_bordered_scroll_view_keeps_its_child_inside_the_border() {
    let view = ScrollView::new().child(Text::new("hello"));
    let (scene, regions) = layout(&view, 40.0, 10.0);
    let outer = first_child_of_root(&scene, &regions);
    let text = region_with_text(&scene, &regions, "hello");
    assert_eq!(
        (text.x - outer.x, text.y - outer.y),
        (1.0, 1.0),
        "the child starts one cell in from the border"
    );
}

#[test]
fn a_bordered_list_keeps_its_items_inside_the_border() {
    let view = List::new().items(vec!["first", "second"]);
    let (scene, regions) = layout(&view, 40.0, 10.0);
    let outer = first_child_of_root(&scene, &regions);
    let item = region_with_text(&scene, &regions, "first");
    assert!(
        item.x - outer.x >= 1.0 && item.y - outer.y >= 1.0,
        "the first item is on the border: {item:?} in {outer:?}"
    );
}

/// The region holding `needle` sits at least one cell inside the view's own
/// bordered region.
fn assert_inside_border(view: &dyn View, needle: &str) {
    let (scene, regions) = layout(view, 40.0, 12.0);
    let outer = first_child_of_root(&scene, &regions);
    let inner = region_with_text(&scene, &regions, needle);
    assert!(
        inner.x - outer.x >= 1.0 && inner.y - outer.y >= 1.0,
        "{needle:?} is on the border: {inner:?} in {outer:?}"
    );
}

#[test]
fn a_bordered_table_keeps_its_header_inside_the_border() {
    let view = Table::new()
        .headers(vec!["Name", "Size"])
        .rows(vec![vec!["a.rs", "12"]]);
    assert_inside_border(&view, "Name");
}

#[test]
fn a_bordered_modal_keeps_its_body_inside_the_border() {
    let view = Modal::new()
        .title("Confirm")
        .body("Apply the change?")
        .buttons(vec!["Yes", "No"])
        .visible(true);
    assert_inside_border(&view, "Apply the change?");
}

/// Between two lines of text in a 10-row window, a list or table with 50
/// rows takes the 8 rows left and no more, so its bottom border and the text
/// under it show, and its own rows are what scrolls.
#[test]
fn a_long_list_or_table_takes_the_height_left_in_its_column() {
    let names: Vec<String> = (0..50).map(|n| format!("row{n}")).collect();
    let rows = names.iter().map(|name| vec![name.clone()]).collect();
    let list = Column::new()
        .child(Text::new("above"))
        .child(List::new().items(names))
        .child(Text::new("below"));
    let table = Column::new()
        .child(Text::new("above"))
        .child(Table::new().headers(vec!["Name"]).rows(rows))
        .child(Text::new("below"));

    let (scene, regions) = layout(&fill(list), 40.0, 10.0);
    let parent = |id: RegionId| {
        let id = scene.get(id).unwrap().parent.unwrap();
        *regions.iter().find(|r| r.id == id).unwrap()
    };
    let row = region_with_text(&scene, &regions, "row0");
    let outer = parent(row.id);
    assert_eq!(
        (outer.y, outer.height, outer.content_height),
        (1.0, 8.0, 6.0)
    );
    assert_eq!(row.height, 1.0, "rows keep their height");
    assert_eq!(region_with_text(&scene, &regions, "below").y, 9.0);

    let (scene, regions) = layout(&fill(table), 40.0, 10.0);
    let parent = |id: RegionId| {
        let id = scene.get(id).unwrap().parent.unwrap();
        *regions.iter().find(|r| r.id == id).unwrap()
    };
    let header = region_with_text(&scene, &regions, "Name");
    let row = parent(region_with_text(&scene, &regions, "row0").id);
    let body = parent(row.id);
    let outer = parent(body.id);
    assert_eq!((outer.y, outer.height), (1.0, 8.0));
    assert_eq!((header.y, header.height), (2.0, 1.0));
    assert_eq!((body.y, body.height), (3.0, 5.0), "under the header");
    assert_eq!(parent(parent(header.id).id).id, outer.id);
    assert_eq!(row.height, 1.0);
    assert_eq!(region_with_text(&scene, &regions, "below").y, 9.0);
}

/// `column` as tall as the window, as the app's root view is.
fn fill(column: Column) -> Column {
    column.height(ultty_protocol::Dimension::Cells(10.0))
}

/// In a parent as tall as its content, a list is as tall as its items.
#[test]
fn a_list_in_an_unbounded_column_shows_every_item() {
    let view = Column::new().child(List::new().items(vec!["a", "b", "c"]));
    let (scene, regions) = layout(&view, 40.0, 10.0);
    let column = first_child_of_root(&scene, &regions);
    let list = scene.get(column.id).unwrap().children[0];
    let list = regions.iter().find(|r| r.id == list).unwrap();
    assert_eq!((column.height, list.height), (5.0, 5.0));
}

fn numbered(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("row{n}")).collect()
}

fn parent_of(
    scene: &SceneTree,
    regions: &[ComputedRegionLayout],
    id: RegionId,
) -> ComputedRegionLayout {
    let parent = scene.get(id).unwrap().parent.unwrap();
    *regions.iter().find(|r| r.id == parent).unwrap()
}

/// The dashboard's shape: a row that fills the window between two lines of
/// text, with a long list in its left column. The list stops where the row
/// does, and the columns share the row's width.
#[test]
fn a_long_list_in_a_side_column_stays_in_the_row_that_fills_the_window() {
    let percent = ultty_protocol::Dimension::Percent;
    let view = fill(
        Column::new()
            .child(Text::new("above"))
            .child(
                Row::new()
                    .flex_grow(1.0)
                    .child(
                        Column::new()
                            .width(percent(30.0))
                            .child(List::new().items(numbered(50))),
                    )
                    .child(Column::new().flex_grow(1.0).child(Text::new("detail"))),
            )
            .child(Text::new("below")),
    );
    let (scene, regions) = layout(&view, 40.0, 10.0);
    let row = region_with_text(&scene, &regions, "row0");
    let list = parent_of(&scene, &regions, row.id);
    assert_eq!((list.y, list.height, list.width), (1.0, 8.0, 12.0));
    assert_eq!(row.height, 1.0);
    let detail = region_with_text(&scene, &regions, "detail");
    assert_eq!((detail.x, detail.width), (12.0, 28.0));
    assert_eq!(region_with_text(&scene, &regions, "below").y, 9.0);
}

/// A scroll view's content keeps its height, whatever the child, so there is
/// something to scroll; the view gives way before the text beside it.
#[test]
fn a_long_scroll_view_leaves_the_text_beside_it() {
    let lines = numbered(50).join("\n");
    let column = || {
        numbered(50)
            .into_iter()
            .fold(Column::new(), |column, line| column.child(Text::new(line)))
    };
    for (name, scroll) in [
        ("text", ScrollView::new().child(Text::new(lines))),
        ("column", ScrollView::new().child(column())),
        ("filling", ScrollView::new().child(column().flex_grow(1.0))),
        (
            "list",
            ScrollView::new().child(List::new().items(numbered(50))),
        ),
    ] {
        let view = fill(
            Column::new()
                .child(Text::new("above"))
                .child(scroll)
                .child(Text::new("below")),
        );
        let (scene, regions) = layout(&view, 40.0, 10.0);
        let above = region_with_text(&scene, &regions, "above");
        let below = region_with_text(&scene, &regions, "below");
        assert_eq!(
            (above.height, below.y, below.height),
            (1.0, 9.0, 1.0),
            "{name}"
        );
        let root = first_child_of_root(&scene, &regions);
        let scroll = scene.get(root.id).unwrap().children[1];
        let content = scene.get(scroll).unwrap().children[0];
        let height = |id| regions.iter().find(|r| r.id == id).unwrap().height;
        assert_eq!(height(scroll), 8.0, "{name}");
        assert!(height(content) >= 50.0, "{name}: {}", height(content));
    }
}

/// Giving way first is about height: side by side, a list, a scroll view or
/// a growing column shares the width with text instead of vanishing.
#[test]
fn widgets_that_give_way_keep_their_share_of_a_row() {
    let text = || Text::new("beside");
    let rows = [
        Row::new()
            .child(List::new().items(numbered(50)))
            .child(text()),
        Row::new()
            .child(ScrollView::new().child(Text::new("in")))
            .child(text()),
        Row::new()
            .child(Column::new().flex_grow(1.0).child(Text::new("in")))
            .child(text()),
    ];
    for (index, row) in rows.into_iter().enumerate() {
        let view = fill(Column::new().child(row));
        let (scene, regions) = layout(&view, 40.0, 10.0);
        let beside = region_with_text(&scene, &regions, "beside");
        assert!(
            (19.0..=20.0).contains(&beside.width) && beside.x + beside.width == 40.0,
            "row {index}: {beside:?}"
        );
    }
}
