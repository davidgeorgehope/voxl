//! The host's own cursor drawn into the video (Windows: --show-cursor, or the "hc"
//! command at run time). Normally clients draw the cursor themselves at their own
//! pointer, but a mouse or trackpad attached to the host moves a cursor the viewer
//! can't see. The cursor goes onto the frame the encoder reads, never onto the
//! captured desktop image, and the pixels under it are put back from that image
//! before it is drawn again, so it leaves no trail.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Arc;

/// A cursor image as straight (not premultiplied) RGBA, with its hotspot.
#[derive(Debug, PartialEq, Eq)]
pub struct Shape {
    pub w: usize,
    pub h: usize,
    pub hx: i32,
    pub hy: i32,
    pub rgba: Vec<u8>,
}

/// An area of the frame as (x0, y0, x1, y1), exclusive ends.
pub type Rect = (u32, u32, u32, u32);

/// The cursor image's top-left corner in frame pixels: the pointer position on the
/// virtual desktop, less the display's origin and the hotspot.
pub fn top_left(shape: &Shape, pos: (i32, i32), origin: (i32, i32)) -> (i32, i32) {
    (pos.0 - origin.0 - shape.hx, pos.1 - origin.1 - shape.hy)
}

/// The part of a `w` x `h` image at `at` that lies inside a `fw` x `fh` frame.
pub fn clip(at: (i32, i32), w: usize, h: usize, fw: u32, fh: u32) -> Option<Rect> {
    let x0 = at.0.max(0) as i64;
    let y0 = at.1.max(0) as i64;
    let x1 = (at.0 as i64 + w as i64).min(fw as i64);
    let y1 = (at.1 as i64 + h as i64).min(fh as i64);
    (x1 > x0 && y1 > y0).then_some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
}

/// Alpha-blends `shape` with its top-left at `at` onto a BGRA frame (`stride` bytes
/// per row, `fw` x `fh` pixels), clipped to the frame. Returns the area drawn.
pub fn blend(
    frame: &mut [u8],
    stride: usize,
    fw: u32,
    fh: u32,
    shape: &Shape,
    at: (i32, i32),
) -> Option<Rect> {
    if shape.rgba.len() < shape.w * shape.h * 4 {
        return None;
    }
    let r = clip(at, shape.w, shape.h, fw, fh)?;
    let (x0, y0, x1, y1) = r;
    for y in y0..y1 {
        let sy = (y as i64 - at.1 as i64) as usize;
        for x in x0..x1 {
            let sx = (x as i64 - at.0 as i64) as usize;
            let s = &shape.rgba[(sy * shape.w + sx) * 4..][..4];
            let a = s[3] as u32;
            if a == 0 {
                continue;
            }
            let o = y as usize * stride + x as usize * 4;
            let Some(d) = frame.get_mut(o..o + 4) else {
                continue;
            };
            // Frame bytes are B, G, R, X; the cursor's are R, G, B, A.
            for (di, si) in [(0, 2), (1, 1), (2, 0)] {
                d[di] = ((s[si] as u32 * a + d[di] as u32 * (255 - a) + 127) / 255) as u8;
            }
        }
    }
    Some(r)
}

/// Copies area `r` from `src` into `dst`, both BGRA with `stride` bytes per row.
pub fn restore(dst: &mut [u8], src: &[u8], stride: usize, r: Rect) {
    let (x0, y0, x1, y1) = r;
    let (a, len) = (x0 as usize * 4, (x1 - x0) as usize * 4);
    for y in y0 as usize..y1 as usize {
        let o = y * stride + a;
        if o + len <= dst.len() && o + len <= src.len() {
            dst[o..o + len].copy_from_slice(&src[o..o + len]);
        }
    }
}

/// The argument of "hc,1" / "hc,0": draw the host cursor into the video, or not.
pub fn parse_toggle(rest: &str) -> Option<bool> {
    match rest.trim() {
        "1" | "on" | "true" => Some(true),
        "0" | "off" | "false" => Some(false),
        _ => None,
    }
}

/// A cursor to draw: its image and top-left corner in frame pixels.
pub type Placed = (Arc<Shape>, (i32, i32));

/// What the capturer has drawn and what it should draw next.
#[derive(Default)]
pub struct Overlay {
    want: Option<Placed>,
    drawn: Option<Rect>,
}

impl Overlay {
    /// Sets the cursor to draw, or none. Returns the areas that change, the old and the
    /// new, for the damage bookkeeping.
    pub fn set(&mut self, want: Option<Placed>, fw: u32, fh: u32) -> Vec<Rect> {
        let same = match (&self.want, &want) {
            (None, None) => true,
            (Some((a, p)), Some((b, q))) => Arc::ptr_eq(a, b) && p == q,
            _ => false,
        };
        if same {
            return Vec::new();
        }
        let mut damage: Vec<Rect> = self.drawn.into_iter().collect();
        if let Some((s, at)) = &want {
            damage.extend(clip(*at, s.w, s.h, fw, fh));
        }
        self.want = want;
        damage
    }

    /// Puts back the pixels under the last cursor from `src` (the captured desktop)
    /// and draws the current one. Drawing again over the same frame gives the same
    /// pixels, so it can run after every grab.
    pub fn draw(&mut self, frame: &mut [u8], src: &[u8], stride: usize, fw: u32, fh: u32) {
        if let Some(r) = self.drawn.take() {
            restore(frame, src, stride, r);
        }
        if let Some((s, at)) = &self.want {
            self.drawn = blend(frame, stride, fw, fh, s, *at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(w: usize, h: usize, hx: i32, hy: i32, rgba: [u8; 4]) -> Arc<Shape> {
        Arc::new(Shape {
            w,
            h,
            hx,
            hy,
            rgba: rgba.repeat(w * h),
        })
    }

    /// A BGRA frame whose pixels all differ, so a misplaced copy shows.
    fn desktop(w: u32, h: u32) -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| [(i % 251) as u8, (i % 241) as u8, (i % 239) as u8, 255])
            .collect()
    }

    fn px(f: &[u8], stride: usize, x: usize, y: usize) -> [u8; 4] {
        f[y * stride + x * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn hotspot_and_origin_offset() {
        let s = shape(4, 4, 1, 2, [0; 4]);
        // Pointer at (110, 220) on a display whose origin is (100, 200).
        assert_eq!(top_left(&s, (110, 220), (100, 200)), (9, 18));
        // A display left of the primary one has a negative origin.
        assert_eq!(top_left(&s, (-1910, 5), (-1920, 0)), (9, 3));
    }

    #[test]
    fn blends_opaque_transparent_and_half() {
        let (w, h) = (4u32, 4u32);
        let stride = w as usize * 4;
        let mut f = vec![0u8; stride * h as usize];
        // Opaque red: B, G, R in the frame.
        blend(
            &mut f,
            stride,
            w,
            h,
            &shape(1, 1, 0, 0, [255, 0, 0, 255]),
            (0, 0),
        );
        assert_eq!(px(&f, stride, 0, 0), [0, 0, 255, 0]);
        // Fully transparent: untouched.
        blend(
            &mut f,
            stride,
            w,
            h,
            &shape(1, 1, 0, 0, [255, 255, 255, 0]),
            (1, 0),
        );
        assert_eq!(px(&f, stride, 1, 0), [0, 0, 0, 0]);
        // Half-transparent white over black: mid grey.
        blend(
            &mut f,
            stride,
            w,
            h,
            &shape(1, 1, 0, 0, [255, 255, 255, 128]),
            (2, 0),
        );
        assert_eq!(px(&f, stride, 2, 0), [128, 128, 128, 0]);
    }

    #[test]
    fn clips_at_every_edge() {
        let (w, h) = (8u32, 6u32);
        let stride = w as usize * 4;
        let s = shape(4, 4, 0, 0, [255, 255, 255, 255]);
        for (at, want) in [
            ((-2, -3), Some((0, 0, 2, 1))),
            ((6, 4), Some((6, 4, 8, 6))),
            ((-4, 0), None),
            ((8, 0), None),
            ((0, 6), None),
            ((2, 1), Some((2, 1, 6, 5))),
        ] {
            let mut f = vec![0u8; stride * h as usize];
            assert_eq!(blend(&mut f, stride, w, h, &s, at), want, "at {at:?}");
            let lit = f.chunks_exact(4).filter(|p| p[0] == 255).count();
            let area = want.map_or(0, |(x0, y0, x1, y1)| (x1 - x0) * (y1 - y0));
            assert_eq!(lit as u32, area, "at {at:?}");
        }
    }

    #[test]
    fn moving_leaves_no_trail() {
        let (w, h) = (32u32, 24u32);
        let stride = w as usize * 4;
        let src = desktop(w, h);
        let mut frame = src.clone();
        let mut o = Overlay::default();
        let s = shape(5, 7, 1, 1, [10, 200, 30, 180]);
        let mut at = (0, 0);
        for (i, p) in [(3, 4), (4, 4), (20, 2), (30, 22), (-2, -3), (10, 10)]
            .into_iter()
            .enumerate()
        {
            at = top_left(&s, p, (0, 0));
            let dmg = o.set(Some((s.clone(), at)), w, h);
            assert!(i == 0 || dmg.len() == 2, "old and new areas at step {i}");
            o.draw(&mut frame, &src, stride, w, h);
        }
        // Everything outside the last cursor is the desktop again.
        let r = clip(at, s.w, s.h, w, h).unwrap();
        for y in 0..h {
            for x in 0..w {
                let inside = x >= r.0 && x < r.2 && y >= r.1 && y < r.3;
                let same = px(&frame, stride, x as usize, y as usize)
                    == px(&src, stride, x as usize, y as usize);
                assert_eq!(!inside, same, "({x}, {y})");
            }
        }
        // Turning it off puts the desktop back exactly.
        assert_eq!(o.set(None, w, h), vec![r]);
        o.draw(&mut frame, &src, stride, w, h);
        assert_eq!(frame, src);
    }

    #[test]
    fn redrawing_does_not_darken_soft_edges() {
        let (w, h) = (8u32, 8u32);
        let stride = w as usize * 4;
        let src = desktop(w, h);
        let mut frame = src.clone();
        let mut o = Overlay::default();
        o.set(Some((shape(3, 3, 0, 0, [0, 0, 0, 100]), (2, 2))), w, h);
        o.draw(&mut frame, &src, stride, w, h);
        let once = frame.clone();
        o.draw(&mut frame, &src, stride, w, h);
        o.draw(&mut frame, &src, stride, w, h);
        assert_eq!(frame, once);
    }

    #[test]
    fn unchanged_cursor_damages_nothing() {
        let (w, h) = (10u32, 10u32);
        let stride = w as usize * 4;
        let src = vec![0u8; stride * h as usize];
        let mut frame = src.clone();
        let mut o = Overlay::default();
        let s = shape(2, 2, 0, 0, [1, 2, 3, 255]);
        assert_eq!(o.set(Some((s.clone(), (1, 1))), w, h), vec![(1, 1, 3, 3)]);
        o.draw(&mut frame, &src, stride, w, h);
        assert!(o.set(Some((s, (1, 1))), w, h).is_empty());
        assert_eq!(o.set(None, w, h), vec![(1, 1, 3, 3)]);
        assert!(o.set(None, w, h).is_empty());
    }

    #[test]
    fn parses_hc_argument() {
        assert_eq!(parse_toggle("1"), Some(true));
        assert_eq!(parse_toggle("0"), Some(false));
        assert_eq!(parse_toggle(" on "), Some(true));
        assert_eq!(parse_toggle("false"), Some(false));
        assert_eq!(parse_toggle(""), None);
        assert_eq!(parse_toggle("2"), None);
    }
}
