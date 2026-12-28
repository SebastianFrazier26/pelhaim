pub mod a11y;
pub mod cards;
pub mod cmdpal;
pub mod color;
pub mod console_cmd;
pub mod display;
pub mod font;
pub mod input;
pub mod palette;
pub mod scene;
pub mod textinput;
pub mod train_view;
pub mod view;

pub use a11y::{A11yNode, A11yRole, a11y_tree, a11y_tree_with};
pub use cards::{CardRow, Mark, parse_cards};
pub use color::{Rgba, oklab_l, oklab_mute};
pub use console_cmd::{ConsoleCmd, parse_console};
pub use display::{DisplayList, MONO_ADVANCE, P, Prim, R, TEXT_LINE, TextStyle};
pub use input::{
    ArrivalCard, Compose, InsetState, Mods, PopupState, ReviewTab, ReviewView, UiAction, UiInput,
    UiKey, ViewState, clamp_review, log_push, log_since, next_arrival_expiry, on_input,
    open_stop_review, reviewable, sync, sync_arrivals,
};
pub use palette::{
    BlockState, LineColor, Palette, PaletteKind, assign_line_colors, block_color, line_color,
    line_rgba, palette, parse_line_color,
};
pub use scene::{
    AlertButton, Hit, InsetAction, Layout, LineBox, LineGeom, LineStops, LineTrain, Scene,
    SceneInput, board_layout, build_board, build_overlays, build_scene, line_stops, line_train_of,
    line_trains, state_rank, state_words, tag_rect, tag_text,
};
pub use textinput::TextInput;
pub use train_view::{
    Panel, TrainView, TvAct, clamp_train_view, close_train_view, open_train_view, train_view_target,
};
pub use view::{View, fit};
