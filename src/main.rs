mod api;
mod app;
mod model;
mod views;

use anyhow::{Context, Result};
use ratatui_image::picker::Picker;

fn main() -> Result<()> {
    let host = std::env::var("MEMOS_HOST").unwrap_or_else(|_| "https://memos.nkonlab.net".into());
    let token = std::env::var("MEMOS_TOKEN").context("環境変数 MEMOS_TOKEN を設定してください")?;

    let client = api::Client::new(&host, &token)?;

    // 端末の画像プロトコル（kitty / iTerm2 / sixel など）は、代替画面に入る前に問い合わせる。
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));

    let mut terminal = ratatui::init();
    let result = app::App::new(client, picker).run(&mut terminal);
    ratatui::restore();
    result
}
