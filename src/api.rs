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

    /// Memos whose local date is `date`.
    ///
    /// The server is asked only for the window from the day before to two days after,
    /// because the created time and the display time may fall on different days.
    /// The field names differ between Memos releases, so several filter forms are tried.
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

        let order = std::iter::once(self.filter_index)
            .chain((0..candidates.len()).filter(|&i| i != self.filter_index));

        let mut last_err = None;
        for i in order {
            match self.fetch_filter(&candidates[i]) {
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
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("日付フィルタの候補がありません")))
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
