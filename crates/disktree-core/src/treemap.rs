//! Squarified treemap layout.
//!
//! Bruls, Huizing and van Wijk's squarified algorithm: grow a row of tiles
//! while the worst aspect ratio inside it keeps improving, then start a new row
//! in the remaining space. That is what produces the legible mosaic of
//! KDirStat-style explorers instead of the slivers a naive slice-and-dice
//! gives.
//!
//! Layout runs in pixels, in the coordinate space of an unzoomed viewport. The
//! view applies its own pan and zoom when painting, so re-layout is only needed
//! when the tree, the viewport size, or the requested depth changes.

use crate::filter::{Keep, Matches};
use crate::tree::{Metric, Node};

/// An axis-aligned rectangle in viewport pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn area(&self) -> f32 {
        (self.w.max(0.0)) * (self.h.max(0.0))
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// Shrink on every side, never past empty.
    #[must_use]
    pub fn inset(&self, padding: f32) -> Self {
        let w = padding.mul_add(-2.0, self.w).max(0.0);
        let h = padding.mul_add(-2.0, self.h).max(0.0);
        Self::new(self.x + padding, self.y + padding, w, h)
    }

    #[must_use]
    pub fn scaled(&self, scale: f32) -> Self {
        Self::new(
            self.x * scale,
            self.y * scale,
            self.w * scale,
            self.h * scale,
        )
    }

    #[must_use]
    pub fn translated(&self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// What a tile stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TileKind {
    /// A real node at `crumbs`, which are child indices from the scanned root.
    Node { crumbs: Vec<usize> },
    /// The tail of a long child list, merged so its area is still accounted
    /// for instead of silently dropped.
    Others { crumbs: Vec<usize>, count: usize },
}

/// One rectangle of the mosaic.
#[derive(Clone, Debug)]
pub struct Tile {
    pub kind: TileKind,
    pub rect: Rect,
    /// Nesting level: 0 tiles are children of the current root.
    pub depth: u32,
    /// The band this directory reserved for its own name, when it is
    /// subdivided. Its children are laid out below it, so a parent's name
    /// never sits on top of a child — and the band is part of the parent for
    /// hit-testing, which makes a parent reachable without aiming at its
    /// border.
    pub header: Option<Rect>,
}

impl Tile {
    pub fn crumbs(&self) -> &[usize] {
        match &self.kind {
            TileKind::Node { crumbs } | TileKind::Others { crumbs, .. } => {
                crumbs
            }
        }
    }
}

/// How much of the tree to draw, and how finely.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutOptions {
    /// Nesting levels drawn at once; 1 draws only the root's children.
    pub max_depth: u32,
    /// Gap between siblings inside a directory, and inset into it.
    pub padding: f32,
    /// Gap between the top-level directories: wider than `padding`, so the
    /// first level of structure reads before the detail inside it.
    pub padding_outer: f32,
    /// Tiles below this many pixels are dropped; they cannot be read or hit.
    pub min_tile: f32,
    /// Children kept per directory. The tail merges into one `Others` tile.
    pub max_children: usize,
    /// Height of the band a top-level directory keeps for its name.
    pub header: f32,
    /// Height of the slimmer band a deeper directory keeps when it is drawn
    /// open. A directory drawn closed has no band: its label sits in its
    /// corner, over nothing but its own fill.
    pub header_inner: f32,
    /// Width needed to reserve a readable header and draw children beneath it.
    pub min_header_width: f32,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            max_depth: 4,
            padding: 1.0,
            min_tile: 5.0,
            max_children: 96,
            padding_outer: 3.0,
            header: 20.0,
            header_inner: 15.0,
            min_header_width: 44.0,
        }
    }
}

/// Lay out everything beneath `root` inside `area`.
///
/// `root_crumbs` is where `root` sits in the scanned tree. Every tile's
/// crumbs extend it, so they always address the scanned tree, never the node
/// being drawn: a caller that resolves a tile from the scanned root gets that
/// tile, at any depth.
pub fn layout(
    root: Node<'_>,
    root_crumbs: &[usize],
    area: Rect,
    metric: Metric,
    options: &LayoutOptions,
) -> Vec<Tile> {
    layout_filtered(root, root_crumbs, area, metric, options, None)
}

/// [`layout`], showing only what `filter` keeps: its matches, at the size
/// of what matched, inside ancestors sized the same way.
pub fn layout_filtered(
    root: Node<'_>,
    root_crumbs: &[usize],
    area: Rect,
    metric: Metric,
    options: &LayoutOptions,
    filter: Option<&Matches>,
) -> Vec<Tile> {
    let mut tiles = Vec::new();
    let mut crumbs = root_crumbs.to_vec();
    let place = Placement {
        metric,
        options,
        filter,
    };
    place_children(root, area, &place, 0, &mut crumbs, &mut tiles);
    tiles
}

/// What stays the same for every level of one layout.
struct Placement<'a> {
    metric: Metric,
    options: &'a LayoutOptions,
    /// Set while the level being placed is inside a filtered region; a
    /// match clears it for everything beneath.
    filter: Option<&'a Matches>,
}

fn place_children(
    node: Node<'_>,
    area: Rect,
    place: &Placement<'_>,
    depth: u32,
    crumbs: &mut Vec<usize>,
    out: &mut Vec<Tile>,
) {
    let (metric, options) = (place.metric, place.options);
    if !node.has_children() || area.w <= 0.0 || area.h <= 0.0 {
        return;
    }

    // Fast path when unfiltered and already sorted by `metric`: take the first
    // `max_children` positive children directly in O(max_children) and compute
    // the tail total in O(1) from `node.value(metric) - kept_sum`, avoiding
    // decoding millions of tail leaves in huge directories!
    let (values, sources, tail_count) = if place.filter.is_none()
        && node.tree().metric() == metric
    {
        let mut values = Vec::with_capacity(options.max_children + 1);
        let mut sources: Vec<Option<(usize, Node<'_>)>> =
            Vec::with_capacity(options.max_children + 1);
        let mut kept_sum = 0u64;
        let mut positive_seen = 0usize;
        let mut iter = node.child_entries().enumerate();
        for (index, child) in iter.by_ref() {
            let value = child.value(metric);
            if value == 0 {
                break;
            }
            positive_seen += 1;
            if values.len() < options.max_children {
                values.push(value as f64);
                sources.push(Some((index, child.node())));
                kept_sum = kept_sum.saturating_add(value);
            } else {
                break;
            }
        }
        if positive_seen == 0 {
            return;
        }
        let total = node.value(metric);
        let tail_val = total.saturating_sub(kept_sum);
        let tail_count = if positive_seen > options.max_children {
            // The loop above already consumed the first positive tail child;
            // continue scanning the remaining positive children from the same
            // sequential cursor and stop as soon as values reach 0 so
            // `Others { count }` excludes zero-value entries at any dir size.
            1 + iter.take_while(|(_, c)| c.value(metric) > 0).count()
        } else {
            0
        };
        if tail_count > 0 && tail_val > 0 {
            values.push(tail_val as f64);
            sources.push(None);
        }
        (values, sources, if tail_val > 0 { tail_count } else { 0 })
    } else {
        let mut ranked: Vec<(usize, Node<'_>, f64)> = node
            .child_entries()
            .enumerate()
            .filter_map(|(index, child)| {
                let value = match place.filter {
                    None => child.value(metric),
                    Some(filter) => {
                        crumbs.push(index);
                        let keep = filter.keep(crumbs);
                        crumbs.pop();
                        match keep? {
                            crate::filter::Keep::Whole => child.value(metric),
                            crate::filter::Keep::Partial { bytes, files } => {
                                match metric {
                                    Metric::Bytes => bytes,
                                    Metric::Files => files,
                                }
                            }
                        }
                    }
                };
                Some((index, child.node(), value as f64))
            })
            .filter(|(_, _, value)| *value > 0.0)
            .collect();
        if ranked.is_empty() {
            return;
        }
        let by_value = |left: &(usize, Node<'_>, f64),
                        right: &(usize, Node<'_>, f64)| {
            right.2.total_cmp(&left.2).then(left.0.cmp(&right.0))
        };
        let kept = ranked.len().min(options.max_children);
        if kept < ranked.len() {
            ranked.select_nth_unstable_by(kept, by_value);
        }
        ranked[..kept].sort_unstable_by(by_value);

        let mut values: Vec<f64> =
            ranked[..kept].iter().map(|(_, _, value)| *value).collect();
        let mut sources: Vec<Option<(usize, Node<'_>)>> = ranked[..kept]
            .iter()
            .map(|&(index, child, _)| Some((index, child)))
            .collect();
        let tail_count = ranked.len() - kept;
        if tail_count > 0 {
            values
                .push(ranked[kept..].iter().map(|(_, _, value)| *value).sum());
            sources.push(None);
        }
        (values, sources, tail_count)
    };

    for (slot, raw) in squarify(&values, area).iter().enumerate() {
        let rect = raw.inset(if depth == 0 {
            options.padding_outer
        } else {
            options.padding
        });
        if rect.w < options.min_tile || rect.h < options.min_tile {
            continue;
        }
        let Some((index, child)) = sources[slot] else {
            out.push(Tile {
                kind: TileKind::Others {
                    crumbs: crumbs.clone(),
                    count: tail_count,
                },
                rect,
                depth,
                header: None,
            });
            continue;
        };

        let subdividable = child.is_dir() && depth + 1 < options.max_depth;
        let header = subdividable
            .then(|| header_band(rect, options, depth))
            .flatten();
        crumbs.push(index);
        out.push(Tile {
            kind: TileKind::Node {
                crumbs: crumbs.clone(),
            },
            rect,
            depth,
            header,
        });
        if let Some(header) = header {
            let body = Rect::new(
                rect.x,
                header.bottom(),
                rect.w,
                rect.bottom() - header.bottom(),
            );
            let inner = Placement {
                filter: place
                    .filter
                    .filter(|filter| filter.keep(crumbs) != Some(Keep::Whole)),
                ..*place
            };
            place_children(child, body, &inner, depth + 1, crumbs, out);
        }
        crumbs.pop();
    }
}

/// The band a directory keeps for its name, or `None` when the tile is too
/// small to leave its children a usable area below it.
///
/// The top level gets the full header; deeper directories a slimmer band.
fn header_band(
    rect: Rect,
    options: &LayoutOptions,
    depth: u32,
) -> Option<Rect> {
    let height = if depth == 0 {
        options.header
    } else {
        options.header_inner
    };
    let body = rect.h - height;
    if rect.w < options.min_header_width || body < options.min_tile * 3.0 {
        return None;
    }
    Some(Rect::new(rect.x, rect.y, rect.w, height))
}

/// Split `area` into one rectangle per value, proportional to it.
///
/// Returned in the order of `values`, not in layout order.
pub fn squarify(values: &[f64], area: Rect) -> Vec<Rect> {
    let mut rects = vec![Rect::default(); values.len()];
    let total: f64 = values.iter().filter(|value| **value > 0.0).sum();
    if total <= 0.0 || area.w <= 0.0 || area.h <= 0.0 {
        return rects;
    }

    let mut order: Vec<usize> =
        (0..values.len()).filter(|i| values[*i] > 0.0).collect();
    order.sort_by(|left, right| values[*right].total_cmp(&values[*left]));

    let scale = f64::from(area.w) * f64::from(area.h) / total;
    let areas: Vec<f64> =
        order.iter().map(|index| values[*index] * scale).collect();

    let mut free = area;
    let mut start = 0;
    while start < areas.len() {
        let side = f64::from(free.w.min(free.h));
        let mut end = start + 1;
        let mut row_sum = areas[start];
        let mut row_worst = worst_ratio(&areas[start..end], row_sum, side);

        while end < areas.len() {
            let candidate_sum = row_sum + areas[end];
            let candidate_worst =
                worst_ratio(&areas[start..=end], candidate_sum, side);
            if candidate_worst > row_worst {
                break;
            }
            row_sum = candidate_sum;
            row_worst = candidate_worst;
            end += 1;
        }

        if free.w >= free.h {
            // A vertical strip on the left; tiles stack top to bottom.
            let strip_w = (row_sum / f64::from(free.h)) as f32;
            let strip_w = strip_w.min(free.w);
            let mut y = free.y;
            for index in start..end {
                let height = if strip_w > 0.0 {
                    (areas[index] / f64::from(strip_w)) as f32
                } else {
                    0.0
                };
                let height = height.min(free.bottom() - y).max(0.0);
                rects[order[index]] = Rect::new(free.x, y, strip_w, height);
                y += height;
            }
            free.x += strip_w;
            free.w -= strip_w;
        } else {
            // A horizontal strip along the top; tiles run left to right.
            let strip_h = (row_sum / f64::from(free.w)) as f32;
            let strip_h = strip_h.min(free.h);
            let mut x = free.x;
            for index in start..end {
                let width = if strip_h > 0.0 {
                    (areas[index] / f64::from(strip_h)) as f32
                } else {
                    0.0
                };
                let width = width.min(free.right() - x).max(0.0);
                rects[order[index]] = Rect::new(x, free.y, width, strip_h);
                x += width;
            }
            free.y += strip_h;
            free.h -= strip_h;
        }
        start = end;
    }
    rects
}

/// Worst (largest) aspect ratio in a row of `areas` laid along `side`.
fn worst_ratio(areas: &[f64], row_sum: f64, side: f64) -> f64 {
    if row_sum <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let thickness = row_sum / side;
    areas.iter().fold(0.0_f64, |worst, area| {
        if *area <= 0.0 || thickness <= 0.0 {
            return worst;
        }
        let other = area / thickness;
        let ratio = (thickness / other).max(other / thickness);
        worst.max(ratio)
    })
}

/// The deepest tile containing a point.
///
/// Children are emitted after their parent and are inset inside it, so the last
/// match in reverse order is the most specific one.
pub fn hit(tiles: &[Tile], x: f32, y: f32) -> Option<&Tile> {
    tiles.iter().rev().find(|tile| tile.rect.contains(x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Draft, NodeKind, Tree};

    fn file(name: &str, bytes: u64) -> Draft {
        Draft::entry(name, NodeKind::File, bytes)
    }

    fn dir(name: &str, children: Vec<Draft>) -> Draft {
        let mut node = Draft::directory(name);
        node.children = children;
        node
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "test helper consumes owned Draft builders directly"
    )]
    fn tree(draft: Draft) -> Tree {
        Tree::from_draft(&draft, Metric::Bytes)
    }

    fn area() -> Rect {
        Rect::new(0.0, 0.0, 800.0, 500.0)
    }

    #[test]
    fn squarify_fills_the_area() {
        let values = [40.0, 30.0, 20.0, 5.0, 3.0, 2.0];
        let rects = squarify(&values, area());
        let covered: f32 = rects.iter().map(Rect::area).sum();
        assert!(
            (covered - area().area()).abs() < 1.0,
            "covered {covered} of {}",
            area().area()
        );
        for rect in &rects {
            assert!(rect.x >= -0.01 && rect.y >= -0.01);
            assert!(rect.right() <= area().right() + 0.01);
            assert!(rect.bottom() <= area().bottom() + 0.01);
        }
    }

    #[test]
    fn squarify_keeps_aspect_ratios_reasonable() {
        // Same distribution as the canonical squarify example: 6, 6, 4, 3, 2, 2,
        // 1 on a 6x4 canvas.
        let values = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0];
        let rects = squarify(&values, Rect::new(0.0, 0.0, 600.0, 400.0));
        for rect in &rects {
            let ratio = (rect.w / rect.h).max(rect.h / rect.w);
            assert!(ratio <= 4.0, "aspect ratio {ratio} in {rect:?}");
        }
    }

    #[test]
    fn squarify_survives_degenerate_input() {
        assert_eq!(squarify(&[], area()).len(), 0);
        assert!(
            squarify(&[0.0, 0.0], area())
                .iter()
                .all(|r| r.area().abs() < f32::EPSILON)
        );
        assert!(
            squarify(&[1.0], Rect::new(0.0, 0.0, 0.0, 10.0))[0]
                .area()
                .abs()
                < f32::EPSILON
        );
    }

    #[test]
    fn layout_nests_children_inside_their_parent() {
        let root = tree(dir(
            "root",
            vec![
                dir("big", vec![file("inside", 100), file("also", 50)]),
                file("small", 10),
            ],
        ));

        let tiles = layout(
            root.root(),
            &[],
            area(),
            Metric::Bytes,
            &LayoutOptions::default(),
        );
        let crumbs: Vec<&[usize]> = tiles.iter().map(Tile::crumbs).collect();
        assert_eq!(crumbs, vec![&[0][..], &[0, 0], &[0, 1], &[1]]);

        let parent = &tiles[0];
        let child = &tiles[1];
        assert_eq!(child.depth, 1);
        assert!(parent.rect.contains(child.rect.x, child.rect.y));
        assert!(
            parent
                .rect
                .contains(child.rect.right() - 0.5, child.rect.bottom() - 0.5)
        );
    }

    #[test]
    fn layout_depth_one_stops_at_direct_children() {
        let root =
            tree(dir("root", vec![dir("big", vec![file("inside", 100)])]));

        let options = LayoutOptions {
            max_depth: 1,
            ..LayoutOptions::default()
        };
        let tiles = layout(root.root(), &[], area(), Metric::Bytes, &options);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].crumbs(), &[0]);
    }

    #[test]
    fn a_subdivided_directory_keeps_a_header_for_its_own_name() {
        let root = tree(dir(
            "root",
            vec![dir("big", vec![file("inside", 100), file("also", 50)])],
        ));
        let tiles = layout(
            root.root(),
            &[],
            area(),
            Metric::Bytes,
            &LayoutOptions::default(),
        );

        let parent = tiles
            .iter()
            .find(|tile| tile.crumbs() == [0])
            .expect("the parent tile");
        let header = parent.header.expect("a parent keeps a header");
        assert!(header.w > 0.0 && header.h > 0.0);
        assert!(
            (header.y - parent.rect.y).abs() < f32::EPSILON,
            "the band sits at the top of its tile"
        );
        assert!(header.bottom() <= parent.rect.bottom());

        for tile in tiles.iter().filter(|tile| tile.crumbs().len() > 1) {
            assert!(
                tile.rect.y >= header.bottom() - f32::EPSILON,
                "{:?} overlaps the header",
                tile.crumbs()
            );
        }

        let centre = (header.x + header.w / 2.0, header.y + header.h / 2.0);
        let hit_tile = hit(&tiles, centre.0, centre.1).expect("a hit");
        assert_eq!(hit_tile.crumbs(), &[0]);
    }

    #[test]
    fn a_narrower_presentation_can_keep_a_header() {
        let root =
            tree(dir("root", vec![dir("big", vec![file("inside", 100)])]));
        let area = Rect::new(0.0, 0.0, 30.0, 100.0);
        let default = layout(
            root.root(),
            &[],
            area,
            Metric::Bytes,
            &LayoutOptions::default(),
        );
        assert_eq!(default.len(), 1, "GUI width keeps this tile whole");

        let options = LayoutOptions {
            min_header_width: 20.0,
            ..LayoutOptions::default()
        };
        let narrow = layout(root.root(), &[], area, Metric::Bytes, &options);
        assert_eq!(narrow.len(), 2, "terminal width shows the child");
        assert!(narrow[0].header.is_some());
    }

    #[test]
    fn a_tile_without_room_for_a_header_stays_whole() {
        let root =
            tree(dir("root", vec![dir("big", vec![file("inside", 100)])]));
        let options = LayoutOptions {
            header: 400.0,
            min_tile: 150.0,
            ..LayoutOptions::default()
        };
        let tiles = layout(root.root(), &[], area(), Metric::Bytes, &options);
        assert_eq!(tiles.len(), 1, "the child was not subdivided");
        assert!(tiles[0].header.is_none(), "and it has no band of its own");
    }

    #[test]
    fn tile_crumbs_address_the_scanned_tree_not_the_drawn_node() {
        let node = tree(dir("inner", vec![file("a", 10), file("b", 5)]));
        let tiles = layout(
            node.root(),
            &[3, 1],
            area(),
            Metric::Bytes,
            &LayoutOptions::default(),
        );
        assert!(!tiles.is_empty());
        for tile in &tiles {
            assert!(tile.crumbs().starts_with(&[3, 1]), "{:?}", tile.crumbs());
            assert_eq!(tile.crumbs().len(), 3);
        }
    }

    #[test]
    fn a_leaf_never_claims_a_header() {
        let root = tree(dir("root", vec![file("solo", 10)]));
        let tiles = layout(
            root.root(),
            &[],
            area(),
            Metric::Bytes,
            &LayoutOptions::default(),
        );
        assert!(tiles.iter().all(|tile| tile.header.is_none()));
    }

    #[test]
    fn layout_merges_the_child_tail_into_one_tile() {
        let children: Vec<Draft> = (0..10)
            .map(|index| file(&format!("f{index}"), 10 - index))
            .collect();
        let root = tree(dir("root", children));
        let options = LayoutOptions {
            max_children: 4,
            ..LayoutOptions::default()
        };
        let tiles = layout(root.root(), &[], area(), Metric::Bytes, &options);
        let others: Vec<&Tile> = tiles
            .iter()
            .filter(|tile| matches!(tile.kind, TileKind::Others { .. }))
            .collect();
        assert_eq!(others.len(), 1);
        assert!(matches!(others[0].kind, TileKind::Others { count: 6, .. }));
    }

    #[test]
    fn hit_returns_the_deepest_tile() {
        let root = tree(dir(
            "root",
            vec![dir("big", vec![file("inside", 100)]), file("small", 1)],
        ));

        let tiles = layout(
            root.root(),
            &[],
            area(),
            Metric::Bytes,
            &LayoutOptions::default(),
        );
        let child = tiles
            .iter()
            .find(|tile| tile.crumbs() == [0, 0])
            .expect("child tile");
        let centre = (
            child.rect.x + child.rect.w / 2.0,
            child.rect.y + child.rect.h / 2.0,
        );
        let found = hit(&tiles, centre.0, centre.1).expect("a hit");
        assert_eq!(found.crumbs(), &[0, 0]);
        assert!(hit(&tiles, -50.0, -50.0).is_none());
    }

    #[test]
    fn a_filtered_layout_shows_only_the_matches_at_their_size() {
        use crate::filter::filter;

        let mut src = Draft::directory("src");
        src.children = vec![file("big_test.rs", 300), file("other.rs", 700)];
        let mut root_draft = Draft::directory("root");
        root_draft.children =
            vec![src, file("unit_test.txt", 100), file("huge.iso", 5000)];
        let t = tree(root_draft);
        let root = t.root();

        let matches = filter(root, &[], "test").expect("needle");
        let area = Rect::new(0.0, 0.0, 400.0, 400.0);
        let options = LayoutOptions {
            padding: 0.0,
            padding_outer: 0.0,
            ..LayoutOptions::default()
        };
        let tiles = layout_filtered(
            root,
            &[],
            area,
            Metric::Bytes,
            &options,
            Some(&matches),
        );
        let names: Vec<String> = tiles
            .iter()
            .filter_map(|tile| root.resolve(tile.crumbs()))
            .map(|node| node.name().to_string())
            .collect();
        assert!(names.contains(&"big_test.rs".to_string()));
        assert!(names.contains(&"unit_test.txt".to_string()));
        assert!(
            !names
                .iter()
                .any(|name| name == "huge.iso" || name == "other.rs")
        );

        let area_of = |name: &str| {
            tiles
                .iter()
                .find(|tile| {
                    root.resolve(tile.crumbs())
                        .is_some_and(|node| node.name() == name)
                })
                .map(|tile| tile.rect.w * tile.rect.h)
                .expect("drawn")
        };
        let ratio = area_of("src") / area_of("unit_test.txt");
        assert!((ratio - 3.0).abs() < 0.05, "ratio {ratio}");
    }

    #[test]
    fn max_children_zero_emits_others_tile_on_fast_path() {
        let root = tree(dir("root", vec![file("a", 100), file("b", 200)]));
        let options = LayoutOptions {
            max_children: 0,
            ..LayoutOptions::default()
        };
        let tiles = layout(root.root(), &[], area(), Metric::Bytes, &options);
        assert_eq!(tiles.len(), 1);
        assert!(matches!(tiles[0].kind, TileKind::Others { count: 2, .. }));
    }

    #[test]
    fn fast_path_matches_slow_path_oracle_across_reproject_toggles() {
        use std::path::PathBuf;
        use std::sync::Arc;

        use disktree_scanner::{
            NodeFlags, NodeKind as ScanKind, RawLeaf, TreeArena,
        };

        let mut arena = TreeArena::new(PathBuf::from("/root"), "root");
        let root_id = arena.root();
        let mut scratch = Vec::new();
        let d_vis = arena.add_dir(
            root_id,
            "vis_dir",
            100,
            NodeFlags::new(ScanKind::Directory),
            100,
        );
        arena.commit_dir_leaves(
            d_vis,
            &[
                RawLeaf {
                    name: "big.bin".into(),
                    allocated_bytes: 16_384,
                    apparent_bytes: 4_000,
                    modified: 100,
                    flags: NodeFlags::new(ScanKind::File),
                    hardlink: Some((1, 77)),
                },
                RawLeaf {
                    name: ".secret".into(),
                    allocated_bytes: 32_768,
                    apparent_bytes: 30_000,
                    modified: 100,
                    flags: {
                        let mut f = NodeFlags::new(ScanKind::File);
                        f.set(NodeFlags::HIDDEN, true);
                        f
                    },
                    hardlink: None,
                },
                RawLeaf {
                    name: "empty".into(),
                    allocated_bytes: 0,
                    apparent_bytes: 0,
                    modified: 100,
                    flags: NodeFlags::new(ScanKind::File),
                    hardlink: None,
                },
            ],
            0,
            &mut scratch,
        );
        let mut hid_dir_flags = NodeFlags::new(ScanKind::Directory);
        hid_dir_flags.set(NodeFlags::HIDDEN, true);
        let d_hid =
            arena.add_dir(root_id, ".hidden_dir", 100, hid_dir_flags, 100);
        arena.commit_dir_leaves(
            d_hid,
            &[RawLeaf {
                name: "inside_hidden.bin".into(),
                allocated_bytes: 65_536,
                apparent_bytes: 100,
                modified: 100,
                flags: NodeFlags::new(ScanKind::File),
                hardlink: None,
            }],
            0,
            &mut scratch,
        );
        arena.commit_dir_leaves(
            root_id,
            &[
                RawLeaf {
                    name: "dup_link.bin".into(),
                    allocated_bytes: 16_384,
                    apparent_bytes: 4_000,
                    modified: 100,
                    flags: NodeFlags::new(ScanKind::File),
                    hardlink: Some((1, 77)),
                },
                RawLeaf {
                    name: "medium.bin".into(),
                    allocated_bytes: 8_192,
                    apparent_bytes: 20_000,
                    modified: 100,
                    flags: NodeFlags::new(ScanKind::File),
                    hardlink: None,
                },
                RawLeaf {
                    name: "zero.bin".into(),
                    allocated_bytes: 0,
                    apparent_bytes: 0,
                    modified: 100,
                    flags: NodeFlags::new(ScanKind::File),
                    hardlink: None,
                },
                RawLeaf {
                    name: ".dotfile".into(),
                    allocated_bytes: 4_096,
                    apparent_bytes: 9_000,
                    modified: 100,
                    flags: {
                        let mut f = NodeFlags::new(ScanKind::File);
                        f.set(NodeFlags::HIDDEN, true);
                        f
                    },
                    hardlink: None,
                },
            ],
            0,
            &mut scratch,
        );
        arena.finish_building();
        let mut t =
            Tree::from_arena(Arc::new(arena), false, true, true, Metric::Bytes);

        for apparent_size in [false, true] {
            for include_hidden in [true, false] {
                for dedup_hardlinks in [true, false] {
                    for metric in [Metric::Bytes, Metric::Files] {
                        t.reproject(
                            apparent_size,
                            include_hidden,
                            dedup_hardlinks,
                            metric,
                        );
                        // Force the general slow path on the exact same `t`
                        // using a filter whose base never matches (so `keep()`
                        // returns `Keep::Whole` for every node), giving an
                        // exact tile-for-tile oracle!
                        let match_all = Matches {
                            base: vec![usize::MAX],
                            ..Matches::default()
                        };

                        for max_children in [0, 1, 2, 4, 96] {
                            let opts = LayoutOptions {
                                max_children,
                                max_depth: 3,
                                ..LayoutOptions::default()
                            };
                            let fast =
                                layout(t.root(), &[], area(), metric, &opts);
                            let slow = layout_filtered(
                                t.root(),
                                &[],
                                area(),
                                metric,
                                &opts,
                                Some(&match_all),
                            );
                            assert_eq!(
                                fast.len(),
                                slow.len(),
                                "len mismatch app={apparent_size} hid={include_hidden} dedup={dedup_hardlinks} metric={metric:?} max={max_children}"
                            );
                            for (f_tile, s_tile) in fast.iter().zip(&slow) {
                                assert_eq!(
                                    f_tile.kind, s_tile.kind,
                                    "kind mismatch app={apparent_size} hid={include_hidden} dedup={dedup_hardlinks} metric={metric:?} max={max_children}"
                                );
                                assert_eq!(f_tile.depth, s_tile.depth);
                                assert!(
                                    (f_tile.rect.area() - s_tile.rect.area())
                                        .abs()
                                        < 1e-3,
                                    "area mismatch fast={:?} slow={:?}",
                                    f_tile.rect,
                                    s_tile.rect
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn others_count_excludes_zero_value_children_above_4096() {
        let mut arena = disktree_scanner::TreeArena::new(
            std::path::PathBuf::from("/huge"),
            "huge",
        );
        let root = arena.root();
        // 120 positive-byte files + 4,100 zero-byte files = 4,220 children (> 4096).
        for i in 0..120u32 {
            arena.add_child(
                root,
                &format!("pos_{i:04}.bin"),
                disktree_scanner::NodeKind::File,
                4096 * u64::from(i + 1),
                4096 * u64::from(i + 1),
                100,
                disktree_scanner::NodeFlags::new(
                    disktree_scanner::NodeKind::File,
                ),
            );
        }
        for i in 0..4100u32 {
            arena.add_child(
                root,
                &format!("empty_{i:04}.bin"),
                disktree_scanner::NodeKind::File,
                0,
                0,
                100,
                disktree_scanner::NodeFlags::new(
                    disktree_scanner::NodeKind::File,
                ),
            );
        }
        arena.finish_building();
        let t = Tree::from_arena(
            std::sync::Arc::new(arena),
            false,
            true,
            true,
            Metric::Bytes,
        );
        let opts = LayoutOptions {
            max_children: 20,
            max_depth: 1,
            ..LayoutOptions::default()
        };
        let match_all = Matches {
            base: vec![usize::MAX],
            ..Matches::default()
        };
        let fast = layout(t.root(), &[], area(), Metric::Bytes, &opts);
        let slow = layout_filtered(
            t.root(),
            &[],
            area(),
            Metric::Bytes,
            &opts,
            Some(&match_all),
        );
        let fast_others = fast.iter().find_map(|tile| match tile.kind {
            TileKind::Others { count, .. } => Some(count),
            TileKind::Node { .. } => None,
        });
        let slow_others = slow.iter().find_map(|tile| match tile.kind {
            TileKind::Others { count, .. } => Some(count),
            TileKind::Node { .. } => None,
        });
        assert_eq!(
            fast_others,
            Some(100),
            "Others count above 4096 entries must exclude zero-value children"
        );
        assert_eq!(fast_others, slow_others);
    }
}
