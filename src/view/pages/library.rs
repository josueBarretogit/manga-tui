use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, ToSpan};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, StatefulWidget, Widget, Wrap};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::backend::cbz::{CbzGroup, CbzReadingRequest, scan_downloads};
use crate::backend::tui::Events;
use crate::global::{CURRENT_LIST_ITEM_STYLE, ERROR_STYLE, INSTRUCTIONS_STYLE};
use crate::view::widgets::Component;

#[derive(Debug, PartialEq, Eq)]
pub enum LibraryActions {
    Rescan,
    SelectNextGroup,
    SelectPreviousGroup,
    SelectNextChapter,
    SelectPreviousChapter,
    SwitchPanel,
    FocusGroups,
    FocusChapters,
    OpenSelectedChapter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryPanel {
    #[default]
    Groups,
    Chapters,
}

/// Browses the configured downloads folder.
///
/// `.cbz` files are scanned recursively and grouped by their parent folder, then shown in a
/// two-pane layout: manga groups on the left and the chapters of the selected group on the right.
pub struct LibraryPage {
    downloads_dir: PathBuf,
    groups: Vec<CbzGroup>,
    selected_group: usize,
    selected_chapter: usize,
    active_panel: LibraryPanel,
    group_list_state: ListState,
    chapter_list_state: ListState,
    scan_error: Option<String>,
    groups_area: Rect,
    chapters_area: Rect,
    pub global_event_tx: Option<UnboundedSender<Events>>,
    pub local_action_tx: UnboundedSender<LibraryActions>,
    pub local_action_rx: UnboundedReceiver<LibraryActions>,
}

impl Component for LibraryPage {
    type Actions = LibraryActions;

    fn render(&mut self, area: Rect, frame: &mut Frame<'_>) {
        let buf = frame.buffer_mut();

        let outer_block = Block::bordered()
            .title(Line::from(vec![" Downloads ".bold(), format!("{}", self.downloads_dir.display()).into()]))
            .title_bottom(Line::from(vec![
                " Move ".into(),
                "<j/k>".to_span().style(*INSTRUCTIONS_STYLE),
                " Panel ".into(),
                "<Tab/h/l>".to_span().style(*INSTRUCTIONS_STYLE),
                " Open ".into(),
                "<Enter>".to_span().style(*INSTRUCTIONS_STYLE),
                " Rescan ".into(),
                "<r>".to_span().style(*INSTRUCTIONS_STYLE),
            ]));

        outer_block.render(area, buf);

        let inner_area = area.inner(Margin {
            horizontal: 1,
            vertical: 1,
        });

        let [groups_area, chapters_area] =
            Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)]).areas(inner_area);

        self.groups_area = groups_area;
        self.chapters_area = chapters_area;

        self.render_groups(groups_area, buf);
        self.render_chapters(chapters_area, buf);
    }

    fn update(&mut self, action: Self::Actions) {
        match action {
            LibraryActions::Rescan => self.scan(),
            LibraryActions::SelectNextGroup => {
                if !self.groups.is_empty() && self.selected_group + 1 < self.groups.len() {
                    self.selected_group += 1;
                    self.selected_chapter = 0;
                    self.sync_list_states();
                }
            },
            LibraryActions::SelectPreviousGroup => {
                if self.selected_group > 0 {
                    self.selected_group -= 1;
                    self.selected_chapter = 0;
                    self.sync_list_states();
                }
            },
            LibraryActions::SelectNextChapter => {
                if self.selected_chapter + 1 < self.current_chapters_len() {
                    self.selected_chapter += 1;
                    self.sync_list_states();
                }
            },
            LibraryActions::SelectPreviousChapter => {
                if self.selected_chapter > 0 {
                    self.selected_chapter -= 1;
                    self.sync_list_states();
                }
            },
            LibraryActions::SwitchPanel => {
                if self.active_panel == LibraryPanel::Groups {
                    if self.current_chapters_len() > 0 {
                        self.active_panel = LibraryPanel::Chapters;
                    }
                } else {
                    self.active_panel = LibraryPanel::Groups;
                }
            },
            LibraryActions::FocusGroups => self.active_panel = LibraryPanel::Groups,
            LibraryActions::FocusChapters => {
                if self.current_chapters_len() > 0 {
                    self.active_panel = LibraryPanel::Chapters;
                }
            },
            LibraryActions::OpenSelectedChapter => self.open_selected_chapter(),
        }
    }

    fn handle_events(&mut self, events: Events) {
        match events {
            Events::Key(key_event) => self.handle_key_events(key_event),
            Events::Mouse(mouse_event) => self.handle_mouse_events(mouse_event),
            _ => {},
        }
    }

    fn clean_up(&mut self) {}
}

impl LibraryPage {
    pub fn new(downloads_dir: PathBuf) -> Self {
        let (local_action_tx, local_action_rx) = mpsc::unbounded_channel();

        let mut library_page = Self {
            downloads_dir,
            groups: Vec::new(),
            selected_group: 0,
            selected_chapter: 0,
            active_panel: LibraryPanel::Groups,
            group_list_state: ListState::default(),
            chapter_list_state: ListState::default(),
            scan_error: None,
            groups_area: Rect::default(),
            chapters_area: Rect::default(),
            global_event_tx: None,
            local_action_tx,
            local_action_rx,
        };

        library_page.scan();
        library_page
    }

    pub fn with_global_sender(mut self, sender: UnboundedSender<Events>) -> Self {
        self.global_event_tx = Some(sender);
        self
    }

    pub fn downloads_dir(&self) -> &PathBuf {
        &self.downloads_dir
    }

    pub fn groups(&self) -> &[CbzGroup] {
        &self.groups
    }

    pub fn active_panel(&self) -> LibraryPanel {
        self.active_panel
    }

    /// Rescans the downloads directory and keeps the current selection if it still exists.
    pub fn refresh(&mut self) {
        self.scan();
    }

    fn scan(&mut self) {
        match scan_downloads(&self.downloads_dir) {
            Ok(groups) => {
                self.groups = groups;
                self.scan_error = None;
            },
            Err(e) => {
                self.groups = Vec::new();
                self.scan_error = Some(e.to_string());
            },
        }

        if self.groups.is_empty() {
            self.selected_group = 0;
            self.selected_chapter = 0;
            self.active_panel = LibraryPanel::Groups;
        } else {
            if self.selected_group >= self.groups.len() {
                self.selected_group = self.groups.len() - 1;
            }

            let chapters_amount = self.current_chapters_len();

            if chapters_amount == 0 {
                self.selected_chapter = 0;
                self.active_panel = LibraryPanel::Groups;
            } else if self.selected_chapter >= chapters_amount {
                self.selected_chapter = chapters_amount - 1;
            }
        }

        self.sync_list_states();
    }

    fn current_group(&self) -> Option<&CbzGroup> {
        self.groups.get(self.selected_group)
    }

    fn current_chapters_len(&self) -> usize {
        self.current_group().map(|group| group.chapters.len()).unwrap_or(0)
    }

    fn sync_list_states(&mut self) {
        if self.groups.is_empty() {
            self.group_list_state.select(None);
        } else {
            self.group_list_state.select(Some(self.selected_group));
        }

        let chapters_amount = self.current_chapters_len();

        if chapters_amount == 0 {
            self.chapter_list_state.select(None);
        } else {
            self.chapter_list_state.select(Some(self.selected_chapter));
        }
    }

    fn open_selected_chapter(&mut self) {
        let Some(group) = self.groups.get(self.selected_group) else {
            return;
        };

        if self.selected_chapter >= group.chapters.len() {
            return;
        }

        let request = CbzReadingRequest {
            group_name: group.name.clone(),
            chapters: group.chapters.clone(),
            chapter_index: self.selected_chapter,
        };

        if let Some(tx) = &self.global_event_tx {
            tx.send(Events::ReadCbzChapter(request)).ok();
        }
    }

    fn render_groups(&mut self, area: Rect, buf: &mut Buffer) {
        let active = self.active_panel == LibraryPanel::Groups;
        let title = format!(" {}Manga ({}) ", if active { "● " } else { "" }, self.groups.len());
        let border_style = if active { Style::new().fg(Color::Cyan) } else { Style::new().fg(Color::DarkGray) };

        if self.groups.is_empty() {
            Block::bordered().title(title).border_style(border_style).render(area, buf);

            let inner_area = area.inner(Margin {
                horizontal: 1,
                vertical: 1,
            });

            if let Some(error) = &self.scan_error {
                Paragraph::new(format!("Could not read downloads directory:\n{error}"))
                    .style(*ERROR_STYLE)
                    .wrap(Wrap { trim: true })
                    .render(inner_area, buf);
            } else {
                let message = format!(
                    "No .cbz files found in:\n{}\n\nPlace .cbz files in folders inside the downloads directory and press <r> to rescan.",
                    self.downloads_dir.display()
                );

                Paragraph::new(message).wrap(Wrap { trim: true }).render(inner_area, buf);
            }

            return;
        }

        let items: Vec<ListItem<'static>> = self
            .groups
            .iter()
            .map(|group| {
                ListItem::new(Line::from(vec![group.name.clone().into(), format!(" ({} ch)", group.chapters.len()).into()]))
            })
            .collect();

        let list = List::new(items)
            .block(Block::bordered().title(title).border_style(border_style))
            .highlight_style(*CURRENT_LIST_ITEM_STYLE)
            .highlight_symbol("› ");

        StatefulWidget::render(list, area, buf, &mut self.group_list_state);
    }

    fn render_chapters(&mut self, area: Rect, buf: &mut Buffer) {
        let active = self.active_panel == LibraryPanel::Chapters;
        let group_title = self
            .current_group()
            .map(|group| group.name.clone())
            .unwrap_or_else(|| "Chapters".to_string());
        let title = format!(" {}Chapters - {} ({}) ", if active { "● " } else { "" }, group_title, self.current_chapters_len());
        let border_style = if active { Style::new().fg(Color::Cyan) } else { Style::new().fg(Color::DarkGray) };

        let chapters: Vec<String> = self
            .current_group()
            .map(|group| group.chapters.iter().map(|chapter| chapter.title.clone()).collect())
            .unwrap_or_default();

        if chapters.is_empty() {
            Block::bordered().title(title).border_style(border_style).render(area, buf);

            let inner_area = area.inner(Margin {
                horizontal: 1,
                vertical: 1,
            });

            let message = if self.groups.is_empty() {
                "Select a manga folder to see its chapters."
            } else {
                "This folder has no .cbz chapters."
            };

            Paragraph::new(message).wrap(Wrap { trim: true }).render(inner_area, buf);
            return;
        }

        let items: Vec<ListItem<'static>> = chapters.into_iter().map(ListItem::new).collect();

        let list = List::new(items)
            .block(Block::bordered().title(title).border_style(border_style))
            .highlight_style(*CURRENT_LIST_ITEM_STYLE)
            .highlight_symbol("› ");

        StatefulWidget::render(list, area, buf, &mut self.chapter_list_state);
    }

    fn handle_key_events(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let action = match self.active_panel {
                    LibraryPanel::Groups => LibraryActions::SelectNextGroup,
                    LibraryPanel::Chapters => LibraryActions::SelectNextChapter,
                };
                self.local_action_tx.send(action).ok();
            },
            KeyCode::Char('k') | KeyCode::Up => {
                let action = match self.active_panel {
                    LibraryPanel::Groups => LibraryActions::SelectPreviousGroup,
                    LibraryPanel::Chapters => LibraryActions::SelectPreviousChapter,
                };
                self.local_action_tx.send(action).ok();
            },
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => {
                self.local_action_tx.send(LibraryActions::FocusGroups).ok();
            },
            KeyCode::Char('l') | KeyCode::Right => {
                self.local_action_tx.send(LibraryActions::FocusChapters).ok();
            },
            KeyCode::Tab => {
                self.local_action_tx.send(LibraryActions::SwitchPanel).ok();
            },
            KeyCode::Enter => {
                let action = match self.active_panel {
                    LibraryPanel::Groups => LibraryActions::FocusChapters,
                    LibraryPanel::Chapters => LibraryActions::OpenSelectedChapter,
                };
                self.local_action_tx.send(action).ok();
            },
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.local_action_tx.send(LibraryActions::Rescan).ok();
            },
            _ => {},
        }
    }

    fn handle_mouse_events(&mut self, mouse_event: MouseEvent) {
        let position = Position::new(mouse_event.column, mouse_event.row);

        match mouse_event.kind {
            MouseEventKind::ScrollDown => {
                if self.groups_area.contains(position) {
                    self.local_action_tx.send(LibraryActions::SelectNextGroup).ok();
                } else if self.chapters_area.contains(position) {
                    self.local_action_tx.send(LibraryActions::SelectNextChapter).ok();
                }
            },
            MouseEventKind::ScrollUp => {
                if self.groups_area.contains(position) {
                    self.local_action_tx.send(LibraryActions::SelectPreviousGroup).ok();
                } else if self.chapters_area.contains(position) {
                    self.local_action_tx.send(LibraryActions::SelectPreviousChapter).ok();
                }
            },
            _ => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use pretty_assertions::assert_eq;
    use uuid::Uuid;

    use super::*;
    use crate::view::widgets::press_key;

    struct TempDirectory {
        path: PathBuf,
    }

    impl TempDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("manga-tui-library-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn create_empty_file(path: &PathBuf) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        File::create(path).unwrap();
    }

    fn apply_pending_actions(page: &mut LibraryPage) {
        while let Ok(action) = page.local_action_rx.try_recv() {
            page.update(action);
        }
    }

    fn sample_library() -> (TempDirectory, PathBuf) {
        let directory = TempDirectory::new();
        let series_a = directory.path.join("Series A").join("English");
        let series_b = directory.path.join("Series B").join("English");
        create_empty_file(&series_a.join("Ch 1.cbz"));
        create_empty_file(&series_a.join("Ch 2.cbz"));
        create_empty_file(&series_b.join("Ch 1.cbz"));
        let path = directory.path.clone();
        (directory, path)
    }

    #[test]
    fn library_page_scans_and_displays_groups() {
        let (_directory, path) = sample_library();

        let page = LibraryPage::new(path);

        assert_eq!(2, page.groups().len());
        assert_eq!("Series A", page.groups()[0].name);
        assert_eq!(2, page.groups()[0].chapters.len());
        assert_eq!("Series B", page.groups()[1].name);
    }

    #[test]
    fn library_page_navigates_groups_and_chapters() {
        let (_directory, path) = sample_library();
        let mut page = LibraryPage::new(path);

        press_key(&mut page, KeyCode::Char('j'));
        apply_pending_actions(&mut page);
        assert_eq!("Series B", page.groups()[page.selected_group].name);

        press_key(&mut page, KeyCode::Char('k'));
        apply_pending_actions(&mut page);
        assert_eq!("Series A", page.groups()[page.selected_group].name);

        press_key(&mut page, KeyCode::Enter);
        apply_pending_actions(&mut page);
        assert_eq!(LibraryPanel::Chapters, page.active_panel());

        press_key(&mut page, KeyCode::Char('j'));
        apply_pending_actions(&mut page);
        assert_eq!(1, page.selected_chapter);

        press_key(&mut page, KeyCode::Tab);
        apply_pending_actions(&mut page);
        assert_eq!(LibraryPanel::Groups, page.active_panel());
    }

    #[test]
    fn library_page_opens_selected_chapter() {
        let (_directory, path) = sample_library();
        let mut page = LibraryPage::new(path);
        let (tx, mut rx) = mpsc::unbounded_channel();
        page = page.with_global_sender(tx);

        press_key(&mut page, KeyCode::Enter);
        apply_pending_actions(&mut page);
        press_key(&mut page, KeyCode::Enter);
        apply_pending_actions(&mut page);

        let event = rx.try_recv().expect("should send event to open reader");
        match event {
            Events::ReadCbzChapter(request) => {
                assert_eq!("Series A", request.group_name);
                assert_eq!(0, request.chapter_index);
                assert_eq!(2, request.chapters.len());
                assert!(request.chapters[0].title.contains("Ch 1"));
            },
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn library_page_rescan_finds_new_chapters() {
        let (_directory, path) = sample_library();
        let mut page = LibraryPage::new(path.clone());

        assert_eq!(2, page.groups()[0].chapters.len());

        create_empty_file(&path.join("Series A").join("English").join("Ch 3.cbz"));

        press_key(&mut page, KeyCode::Char('r'));
        apply_pending_actions(&mut page);

        assert_eq!(3, page.groups()[0].chapters.len());
        assert!(page.groups()[0].chapters[2].title.contains("Ch 3"));
    }

    #[test]
    fn library_page_reports_when_downloads_dir_is_not_a_directory() {
        let directory = TempDirectory::new();
        let file_path = directory.path.join("not-a-directory");
        File::create(&file_path).unwrap();

        let page = LibraryPage::new(file_path);

        assert!(page.groups().is_empty());
        assert!(page.scan_error.is_some());
    }
}
