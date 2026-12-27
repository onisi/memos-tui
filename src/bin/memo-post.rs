//! Post standard input as a new memo.
//!
//!   echo "買い物メモ" | memo-post
//!   echo "旅程" | memo-post -t 旅行 -t 日次記録 -d 2026-12-20
//!
//! Uses the same environment as the TUI: MEMOS_TOKEN (required) and MEMOS_HOST.

use std::io::{self, Read};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{Local, NaiveDate, SecondsFormat, TimeZone, Utc};
use serde::Serialize;

const DEFAULT_TAG: &str = "TUI";

const USAGE: &str = "\
使い方: memo-post [オプション] < 本文
  標準入力の文字列を新規メモとして投稿します。

  -t, --tag NAME     タグ（# は付けても付けなくてもよい）。複数指定できます。
                     省略時は TUI
  -d, --date DATE    投稿日（YYYY-MM-DD）。その日の先頭（00:00）に表示されます。
                     省略時は今の時刻
  -h, --help         この説明を表示

環境変数: MEMOS_TOKEN（必須）, MEMOS_HOST（省略時 https://memos.nkonlab.net）";

#[derive(Serialize)]
struct NewMemo<'a> {
    content: &'a str,
    visibility: &'static str,
    /// RFC 3339 creation time; omitted means "now".
    #[serde(rename = "createTime", skip_serializing_if = "Option::is_none")]
    create_time: Option<String>,
}

struct Options {
    tags: Vec<String>,
    date: Option<NaiveDate>,
}

/// `None` when help was requested.
fn parse_args() -> Result<Option<Options>> {
    let mut tags = Vec::new();
    let mut date = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-t" | "--tag" => {
                let v = args.next().context("-t にはタグ名が必要です")?;
                let name = v.trim().trim_start_matches('#').to_string();
                if name.is_empty() || name.contains(char::is_whitespace) {
                    bail!("不正なタグ名: {v}");
                }
                tags.push(name);
            }
            "-d" | "--date" => {
                let v = args.next().context("-d には日付（YYYY-MM-DD）が必要です")?;
                let d = NaiveDate::parse_from_str(&v, "%Y-%m-%d")
                    .with_context(|| format!("日付の形式が不正です（YYYY-MM-DD）: {v}"))?;
                date = Some(d);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            }
            other => bail!("不明なオプション: {other}\n\n{USAGE}"),
        }
    }
    if tags.is_empty() {
        tags.push(DEFAULT_TAG.to_string());
    }
    Ok(Some(Options { tags, date }))
}

/// Put the tags on a first line, skipping any tag the body already has.
fn with_tags(body: &str, tags: &[String]) -> String {
    let words: Vec<&str> = body.split_whitespace().collect();
    let missing: Vec<String> = tags
        .iter()
        .map(|t| format!("#{t}"))
        .filter(|tag| !words.contains(&tag.as_str()))
        .collect();
    if missing.is_empty() {
        body.to_string()
    } else {
        format!("{}\n{}", missing.join(" "), body)
    }
}

/// Local midnight of `date`, as RFC 3339 in UTC.
fn day_start(date: NaiveDate) -> Result<String> {
    let naive = date.and_hms_opt(0, 0, 0).context("不正な日付")?;
    let local = Local
        .from_local_datetime(&naive)
        .earliest()
        .context("ローカル時刻を特定できません")?;
    Ok(local
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn main() -> Result<()> {
    let Some(opts) = parse_args()? else {
        return Ok(());
    };
    let host = std::env::var("MEMOS_HOST").unwrap_or_else(|_| "https://memos.nkonlab.net".into());
    let token = std::env::var("MEMOS_TOKEN").context("環境変数 MEMOS_TOKEN を設定してください")?;

    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("標準入力を読めません")?;
    let body = input.trim_end();
    if body.trim().is_empty() {
        bail!("標準入力が空です");
    }
    let content = with_tags(body, &opts.tags);

    let create_time = match opts.date {
        Some(d) => Some(day_start(d)?),
        None => None,
    };

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("HTTP クライアントの作成に失敗")?;
    let url = format!("{}/api/memos", host.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&NewMemo {
            content: &content,
            visibility: "PRIVATE",
            create_time,
        })
        .send()
        .context("接続に失敗")?;

    let status = resp.status();
    if !status.is_success() {
        let detail = resp.text().unwrap_or_default();
        bail!("投稿に失敗: HTTP {status} {detail}");
    }
    println!("投稿しました");
    Ok(())
}
