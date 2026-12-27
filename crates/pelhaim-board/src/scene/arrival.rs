//! M3b: the arrival card (spec §8.1), in the pixel font beside the stop a train reached.

use pelhaim_core::{Snapshot, StationId, sanitize_line, truncate_chars};

use super::{Hit, Layout, OVERLAY_K, Ov, Scene, SceneInput, pad};
use crate::font::{Cut, text_width};
use crate::input::ArrivalCard;
use crate::scene::review::brief_text;

/// Answer 1(b): a card shows for 5 s.
pub const ARRIVAL_S: f64 = 5.0;
/// Cards shown at once, newest on top (proposal).
pub const MAX_CARDS: usize = 3;
/// Spec §8.1 wording.
pub const CLICK: &str = "click to review";
const TITLE_CHARS: usize = 28;
const PAD: f32 = 5.0;
const ROW: f32 = 10.0;
const GAP: f32 = 8.0;

/// Its lines: the title, `+12 −3 in 4 files` for a planned stop with a brief (answer 5(a):
/// never for an observed one), and "click to review".
pub fn card_lines(snap: &Snapshot, station: StationId) -> Vec<String> {
    let Some(st) = snap.stations.get(&station) else {
        return Vec::new();
    };
    let mut out = vec![truncate_chars(&sanitize_line(&st.title), TITLE_CHARS)];
    if st.plan.is_some()
        && let Some(b) = &st.review
    {
        out.push(brief_text(b));
    }
    out.push(CLICK.into());
    out
}

/// Whether `card` still shows at `now_s`.
pub fn live(card: &ArrivalCard, now_s: f64) -> bool {
    now_s - card.at_s < ARRIVAL_S
}

/// The stop's centre in screen units, where the live layout draws it.
fn station_at(inp: &SceneInput, layout: &Layout, station: StationId) -> Option<(f32, f32)> {
    let v = inp.view.view();
    layout.geoms.iter().find_map(|g| {
        let i = g.stops.stations.iter().position(|s| *s == station)?;
        let (x, y) = g.station_xy(i);
        Some((v.x(x), v.y(y)))
    })
}

/// No slide in or out, so `motion = "reduced"` changes nothing here.
pub fn draw(out: &mut Scene, inp: &SceneInput, layout: &Layout) {
    let ov = Ov::new(inp);
    let p = ov.p;
    let shown: Vec<&ArrivalCard> = inp
        .view
        .arrivals
        .iter()
        .filter(|c| live(c, inp.now_s))
        .collect();
    let skip = shown.len().saturating_sub(MAX_CARDS);
    for card in shown.into_iter().skip(skip) {
        let lines = card_lines(inp.snap, card.station);
        let Some((sx, sy)) = station_at(inp, layout, card.station) else {
            continue;
        };
        if lines.is_empty() {
            continue;
        }
        let w = lines
            .iter()
            .map(|l| text_width(l, Cut::C5x7, 1.0))
            .fold(0.0, f32::max)
            + 2.0 * PAD;
        let h = lines.len() as f32 * ROW + 2.0 * PAD - 3.0;
        let (ax, ay) = (sx / OVERLAY_K, sy / OVERLAY_K);
        let r = crate::display::R {
            x: (ax + GAP).min(ov.w - w).max(0.0),
            y: (ay - GAP - h).max(0.0),
            w,
            h,
        };
        ov.rect(&mut out.list, r, p.frame_navy);
        ov.outline(&mut out.list, r, 1.0, p.frame_dash);
        for (i, l) in lines.iter().enumerate() {
            let color = if i + 1 == lines.len() {
                p.wait
            } else {
                p.label
            };
            ov.text(
                &mut out.list,
                l,
                r.x + PAD,
                r.y + PAD + i as f32 * ROW,
                Cut::C5x7,
                color,
            );
        }
        ov.hit(out, pad(r, 1.0), Hit::Arrival(card.station));
    }
}
