use glyphon::cosmic_text::{FeatureTag, FontFeatures};
use glyphon::{
    Attrs, Buffer, Cache, Color, Family, FontSystem, Metrics, PrepareError, RenderError,
    Resolution, Shaping, SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport, Wrap,
    fontdb,
};
use pelhaim_board::TEXT_LINE;

use crate::tessellate::TextItem;

pub const BUNDLED_FAMILY: &str = "JetBrains Mono";
const BUNDLED: &[u8] =
    include_bytes!("../../../assets/font/jetbrains-mono/JetBrainsMono-Regular.ttf");

/// Goldens and offscreen renders load the bundled font only, so macOS and Linux CI draw the
/// same glyphs; the live window adds the system fonts as fallback (spec §4).
pub fn font_system(system_fonts: bool) -> FontSystem {
    let mut fs = if system_fonts {
        FontSystem::new()
    } else {
        let mut db = fontdb::Database::new();
        db.set_sans_serif_family(BUNDLED_FAMILY);
        FontSystem::new_with_locale_and_db("en-US".into(), db)
    };
    let db = fs.db_mut();
    db.load_font_data(BUNDLED.to_vec());
    db.set_monospace_family(BUNDLED_FAMILY);
    fs
}

pub fn shape(fs: &mut FontSystem, item: &TextItem) -> Buffer {
    let mut buf = Buffer::new(fs, Metrics::new(item.size, item.size * TEXT_LINE));
    buf.set_wrap(Wrap::None);
    buf.set_size(None, None);
    let family = if item.mono {
        Family::Name(BUNDLED_FAMILY)
    } else {
        Family::SansSerif
    };
    // A review must show the characters written: JetBrains Mono's ligatures would draw `->`
    // as an arrow and `!=` as `≠`.
    let mut plain = FontFeatures::new();
    for tag in [
        FeatureTag::STANDARD_LIGATURES,
        FeatureTag::CONTEXTUAL_LIGATURES,
        FeatureTag::CONTEXTUAL_ALTERNATES,
        FeatureTag::DISCRETIONARY_LIGATURES,
    ] {
        plain.disable(tag);
    }
    buf.set_text(
        &item.text,
        &Attrs::new().family(family).font_features(plain),
        Shaping::Advanced,
        None,
    );
    buf.shape_until_scroll(fs, false);
    buf
}

/// glyphon state shared by every text layer of a frame: one atlas, one `TextRenderer` per
/// layer, so each layer can be drawn between the quad batches around it.
pub struct TextLayers {
    fonts: FontSystem,
    swash: SwashCache,
    atlas: TextAtlas,
    viewport: Viewport,
    renderers: Vec<TextRenderer>,
    multisample: wgpu::MultisampleState,
}

impl TextLayers {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        samples: u32,
        system_fonts: bool,
    ) -> TextLayers {
        let cache = Cache::new(device);
        TextLayers {
            fonts: font_system(system_fonts),
            swash: SwashCache::new(),
            atlas: TextAtlas::new(device, queue, &cache, format),
            viewport: Viewport::new(device, &cache),
            renderers: Vec::new(),
            multisample: wgpu::MultisampleState {
                count: samples,
                ..Default::default()
            },
        }
    }

    /// Lays out and uploads every layer; layer `i` is then drawn by `render(i, …)`.
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        viewport_px: (u32, u32),
        layers: &[&[TextItem]],
    ) -> Result<(), PrepareError> {
        self.viewport.update(
            queue,
            Resolution {
                width: viewport_px.0,
                height: viewport_px.1,
            },
        );
        while self.renderers.len() < layers.len() {
            self.renderers.push(TextRenderer::new(
                &mut self.atlas,
                device,
                self.multisample,
                None,
            ));
        }
        for (renderer, items) in self.renderers.iter_mut().zip(layers) {
            let buffers: Vec<Buffer> = items.iter().map(|it| shape(&mut self.fonts, it)).collect();
            let areas = items.iter().zip(&buffers).map(|(it, buffer)| {
                let [r, g, b, a] = it.color.0;
                TextArea {
                    buffer,
                    left: it.left,
                    top: it.top,
                    scale: it.scale,
                    bounds: TextBounds {
                        left: it.bounds[0] as i32,
                        top: it.bounds[1] as i32,
                        right: it.bounds[2] as i32,
                        bottom: it.bounds[3] as i32,
                    },
                    default_color: Color::rgba(r, g, b, a),
                    custom_glyphs: &[],
                }
            });
            renderer.prepare(
                device,
                queue,
                &mut self.fonts,
                &mut self.atlas,
                &self.viewport,
                areas,
                &mut self.swash,
            )?;
        }
        Ok(())
    }

    pub fn render(&self, layer: usize, pass: &mut wgpu::RenderPass<'_>) -> Result<(), RenderError> {
        match self.renderers.get(layer) {
            Some(r) => r.render(&self.atlas, &self.viewport, pass),
            None => Ok(()),
        }
    }

    pub fn trim(&mut self) {
        self.atlas.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pelhaim_board::{MONO_ADVANCE, Rgba};

    #[test]
    fn mono_advance_matches_bundled_font() {
        let mut fs = font_system(false);
        for mono in [true, false] {
            let item = TextItem {
                text: "Mi0 -+−".into(),
                left: 0.0,
                top: 0.0,
                scale: 1.0,
                size: 100.0,
                bounds: [0, 0, 1000, 1000],
                color: Rgba([0, 0, 0, 255]),
                mono,
            };
            let buf = shape(&mut fs, &item);
            let w: f32 = buf.layout_runs().map(|r| r.line_w).sum();
            let want = 7.0 * MONO_ADVANCE * 100.0;
            assert!((w - want).abs() < 0.5, "mono={mono}: {w} vs {want}");
        }
    }
}
