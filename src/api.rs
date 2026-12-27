use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{Days, Local, NaiveDate, TimeZone, Utc};
use serde::Deserialize;

use crate::model::{Attachment, Memo};

#[derive(Deserialize)]
struct ListResponse {
    #[serde(default)]
    memos: Vec<Memo>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

pub struct Client {
    http: reqwest::blocking::Client,
    host: String,
    token: String,
    /// Index of the time-field filter form that the server accepted last time.
    filter_index: usize,
}

impl Client {
    pub fn new(host: &str, token: &str) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("HTTP クライアントの作成に失敗")?;
        Ok(Self {
            http,
            host: host.trim_end_matches('/').to_string(),
            token: token.to_string(),
            filter_index: 0,
        })
    }

    fn get(&self, url: &str) -> Result<reqwest::blocking::Response> {
        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .with_context(|| format!("接続に失敗: {url}"))?;
        if !resp.status().is_success() {
            bail!("HTTP {} : {url}", resp.status());
        }
        Ok(resp)
    }

    /// Every memo matching `filter`, following `nextPageToken`.
    fn fetch_filter(&self, filter: &str) -> Result<Vec<Memo>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut url = reqwest::Url::parse(&format!("{}/api/memos", self.host))?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("pageSize", "100");
                q.append_pair("filter", filter);
                if let Some(t) = &token {
                    q.append_pair("pageToken", t);
                }
            }
            let page: ListResponse = self.get(url.as_str())?.json()?;
            out.extend(page.memos);
            match page.next_page_token {
                Some(t) if !t.is_empty() => token = Some(t),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Unfiltered listing, newest first, stopping once a page reaches `ws` (Unix seconds).
    /// Works on every release, but it reads everything newer than the requested day.
    fn fetch_recent_until(&self, ws: i64) -> Result<Vec<Memo>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut url = reqwest::Url::parse(&format!("{}/api/memos", self.host))?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("pageSize", "100");
                if let Some(t) = &token {
                    q.append_pair("pageToken", t);
                }
            }
            let page: ListResponse = self.get(url.as_str())?.json()?;
            // The list is newest first, so once one memo is older than the window,
            // the rest of the list is older too.
            let reached_start = page
                .memos
                .iter()
                .any(|m| m.created_secs().is_some_and(|t| t < ws));
            out.extend(page.memos);
            if reached_start {
                break;
            }
            match page.next_page_token {
                Some(t) if !t.is_empty() => token = Some(t),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Memos whose local date is `date`.
    ///
    /// Tries the server-side time filters first, then falls back to the unfiltered listing.
    /// The working method is remembered for the next call.
    pub fn fetch_day(&mut self, date: NaiveDate) -> Result<Vec<Memo>> {
        let start = local_midnight(date - Days::new(1))?;
        let end = local_midnight(date + Days::new(2))?;
        let (ws, we) = (start.timestamp(), end.timestamp());
        let ws_iso = start.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let we_iso = end.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string();

        let candidates = [
            format!("created_ts >= {ws} && created_ts < {we}"),
            format!("create_time >= timestamp(\"{ws_iso}\") && create_time < timestamp(\"{we_iso}\")"),
            format!("create_time > \"{ws_iso}\" && create_time < \"{we_iso}\""),
        ];
        // Index `candidates.len()` is the unfiltered fallback.
        let fallback = candidates.len();
        let current = self.filter_index;
        let order: Vec<usize> = std::iter::once(current)
            .chain((0..=fallback).filter(|&i| i != current))
            .collect();

        let mut last_err = None;
        for i in order {
            let res = if i < fallback {
                self.fetch_filter(&candidates[i])
            } else {
                self.fetch_recent_until(ws)
            };
            match res {
                Ok(items) => {
                    self.filter_index = i;
                    return Ok(items
                        .into_iter()
                        .filter(|m| m.local_date() == Some(date))
                        .collect());
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("取得方法がありません")))
    }

    pub fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        Ok(self.get(url)?.bytes()?.to_vec())
    }

    /// Download URL of an attachment: `<host>/file/<name>/<filename>`.
    /// The `/file/` route is an assumption; check it against the running instance.
    pub fn attachment_url(&self, att: &Attachment) -> Result<String> {
        let mut url = reqwest::Url::parse(&self.host).context("host の URL が不正")?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("host に path を付けられません"))?;
            segs.pop_if_empty().push("file");
            for part in att.name.split('/') {
                segs.push(part);
            }
            segs.push(&att.filename);
        }
        Ok(url.to_string())
    }
}

fn local_midnight(date: NaiveDate) -> Result<chrono::DateTime<Local>> {
    let naive = date.and_hms_opt(0, 0, 0).context("不正な日付")?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .context("ローカル時刻を特定できません")
}
