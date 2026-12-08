//! Download the current cover off the render loop and keep only the active cover.

use std::io::{self, Cursor, IsTerminal, Write};
use std::time::{Duration, Instant};

use image::{imageops::FilterType, ImageReader, Limits, RgbImage};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::Frame;
use ratatui_image::picker::cap_parser::{Parser, QueryStdioOptions, Response};
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::{StatefulProtocol, StatefulProtocolType};
use ratatui_image::{Resize, StatefulImage};
use rustix::event::{poll, PollFd, PollFlags};
use tokio::task::JoinHandle;

use crate::api::CatalogApi;
use crate::queue::QueueTrack;

const COVER_SIZE: u32 = 512;
const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArtworkSource {
    Url(String),
    Track(String),
}

#[derive(Debug)]
pub(crate) struct ArtworkLoader {
    client: reqwest::Client,
    catalog: Option<CatalogApi>,
    source: Option<ArtworkSource>,
    task: Option<JoinHandle<Option<RgbImage>>>,
    pub(crate) image: Option<RgbImage>,
    pub(crate) revision: u64,
}

impl ArtworkLoader {
    pub(crate) fn new(catalog: Option<CatalogApi>) -> Option<Self> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .timeout(Duration::from_secs(8))
            .build()
            .ok()?;
        Some(Self {
            client,
            catalog,
            source: None,
            task: None,
            image: None,
            revision: 0,
        })
    }

    pub(crate) async fn update(
        &mut self,
        track: Option<&QueueTrack>,
        developer_token: Option<&str>,
        music_user_token: Option<&str>,
    ) {
        let source = track.and_then(|track| {
            if let Some(url) = &track.artwork_url {
                Some(ArtworkSource::Url(url.clone()))
            } else if self.catalog.is_some()
                && developer_token.is_some()
                && (!track.track_id.starts_with("i.") || music_user_token.is_some())
            {
                Some(ArtworkSource::Track(track.track_id.clone()))
            } else {
                None
            }
        });

        if source != self.source {
            if let Some(task) = self.task.take() {
                task.abort();
            }
            self.image = None;
            self.source = source.clone();

            if let Some(source) = source {
                let client = self.client.clone();
                let catalog = self.catalog.clone();
                let developer_token = developer_token.map(str::to_owned);
                let music_user_token = music_user_token.map(str::to_owned);
                self.task = Some(tokio::spawn(async move {
                    let url = match source {
                        ArtworkSource::Url(url) => url,
                        ArtworkSource::Track(id) => {
                            catalog?
                                .fetch_song_artwork_url(
                                    &id,
                                    developer_token.as_deref()?,
                                    music_user_token.as_deref(),
                                )
                                .await?
                        }
                    };
                    download_cover(&client, &url).await
                }));
            }
        }

        if self.task.as_ref().is_some_and(JoinHandle::is_finished) {
            if let Some(task) = self.task.take() {
                self.image = task.await.ok().flatten();
                self.revision = self.revision.wrapping_add(1);
            }
        }
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.task.is_some()
    }
}

impl Drop for ArtworkLoader {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn download_cover(client: &reqwest::Client, template: &str) -> Option<RgbImage> {
    let size = COVER_SIZE.to_string();
    let url = template
        .replace("{w}", &size)
        .replace("{h}", &size)
        .replace("{f}", "jpg");
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_DOWNLOAD_BYTES - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    tokio::task::spawn_blocking(move || decode_cover(&bytes))
        .await
        .ok()
        .flatten()
}

fn decode_cover(bytes: &[u8]) -> Option<RgbImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let cover = if decoded.width().max(decoded.height()) > COVER_SIZE {
        decoded
            .resize(COVER_SIZE, COVER_SIZE, FilterType::Triangle)
            .into_rgb8()
    } else {
        decoded.into_rgb8()
    };
    (cover.width() > 0 && cover.height() > 0).then_some(cover)
}

/// Keep the encoded cover across draws so elapsed-time updates only redraw text.
pub(crate) struct CoverRenderer {
    picker: Option<Picker>,
    encoded: Option<(u64, StatefulProtocol)>,
    text_cover: Option<(u64, Buffer)>,
}

impl CoverRenderer {
    pub(crate) fn detect() -> Self {
        Self {
            picker: detect_picker(),
            encoded: None,
            text_cover: None,
        }
    }

    pub(crate) fn is_native(&self) -> bool {
        self.picker
            .as_ref()
            .is_some_and(|picker| picker.protocol_type() != ProtocolType::Halfblocks)
    }

    pub(crate) fn graphics_label(&self) -> &'static str {
        match self.picker.as_ref().map(Picker::protocol_type) {
            Some(ProtocolType::Kitty) => "Terminal graphics: Kitty",
            Some(ProtocolType::Sixel) => "Terminal graphics: Sixel",
            Some(ProtocolType::Iterm2) => "Terminal graphics: iTerm2",
            _ => "Terminal graphics: text only",
        }
    }

    pub(crate) fn forget(&mut self) -> Option<u32> {
        match self.encoded.take()?.1.protocol_type_owned() {
            StatefulProtocolType::Kitty(kitty) => Some(kitty.unique_id),
            _ => None,
        }
    }

    pub(crate) fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        image: &RgbImage,
        revision: u64,
    ) -> bool {
        if area.is_empty() || !self.is_native() {
            return false;
        }
        let Some(picker) = self.picker.as_ref() else {
            return false;
        };
        if self
            .encoded
            .as_ref()
            .is_none_or(|(cached, _)| *cached != revision)
        {
            self.encoded = Some((revision, picker.new_resize_protocol(image.clone().into())));
        }
        let Some((_, protocol)) = &mut self.encoded else {
            return false;
        };
        let resize = Resize::Scale(Some(FilterType::Lanczos3));
        let size = protocol.size_for(resize.clone(), area);
        let width = size.width.min(area.width);
        let height = size.height.min(area.height);
        if width == 0 || height == 0 {
            return false;
        }
        let cover = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        frame.render_stateful_widget(StatefulImage::new().resize(resize), cover, protocol);
        protocol
            .last_encoding_result()
            .is_none_or(|result| result.is_ok())
    }

    pub(crate) fn render_text_cover(
        &mut self,
        image: &RgbImage,
        revision: u64,
        area: Rect,
        buffer: &mut Buffer,
    ) {
        if self
            .text_cover
            .as_ref()
            .is_none_or(|(cached, cover)| *cached != revision || cover.area != area)
        {
            let mut cover = Buffer::empty(area);
            render_cover(image, area, &mut cover);
            self.text_cover = Some((revision, cover));
        }
        if let Some((_, cover)) = &self.text_cover {
            buffer.merge(cover);
        }
    }
}

fn detect_picker() -> Option<Picker> {
    // The multiplexer may require a separately configured graphics passthrough.
    let term = std::env::var("TERM").unwrap_or_default();
    if term == "dumb"
        || term.starts_with("tmux")
        || std::env::var_os("TMUX").is_some()
        || std::env::var("TERM_PROGRAM").is_ok_and(|program| program == "tmux")
    {
        return None;
    }
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    if !stdin.is_terminal() || !stdout.is_terminal() {
        return None;
    }

    let query = Parser::query(
        false,
        QueryStdioOptions {
            text_sizing_protocol: false,
        },
    );
    stdout.write_all(query.as_bytes()).ok()?;
    stdout.flush().ok()?;

    // Probe before the key reader starts. Poll directly so a terminal that
    // never replies cannot leave a reader competing with key events.
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut parser = Parser::new();
    let mut protocol = ProtocolType::Halfblocks;
    let mut cell_size = None;
    let mut input = [0; 128];
    'query: loop {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32;
        let mut fd = [PollFd::new(&stdin, PollFlags::IN)];
        if remaining == 0 || poll(&mut fd, remaining).ok()? == 0 {
            break;
        }
        let count = rustix::io::read(&stdin, &mut input).ok()?;
        if count == 0 {
            break;
        }
        for byte in &input[..count] {
            for response in parser.push(char::from(*byte)) {
                match response {
                    Response::Kitty => protocol = ProtocolType::Kitty,
                    Response::Sixel if protocol != ProtocolType::Kitty => {
                        protocol = ProtocolType::Sixel
                    }
                    Response::CellSize(Some(size)) => cell_size = Some(size),
                    Response::Status => break 'query,
                    _ => {}
                }
            }
        }
    }

    let cell_size = cell_size.or_else(|| {
        let size = crossterm::terminal::window_size().ok()?;
        let width = size.width.checked_div(size.columns)?;
        let height = size.height.checked_div(size.rows)?;
        (width > 0 && height > 0).then_some((width, height))
    });
    let mut picker = Picker::from_fontsize(cell_size.unwrap_or((1, 2)));
    if cell_size.is_none() || picker.protocol_type() != ProtocolType::Iterm2 {
        picker.set_protocol_type(if cell_size.is_some() {
            protocol
        } else {
            ProtocolType::Halfblocks
        });
    }
    Some(picker)
}

/// Draw two vertically adjacent image pixels in a single true-color cell.
pub(crate) fn render_cover(image: &RgbImage, area: Rect, buffer: &mut Buffer) {
    if area.is_empty() {
        return;
    }
    let pixels = image::imageops::resize(
        image,
        u32::from(area.width),
        u32::from(area.height) * 2,
        FilterType::Triangle,
    );
    for row in 0..area.height {
        for col in 0..area.width {
            let x = u32::from(col);
            let top = u32::from(row) * 2;
            let color = |y| {
                let [r, g, b] = pixels.get_pixel(x, y).0;
                Color::Rgb(r, g, b)
            };
            if let Some(cell) = buffer.cell_mut((area.x + col, area.y + row)) {
                cell.set_char('▀')
                    .set_style(Style::default().fg(color(top)).bg(color(top + 1)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixel_renderer_emits_bitmap_data_for_the_cover() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut picker = Picker::from_fontsize((8, 16));
        picker.set_protocol_type(ProtocolType::Sixel);
        let mut renderer = CoverRenderer {
            picker: Some(picker),
            encoded: None,
            text_cover: None,
        };
        let image = RgbImage::from_pixel(64, 64, image::Rgb([255, 80, 40]));
        let mut terminal = Terminal::new(TestBackend::new(10, 6)).unwrap();
        terminal
            .draw(|frame| {
                assert!(renderer.render(frame, frame.area(), &image, 1));
            })
            .unwrap();
        assert!(terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .any(|cell| { cell.symbol().starts_with("\x1bP") }));
    }

    #[test]
    fn kitty_sends_native_pixels_at_the_panel_size() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut picker = Picker::from_fontsize((10, 20));
        picker.set_protocol_type(ProtocolType::Kitty);
        let mut renderer = CoverRenderer {
            picker: Some(picker),
            encoded: None,
            text_cover: None,
        };
        let image = RgbImage::from_pixel(512, 512, image::Rgb([255, 80, 40]));
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal
            .draw(|frame| {
                assert!(renderer.render(frame, frame.area(), &image, 1));
            })
            .unwrap();
        let first_cell = terminal.backend().buffer()[(0, 0)].symbol();
        assert!(first_cell.starts_with("\x1b_G"));
        assert!(first_cell.contains("f=32,t=d,s=400,v=400,"));
    }

    #[test]
    fn decoding_album_art_preserves_its_colors_in_terminal_cells() {
        let pixels = RgbImage::from_fn(1, 2, |_, row| {
            if row == 0 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::from(pixels)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();

        let image = decode_cover(bytes.get_ref()).unwrap();
        let area = Rect::new(0, 0, 1, 1);
        let mut buffer = Buffer::empty(area);
        render_cover(&image, area, &mut buffer);
        let cell = &buffer[(0, 0)];
        assert_eq!(cell.symbol(), "▀");
        assert_eq!(cell.fg, Color::Rgb(255, 0, 0));
        assert_eq!(cell.bg, Color::Rgb(0, 0, 255));
    }
}
