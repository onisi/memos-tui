use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Datelike, Days, Local, NaiveDate};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal, Frame,
};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, StatefulImage};

use crate::api::Client;
use crate::model::Memo;

/// Which pane receives the cursor keys.
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Calendar,
    Tags,
    Memos,
}

#[derive(PartialEq)]
enum Flow {
    Continue,
    Quit,
}

pub struct App {
    client: Client,
    picker: Picker,
    /// The day whose memos are loaded.
    date: NaiveDate,
    /// Cursor in the calendar; `Enter` loads this day.
    cal: NaiveDate,
    focus: Focus,
    /// Memos of the loaded day, oldest first.
    memos: Vec<Memo>,
    /// Tags on the loaded day with their counts.
    tags: Vec<(String, usize)>,
    tag_cursor: usize,
    /// Checked tags. A memo is shown when it has at least one of them; empty means all.
    chosen: BTreeSet<String>,
    /// Index into `visible()`.
    selected: usize,
    cache: HashMap<NaiveDate, Vec<Memo>>,
    images: HashMap<String, StatefulProtocol>,
    status: String,
}

impl App {
    pub fn new(client: Client, picker: Picker) -> Self {
        let today = Local::now().date_naive();
        Self {
            client,
            picker,
            date: today,
            cal: today,
            focus: Focus::Memos,
            memos: Vec::new(),
            tags: Vec::new(),
            tag_cursor: 0,
            chosen: BTreeSet::new(),
            selected: 0,
            cache: HashMap::new(),
            images: HashMap::new(),
            status: String::new(),
        }
    }

    pub fn run(mut self, terminal: &mut DefaultTerminal) -> anyhow::Result<()> {
        self.load_current();
        loop {
            self.prepare_image();
            terminal.draw(|f| self.draw(f))?;
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press && self.handle_key(key.code) == Flow::Quit {
                    break;
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // State

    /// Memos that pass the tag filter, in display order.
    fn visible(&self) -> Vec<&Memo> {
        self.memos
            .iter()
            .filter(|m| {
                self.chosen.is_empty() || m.tags().iter().any(|t| self.chosen.contains(t))
            })
            .collect()
    }

    fn selected_memo(&self) -> Option<&Memo> {
        self.visible().get(self.selected).copied()
    }

    fn selected_image_url(&self) -> Option<String> {
        let memo = self.selected_memo()?;
        let att = memo.attachments_all().into_iter().find(|a| a.is_image())?;
        self.client.attachment_url(att).ok()
    }

    fn clamp_selection(&mut self) {
        let n = self.visible().len();
        self.selected = self.selected.min(n.saturating_sub(1));
    }

    fn recount_tags(&mut self) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for m in &self.memos {
            for t in m.tags() {
                *counts.entry(t).or_insert(0) += 1;
            }
        }
        self.tags = counts.into_iter().collect();
        self.tag_cursor = self.tag_cursor.min(self.tags.len().saturating_sub(1));
    }

    fn go(&mut self, date: NaiveDate) {
        self.date = date;
        self.cal = date;
        self.selected = 0;
        self.load_current();
    }

    fn load_current(&mut self) {
        if let Some(day) = self.cache.get(&self.date).cloned() {
            self.memos = day;
        } else {
            self.status = "取得中...".into();
            match self.client.fetch_day(self.date) {
                Ok(mut items) => {
                    items.sort_by_key(|m| m.timestamp().map(|t| t.timestamp()));
                    self.cache.insert(self.date, items.clone());
                    self.memos = items;
                }
                Err(e) => {
                    self.memos.clear();
                    self.status = format!("エラー: {e:#}");
                    self.recount_tags();
                    self.clamp_selection();
                    return;
                }
            }
        }
        self.status = format!("{} 件", self.memos.len());
        self.recount_tags();
        self.clamp_selection();
    }

    /// Fetch and decode the selected memo's image once, before drawing.
    fn prepare_image(&mut self) {
        let Some(url) = self.selected_image_url() else {
            return;
        };
        if self.images.contains_key(&url) {
            return;
        }
        let loaded = self
            .client
            .fetch_bytes(&url)
            .and_then(|bytes| image::load_from_memory(&bytes).map_err(anyhow::Error::from));
        match loaded {
            Ok(img) => {
                let proto = self.picker.new_resize_protocol(img);
                self.images.insert(url, proto);
            }
            Err(e) => self.status = format!("画像の取得に失敗: {e:#}"),
        }
    }

    // ------------------------------------------------------------------
    // Keys

    fn handle_key(&mut self, code: KeyCode) -> Flow {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return Flow::Quit,
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Calendar => Focus::Tags,
                    Focus::Tags => Focus::Memos,
                    Focus::Memos => Focus::Calendar,
                };
            }
            KeyCode::Char(']') => self.go(self.date + Days::new(1)),
            KeyCode::Char('[') => self.go(self.date - Days::new(1)),
            KeyCode::Char('}') => self.go(add_months(self.date, 1)),
            KeyCode::Char('{') => self.go(add_months(self.date, -1)),
            KeyCode::Char('t') => self.go(Local::now().date_naive()),
            KeyCode::Char('g') => {
                self.cache.remove(&self.date);
                self.load_current();
            }
            _ => match self.focus {
                Focus::Calendar => self.key_calendar(code),
                Focus::Tags => self.key_tags(code),
                Focus::Memos => self.key_memos(code),
            },
        }
        Flow::Continue
    }

    fn key_calendar(&mut self, code: KeyCode) {
        let next = match code {
            KeyCode::Left => self.cal.pred_opt(),
            KeyCode::Right => self.cal.succ_opt(),
            KeyCode::Up => self.cal.checked_sub_days(Days::new(7)),
            KeyCode::Down => self.cal.checked_add_days(Days::new(7)),
            KeyCode::PageUp => Some(add_months(self.cal, -1)),
            KeyCode::PageDown => Some(add_months(self.cal, 1)),
            KeyCode::Enter => {
                let day = self.cal;
                self.go(day);
                return;
            }
            _ => None,
        };
        if let Some(d) = next {
            self.cal = d;
        }
    }

    fn key_tags(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.tag_cursor = self.tag_cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.tag_cursor + 1 < self.tags.len() {
                    self.tag_cursor += 1;
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if let Some((name, _)) = self.tags.get(self.tag_cursor) {
                    let name = name.clone();
                    if !self.chosen.remove(&name) {
                        self.chosen.insert(name);
                    }
                    self.selected = 0;
                }
            }
            KeyCode::Char('x') => {
                self.chosen.clear();
                self.selected = 0;
            }
            _ => {}
        }
    }

    fn key_memos(&mut self, code: KeyCode) {
        let n = self.visible().len();
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < n {
                    self.selected += 1;
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------
    // Drawing

    fn draw(&mut self, f: &mut Frame) {
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(f.area());

        let header = format!("{} ({})  {}", self.date, self.date.format("%a"), self.status);
        f.render_widget(
            Paragraph::new(header).style(Style::default().add_modifier(Modifier::BOLD)),
            rows[0],
        );
        f.render_widget(
            Paragraph::new(
                "Tab 欄切替  ]/[ 日  }/{ 月  t 今日  g 再取得  q 終了  |  タグ: Space 選択 x 解除",
            )
            .style(Style::default().add_modifier(Modifier::DIM)),
            rows[2],
        );

        // Column 1: calendar above, tags below. Column 2: memo list. Column 3: detail.
        let cols = Layout::horizontal([
            Constraint::Percentage(28),
            Constraint::Percentage(27),
            Constraint::Percentage(45),
        ])
        .split(rows[1]);
        let left = Layout::vertical([Constraint::Length(10), Constraint::Min(0)]).split(cols[0]);

        self.draw_calendar(f, left[0]);
        self.draw_tags(f, left[1]);
        self.draw_list(f, cols[1]);
        self.draw_detail(f, cols[2]);
    }

    fn draw_calendar(&self, f: &mut Frame, area: Rect) {
        let cursor = self.cal;
        let first = NaiveDate::from_ymd_opt(cursor.year(), cursor.month(), 1).unwrap_or(cursor);
        let offset = first.weekday().num_days_from_sunday() as usize;
        let days = last_day_of_month(cursor.year(), cursor.month());

        let mut cells: Vec<String> = (0..offset).map(|_| "    ".to_string()).collect();
        for d in 1..=days {
            cells.push(if d == cursor.day() {
                format!("[{d:>2}]")
            } else {
                format!(" {d:>2} ")
            });
        }
        let weekdays: String = ["日", "月", "火", "水", "木", "金", "土"]
            .iter()
            .map(|s| format!(" {s} "))
            .collect();

        let mut lines = vec![
            Line::from(format!("{} 年 {} 月", cursor.year(), cursor.month())),
            Line::from(weekdays),
        ];
        for week in cells.chunks(7) {
            lines.push(Line::from(week.concat()));
        }
        f.render_widget(
            Paragraph::new(lines).block(frame_block("カレンダー", self.focus == Focus::Calendar)),
            area,
        );
    }

    fn draw_tags(&self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .tags
            .iter()
            .map(|(name, count)| {
                let mark = if self.chosen.contains(name) { "[✓]" } else { "[ ]" };
                ListItem::new(format!("{mark} #{name} ({count})"))
            })
            .collect();
        let list = List::new(items)
            .block(frame_block("タグ", self.focus == Focus::Tags))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        if !self.tags.is_empty() {
            state.select(Some(self.tag_cursor));
        }
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_list(&self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .visible()
            .iter()
            .map(|m| {
                let time = m
                    .timestamp()
                    .map(|t| t.format("%H:%M").to_string())
                    .unwrap_or_else(|| "--:--".into());
                let first = m.content.lines().next().unwrap_or("");
                ListItem::new(format!("{time} {first}"))
            })
            .collect();
        let count = items.len();
        let title = format!("メモ ({count})");
        let list = List::new(items)
            .block(frame_block(&title, self.focus == Focus::Memos))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        if count > 0 {
            state.select(Some(self.selected));
        }
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_detail(&mut self, f: &mut Frame, area: Rect) {
        // Build owned values first so the borrow of `self.memos` ends before the image is drawn.
        let (text, url) = match self.selected_memo() {
            Some(m) => {
                let time = m
                    .timestamp()
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                (format!("{time}\n\n{}", m.content), self.selected_image_url())
            }
            None => ("（条件に合うメモはありません）".to_string(), None),
        };

        let has_image = url.as_ref().is_some_and(|u| self.images.contains_key(u));
        let parts = if has_image {
            Layout::vertical([Constraint::Min(3), Constraint::Percentage(60)]).split(area)
        } else {
            Layout::vertical([Constraint::Min(0)]).split(area)
        };
        f.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .block(frame_block("本文", false)),
            parts[0],
        );
        if let (true, Some(u)) = (has_image, url) {
            if let Some(proto) = self.images.get_mut(&u) {
                f.render_stateful_widget(StatefulImage::default(), parts[1], proto);
            }
        }
    }
}

fn frame_block(title: &str, focused: bool) -> Block<'_> {
    let style = if focused {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };
    Block::bordered().title(title).border_style(style)
}

/// Shift a date by whole months, keeping the day of month where possible.
fn add_months(d: NaiveDate, n: i32) -> NaiveDate {
    let total = d.year() * 12 + d.month0() as i32 + n;
    let year = total.div_euclid(12);
    let month = total.rem_euclid(12) as u32 + 1;
    let day = d.day().min(last_day_of_month(year, month));
    NaiveDate::from_ymd_opt(year, month, day).unwrap_or(d)
}

fn last_day_of_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|first| first.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}
