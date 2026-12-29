use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Datelike, Days, Local, NaiveDate};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use image::DynamicImage;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap},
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
const MAX_IMAGE_PX: u32 = 800;
/// The image is drawn only after the selection has rested this long, so quick moves stay smooth.
const IMAGE_SETTLE: Duration = Duration::from_millis(250);

/// Text a new memo starts with: the default tag, then a line for the body.
const COMPOSE_START: &str = "#TUI\n";

/// Key reference shown by `h`.
const HELP: &str = "\
移動・欄
  Tab / Shift+Tab   欄を順に切り替え（カレンダー → ビュー → タグ → メモ）
  ] [               前日 / 翌日        } {  前月 / 翌月        t  今日

カレンダー欄
  ↑ ↓ ← →           日を移動          PgUp / PgDn  月を移動
  Enter             その日の一覧を表示

ビュー欄
  ↑ ↓               選択              Enter  表示
  x                 ビュー・検索を解除

タグ欄
  ↑ ↓               選択              Space / Enter  チェックを付ける・外す
  x                 チェックを全部外す

メモ欄
  ↑ ↓               1 件ずつ移動      PgUp / PgDn  前後の日へ移動
  （選ぶと、カレンダーもそのメモの日に移ります）
  D                 削除（確認して y で確定、他のキーで取消）

検索・フィルター
  /                 本文の語で検索（空の Enter で解除）
  :                 フィルター式で絞り込み（例: has_image、tag in [\"TUI\"]）
  g                 いまの検索・ビューを含めて再取得

新規メモ
  n                 新規作成（今日の日付）
  N                 選択中のメモの直前に挿入
  Enter 改行   Ctrl+S 投稿   Esc 取消（編集中）

マウス（端末が対応している場合）
  クリック          項目を選ぶ・開く（日付は移動、ビューは表示、タグはチェック）
  ホイール          欄をスクロール（本文はその場でスクロール）
  リンク欄のクリック  ブラウザで開く
  文字を選ぶには Shift を押しながらドラッグ

その他
  i                 画像の表示・非表示を切り替え
  h                 この一覧を表示（どのキーでも閉じます）
  q / Esc           終了";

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

/// What the text input is for.
#[derive(Clone, Copy, PartialEq)]
enum InputKind {
    /// One line in the footer; Enter runs a keyword search (`/`).
    Search,
    /// One line in the footer; Enter runs a Memos filter expression (`:`).
    Filter,
    /// Multi-line text in the detail pane; Ctrl+S posts it.
    Compose,
}

/// The active search, kept so that `g` can run it again.
#[derive(Clone)]
enum Search {
    /// Body text containing this word.
    Keyword(String),
    /// A Memos filter expression, as typed.
    Expr(String),
}

#[derive(PartialEq)]
enum Flow {
    Continue,
    Quit,
}

/// Screen areas from the last frame, used to route mouse events.
#[derive(Default)]
struct Hit {
    cal: Rect,
    views: Rect,
    tags: Rect,
    list: Rect,
    detail: Rect,
    /// The links box, and the URLs it lists (empty when the memo has none).
    links: Rect,
    link_urls: Vec<String>,
    /// First visible row of each pane, as reported by the list widget.
    views_offset: usize,
    tags_offset: usize,
    list_offset: usize,
    /// For each row of the memo list: its position in `order`, or `None` for a day header.
    list_rows: Vec<Option<usize>>,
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
    /// Active search and its results, across all dates.
    search: Option<Search>,
    search_memos: Vec<Memo>,
    /// Text being typed, if any.
    input: Option<(InputKind, String)>,
    /// The key reference overlay is open.
    help: bool,
    /// Set by `N`: the day and display time (RFC 3339) the next post should get.
    insert_at: Option<(NaiveDate, String)>,
    /// Memo name waiting for confirmation after `D`. Any key but `y` cancels.
    pending_delete: Option<String>,
    /// Whether the memo's image is shown and fetched. Toggled with `i`.
    show_images: bool,
    /// Screen areas of the last frame.
    hit: Hit,
    /// Lines the memo body is scrolled down by.
    detail_scroll: u16,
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
    /// Saved views (from the server; views.toml when the server cannot be read).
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
            search: None,
            search_memos: Vec::new(),
            input: None,
            help: false,
            insert_at: None,
            pending_delete: None,
            show_images: true,
            hit: Hit::default(),
            detail_scroll: 0,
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
                // Apply every event already waiting before the next redraw. A trackpad sends
                // a burst of scroll events; one redraw per event made the list look frozen.
                loop {
                    let quit = match event::read()? {
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            dirty = true;
                            self.handle_key(key) == Flow::Quit
                        }
                        Event::Mouse(m) => {
                            if self.handle_mouse(m) {
                                dirty = true;
                            }
                            false
                        }
                        Event::Resize(..) => {
                            dirty = true;
                            false
                        }
                        _ => false,
                    };
                    if quit {
                        return Ok(());
                    }
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // State

    /// The data the middle column shows: search results, a view, or the whole feed.
    fn source(&self) -> &[Memo] {
        if self.search.is_some() {
            self.search_memos.as_slice()
        } else {
            match self.active_view {
                Some(_) => self.view_memos.as_slice(),
                None => self.feed.as_slice(),
            }
        }
    }

    /// True when the middle column is the day list (not a search or a view).
    fn uses_feed(&self) -> bool {
        self.search.is_none() && self.active_view.is_none()
    }

    /// Rebuild `order`: filter by anchor day and tags, then sort newest day first.
    fn rebuild_order(&mut self) {
        let flat = !self.uses_feed();
        let date = self.date;
        let chosen = &self.chosen;
        let src = self.source();
        let mut idx: Vec<usize> = (0..src.len())
            .filter(|&i| flat || src[i].local_date().is_some_and(|d| d <= date))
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
        // A different memo starts at the top of its body.
        self.detail_scroll = 0;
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
        if !self.uses_feed() || self.feed_end || self.fetching.is_some() {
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
                if self.uses_feed() {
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
        // Hidden images are not downloaded. Don't start downloads while the cursor is still moving.
        if !self.show_images || !self.image_settled() {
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
        self.status = if let Some(spec) = &self.search {
            let label = match spec {
                Search::Keyword(t) => format!("検索「{t}」"),
                Search::Expr(e) => format!("フィルター「{e}」"),
            };
            format!("{label} {n} 件")
        } else {
            match self.active_view {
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

    /// Full refresh (`g`, after posting, and at startup): feed, tags, views, and the current search or view.
    fn refresh(&mut self) {
        self.reset_feed();
        let mut notices = Vec::new();
        if let Some(n) = self.load_tags() {
            notices.push(n);
        }
        // Views saved on the server (the Web 画面と同じもの). views.toml is only a fallback.
        match self.client.fetch_server_views() {
            Ok(list) => {
                self.views = list
                    .into_iter()
                    .map(|(name, filter)| views::View { name, filter })
                    .collect();
            }
            Err(e) => {
                notices.push(format!("サーバーのビュー取得に失敗（views.toml を使用）: {e:#}"));
                match views::load() {
                    Ok(v) => self.views = v,
                    Err(e2) => notices.push(format!("ビューの読込に失敗: {e2:#}")),
                }
            }
        }
        match (self.search.clone(), self.active_view) {
            (Some(Search::Keyword(t)), _) => self.run_search(&t),
            (Some(Search::Expr(e)), _) => self.run_expr(&e),
            (None, Some(i)) => self.activate_view(i),
            (None, None) => self.reload_day(),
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
        self.search = None;
        self.search_memos.clear();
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
                self.search = None;
                self.search_memos.clear();
                self.rebuild_order();
                self.select_pos(0);
                self.update_status();
            }
            Err(e) => self.status = format!("ビューの取得に失敗: {e:#}"),
        }
    }

    /// Run a keyword search over all memos. An empty text clears the search.
    fn run_search(&mut self, text: &str) {
        if text.is_empty() {
            self.clear_search();
            return;
        }
        self.status = format!("検索「{text}」を取得中...");
        match self.client.fetch_search(text) {
            Ok(items) => self.apply_search(Search::Keyword(text.to_string()), items),
            Err(e) => self.status = format!("検索に失敗: {e:#}"),
        }
    }

    /// Run a Memos filter expression (CEL, as in the Web views) over all memos.
    /// An empty text clears the search. An invalid expression shows the server's error.
    fn run_expr(&mut self, text: &str) {
        if text.is_empty() {
            self.clear_search();
            return;
        }
        self.status = format!("フィルター「{text}」を取得中...");
        match self.client.fetch_view(text) {
            Ok(items) => self.apply_search(Search::Expr(text.to_string()), items),
            Err(e) => self.status = format!("フィルターが通りません: {e:#}"),
        }
    }

    fn apply_search(&mut self, spec: Search, items: Vec<Memo>) {
        self.search_memos = items;
        self.search = Some(spec);
        self.active_view = None;
        self.view_memos.clear();
        self.rebuild_order();
        self.select_pos(0);
        self.update_status();
    }

    fn clear_search(&mut self) {
        self.search = None;
        self.search_memos.clear();
        self.reload_day();
    }

    /// `N`: compose a memo that sorts just before the selected memo.
    fn begin_insert(&mut self) {
        let Some(m) = self.selected_memo() else {
            self.status = "挿入先のメモがありません".into();
            return;
        };
        let (Some(ts), Some(day)) = (m.timestamp(), m.local_date()) else {
            self.status = "挿入先の時刻が分かりません".into();
            return;
        };
        // One second earlier than the selected memo, in UTC for the API.
        let before = (ts - chrono::Duration::seconds(1))
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.insert_at = Some((day, before));
        self.input = Some((InputKind::Compose, COMPOSE_START.to_string()));
    }

    /// Post a new memo, then reload so it shows up: on today's list, or on the day it was inserted into.
    fn post(&mut self, text: String) {
        // Nothing typed beyond the default tag counts as empty.
        if text.trim().is_empty() || text.trim() == COMPOSE_START.trim() {
            self.status = "空のメモは投稿しません".into();
            return;
        }
        let insert = self.insert_at.take();
        let display = insert.as_ref().map(|(_, t)| t.as_str());
        match self.client.create_memo(&text, display) {
            Ok(()) => {
                let day = insert
                    .as_ref()
                    .map(|(d, _)| *d)
                    .unwrap_or_else(|| Local::now().date_naive());
                self.go(day);
                self.refresh();
                self.status = format!("投稿しました | {}", self.status);
            }
            Err(e) => self.status = format!("投稿に失敗: {e:#}"),
        }
    }

    /// Clicks select or open; the wheel scrolls. Returns true when the screen should be redrawn.
    fn handle_mouse(&mut self, m: MouseEvent) -> bool {
        let click = matches!(m.kind, MouseEventKind::Down(MouseButton::Left));
        let up = matches!(m.kind, MouseEventKind::ScrollUp);
        let down = matches!(m.kind, MouseEventKind::ScrollDown);
        if !(click || up || down) {
            return false;
        }
        // The key reference is closed by a click; a typed line ignores the mouse.
        if self.help {
            if click {
                self.help = false;
            }
            return true;
        }
        if self.input.is_some() {
            return false;
        }
        let (x, y) = (m.column, m.row);
        let towards = |up: bool, a: KeyCode, b: KeyCode| if up { a } else { b };

        if inside(self.hit.cal, x, y) {
            self.focus = Focus::Calendar;
            if click {
                if let Some(day) = self.cal_day_at(x, y) {
                    self.go(day);
                }
            } else {
                self.key_calendar(towards(up, KeyCode::PageUp, KeyCode::PageDown));
            }
        } else if inside(self.hit.views, x, y) {
            self.focus = Focus::Views;
            if click {
                let row = row_in(self.hit.views, y) + self.hit.views_offset;
                if row < self.views.len() {
                    self.view_cursor = row;
                    self.activate_view(row);
                }
            } else {
                self.key_views(towards(up, KeyCode::Up, KeyCode::Down));
            }
        } else if inside(self.hit.tags, x, y) {
            self.focus = Focus::Tags;
            if click {
                let row = row_in(self.hit.tags, y) + self.hit.tags_offset;
                if row < self.tag_list().len() {
                    self.tag_cursor = row;
                    // Same as Space on the tag pane: check or uncheck it.
                    self.key_tags(KeyCode::Char(' '));
                }
            } else {
                self.key_tags(towards(up, KeyCode::Up, KeyCode::Down));
            }
        } else if inside(self.hit.list, x, y) {
            self.focus = Focus::Memos;
            if click {
                let row = row_in(self.hit.list, y) + self.hit.list_offset;
                if let Some(Some(p)) = self.hit.list_rows.get(row).copied() {
                    self.select_pos(p);
                    self.update_status();
                }
            } else {
                self.key_memos(towards(up, KeyCode::Up, KeyCode::Down));
            }
        } else if inside(self.hit.detail, x, y) {
            if inside(self.hit.links, x, y) {
                if click {
                    let row = row_in(self.hit.links, y);
                    if let Some(url) = self.hit.link_urls.get(row).cloned() {
                        self.open_link(&url);
                    }
                }
            } else if up {
                self.detail_scroll = self.detail_scroll.saturating_sub(3);
            } else if down {
                self.detail_scroll = self.detail_scroll.saturating_add(3);
            }
        }
        true
    }

    /// The day under a click in the calendar, if the click is on a day.
    fn cal_day_at(&self, x: u16, y: u16) -> Option<NaiveDate> {
        let r = self.hit.cal;
        // Inside the border: the month row, the weekday row, then one row per week.
        // Each day cell is 4 columns wide.
        let (inner_x, inner_y) = (r.x + 1, r.y + 1);
        if x < inner_x || y < inner_y + 2 {
            return None;
        }
        let col = ((x - inner_x) / 4) as usize;
        if col >= 7 {
            return None;
        }
        let week = (y - inner_y - 2) as usize;
        let cursor = self.cal;
        let first = NaiveDate::from_ymd_opt(cursor.year(), cursor.month(), 1)?;
        let offset = first.weekday().num_days_from_sunday() as usize;
        let idx = week * 7 + col;
        if idx < offset {
            return None;
        }
        NaiveDate::from_ymd_opt(cursor.year(), cursor.month(), (idx - offset + 1) as u32)
    }

    /// Open a link in the browser, without waiting for it.
    fn open_link(&mut self, url: &str) {
        // Each system has its own opener. Windows uses rundll32 rather than cmd, so `&` in a URL is safe.
        let spawned = if cfg!(target_os = "macos") {
            std::process::Command::new("open").arg(url).spawn()
        } else if cfg!(windows) {
            std::process::Command::new("rundll32")
                .args(["url.dll,FileProtocolHandler", url])
                .spawn()
        } else {
            std::process::Command::new("xdg-open").arg(url).spawn()
        };
        match spawned {
            Ok(_) => self.status = "リンクをブラウザで開きました".into(),
            Err(e) => self.status = format!("リンクを開けません: {e}"),
        }
    }

    /// `D`: ask before deleting the selected memo.
    fn ask_delete(&mut self) {
        let Some(m) = self.selected_memo() else {
            self.status = "削除するメモがありません".into();
            return;
        };
        if m.name.is_empty() {
            self.status = "このメモは ID が分からないため削除できません".into();
            return;
        }
        let name = m.name.clone();
        let preview: String = m.content.lines().next().unwrap_or("").chars().take(30).collect();
        self.status = format!("「{preview}」を削除します。y で確定、他のキーで取消");
        self.pending_delete = Some(name);
    }

    /// Delete the memo confirmed with `y`, then drop it from every list and keep the cursor nearby.
    fn delete_memo(&mut self, name: String) {
        let pos = self.sel_pos();
        match self.client.delete_memo(&name) {
            Ok(()) => {
                self.feed.retain(|m| m.name != name);
                self.view_memos.retain(|m| m.name != name);
                self.search_memos.retain(|m| m.name != name);
                self.rebuild_order();
                let n = self.order.len();
                if n == 0 {
                    self.sel = None;
                } else {
                    self.select_pos(pos.min(n - 1));
                }
                self.update_status();
                self.status = format!("削除しました | {}", self.status);
            }
            Err(e) => self.status = format!("削除に失敗: {e:#}"),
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
        // The key reference is closed by any key.
        if self.help {
            self.help = false;
            return Flow::Continue;
        }
        if self.input.is_some() {
            self.handle_input(key);
            return Flow::Continue;
        }
        // A pending delete takes the next key: `y` confirms, anything else cancels.
        if let Some(name) = self.pending_delete.take() {
            if key.code == KeyCode::Char('y') {
                self.delete_memo(name);
            } else {
                self.status = "削除を取り消しました".into();
            }
            return Flow::Continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Flow::Quit,
            KeyCode::Char('/') => {
                let text = match &self.search {
                    Some(Search::Keyword(t)) => t.clone(),
                    _ => String::new(),
                };
                self.input = Some((InputKind::Search, text));
            }
            KeyCode::Char(':') => self.input = Some((InputKind::Filter, String::new())),
            KeyCode::Char('n') => {
                self.insert_at = None;
                self.input = Some((InputKind::Compose, COMPOSE_START.to_string()));
            }
            KeyCode::Char('N') => self.begin_insert(),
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
            KeyCode::Char('h') => self.help = true,
            KeyCode::Char('i') => {
                self.show_images = !self.show_images;
                self.status = if self.show_images {
                    "画像を表示します".into()
                } else {
                    "画像を隠しました".into()
                };
            }
            code => match self.focus {
                Focus::Calendar => self.key_calendar(code),
                Focus::Views => self.key_views(code),
                Focus::Tags => self.key_tags(code),
                Focus::Memos => self.key_memos(code),
            },
        }
        Flow::Continue
    }

    /// Keys while the search line or the compose box is open.
    fn handle_input(&mut self, key: KeyEvent) {
        let Some((kind, mut buf)) = self.input.take() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let keep = match key.code {
            KeyCode::Esc => {
                self.insert_at = None;
                false
            }
            KeyCode::Enter => match kind {
                InputKind::Search => {
                    self.run_search(buf.trim());
                    false
                }
                InputKind::Filter => {
                    self.run_expr(buf.trim());
                    false
                }
                InputKind::Compose => {
                    buf.push('\n');
                    true
                }
            },
            KeyCode::Char('s') if ctrl && kind == InputKind::Compose => {
                self.post(buf.clone());
                false
            }
            KeyCode::Backspace => {
                buf.pop();
                true
            }
            KeyCode::Char(c) if !ctrl => {
                buf.push(c);
                true
            }
            _ => true,
        };
        if keep {
            self.input = Some((kind, buf));
        }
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
                // Leave the view or the search and go back to the day list.
                self.active_view = None;
                self.view_memos.clear();
                self.search = None;
                self.search_memos.clear();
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
        if code == KeyCode::Char('D') {
            self.ask_delete();
            return;
        }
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

        // Footer: the search line while searching, otherwise the key hints.
        let footer = match &self.input {
            Some((InputKind::Search, buf)) => {
                format!("検索: {buf}_    Enter 実行（空で解除）  Esc 取消")
            }
            Some((InputKind::Filter, buf)) => {
                format!("フィルター式: {buf}_    Enter 実行（空で解除）  Esc 取消")
            }
            Some((InputKind::Compose, _)) => "新規メモ: Enter 改行  Ctrl+S 投稿  Esc 取消".to_string(),
            None => "h ヘルプ  i 画像  Tab/Shift+Tab 欄切替  ]/[ 日  t 今日  g 再取得  / 検索  : フィルター  n 新規  N 直前に挿入  q 終了".to_string(),
        };
        f.render_widget(
            Paragraph::new(footer).style(Style::default().add_modifier(Modifier::DIM)),
            rows[2],
        );

        // Column 1: calendar, views, tags. Column 2: memo list. Column 3: detail or compose box.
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

        // Remember where each pane is, for mouse clicks.
        self.hit.cal = left[0];
        self.hit.views = if views_h > 0 { left[1] } else { Rect::default() };
        self.hit.tags = left[2];
        self.hit.list = cols[1];
        self.hit.detail = cols[2];
        self.hit.links = Rect::default();
        self.hit.link_urls.clear();

        self.draw_calendar(f, left[0]);
        if views_h > 0 {
            self.draw_views(f, left[1]);
        }
        self.draw_tags(f, left[2]);
        self.draw_list(f, cols[1]);

        let compose = match &self.input {
            Some((InputKind::Compose, buf)) => Some(buf.clone()),
            _ => None,
        };
        match compose {
            Some(buf) => {
                let title = if self.insert_at.is_some() {
                    "新規メモ（選択中のメモの直前に挿入）"
                } else {
                    "新規メモ"
                };
                let p = Paragraph::new(buf)
                    .wrap(Wrap { trim: false })
                    .block(frame_block(title, true));
                f.render_widget(p, cols[2]);
            }
            None => self.draw_detail(f, cols[2]),
        }

        if self.help {
            self.draw_help(f);
        }
    }

    /// The key reference, centered over the screen.
    fn draw_help(&self, f: &mut Frame) {
        let area = centered(f.area(), 84, 90);
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(HELP)
                .wrap(Wrap { trim: false })
                .block(frame_block("キー割り当て（どのキーでも閉じます）", true)),
            area,
        );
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

    fn draw_views(&mut self, f: &mut Frame, area: Rect) {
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
        self.hit.views_offset = state.offset();
    }

    fn draw_tags(&mut self, f: &mut Frame, area: Rect) {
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
        self.hit.tags_offset = state.offset();
    }

    /// Memo list with a header row at the start of each day.
    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        let list = self.list();
        let cur = self.sel_pos();
        let mut items: Vec<ListItem> = Vec::new();
        let mut row_pos: Vec<Option<usize>> = Vec::new();
        let mut row_of_selected = None;
        let mut last_day: Option<Option<NaiveDate>> = None;
        for (i, m) in list.iter().enumerate() {
            let day = m.local_date();
            if last_day != Some(day) {
                if let Some(d) = day {
                    let text = format!("── {} ({}) ──", d.format("%Y-%m-%d"), weekday_ja(d));
                    let style = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
                    items.push(ListItem::new(Line::styled(text, style)));
                    row_pos.push(None);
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
            row_pos.push(Some(i));
        }
        let title = format!("メモ ({})", list.len());
        let widget = List::new(items)
            .block(frame_block(&title, self.focus == Focus::Memos))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default();
        state.select(row_of_selected);
        f.render_stateful_widget(widget, area, &mut state);
        self.hit.list_offset = state.offset();
        self.hit.list_rows = row_pos;
    }

    fn draw_detail(&mut self, f: &mut Frame, area: Rect) {
        // Build owned values first so the borrow of `self` ends before the image is drawn.
        let (text, url, links) = match self.selected_memo() {
            Some(m) => {
                let time = m
                    .timestamp()
                    .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                (
                    format!("{time}\n\n{}", m.content),
                    self.selected_image_url(),
                    extract_links(&m.content),
                )
            }
            None => ("（条件に合うメモはありません）".to_string(), None, Vec::new()),
        };

        // Hidden with `i`: no image slot, so the body and links take the whole pane.
        let url = url.filter(|_| self.show_images);

        // Body, then the links box (when there are links), then the image (when there is one).
        let settled = self.image_settled();
        let link_h = if links.is_empty() {
            0
        } else {
            (links.len() as u16 + 2).min(8)
        };
        let mut constraints = vec![Constraint::Min(3)];
        if link_h > 0 {
            constraints.push(Constraint::Length(link_h));
        }
        if url.is_some() {
            constraints.push(Constraint::Percentage(60));
        }
        let parts = Layout::vertical(constraints).split(area);
        let mut slot = parts.iter();

        let body = slot.next().copied().unwrap_or(area);
        f.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .scroll((self.detail_scroll, 0))
                .block(frame_block("本文", false)),
            body,
        );

        if link_h > 0 {
            let box_area = slot.next().copied().unwrap_or(area);
            let lines: Vec<Line> = links.iter().map(|u| Line::from(u.as_str())).collect();
            f.render_widget(
                Paragraph::new(lines).block(frame_block("リンク（クリックで開く）", false)),
                box_area,
            );
            self.hit.links = box_area;
        } else {
            self.hit.links = Rect::default();
        }
        self.hit.link_urls = links;

        if let Some(u) = url {
            let img_area = slot.next().copied().unwrap_or(area);
            match self.images.get_mut(&u) {
                Some(proto) if settled => {
                    f.render_stateful_widget(StatefulImage::default(), img_area, proto)
                }
                _ => {
                    let msg = if settled { "画像を読み込み中…" } else { "" };
                    f.render_widget(Paragraph::new(msg), img_area);
                }
            }
        }
    }
}

/// `http://` and `https://` links in a memo body, in order, without repeats.
fn extract_links(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("http") {
        let tail = &rest[i..];
        if tail.starts_with("http://") || tail.starts_with("https://") {
            // A link ends at the first space, non-ASCII character or closing bracket or quote.
            let end = tail
                .find(|c: char| !c.is_ascii_graphic() || "<>\"'`)]}".contains(c))
                .unwrap_or(tail.len());
            let url = tail[..end]
                .trim_end_matches(|c: char| ",.;:!?".contains(c))
                .to_string();
            if url.len() > "https://".len() && !out.contains(&url) {
                out.push(url);
            }
            rest = &tail[end..];
        } else {
            rest = &tail["http".len()..];
        }
    }
    out
}

/// True when the cell (`x`, `y`) lies inside `r`.
fn inside(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

/// Row of `y` inside a bordered pane, counted from the first row below the top border.
fn row_in(r: Rect, y: u16) -> usize {
    y.saturating_sub(r.y + 1) as usize
}

/// A rectangle of `w_pct` × `h_pct` percent of `area`, centered.
fn centered(area: Rect, w_pct: u16, h_pct: u16) -> Rect {
    let v_margin = (100 - h_pct) / 2;
    let h_margin = (100 - w_pct) / 2;
    let v = Layout::vertical([
        Constraint::Percentage(v_margin),
        Constraint::Percentage(h_pct),
        Constraint::Percentage(v_margin),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage(h_margin),
        Constraint::Percentage(w_pct),
        Constraint::Percentage(h_margin),
    ])
    .split(v[1])[1]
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
