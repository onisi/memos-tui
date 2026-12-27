use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Datelike, Days, Local, NaiveDate};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use image::DynamicImage;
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
use crate::views;

/// How many memos the middle column tries to show before stopping to fetch.
const WANT_ITEMS: usize = 60;
/// How far below the cursor the feed is kept loaded.
const PREFETCH_AHEAD: usize = 40;
/// Longest side of a decoded image before it is handed to the terminal renderer.
const MAX_IMAGE_PX: u32 = 1200;
/// The image is drawn only after the selection has rested this long, so quick moves stay smooth.
const IMAGE_SETTLE: Duration = Duration::from_millis(250);

/// One page of the unfiltered listing, with the next page token.
type PageResult = anyhow::Result<(Vec<Memo>, Option<String>)>;
/// A downloaded and decoded image, keyed by its URL.
type ImageResult = (String, anyhow::Result<DynamicImage>);

/// Which pane receives the cursor keys.
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Calendar,
    Views,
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
    /// Anchor day. The memo list shows this day and every earlier day.
    date: NaiveDate,
    /// Calendar cursor. Moves with the memo cursor.
    cal: NaiveDate,
    focus: Focus,
    /// Unfiltered memos fetched so far, newest first. Only appended to.
    feed: Vec<Memo>,
    /// True once the server has no further page.
    feed_end: bool,
    /// Token for the next page of `feed`.
    feed_token: Option<String>,
    /// Page request in flight, if any.
    fetching: Option<Receiver<PageResult>>,
    /// Memos of the active view, across all dates.
    view_memos: Vec<Memo>,
    /// Indices into `source()`, in display order (days newest first, then time). Rebuilt on change.
    order: Vec<usize>,
    /// Selected memo as an index into `source()`. Stays valid when pages are appended.
    sel: Option<usize>,
    /// Number of memos the list should have; the feed is extended in the background until then.
    want: usize,
    /// Tags over all memos, from the stats API. `None` when that request failed.
    all_tags: Option<Vec<(String, usize)>>,
    tag_cursor: usize,
    /// Checked tags. A memo is shown when it has at least one of them; empty means all.
    chosen: BTreeSet<String>,
    /// Saved views from `~/.config/memos-tui/views.toml`.
    views: Vec<views::View>,
    view_cursor: usize,
    /// Index into `views` while a view is shown instead of the day list.
    active_view: Option<usize>,
    images: HashMap<String, StatefulProtocol>,
    img_tx: Sender<ImageResult>,
    img_rx: Receiver<ImageResult>,
    img_pending: HashSet<String>,
    /// When the memo cursor last moved.
    last_nav: Instant,
    status: String,
}

impl App {
    pub fn new(client: Client, picker: Picker) -> Self {
        let today = Local::now().date_naive();
        let (img_tx, img_rx) = mpsc::channel();
        Self {
            client,
            picker,
            date: today,
            cal: today,
            focus: Focus::Memos,
            feed: Vec::new(),
            feed_end: false,
            feed_token: None,
            fetching: None,
            view_memos: Vec::new(),
            order: Vec::new(),
            sel: None,
            want: WANT_ITEMS,
            all_tags: None,
            tag_cursor: 0,
            chosen: BTreeSet::new(),
            views: Vec::new(),
            view_cursor: 0,
            active_view: None,
            images: HashMap::new(),
            img_tx,
            img_rx,
            img_pending: HashSet::new(),
            last_nav: Instant::now(),
            status: String::new(),
        }
    }

    pub fn run(mut self, terminal: &mut DefaultTerminal) -> anyhow::Result<()> {
        self.refresh();
        let mut dirty = true;
        let mut settled = false;
        loop {
            // Background work first; anything that arrived makes the screen dirty.
            if self.pump() {
                dirty = true;
            }
            // Redraw once when the selection comes to rest, so the image appears then.
            let now_settled = self.image_settled();
            if now_settled != settled {
                settled = now_settled;
                dirty = true;
            }
            self.top_up();
            self.request_image();
            if dirty {
                terminal.draw(|f| self.draw(f))?;
                dirty = false;
            }
            if event::poll(Duration::from_millis(100))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Press {
                        if self.handle_key(key) == Flow::Quit {
                            break;
                        }
                        dirty = true;
                    }
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // State

    /// The data the middle column shows: the active view, or the whole feed.
    fn source(&self) -> &[Memo] {
        match self.active_view {
            Some(_) => self.view_memos.as_slice(),
            None => self.feed.as_slice(),
        }
    }

    /// Rebuild `order`: filter by anchor day and tags, then sort newest day first.
    fn rebuild_order(&mut self) {
        let in_view = self.active_view.is_some();
        let date = self.date;
        let chosen = &self.chosen;
        let src = self.source();
        let mut idx: Vec<usize> = (0..src.len())
            .filter(|&i| in_view || src[i].local_date().is_some_and(|d| d <= date))
            .filter(|&i| chosen.is_empty() || src[i].tags().iter().any(|t| chosen.contains(t)))
            .collect();
        idx.sort_by(|&a, &b| {
            src[b]
                .local_date()
                .cmp(&src[a].local_date())
                .then_with(|| ts(&src[a]).cmp(&ts(&src[b])))
        });
        self.order = idx;
    }

    /// The list as memo references, in display order.
    fn list(&self) -> Vec<&Memo> {
        let src = self.source();
        self.order.iter().filter_map(|&i| src.get(i)).collect()
    }

    /// Position of the selected memo in `order` (0 when nothing is selected).
    fn sel_pos(&self) -> usize {
        self.sel
            .and_then(|s| self.order.iter().position(|&i| i == s))
            .unwrap_or(0)
    }

    fn selected_memo(&self) -> Option<&Memo> {
        let i = *self.order.get(self.sel_pos())?;
        self.source().get(i)
    }

    fn selected_image_url(&self) -> Option<String> {
        let memo = self.selected_memo()?;
        let att = memo.attachments_all().into_iter().find(|a| a.is_image())?;
        self.client.attachment_url(att).ok()
    }

    /// True once the memo cursor has rested long enough to draw its image.
    fn image_settled(&self) -> bool {
        self.last_nav.elapsed() >= IMAGE_SETTLE
    }

    /// Move the memo cursor by position and let the calendar follow it.
    fn select_pos(&mut self, p: usize) {
        self.last_nav = Instant::now();
        self.sel = self.order.get(p).copied();
        let d = self.selected_memo().and_then(|m| m.local_date());
        if let Some(d) = d {
            self.cal = d;
        }
    }

    /// Put the memo cursor on the first memo of the anchor day, or on the top of the list.
    fn reanchor(&mut self) {
        let date = self.date;
        let src = self.source();
        let p = self
            .order
            .iter()
            .position(|&i| src[i].local_date() == Some(date))
            .unwrap_or(0);
        self.last_nav = Instant::now();
        self.sel = self.order.get(p).copied();
    }

    /// Tags shown in the tag pane with their counts.
    fn tag_list(&self) -> Vec<(String, usize)> {
        match &self.all_tags {
            Some(all) => all.clone(),
            None => {
                let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                for m in self.list() {
                    for t in m.tags() {
                        *counts.entry(t).or_insert(0) += 1;
                    }
                }
                counts.into_iter().collect()
            }
        }
    }

    /// Fetch the tag list over all memos. Returns a notice when that fails.
    fn load_tags(&mut self) -> Option<String> {
        match self.client.fetch_tags() {
            Ok(all) => {
                self.all_tags = Some(all);
                None
            }
            Err(e) => {
                self.all_tags = None;
                Some(format!("タグ一覧の取得に失敗（表示中のメモから集計）: {e:#}"))
            }
        }
    }

    // ------------------------------------------------------------------
    // Background fetching

    fn reset_feed(&mut self) {
        self.feed.clear();
        self.feed_end = false;
        self.feed_token = None;
        self.fetching = None;
    }

    /// Start fetching the next feed page on a worker thread.
    fn request_page(&mut self) {
        let client = self.client.clone();
        let token = self.feed_token.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(client.fetch_page(token.as_deref()));
        });
        self.fetching = Some(rx);
        self.update_status();
    }

    /// Keep the feed loaded until the list reaches `want`.
    fn top_up(&mut self) {
        if self.active_view.is_some() || self.feed_end || self.fetching.is_some() {
            return;
        }
        if self.order.len() < self.want {
            self.request_page();
        }
    }

    /// Apply whatever the background work has delivered. Returns true when the screen changed.
    fn pump(&mut self) -> bool {
        let mut changed = false;

        let result = match self.fetching.as_ref() {
            Some(rx) => rx.try_recv(),
            None => Err(TryRecvError::Empty),
        };
        match result {
            Ok(Ok((items, next))) => {
                let was_empty = self.order.is_empty();
                self.feed.extend(items);
                match next {
                    Some(t) => self.feed_token = Some(t),
                    None => {
                        self.feed_token = None;
                        self.feed_end = true;
                    }
                }
                self.fetching = None;
                if self.active_view.is_none() {
                    self.rebuild_order();
                    if was_empty {
                        self.reanchor();
                    }
                }
                self.update_status();
                changed = true;
            }
            Ok(Err(e)) => {
                self.fetching = None;
                self.status = format!("取得に失敗: {e:#}");
                changed = true;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.fetching = None,
        }

        while let Ok((url, res)) = self.img_rx.try_recv() {
            self.img_pending.remove(&url);
            match res {
                Ok(img) => {
                    let proto = self.picker.new_resize_protocol(img);
                    self.images.insert(url, proto);
                    changed = true;
                }
                Err(e) => self.status = format!("画像の取得に失敗: {e:#}"),
            }
        }
        changed
    }

    /// Start downloading the selected memo's image, unless it is already here or on its way.
    fn request_image(&mut self) {
        // Don't start downloads while the cursor is still moving.
        if !self.image_settled() {
            return;
        }
        let Some(url) = self.selected_image_url() else {
            return;
        };
        if self.images.contains_key(&url) || self.img_pending.contains(&url) {
            return;
        }
        self.img_pending.insert(url.clone());
        let client = self.client.clone();
        let tx = self.img_tx.clone();
        thread::spawn(move || {
            // Shrink here, off the UI thread: drawing a full-size photo would block the screen.
            let res = client
                .fetch_bytes(&url)
                .and_then(|bytes| image::load_from_memory(&bytes).map_err(anyhow::Error::from))
                .map(|img| img.thumbnail(MAX_IMAGE_PX, MAX_IMAGE_PX));
            let _ = tx.send((url, res));
        });
    }

    fn update_status(&mut self) {
        let n = self.order.len();
        self.status = match self.active_view {
            Some(i) => {
                let name = self.views.get(i).map(|v| v.name.as_str()).unwrap_or("");
                format!("ビュー「{name}」 {n} 件")
            }
            None => {
                let more = if self.feed_end {
                    ""
                } else if self.fetching.is_some() {
                    "（取得中…）"
                } else {
                    "（↓キーでさらに取得）"
                };
                format!("{n} 件{more}")
            }
        };
    }

    /// Re-anchor the list on the current day and load what it needs.
    fn reload_day(&mut self) {
        self.rebuild_order();
        self.want = WANT_ITEMS;
        self.reanchor();
        self.update_status();
    }

    /// Full refresh (`g`, and at startup): feed, tags, views file, active view.
    fn refresh(&mut self) {
        self.reset_feed();
        let mut notices = Vec::new();
        if let Some(n) = self.load_tags() {
            notices.push(n);
        }
        match views::load() {
            Ok(v) => self.views = v,
            Err(e) => notices.push(format!("ビューの読込に失敗: {e:#}")),
        }
        match self.active_view {
            Some(i) => self.activate_view(i),
            None => self.reload_day(),
        }
        if !notices.is_empty() {
            self.status = notices.join(" | ");
        }
    }

    fn go(&mut self, date: NaiveDate) {
        self.date = date;
        self.cal = date;
        self.active_view = None;
        self.view_memos.clear();
        self.reload_day();
    }

    /// Show the memos of a saved view (all dates) in the middle column.
    fn activate_view(&mut self, i: usize) {
        let Some(view) = self.views.get(i).cloned() else {
            return;
        };
        self.status = format!("ビュー「{}」を取得中...", view.name);
        match self.client.fetch_view(&view.filter) {
            Ok(items) => {
                self.view_memos = items;
                self.active_view = Some(i);
                self.rebuild_order();
                self.select_pos(0);
                self.update_status();
            }
            Err(e) => self.status = format!("ビューの取得に失敗: {e:#}"),
        }
    }

    /// After the tag filter changes: rebuild, then place the cursor.
    fn apply_tag_change(&mut self) {
        self.rebuild_order();
        self.want = WANT_ITEMS;
        self.reanchor();
        let p = self.sel_pos();
        self.select_pos(p);
        self.update_status();
    }

    fn next_focus(&self) -> Focus {
        match self.focus {
            Focus::Calendar if self.views.is_empty() => Focus::Tags,
            Focus::Calendar => Focus::Views,
            Focus::Views => Focus::Tags,
            Focus::Tags => Focus::Memos,
            Focus::Memos => Focus::Calendar,
        }
    }

    fn prev_focus(&self) -> Focus {
        match self.focus {
            Focus::Calendar => Focus::Memos,
            Focus::Views => Focus::Calendar,
            Focus::Tags if self.views.is_empty() => Focus::Calendar,
            Focus::Tags => Focus::Views,
            Focus::Memos => Focus::Tags,
        }
    }

    // ------------------------------------------------------------------
    // Keys

    fn handle_key(&mut self, key: KeyEvent) -> Flow {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Flow::Quit,
            KeyCode::BackTab => self.focus = self.prev_focus(),
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.focus = self.prev_focus()
            }
            KeyCode::Tab => self.focus = self.next_focus(),
            KeyCode::Char(']') => self.go(self.date + Days::new(1)),
            KeyCode::Char('[') => self.go(self.date - Days::new(1)),
            KeyCode::Char('}') => self.go(add_months(self.date, 1)),
            KeyCode::Char('{') => self.go(add_months(self.date, -1)),
            KeyCode::Char('t') => self.go(Local::now().date_naive()),
            KeyCode::Char('g') => self.refresh(),
            code => match self.focus {
                Focus::Calendar => self.key_calendar(code),
                Focus::Views => self.key_views(code),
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

    fn key_views(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.view_cursor = self.view_cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.view_cursor + 1 < self.views.len() {
                    self.view_cursor += 1;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_view(self.view_cursor),
            KeyCode::Char('x') => {
                // Leave the view and go back to the day list.
                self.active_view = None;
                self.view_memos.clear();
                self.reload_day();
            }
            _ => {}
        }
    }

    fn key_tags(&mut self, code: KeyCode) {
        let len = self.tag_list().len();
        self.tag_cursor = self.tag_cursor.min(len.saturating_sub(1));
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.tag_cursor = self.tag_cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.tag_cursor + 1 < len {
                    self.tag_cursor += 1;
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                let name = self.tag_list().get(self.tag_cursor).map(|(n, _)| n.clone());
                if let Some(name) = name {
                    if !self.chosen.remove(&name) {
                        self.chosen.insert(name);
                    }
                    self.apply_tag_change();
                }
            }
            KeyCode::Char('x') => {
                self.chosen.clear();
                self.apply_tag_change();
            }
            _ => {}
        }
    }

    fn key_memos(&mut self, code: KeyCode) {
        // Ask the background loader to stay ahead of the cursor.
        if matches!(code, KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown) {
            self.want = self.sel_pos() + PREFETCH_AHEAD;
        }
        let n = self.order.len();
        if n == 0 {
            return;
        }
        let cur = self.sel_pos();
        let dates: Vec<Option<NaiveDate>> = self.list().iter().map(|m| m.local_date()).collect();
        // Index of the first memo of each day group.
        let starts: Vec<usize> = (0..n).filter(|&i| i == 0 || dates[i] != dates[i - 1]).collect();
        let next = match code {
            KeyCode::Up | KeyCode::Char('k') => cur.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (cur + 1).min(n - 1),
            // Jump across day boundaries: previous / next day group.
            KeyCode::PageUp => starts.iter().rev().copied().find(|&s| s < cur).unwrap_or(0),
            KeyCode::PageDown => starts.iter().copied().find(|&s| s > cur).unwrap_or(n - 1),
            _ => return,
        };
        self.select_pos(next);
        self.update_status();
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
                "Tab/Shift+Tab 欄切替  ]/[ 日  }/{ 月  t 今日  g 再取得  q 終了  |  メモ: ↑↓ 移動 PgUp/PgDn 日の移動  |  ビュー: Enter 表示 x 戻る  |  タグ: Space 選択 x 解除",
            )
            .style(Style::default().add_modifier(Modifier::DIM)),
            rows[2],
        );

        // Column 1: calendar, views, tags. Column 2: memo list. Column 3: detail.
        let cols = Layout::horizontal([
            Constraint::Percentage(28),
            Constraint::Percentage(27),
            Constraint::Percentage(45),
        ])
        .split(rows[1]);
        // The views pane is absent when there are no views.
        let views_h = if self.views.is_empty() {
            0
        } else {
            (self.views.len() as u16 + 2).min(8)
        };
        let left = Layout::vertical([
            Constraint::Length(10),
            Constraint::Length(views_h),
            Constraint::Min(0),
        ])
        .split(cols[0]);

        self.draw_calendar(f, left[0]);
        if views_h > 0 {
            self.draw_views(f, left[1]);
        }
        self.draw_tags(f, left[2]);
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

    fn draw_views(&self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .views
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let mark = if self.active_view == Some(i) { "▶" } else { " " };
                ListItem::new(format!("{mark} {}", v.name))
            })
            .collect();
        let list = List::new(items)
            .block(frame_block("ビュー", self.focus == Focus::Views))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        state.select(Some(self.view_cursor));
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_tags(&self, f: &mut Frame, area: Rect) {
        let tags = self.tag_list();
        let items: Vec<ListItem> = tags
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
        if !tags.is_empty() {
            state.select(Some(self.tag_cursor.min(tags.len() - 1)));
        }
        f.render_stateful_widget(list, area, &mut state);
    }

    /// Memo list with a header row at the start of each day.
    fn draw_list(&self, f: &mut Frame, area: Rect) {
        let list = self.list();
        let cur = self.sel_pos();
        let mut items: Vec<ListItem> = Vec::new();
        let mut row_of_selected = None;
        let mut last_day: Option<Option<NaiveDate>> = None;
        for (i, m) in list.iter().enumerate() {
            let day = m.local_date();
            if last_day != Some(day) {
                if let Some(d) = day {
                    let text = format!("── {} ({}) ──", d.format("%Y-%m-%d"), weekday_ja(d));
                    let style = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
                    items.push(ListItem::new(Line::styled(text, style)));
                }
                last_day = Some(day);
            }
            if i == cur {
                row_of_selected = Some(items.len());
            }
            let time = m
                .timestamp()
                .map(|t| t.format("%H:%M").to_string())
                .unwrap_or_else(|| "--:--".into());
            let first = m.content.lines().next().unwrap_or("");
            items.push(ListItem::new(format!("{time} {first}")));
        }
        let title = format!("メモ ({})", list.len());
        let widget = List::new(items)
            .block(frame_block(&title, self.focus == Focus::Memos))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        state.select(row_of_selected);
        f.render_stateful_widget(widget, area, &mut state);
    }

    fn draw_detail(&mut self, f: &mut Frame, area: Rect) {
        // Build owned values first so the borrow of `self` ends before the image is drawn.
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

        let settled = self.image_settled();
        let parts = if url.is_some() {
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
        if let Some(u) = url {
            match self.images.get_mut(&u) {
                Some(proto) if settled => {
                    f.render_stateful_widget(StatefulImage::default(), parts[1], proto)
                }
                _ => {
                    let msg = if settled { "画像を読み込み中…" } else { "" };
                    f.render_widget(Paragraph::new(msg), parts[1]);
                }
            }
        }
    }
}

fn ts(m: &Memo) -> Option<i64> {
    m.timestamp().map(|t| t.timestamp())
}

fn frame_block(title: &str, focused: bool) -> Block<'_> {
    let style = if focused {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };
    Block::bordered().title(title).border_style(style)
}

fn weekday_ja(d: NaiveDate) -> &'static str {
    ["月", "火", "水", "木", "金", "土", "日"][d.weekday().num_days_from_monday() as usize]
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
