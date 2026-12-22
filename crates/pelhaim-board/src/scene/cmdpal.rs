use super::{Hit, Ov, Scene, SceneInput, popup};
use crate::cmdpal::{empty_text, entries, title};
use crate::display::R;
use crate::font::Cut;
use pelhaim_core::truncate_chars;

const W: f32 = 360.0;
const ROW: f32 = 12.0;
const MAX_ROWS: usize = 12;
const HIGHLIGHT_ALPHA: f32 = 0.35;

pub fn draw(out: &mut Scene, inp: &SceneInput) {
    let Some(st) = &inp.view.cmd_palette else {
        return;
    };
    let ov = Ov::new(inp);
    let p = ov.p;
    let list = entries(inp.snap, st);
    // Keep the highlighted row in view when the list is longer than the frame.
    let first = (st.highlighted + 1).saturating_sub(MAX_ROWS);
    let shown = list.len().clamp(1, MAX_ROWS);
    let w = W.min(ov.w - 20.0);
    let h = 44.0 + shown as f32 * ROW;
    let r = R {
        x: (ov.w - w) / 2.0,
        y: (ov.h * 0.25).max(20.0),
        w,
        h,
    };
    ov.hit(out, popup::frame_extent(r), Hit::Blocker);
    let body = popup::frame(out, &ov, r);
    popup::tab(out, &ov, r, title(&st.stage));
    let x = body.x + 8.0;
    let wc = ov.chars_in(body.w - 16.0, Cut::C5x7);
    let filter = format!("> {}_", st.filter);
    ov.text(&mut out.list, &filter, x, body.y + 8.0, Cut::C5x7, p.label);
    let mut y = body.y + 22.0;
    if list.is_empty() {
        ov.text(
            &mut out.list,
            empty_text(&st.stage),
            x,
            y,
            Cut::C5x7,
            p.done,
        );
        return;
    }
    for (i, e) in list.iter().enumerate().skip(first).take(MAX_ROWS) {
        let rr = R {
            x: body.x + 4.0,
            y: y - 2.0,
            w: body.w - 8.0,
            h: ROW,
        };
        if i == st.highlighted {
            ov.rect(&mut out.list, rr, p.frame_dash.alpha(HIGHLIGHT_ALPHA));
        }
        let label = truncate_chars(&e.label, wc);
        ov.text(&mut out.list, &label, x, y, Cut::C5x7, p.label);
        ov.hit(out, rr, Hit::PaletteRow(i));
        y += ROW;
    }
}
