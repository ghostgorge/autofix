//! 空间图布局：把文件夹内容按大小铺成嵌套矩形（squarified treemap）。

use crate::index::{Id, Index, flag};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    fn shrink(self, d: f32) -> Rect {
        Rect {
            x: self.x + d,
            y: self.y + d,
            w: (self.w - 2.0 * d).max(0.0),
            h: (self.h - 2.0 * d).max(0.0),
        }
    }
    fn area(self) -> f32 {
        self.w * self.h
    }
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    File(Id),
    /// 带标题栏的文件夹，内容画在标题栏下方。
    Folder(Id),
    /// 太小而没有展开的文件夹。
    Closed(Id),
    /// 太小而合并显示的若干项。
    Rest {
        parent: Id,
        count: u32,
        size: u64,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Tile {
    pub rect: Rect,
    pub kind: Kind,
    pub depth: u8,
}

pub const HEADER: f32 = 18.0;
const PAD: f32 = 2.0;
/// 小于这个面积（平方点）的方块看不清也点不到，合并显示。
const MIN_AREA: f32 = 40.0;

/// 布局 `items` 下的内容。上级总在下级之前，倒着查找即可命中最内层。
pub fn layout(ix: &Index, items: &[Id], parent: Id, area: Rect, max_depth: u8) -> Vec<Tile> {
    let mut out = Vec::new();
    place(ix, items.to_vec(), parent, area, 0, max_depth, &mut out);
    out
}

fn weight(ix: &Index, id: Id) -> u64 {
    ix.get(id).counted_size()
}

fn place(
    ix: &Index,
    mut items: Vec<Id>,
    parent: Id,
    area: Rect,
    depth: u8,
    max_depth: u8,
    out: &mut Vec<Tile>,
) {
    items.retain(|&i| weight(ix, i) > 0);
    let total: u64 = items.iter().map(|&i| weight(ix, i)).sum();
    if total == 0 || area.w < 1.0 || area.h < 1.0 {
        return;
    }
    let scale = area.area() as f64 / total as f64;
    // 只有放得下的才需要排序和布局，其余合并成一块。
    let min = (MIN_AREA as f64 / scale) as u64;
    let (mut shown, rest): (Vec<Id>, Vec<Id>) =
        items.into_iter().partition(|&i| weight(ix, i) >= min);
    shown.sort_unstable_by_key(|&i| (std::cmp::Reverse(weight(ix, i)), i));
    let rest_size: u64 = rest.iter().map(|&i| weight(ix, i)).sum();

    let mut areas: Vec<f64> = shown
        .iter()
        .map(|&i| weight(ix, i) as f64 * scale)
        .collect();
    if rest_size > 0 {
        areas.push(rest_size as f64 * scale);
    }
    let rects = squarify(&areas, area);
    for (&id, &rect) in shown.iter().zip(&rects) {
        let e = ix.get(id);
        if !e.is_dir() {
            out.push(Tile {
                rect,
                kind: Kind::File(id),
                depth,
            });
            continue;
        }
        let inner = rect.shrink(PAD);
        let open = depth + 1 < max_depth
            && e.flags & flag::LINK == 0
            && inner.w >= 36.0
            && inner.h >= HEADER + 14.0;
        if !open {
            out.push(Tile {
                rect,
                kind: Kind::Closed(id),
                depth,
            });
            continue;
        }
        out.push(Tile {
            rect,
            kind: Kind::Folder(id),
            depth,
        });
        let body = Rect {
            y: inner.y + HEADER,
            h: inner.h - HEADER,
            ..inner
        };
        place(
            ix,
            ix.children(id).collect(),
            id,
            body,
            depth + 1,
            max_depth,
            out,
        );
    }
    if rest_size > 0 {
        let rect = rects[shown.len()];
        out.push(Tile {
            rect,
            kind: Kind::Rest {
                parent,
                count: rest.len() as u32,
                size: rest_size,
            },
            depth,
        });
    }
}

/// Bruls 等人的 squarified 算法。`areas` 之和应等于 `area` 的面积。
fn squarify(areas: &[f64], area: Rect) -> Vec<Rect> {
    let (mut x, mut y, mut w, mut h) = (area.x as f64, area.y as f64, area.w as f64, area.h as f64);
    let mut out = Vec::with_capacity(areas.len());
    let mut i = 0;
    while i < areas.len() {
        let side = w.min(h).max(1e-6);
        let (mut sum, mut max, mut min) = (0.0f64, 0.0f64, f64::INFINITY);
        let mut worst = f64::INFINITY;
        let mut end = i;
        while end < areas.len() {
            let a = areas[end];
            let (s, hi, lo) = (sum + a, max.max(a), min.min(a));
            let ratio = (side * side * hi / (s * s)).max(s * s / (side * side * lo));
            if ratio > worst {
                break;
            }
            (sum, max, min, worst) = (s, hi, lo, ratio);
            end += 1;
        }
        let thick = sum / side;
        let mut along = 0.0;
        for &a in &areas[i..end] {
            let len = a / thick;
            let (rx, ry, rw, rh) = if w >= h {
                (x, y + along, thick, len)
            } else {
                (x + along, y, len, thick)
            };
            out.push(Rect {
                x: rx as f32,
                y: ry as f32,
                w: rw as f32,
                h: rh as f32,
            });
            along += len;
        }
        if w >= h {
            x += thick;
            w = (w - thick).max(0.0);
        } else {
            y += thick;
            h = (h - thick).max(0.0);
        }
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::NewEntry;

    const AREA: Rect = Rect {
        x: 10.0,
        y: 20.0,
        w: 600.0,
        h: 400.0,
    };

    #[test]
    fn tiles_fill_the_area_in_proportion() {
        let areas = [96000.0, 60000.0, 48000.0, 24000.0, 12000.0];
        let rects = squarify(&areas, AREA);
        for (r, a) in rects.iter().zip(areas) {
            assert!((r.area() as f64 - a).abs() < a * 0.01);
            assert!(r.x >= 9.9 && r.y >= 19.9 && r.x + r.w <= 610.1 && r.y + r.h <= 420.1);
        }
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let ox = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let oy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(ox < 0.1 || oy < 0.1, "重叠");
            }
        }
    }

    #[test]
    fn folders_nest_and_small_items_merge() {
        let mut ix = Index::new();
        let root = ix.add_root("/");
        let e = |n: &str, size, flags| NewEntry {
            name: n.into(),
            size,
            mtime: 0,
            flags,
        };
        let d = ix.add_children(root, &[e("d", 0, flag::DIR), e("big", 1 << 30, 0)]);
        let mut kids = vec![e("half", 1 << 29, 0), e("zero", 0, 0)];
        kids.extend((0..500).map(|i| e(&format!("s{i}"), 1000, 0)));
        ix.add_children(d, &kids);
        let items: Vec<Id> = ix.children(root).collect();
        let tiles = layout(&ix, &items, root, AREA, 8);
        assert!(tiles.iter().any(|t| t.kind == Kind::Folder(d)));
        assert!(tiles.iter().any(|t| t.kind
            == Kind::Rest {
                parent: d,
                count: 500,
                size: 500_000
            }));
        // 深度限制为 1 时文件夹不展开。
        let flat = layout(&ix, &items, root, AREA, 1);
        assert_eq!(flat.len(), 2);
        assert!(flat.iter().any(|t| t.kind == Kind::Closed(d)));
        assert!(layout(&ix, &[], root, AREA, 8).is_empty());
    }
}
