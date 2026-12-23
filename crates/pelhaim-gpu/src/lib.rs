pub mod a11y_bridge;
mod app;
mod icon;
pub mod keymap;
mod offscreen;
mod renderer;
pub mod tessellate;
mod text;

pub use app::{AppOptions, ClickTracker, UiBackend, animating, frame_scene, run_app, text_scale};
pub use offscreen::{adapter_info, render_offscreen};
pub use renderer::Renderer;
pub use tessellate::{
    Batch, Layer, Tessellation, TextItem, Vertex, linear_premul, tessellate, tessellate_layers,
};
