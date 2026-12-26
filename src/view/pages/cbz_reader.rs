use crossterm::event::{KeyCode, KeyEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::text::{Line, ToSpan};
use ratatui::widgets::{Block, List, Paragraph, StatefulWidget, Widget, Wrap};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{Resize, StatefulImage};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;

use crate::backend::cbz::{CbzChapter, CbzPageEntry, CbzReadingRequest, load_cbz_page_image, open_cbz};
use crate::backend::error_log::{ErrorType, write_to_error_log};
use crate::backend::manga_provider::MangaPanel;
use crate::backend::tui::Events;
use crate::config::MangaTuiConfig;
use crate::global::{ERROR_STYLE, INSTRUCTIONS_STYLE};
use crate::view::pages::reader::PageSize;
use crate::view::widgets::Component;
use crate::view::widgets::reader::{PageItemState, PagesItem, PagesList, PagesListState};

#[derive(Debug, PartialEq, Eq)]
pub enum CbzReaderActions {
    NextPage,
    PreviousPage,
    ReloadPage,
    NextChapter,
    PreviousChapter,
    ExitReader,
}

#[derive(Debug, PartialEq)]
pub enum CbzReaderEvents {
    LoadPage {
        generation: u64,
        index: usize,
        panel: MangaPanel,
    },
    FailedPage {
        generation: u64,
        index: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum CbzReaderState {
    Reading,
    ChapterOpenError(String),
}

struct CbzPage {
    image_state: Option<Box<dyn StatefulProtocol>>,
    dimensions: Option<(u32, u32)>,
}

impl CbzPage {
    fn new() -> Self {
        Self {
            image_state: None,
            dimensions: None,
        }
    }
}

/// Reads `.cbz` files natively, without needing a manga provider or an internet connection.
pub struct CbzReader {
    group_name: String,
    chapters: Vec<CbzChapter>,
    chapter_index: usize,
    pages_entries: Vec<CbzPageEntry>,
    pages: Vec<CbzPage>,
    pages_list: PagesList,
    page_list_state: PagesListState,
    current_page_size: PageSize,
    picker: Option<Picker>,
    state: CbzReaderState,
    notice: Option<String>,
    image_tasks: JoinSet<()>,
    chapter_generation: u64,
    pub global_event_tx: Option<UnboundedSender<Events>>,
    pub local_action_tx: UnboundedSender<CbzReaderActions>,
    pub local_action_rx: UnboundedReceiver<CbzReaderActions>,
    pub local_event_tx: UnboundedSender<CbzReaderEvents>,
    pub local_event_rx: UnboundedReceiver<CbzReaderEvents>,
}

impl Component for CbzReader {
    type Actions = CbzReaderActions;

    fn render(&mut self, area: Rect, frame: &mut Frame<'_>) {
        let buf = frame.buffer_mut();

        let layout = match self.current_page_size {
            PageSize::Normal => [Constraint::Percentage(30), Constraint::Percentage(40), Constraint::Percentage(30)],
            PageSize::Wide => [Constraint::Percentage(20), Constraint::Percentage(60), Constraint::Percentage(20)],
        };

        let [left, center, right] = Layout::horizontal(layout).areas(area);

        Block::bordered().title("Pages").render(left, buf);

        let show_reload = self.render_center(center, buf);

        self.render_page_list(left, buf);
        self.render_right_panel(buf, right, show_reload);
    }

    fn update(&mut self, action: Self::Actions) {
        match action {
            CbzReaderActions::NextPage => self.next_page(),
            CbzReaderActions::PreviousPage => self.previous_page(),
            CbzReaderActions::ReloadPage => self.reload_page(),
            CbzReaderActions::NextChapter => self.next_chapter(),
            CbzReaderActions::PreviousChapter => self.previous_chapter(),
            CbzReaderActions::ExitReader => self.exit(),
        }
    }

    fn handle_events(&mut self, events: Events) {
        match events {
            Events::Key(key_event) => self.handle_key_events(key_event),
            Events::Mouse(mouse_event) => match mouse_event.kind {
                MouseEventKind::ScrollUp => {
                    self.local_action_tx.send(CbzReaderActions::PreviousPage).ok();
                },
                MouseEventKind::ScrollDown => {
                    self.local_action_tx.send(CbzReaderActions::NextPage).ok();
                },
                _ => {},
            },
            Events::Tick => self.tick(),
            _ => {},
        }
    }

    fn clean_up(&mut self) {
        self.image_tasks.abort_all();
        self.pages.clear();
        self.pages_entries.clear();
        self.pages_list.pages.clear();
        self.page_list_state = PagesListState::new(None);
    }
}

impl CbzReader {
    pub fn new(request: CbzReadingRequest, picker: Option<Picker>) -> Self {
        let (local_action_tx, local_action_rx) = mpsc::unbounded_channel();
        let (local_event_tx, local_event_rx) = mpsc::unbounded_channel();

        let chapter_index = if request.chapters.is_empty() { 0 } else { request.chapter_index.min(request.chapters.len() - 1) };

        let mut reader = Self {
            group_name: request.group_name,
            chapters: request.chapters,
            chapter_index,
            pages_entries: Vec::new(),
            pages: Vec::new(),
            pages_list: PagesList::default(),
            page_list_state: PagesListState::new(None),
            current_page_size: PageSize::Normal,
            picker,
            state: CbzReaderState::Reading,
            notice: None,
            image_tasks: JoinSet::new(),
            chapter_generation: 0,
            global_event_tx: None,
            local_action_tx,
            local_action_rx,
            local_event_tx,
            local_event_rx,
        };

        reader.load_chapter();
        reader
    }

    pub fn with_global_sender(mut self, sender: UnboundedSender<Events>) -> Self {
        self.global_event_tx = Some(sender);
        self
    }

    fn current_page_index(&self) -> usize {
        self.page_list_state.list_state.selected.unwrap_or(0)
    }

    fn current_chapter_title(&self) -> String {
        self.chapters
            .get(self.chapter_index)
            .map(|chapter| chapter.title.clone())
            .unwrap_or_default()
    }

    fn load_chapter(&mut self) {
        self.image_tasks.abort_all();
        self.chapter_generation = self.chapter_generation.wrapping_add(1);
        self.pages_entries.clear();
        self.pages.clear();
        self.pages_list = PagesList::default();
        self.page_list_state = PagesListState::new(None);
        self.notice = None;

        let Some(chapter) = self.chapters.get(self.chapter_index).cloned() else {
            self.state = CbzReaderState::ChapterOpenError("No chapter selected".to_string());
            return;
        };

        match open_cbz(&chapter.path) {
            Ok(archive) if archive.pages.is_empty() => {
                self.state = CbzReaderState::ChapterOpenError(format!("No images were found inside {}", chapter.path.display()));
            },
            Ok(archive) => {
                self.pages_entries = archive.pages;
                let amount_of_pages = self.pages_entries.len();

                self.pages = (0..amount_of_pages).map(|_| CbzPage::new()).collect();
                self.pages_list = PagesList::new((0..amount_of_pages).map(PagesItem::new).collect());
                self.page_list_state = PagesListState::new(None);
                self.page_list_state.list_state.select(Some(0));
                self.state = CbzReaderState::Reading;

                if self.picker.is_none() {
                    for page_item in self.pages_list.pages.iter_mut() {
                        page_item.state = PageItemState::FinishedLoad;
                    }
                } else {
                    self.fetch_pages();
                }
            },
            Err(e) => {
                self.state = CbzReaderState::ChapterOpenError(format!("Could not open {}: {e}", chapter.path.display()));
            },
        }
    }

    fn get_pages_to_fetch(&self) -> Vec<usize> {
        if self.pages.is_empty() {
            return Vec::new();
        }

        let amount_of_pages = MangaTuiConfig::get().amount_pages as usize;
        let current_page = self.current_page_index();
        let start = current_page.saturating_sub(amount_of_pages);
        let end = current_page.saturating_add(amount_of_pages).min(self.pages.len() - 1);

        (start..=end)
            .filter(|&index| {
                let page_already_loaded = self.pages.get(index).is_some_and(|page| page.image_state.is_some());
                let page_waiting = self.pages_list.pages.get(index).is_some_and(|item| item.state == PageItemState::Waiting);
                !page_already_loaded && page_waiting
            })
            .collect()
    }

    fn fetch_page(&mut self, index: usize) {
        if self.picker.is_none() {
            return;
        }

        let Some(page_entry) = self.pages_entries.get(index).cloned() else {
            return;
        };
        let Some(chapter) = self.chapters.get(self.chapter_index).cloned() else {
            return;
        };
        let Some(page_item) = self.pages_list.pages.get(index) else {
            return;
        };

        if matches!(page_item.state, PageItemState::Loading | PageItemState::FinishedLoad) {
            return;
        }

        if let Some(page_item) = self.pages_list.pages.get_mut(index) {
            page_item.state = PageItemState::Loading;
        }

        let tx = self.local_event_tx.clone();
        let generation = self.chapter_generation;
        let path = chapter.path.clone();
        let chapter_label = chapter.path.display().to_string();

        self.image_tasks.spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || load_cbz_page_image(&path, &page_entry).map_err(|e| e.to_string())).await;

            match result {
                Ok(Ok(panel)) => {
                    tx.send(CbzReaderEvents::LoadPage {
                        generation,
                        index,
                        panel,
                    })
                    .ok();
                },
                Ok(Err(error)) => {
                    let message = format!("Could not load page {} of {chapter_label}: {error}", index + 1);
                    write_to_error_log(ErrorType::String(&message));
                    tx.send(CbzReaderEvents::FailedPage { generation, index }).ok();
                },
                Err(join_error) => {
                    let message = format!("Image loading task failed for {chapter_label}: {join_error}");
                    write_to_error_log(ErrorType::String(&message));
                    tx.send(CbzReaderEvents::FailedPage { generation, index }).ok();
                },
            }
        });
    }

    fn fetch_pages(&mut self) {
        for index in self.get_pages_to_fetch() {
            self.fetch_page(index);
        }
    }

    fn next_page(&mut self) {
        if self.pages.is_empty() {
            return;
        }

        let current_page = self.current_page_index();
        let next_page = (current_page + 1).min(self.pages.len() - 1);

        if next_page != current_page {
            self.page_list_state.list_state.select(Some(next_page));
            self.fetch_pages();
        }
    }

    fn previous_page(&mut self) {
        if self.pages.is_empty() {
            return;
        }

        let current_page = self.current_page_index();

        if current_page > 0 {
            self.page_list_state.list_state.select(Some(current_page - 1));
            self.fetch_pages();
        }
    }

    fn reload_page(&mut self) {
        if self.picker.is_none() || self.pages.is_empty() {
            return;
        }

        let index = self.current_page_index();

        if let Some(page) = self.pages.get_mut(index) {
            page.image_state = None;
            page.dimensions = None;
        }

        if let Some(page_item) = self.pages_list.pages.get_mut(index) {
            page_item.state = PageItemState::Waiting;
        }

        self.fetch_page(index);
    }

    fn next_chapter(&mut self) {
        if self.chapter_index + 1 < self.chapters.len() {
            self.chapter_index += 1;
            self.load_chapter();
        } else {
            self.notice = Some("Already reading the last chapter".to_string());
        }
    }

    fn previous_chapter(&mut self) {
        if self.chapter_index > 0 {
            self.chapter_index -= 1;
            self.load_chapter();
        } else {
            self.notice = Some("Already reading the first chapter".to_string());
        }
    }

    fn resize_based_on_image_size(&mut self, width: u32, height: u32) {
        if width > height && width > 300 {
            self.current_page_size = PageSize::Wide;
        } else {
            self.current_page_size = PageSize::Normal;
        }
    }

    fn load_page(&mut self, index: usize, panel: MangaPanel) {
        let protocol = match self.picker.as_mut() {
            Some(picker) => Some(picker.new_resize_protocol(panel.image_decoded)),
            None => None,
        };

        if let Some(page) = self.pages.get_mut(index) {
            page.image_state = protocol;
            page.dimensions = Some(panel.dimensions);
        }

        if let Some(page_item) = self.pages_list.pages.get_mut(index) {
            page_item.state = PageItemState::FinishedLoad;
        }
    }

    fn failed_page(&mut self, index: usize) {
        if let Some(page_item) = self.pages_list.pages.get_mut(index) {
            page_item.state = PageItemState::FailedLoad;
        }
    }

    fn render_page_list(&mut self, area: Rect, buf: &mut Buffer) {
        let inner_area = area.inner(Margin {
            horizontal: 1,
            vertical: 1,
        });
        StatefulWidget::render(self.pages_list.clone(), inner_area, buf, &mut self.page_list_state);
    }

    fn render_center(&mut self, area: Rect, buf: &mut Buffer) -> bool {
        if let CbzReaderState::ChapterOpenError(message) = &self.state {
            Block::bordered().title("Could not open chapter").render(area, buf);

            let inner_area = area.inner(Margin {
                horizontal: 2,
                vertical: 2,
            });

            Paragraph::new(message.clone())
                .style(*ERROR_STYLE)
                .wrap(Wrap { trim: true })
                .render(inner_area, buf);
            return false;
        }

        if self.picker.is_none() {
            let chapter_title = self.current_chapter_title();
            let page_index = self.current_page_index();
            let page_name = self.pages_entries.get(page_index).map(|page| page.name.clone()).unwrap_or_default();
            let title = format!(" {} - page {} / {} ", chapter_title, page_index + 1, self.pages_entries.len());

            Block::bordered().title(title).render(area, buf);

            let inner_area = area.inner(Margin {
                horizontal: 2,
                vertical: 2,
            });

            let message = format!(
                "This terminal does not support image rendering.\n\nCurrent page: {page_name}\n\nUse <j>/<k> to change pages and <w>/<b> to change chapters."
            );

            Paragraph::new(message).wrap(Wrap { trim: true }).render(inner_area, buf);
            return false;
        }

        let index = self.current_page_index();

        if self.pages.get(index).is_some_and(|page| page.image_state.is_some()) {
            let dimensions = {
                let page = self.pages.get_mut(index).unwrap();
                let image = StatefulImage::new(None).resize(Resize::Fit(None));
                StatefulWidget::render(image, area, buf, page.image_state.as_mut().unwrap());
                page.dimensions
            };

            if let Some((width, height)) = dimensions {
                self.resize_based_on_image_size(width, height);
            }

            return false;
        }

        let failed = self
            .pages_list
            .pages
            .get(index)
            .is_some_and(|page| page.state == PageItemState::FailedLoad);

        if failed {
            Block::bordered().title("Failed to load page").render(area, buf);
        } else {
            Block::bordered().title("Loading page").render(area, buf);
        }

        failed
    }

    fn render_right_panel(&mut self, buf: &mut Buffer, area: Rect, show_reload: bool) {
        let [instructions_area, information_area, status_area] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(35), Constraint::Percentage(25)])
                .margin(2)
                .areas(area);

        let mut instructions = vec![
            Line::from(vec!["Go back: ".into(), "<Backspace>".to_span().style(*INSTRUCTIONS_STYLE)]),
            Line::from(vec!["Next page: ".into(), "<j>".to_span().style(*INSTRUCTIONS_STYLE)]),
            Line::from(vec!["Previous page: ".into(), "<k>".to_span().style(*INSTRUCTIONS_STYLE)]),
            Line::from(vec!["Next chapter: ".into(), "<w>".to_span().style(*INSTRUCTIONS_STYLE)]),
            Line::from(vec!["Previous chapter: ".into(), "<b>".to_span().style(*INSTRUCTIONS_STYLE)]),
        ];

        if show_reload {
            instructions.push(Line::from(vec!["Reload: ".into(), "<r>".to_span().style(*INSTRUCTIONS_STYLE)]));
        }

        Widget::render(List::new(instructions).block(Block::bordered()), instructions_area, buf);

        let current_page = if self.pages.is_empty() { 0 } else { self.current_page_index() + 1 };

        let information = vec![
            Line::from(format!("Library: {}", self.group_name)),
            Line::from(format!("Reading: {}", self.current_chapter_title())),
            Line::from(format!("Page: {} / {}", current_page, self.pages.len())),
        ];

        Paragraph::new(information).wrap(Wrap { trim: true }).render(information_area, buf);

        if let Some(notice) = &self.notice {
            Paragraph::new(notice.clone())
                .style(*INSTRUCTIONS_STYLE)
                .wrap(Wrap { trim: true })
                .render(status_area, buf);
        }
    }

    fn tick(&mut self) {
        self.pages_list.on_tick();

        while let Ok(event) = self.local_event_rx.try_recv() {
            match event {
                CbzReaderEvents::LoadPage {
                    generation,
                    index,
                    panel,
                } => {
                    if generation == self.chapter_generation {
                        self.load_page(index, panel);
                    }
                },
                CbzReaderEvents::FailedPage { generation, index } => {
                    if generation == self.chapter_generation {
                        self.failed_page(index);
                    }
                },
            }
        }
    }

    fn handle_key_events(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => {
                self.local_action_tx.send(CbzReaderActions::NextPage).ok();
            },
            KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp => {
                self.local_action_tx.send(CbzReaderActions::PreviousPage).ok();
            },
            KeyCode::Char('w') => {
                self.local_action_tx.send(CbzReaderActions::NextChapter).ok();
            },
            KeyCode::Char('b') => {
                self.local_action_tx.send(CbzReaderActions::PreviousChapter).ok();
            },
            KeyCode::Char('r') => {
                self.local_action_tx.send(CbzReaderActions::ReloadPage).ok();
            },
            KeyCode::Backspace | KeyCode::Esc => {
                self.local_action_tx.send(CbzReaderActions::ExitReader).ok();
            },
            _ => {},
        }
    }

    pub fn exit(&mut self) {
        if let Some(tx) = &self.global_event_tx {
            tx.send(Events::GoBackLibraryPage).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use pretty_assertions::assert_eq;
    use tokio::time::timeout;
    use uuid::Uuid;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::view::widgets::press_key;

    struct TempDirectory {
        path: PathBuf,
    }

    impl TempDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("manga-tui-cbz-reader-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_cbz(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        for (name, bytes) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }

        zip.finish().unwrap();
    }

    fn sample_request(directory: &TempDirectory) -> CbzReadingRequest {
        let chapter_one = directory.path.join("Ch 1.cbz");
        let chapter_two = directory.path.join("Ch 2.cbz");

        write_cbz(&chapter_one, &[("1.jpg", b"one"), ("2.jpg", b"two"), ("3.jpg", b"three")]);
        write_cbz(&chapter_two, &[("1.jpg", b"one"), ("2.jpg", b"two")]);

        CbzReadingRequest {
            group_name: "Sample Manga".to_string(),
            chapters: vec![
                CbzChapter {
                    title: "Ch 1".to_string(),
                    path: chapter_one,
                },
                CbzChapter {
                    title: "Ch 2".to_string(),
                    path: chapter_two,
                },
            ],
            chapter_index: 0,
        }
    }

    #[test]
    fn reader_opens_first_chapter_and_navigates_pages() {
        let directory = TempDirectory::new();
        let request = sample_request(&directory);

        let mut reader = CbzReader::new(request, None);

        assert_eq!(CbzReaderState::Reading, reader.state);
        assert_eq!(3, reader.pages.len());
        assert_eq!(0, reader.current_page_index());

        reader.update(CbzReaderActions::PreviousPage);
        assert_eq!(0, reader.current_page_index());

        reader.update(CbzReaderActions::NextPage);
        assert_eq!(1, reader.current_page_index());

        reader.update(CbzReaderActions::NextPage);
        reader.update(CbzReaderActions::NextPage);
        assert_eq!(2, reader.current_page_index());
    }

    #[test]
    fn reader_navigates_between_chapters() {
        let directory = TempDirectory::new();
        let request = sample_request(&directory);

        let mut reader = CbzReader::new(request, None);

        assert_eq!(3, reader.pages.len());

        reader.update(CbzReaderActions::NextChapter);
        assert_eq!(1, reader.chapter_index);
        assert_eq!(2, reader.pages.len());
        assert_eq!(0, reader.current_page_index());

        reader.update(CbzReaderActions::NextChapter);
        assert_eq!(1, reader.chapter_index);
        assert!(reader.notice.is_some());

        reader.update(CbzReaderActions::PreviousChapter);
        assert_eq!(0, reader.chapter_index);
        assert_eq!(3, reader.pages.len());
    }

    #[test]
    fn reader_reports_missing_or_empty_cbz_files() {
        let directory = TempDirectory::new();
        let empty_cbz = directory.path.join("empty.cbz");
        write_cbz(&empty_cbz, &[]);

        let reader = CbzReader::new(
            CbzReadingRequest {
                group_name: "Broken".to_string(),
                chapters: vec![CbzChapter {
                    title: "Empty".to_string(),
                    path: empty_cbz,
                }],
                chapter_index: 0,
            },
            None,
        );
        assert!(matches!(reader.state, CbzReaderState::ChapterOpenError(_)));

        let reader = CbzReader::new(
            CbzReadingRequest {
                group_name: "Broken".to_string(),
                chapters: vec![CbzChapter {
                    title: "Missing".to_string(),
                    path: directory.path.join("does-not-exist.cbz"),
                }],
                chapter_index: 0,
            },
            None,
        );
        assert!(matches!(reader.state, CbzReaderState::ChapterOpenError(_)));
    }

    #[test]
    fn reader_key_events_send_actions() {
        let directory = TempDirectory::new();
        let request = sample_request(&directory);
        let mut reader = CbzReader::new(request, None);

        press_key(&mut reader, KeyCode::Char('j'));
        assert_eq!(CbzReaderActions::NextPage, reader.local_action_rx.try_recv().unwrap());

        press_key(&mut reader, KeyCode::Char('k'));
        assert_eq!(CbzReaderActions::PreviousPage, reader.local_action_rx.try_recv().unwrap());

        press_key(&mut reader, KeyCode::Char('w'));
        assert_eq!(CbzReaderActions::NextChapter, reader.local_action_rx.try_recv().unwrap());

        press_key(&mut reader, KeyCode::Char('b'));
        assert_eq!(CbzReaderActions::PreviousChapter, reader.local_action_rx.try_recv().unwrap());

        press_key(&mut reader, KeyCode::Char('r'));
        assert_eq!(CbzReaderActions::ReloadPage, reader.local_action_rx.try_recv().unwrap());
    }

    #[tokio::test]
    async fn exiting_reader_sends_go_back_to_library_event() {
        let directory = TempDirectory::new();
        let request = sample_request(&directory);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut reader = CbzReader::new(request, None).with_global_sender(tx);

        reader.update(CbzReaderActions::ExitReader);

        let event = timeout(Duration::from_millis(250), rx.recv()).await.unwrap().unwrap();
        assert_eq!(Events::GoBackLibraryPage, event);
    }

    #[tokio::test]
    async fn reader_loads_page_images_from_cbz() {
        let directory = TempDirectory::new();
        let chapter_path = directory.path.join("Chapter.cbz");

        write_cbz(&chapter_path, &[
            ("1.jpg", include_bytes!("../../../data_test/images/1.jpg")),
            ("2.jpg", include_bytes!("../../../data_test/images/2.jpg")),
        ]);

        let mut reader = CbzReader::new(
            CbzReadingRequest {
                group_name: "Sample Manga".to_string(),
                chapters: vec![CbzChapter {
                    title: "Chapter".to_string(),
                    path: chapter_path,
                }],
                chapter_index: 0,
            },
            Some(Picker::new((8, 8))),
        );

        timeout(Duration::from_secs(5), async {
            loop {
                reader.tick();
                if reader.pages.first().is_some_and(|page| page.image_state.is_some()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("page should be loaded");

        assert_eq!(PageItemState::FinishedLoad, reader.pages_list.pages[0].state);
        assert!(reader.pages[0].dimensions.is_some());
    }
}
