use std::collections::HashMap;

use chrono::{Datelike, Days, Local, NaiveDate};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal, Frame,
};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, StatefulImage};

use crate::api::Client;
use crate::model::Memo;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    /// Calendar popup; the value is the highlighted day.
    Calendar(NaiveDate),
}

#[derive(PartialEq)]
enum Flow {
    Continue,
    Quit,
}

pub struct App {
    client: Client,
    picker: Picker,
    date: NaiveDate,
    memos: Vec<Memo>,
    selected: usize,
    /// Day -> memos, so moving between days does not repeat requests.
    cache: HashMap<NaiveDate, Vec<Memo>>,
    /// Image URL -> protocol state for the terminal.
    images: HashMap<String, StatefulProtocol>,
    status: String,
    mode: Mode,
}

impl App {
    pub fn new(client: Client, picker: Picker) -> Self {
        Self {
            client,
            picker,
            date: Local::now().date_naive(),
            memos: Vec::new(),
            selected: 0,
            cache: HashMap::new(),
            images: HashMap::new(),
            status: String::new(),
            mode: Mode::Normal,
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

    fn handle_key(&mut self, code: KeyCode) -> Flow {
        match self.mode {
            Mode::Calendar(cursor) => {
                self.handle_calendar(code, cursor);
                Flow::Continue
            }
            Mode::Normal => self.handle_normal(code),
        }
    }

    fn handle_normal(&mut self, code: KeyCode) -> Flow {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return Flow::Quit,
            KeyCode::Char(']') => self.go(self.date + Days::new(1)),
            KeyCode::Char('[') => self.go(self.date - Days::new(1)),
            KeyCode::Char('}') => self.go(add_months(self.date, 1)),
            KeyCode::Char('{') => self.go(add_months(self.date, -1)),
            KeyCode::Char('t') => self.go(Local::now().date_naive()),
            KeyCode::Char('c') => self.mode = Mode::Calendar(self.date),
            KeyCode::Char('g') => {
                self.cache.remove(&self.date);
                self.load_current();
            }
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected + 1 < self.memos.len() {
                    self.selected += 1;
                }
            }
            _ => {}
        }
        Flow::Continue
    }

    fn handle_calendar(&mut self, code: KeyCode, cursor: NaiveDate) {
        let next = match code {
            KeyCode::Left => cursor.pred_opt(),
            KeyCode::Right => cursor.succ_opt(),
            KeyCode::Up => cursor.checked_sub_days(Days::new(7)),
            KeyCode::Down => cursor.checked_add_days(Days::new(7)),
            KeyCode::PageUp => Some(add_months(cursor, -1)),
            KeyCode::PageDown => Some(add_months(cursor, 1)),
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                self.go(cursor);
                return;
            }
            KeyCode::Esc | KeyCode::Char('c') => {
                self.mode = Mode::Normal;
                return;
            }
            _ => None,
        };
        if let Some(d) = next {
            self.mode = Mode::Calendar(d);
        }
    }

    fn go(&mut self, date: NaiveDate) {
        self.date = date;
        self.selected = 0;
        self.load_current();
    }

    fn load_current(&mut self) {
        if let Some(day) = self.cache.get(&self.date) {
            self.memos = day.clone();
            self.status = format!("{} 件", self.memos.len());
        } else {
            self.status = "取得中...".into();
            match self.client.fetch_day(self.date) {
                Ok(mut items) => {
                    items.sort_by_key(|m| m.timestamp().map(|t| t.timestamp()));
                    self.status = format!("{} 件", items.len());
                    self.cache.insert(self.date, items.clone());
                    self.memos = items;
                }
                Err(e) => {
                    self.memos.clear();
                    self.status = format!("エラー: {e:#}");
                }
            }
        }
        self.selected = self.selected.min(self.memos.len().saturating_sub(1));
    }

    /// URL of the first image attached to the selected memo, if any.
    fn selected_image_url(&self) -> Option<String> {
        let memo = self.memos.get(self.selected)?;
        let att = memo.attachments_all().into_iter().find(|a| a.is_image())?;
        self.client.attachment_url(att).ok()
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
            Paragraph::new("]/[ 日   }/{ 月   t 今日   c 日付選択   ↑↓ 選択   g 再取得   q 終了")
                .style(Style::default().add_modifier(Modifier::DIM)),
            rows[2],
        );

        let cols = Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(rows[1]);

        // Left: list of the day's memos.
        let items: Vec<ListItem> = self
            .memos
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
        let list = List::new(items)
            .block(Block::bordered().title("メモ"))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        if !self.memos.is_empty() {
            state.select(Some(self.selected));
        }
        f.render_stateful_widget(list, cols[0], &mut state);

        // Right: text of the selected memo, and its image below it when there is one.
        let detail = match self.memos.get(self.selected) {
            Some(m) => {
                let time = m
                    .timestamp()
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                format!("{time}\n\n{}", m.content)
            }
            None => "（この日のメモはありません）".to_string(),
        };
        let image_url = self.selected_image_url();
        let has_image = image_url
            .as_ref()
            .is_some_and(|u| self.images.contains_key(u));
        let right = if has_image {
            Layout::vertical([Constraint::Min(3), Constraint::Percentage(60)]).split(cols[1])
        } else {
            Layout::vertical([Constraint::Min(0)]).split(cols[1])
        };
        f.render_widget(
            Paragraph::new(detail)
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title("本文")),
            right[0],
        );
        if let (true, Some(url)) = (has_image, image_url) {
            if let Some(proto) = self.images.get_mut(&url) {
                f.render_stateful_widget(StatefulImage::default(), right[1], proto);
            }
        }

        if let Mode::Calendar(cursor) = self.mode {
            draw_calendar(f, rows[1], cursor);
        }
    }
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

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w.min(area.width), h.min(area.height))
}

fn draw_calendar(f: &mut Frame, area: Rect, cursor: NaiveDate) {
    let popup = centered(area, 30, 11);
    f.render_widget(Clear, popup);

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
    lines.push(Line::from("←→ 日  ↑↓ 週  PgUp/Dn 月"));
    lines.push(Line::from("Enter 決定  Esc 取消"));

    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title("日付")),
        popup,
    );
}
