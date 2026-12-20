//! Pictures in the terminal.

use image::RgbImage;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Frame;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{FilterType, Resize, StatefulImage};

/// Longest wait for a terminal that does not answer at all.
const ANSWER_MILLISECONDS: i32 = 1_000;

/// How this terminal shows pictures.
pub(super) struct Pictures(Picker);

impl Pictures {
    /// Colored half blocks, which every terminal can show.
    pub(super) fn half_blocks() -> Self {
        Self(Picker::halfblocks())
    }

    /// Ask the terminal. Nothing else may read the keys now.
    pub(super) fn ask_terminal() -> Self {
        // To ask through tmux, the library changes a setting of the person.
        if std::env::var_os("TMUX").is_some() {
            return Self::half_blocks();
        }
        let options = QueryStdioOptions {
            timeout_ms: ANSWER_MILLISECONDS,
            ..QueryStdioOptions::default()
        };
        let Ok(mut picker) = Picker::from_query_stdio_with_options(options) else {
            return Self::half_blocks();
        };
        // Herdr says that it is Ghostty and shows pictures in the same way,
        // but it does not answer the question.
        let is_ghostty = std::env::var("TERM_PROGRAM").is_ok_and(|name| name == "ghostty");
        if is_ghostty && picker.protocol_type() == ProtocolType::Halfblocks {
            picker.set_protocol_type(ProtocolType::Kitty);
        }
        Self(picker)
    }

    /// `background` fills the rest of the last row and column.
    pub(super) fn prepare(&mut self, picture: RgbImage, background: Option<Color>) -> Picture {
        self.0.set_background_color(match background {
            Some(Color::Rgb(red, green, blue)) => Some([red, green, blue, u8::MAX]),
            _ => None,
        });
        Picture(self.0.new_resize_protocol(picture.into()))
    }
}

/// A picture in the form that the terminal understands.
pub(super) struct Picture(StatefulProtocol);

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Picture")
    }
}

impl Picture {
    /// Draw it as large as the area allows, but not larger than it is.
    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, area: Rect) -> Result<(), String> {
        let image = StatefulImage::new().resize(Resize::Fit(Some(FilterType::Triangle)));
        frame.render_stateful_widget(image, area, &mut self.0);
        match self.0.last_encoding_result() {
            Some(Err(error)) => Err(error.to_string()),
            Some(Ok(())) | None => Ok(()),
        }
    }
}
