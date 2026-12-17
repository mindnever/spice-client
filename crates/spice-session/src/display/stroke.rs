//! One-pixel-wide ("cosmetic") path stroking for `DRAW_STROKE`.
//!
//! Paths are flattened like the reference client does (fixed-point rounding,
//! Bézier subdivision until the curve is within half a pixel of a straight
//! line) and drawn as Bresenham lines that leave out their last pixel (GDI
//! cosmetic lines are endpoint-exclusive). Dashes step one style unit per
//! pixel along the line's major axis, as GDI does for cosmetic lines.

use spice_proto::msg::display::{LineAttr, PathSegment, PointFix, Rect, line_flags, path_flags};

/// Most points a stroke may flatten to; a longer path is refused.
const MAX_POINTS: usize = 1 << 20;
/// Deepest Bézier subdivision (at most 2^12 lines per curve).
const MAX_BEZIER_DEPTH: u32 = 12;

/// Rounds 28.4 fixed point to whole pixels, rounding .5 down.
pub(crate) fn fix_to_int(v: i32) -> i32 {
    (v >> 4) + i32::from(v & 0x0f > 8)
}

#[derive(Debug, Clone, Copy)]
struct Fix {
    x: i64,
    y: i64,
}

impl From<PointFix> for Fix {
    fn from(p: PointFix) -> Self {
        Fix { x: p.x.into(), y: p.y.into() }
    }
}

/// Splits a path into polylines in whole pixels. `None` if it is too long.
pub(crate) fn polylines(path: &[PathSegment]) -> Option<Vec<Vec<(i32, i32)>>> {
    let mut out = Vec::new();
    let mut line: Vec<(i32, i32)> = Vec::new();
    let mut total = 0usize;
    let flush = |line: &mut Vec<(i32, i32)>, out: &mut Vec<Vec<(i32, i32)>>| {
        if !line.is_empty() {
            out.push(std::mem::take(line));
        }
    };
    let pixel = |p: PointFix| (fix_to_int(p.x), fix_to_int(p.y));
    for seg in path {
        let mut points = seg.points.as_slice();
        if seg.flags & path_flags::BEGIN != 0 {
            flush(&mut line, &mut out);
            if let Some((&first, rest)) = points.split_first() {
                line.push(pixel(first));
                points = rest;
            }
        }
        if seg.flags & path_flags::BEZIER != 0 {
            for c in points.as_chunks::<3>().0 {
                // A curve without a preceding point has no start.
                let Some(&(x, y)) = line.last() else { continue };
                let p0 = Fix { x: i64::from(x) << 4, y: i64::from(y) << 4 };
                subdivide(&mut line, [p0, c[0].into(), c[1].into(), c[2].into()], 0);
                if line.len() > MAX_POINTS {
                    return None;
                }
            }
        } else {
            line.extend(points.iter().map(|&p| pixel(p)));
        }
        if seg.flags & path_flags::END != 0 {
            if seg.flags & path_flags::CLOSE == path_flags::CLOSE
                && let Some(&first) = line.first()
            {
                line.push(first);
            }
            flush(&mut line, &mut out);
        }
        total += line.len() + seg.points.len();
        if total > MAX_POINTS {
            return None;
        }
    }
    flush(&mut line, &mut out);
    Some(out)
}

/// Appends the end points of the lines approximating a cubic Bézier curve.
fn subdivide(line: &mut Vec<(i32, i32)>, [p0, p1, p2, p3]: [Fix; 4], depth: u32) {
    // Squared distances in 28.4, scaled like the reference (`>> 4` per product).
    let dot =
        |ax: i64, ay: i64, bx: i64, by: i64| (i128::from(ax) * i128::from(bx) + i128::from(ay) * i128::from(by)) >> 4;
    let a2 = dot(p1.x - p0.x, p1.y - p0.y, p1.x - p0.x, p1.y - p0.y);
    let b2 = dot(p3.x - p0.x, p3.y - p0.y, p3.x - p0.x, p3.y - p0.y);
    let c2 = dot(p2.x - p3.x, p2.y - p3.y, p2.x - p3.x, p2.y - p3.y);
    let ab = dot(p1.x - p0.x, p1.y - p0.y, p3.x - p0.x, p3.y - p0.y);
    let cb = dot(p2.x - p3.x, p2.y - p3.y, p0.x - p3.x, p0.y - p3.y);
    let h1 = (a2 * b2 - ab * ab) >> 3;
    let h2 = (c2 * b2 - cb * cb) >> 3;
    let straight = (h1 < b2 && h2 < b2) || (a2 == 0 && b2 == 0 && c2 == 0);
    if straight || depth >= MAX_BEZIER_DEPTH {
        let px = |v: i64| fix_to_int(v.clamp(i32::MIN.into(), i32::MAX.into()) as i32);
        line.push((px(p3.x), px(p3.y)));
        return;
    }
    let mid = |a: Fix, b: Fix| Fix { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
    let (p01, p12, p23) = (mid(p0, p1), mid(p1, p2), mid(p2, p3));
    let (p012, p123) = (mid(p01, p12), mid(p12, p23));
    let p0123 = mid(p012, p123);
    subdivide(line, [p0, p01, p012, p0123], depth + 1);
    subdivide(line, [p0123, p123, p23, p3], depth + 1);
}

/// Dash pattern state for a styled line.
#[derive(Debug, Clone)]
pub(crate) struct Dash {
    lengths: Vec<u32>,
    total: u64,
    gap_first: bool,
    index: usize,
    used: u32,
}

impl Dash {
    /// The dash pattern of `attr`, or `None` for a solid line.
    pub(crate) fn new(attr: &LineAttr) -> Option<Self> {
        if attr.flags & line_flags::STYLED == 0 {
            return None;
        }
        let mut lengths: Vec<u32> = attr.style.iter().map(|&v| fix_to_int(v).clamp(0, 255) as u32).collect();
        // With an odd count, dashes and gaps swap on every repetition.
        if lengths.len() % 2 == 1 {
            lengths.extend_from_within(..);
        }
        let total = lengths.iter().map(|&l| u64::from(l)).sum();
        (total > 0).then_some(Self {
            lengths,
            total,
            gap_first: attr.flags & line_flags::START_WITH_GAP != 0,
            index: 0,
            used: 0,
        })
    }

    pub(crate) fn restart(&mut self) {
        self.index = 0;
        self.used = 0;
    }

    /// Whether the current pixel is drawn; moves on by one pixel.
    fn next(&mut self) -> bool {
        while self.used >= self.lengths[self.index] {
            self.used = 0;
            self.index = (self.index + 1) % self.lengths.len();
        }
        self.used += 1;
        self.index.is_multiple_of(2) != self.gap_first
    }

    fn skip(&mut self, n: u64) {
        let mut n = n % self.total;
        while n > 0 {
            let left = u64::from(self.lengths[self.index] - self.used.min(self.lengths[self.index]));
            if n < left {
                self.used += n as u32;
                return;
            }
            n -= left;
            self.used = 0;
            self.index = (self.index + 1) % self.lengths.len();
        }
    }
}

/// Calls `plot` for every pixel of a polyline inside `clip`.
pub(crate) fn polyline(
    points: &[(i32, i32)],
    clip: &Rect,
    mut dash: Option<&mut Dash>,
    plot: &mut impl FnMut(i32, i32),
) {
    if let Some(d) = dash.as_deref_mut() {
        d.restart();
    }
    for w in points.windows(2) {
        segment(w[0], w[1], clip, dash.as_deref_mut(), plot);
    }
}

/// A Bresenham line from `a` to `b`, leaving out `b`. On a tie the minor axis
/// steps at once when the major axis increases and one pixel later when it
/// decreases (X11's default bias), as in the reference client.
fn segment(a: (i32, i32), b: (i32, i32), clip: &Rect, mut dash: Option<&mut Dash>, plot: &mut impl FnMut(i32, i32)) {
    let (x1, y1, x2, y2) = (i64::from(a.0), i64::from(a.1), i64::from(b.0), i64::from(b.1));
    let (adx, ady) = ((x2 - x1).abs(), (y2 - y1).abs());
    let (sx, sy) = (if x2 < x1 { -1 } else { 1 }, if y2 < y1 { -1 } else { 1 });
    let x_major = adx > ady;
    let (len, dmin, maj0, min0, smaj, smin) =
        if x_major { (adx, ady, x1, y1, sx, sy) } else { (ady, adx, y1, x1, sy, sx) };
    if len == 0 {
        return;
    }
    let bias = i64::from(smaj < 0);
    let (lo, hi, mlo, mhi) = if x_major {
        (clip.left, clip.right, clip.top, clip.bottom)
    } else {
        (clip.top, clip.bottom, clip.left, clip.right)
    };
    let (lo, hi, mlo, mhi) = (i64::from(lo), i64::from(hi), i64::from(mlo), i64::from(mhi));
    // Steps whose major coordinate lies inside the clip.
    let (first, last) = if smaj > 0 { (lo - maj0, hi - 1 - maj0) } else { (maj0 - (hi - 1), maj0 - lo) };
    let (first, last) = (first.max(0), last.min(len - 1));
    if first > last {
        if let Some(d) = dash {
            d.skip(len as u64);
        }
        return;
    }
    if let Some(d) = dash.as_deref_mut() {
        d.skip(first as u64);
    }
    for i in first..=last {
        let on = dash.as_deref_mut().is_none_or(Dash::next);
        let minor = min0 + smin * ((2 * dmin * i + len - bias) / (2 * len));
        if on && minor >= mlo && minor < mhi {
            let major = maj0 + smaj * i;
            let (x, y) = if x_major { (major, minor) } else { (minor, major) };
            plot(x as i32, y as i32);
        }
    }
    if let Some(d) = dash {
        d.skip((len - 1 - last) as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(points: &[(i32, i32)], dash: Option<&mut Dash>) -> Vec<(i32, i32)> {
        let mut out = Vec::new();
        polyline(points, &Rect::new(-100, -100, 100, 100), dash, &mut |x, y| out.push((x, y)));
        out
    }

    fn fix(x: i32, y: i32) -> PointFix {
        PointFix { x: x << 4, y: y << 4 }
    }

    #[test]
    fn rounding_matches_reference() {
        assert_eq!(fix_to_int(0x18), 1); // 1.5 rounds down
        assert_eq!(fix_to_int(0x19), 2);
        assert_eq!(fix_to_int(-0x18), -2); // -1.5 = -2 + 0.5
        assert_eq!(fix_to_int(-0x17), -1);
    }

    #[test]
    fn lines_leave_out_the_end_point() {
        assert_eq!(pixels(&[(0, 0), (3, 0)], None), vec![(0, 0), (1, 0), (2, 0)]);
        assert_eq!(pixels(&[(0, 0), (0, -2)], None), vec![(0, 0), (0, -1)]);
        assert!(pixels(&[(5, 5), (5, 5)], None).is_empty());
        assert!(pixels(&[(5, 5)], None).is_empty());
    }

    #[test]
    fn bresenham_ties_follow_the_x11_bias() {
        // Ties step along the minor axis early when the major axis grows, late when it shrinks.
        assert_eq!(pixels(&[(0, 0), (4, 2)], None), vec![(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(pixels(&[(4, 2), (0, 0)], None), vec![(4, 2), (3, 2), (2, 1), (1, 1)]);
        assert_eq!(pixels(&[(0, 0), (2, 4)], None), vec![(0, 0), (1, 1), (1, 2), (2, 3)]);
    }

    #[test]
    fn clipping_keeps_the_same_pixels() {
        let full = pixels(&[(-7, -3), (40, 9)], None);
        let clip = Rect::new(0, 0, 20, 5);
        let mut clipped = Vec::new();
        polyline(&[(-7, -3), (40, 9)], &clip, None, &mut |x, y| clipped.push((x, y)));
        let expected: Vec<_> = full.into_iter().filter(|&(x, y)| (0..20).contains(&x) && (0..5).contains(&y)).collect();
        assert_eq!(clipped, expected);
        // A far-away line costs only the clipped part.
        let mut n = 0;
        polyline(&[(-1 << 28, 2), (1 << 28, 2)], &clip, None, &mut |_, _| n += 1);
        assert_eq!(n, 20);
    }

    #[test]
    fn dashes_continue_across_segments() {
        let attr = LineAttr { flags: line_flags::STYLED, style: vec![2 << 4, 1 << 4] };
        let mut dash = Dash::new(&attr).unwrap();
        let px = pixels(&[(0, 0), (4, 0), (4, 3)], Some(&mut dash));
        assert_eq!(px, vec![(0, 0), (1, 0), (3, 0), (4, 0), (4, 2)]);

        let gap = LineAttr { flags: line_flags::STYLED | line_flags::START_WITH_GAP, style: vec![1 << 4, 2 << 4] };
        let mut dash = Dash::new(&gap).unwrap();
        assert_eq!(pixels(&[(0, 0), (6, 0)], Some(&mut dash)), vec![(1, 0), (2, 0), (4, 0), (5, 0)]);

        // Odd counts alternate: on 1, off 1, on 1 | off 1, on 1, off 1.
        let odd = LineAttr { flags: line_flags::STYLED, style: vec![1 << 4; 3] };
        let mut dash = Dash::new(&odd).unwrap();
        assert_eq!(pixels(&[(0, 0), (7, 0)], Some(&mut dash)), vec![(0, 0), (2, 0), (4, 0), (6, 0)]);
    }

    #[test]
    fn dashes_stay_in_step_when_clipped() {
        let attr = LineAttr { flags: line_flags::STYLED, style: vec![3 << 4, 2 << 4] };
        let mut dash = Dash::new(&attr).unwrap();
        let full: Vec<_> = pixels(&[(0, 0), (30, 0)], Some(&mut dash)).into_iter().filter(|p| p.0 >= 7).collect();
        let mut clipped = Vec::new();
        polyline(&[(0, 0), (30, 0)], &Rect::new(7, 0, 100, 1), Some(&mut dash), &mut |x, y| clipped.push((x, y)));
        assert_eq!(clipped, full);
    }

    #[test]
    fn path_segments_and_closing() {
        let seg = |flags, points: Vec<PointFix>| PathSegment { flags, points };
        let path = [
            seg(path_flags::BEGIN, vec![fix(0, 0), fix(4, 0)]),
            seg(path_flags::END | path_flags::CLOSE, vec![fix(4, 4)]),
            seg(path_flags::BEGIN | path_flags::END, vec![fix(9, 9), fix(9, 12)]),
        ];
        let lines = polylines(&path).unwrap();
        assert_eq!(lines, vec![vec![(0, 0), (4, 0), (4, 4), (0, 0)], vec![(9, 9), (9, 12)]]);
    }

    #[test]
    fn bezier_is_flattened_and_bounded() {
        let seg = |flags, points: Vec<PointFix>| PathSegment { flags, points };
        let path = [
            seg(path_flags::BEGIN, vec![fix(0, 0)]),
            seg(path_flags::BEZIER | path_flags::END, vec![fix(0, 10), fix(10, 10), fix(10, 0)]),
        ];
        let line = &polylines(&path).unwrap()[0];
        assert_eq!((line[0], *line.last().unwrap()), ((0, 0), (10, 0)));
        assert!(line.len() > 4 && line.len() < 64, "{}", line.len());
        assert!(line.iter().all(|&(x, y)| (0..=10).contains(&x) && (0..=8).contains(&y)));
        // A degenerate curve does not recurse forever.
        let dot = [seg(path_flags::BEGIN | path_flags::BEZIER, vec![fix(1, 1), fix(1, 1), fix(1, 1), fix(1, 1)])];
        assert_eq!(polylines(&dot).unwrap(), vec![vec![(1, 1), (1, 1)]]);
    }
}
