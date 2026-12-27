use std::collections::HashMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::model::{Attachment, Memo};

#[derive(Deserialize)]
struct ListResponse {
    #[serde(default)]
    memos: Vec<Memo>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct StatsResponse {
    #[serde(default, rename = "tagCounts")]
    tag_counts: HashMap<String, usize>,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::blocking::Client,
    host: String,
    token: String,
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

    /// Memos matching a saved view's filter, across all dates.
    pub fn fetch_view(&self, filter: &str) -> Result<Vec<Memo>> {
        self.fetch_filter(filter)
    }

    /// One page of the unfiltered listing, newest first.
    /// Returns the memos and the token of the next page, if there is one.
    /// The server's time filters are not used: they answer HTTP 400 on the target release.
    pub fn fetch_page(&self, token: Option<&str>) -> Result<(Vec<Memo>, Option<String>)> {
        let mut url = reqwest::Url::parse(&format!("{}/api/memos", self.host))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("pageSize", "100");
            if let Some(t) = token {
                q.append_pair("pageToken", t);
            }
        }
        let page: ListResponse = self.get(url.as_str())?.json()?;
        let next = page.next_page_token.filter(|t| !t.is_empty());
        Ok((page.memos, next))
    }

    /// Tag counts over all memos, from the user's stats (one small request).
    /// The user id is taken from the `creator` field of the newest memo.
    pub fn fetch_tags(&self) -> Result<Vec<(String, usize)>> {
        let page: ListResponse = self
            .get(&format!("{}/api/memos?pageSize=1", self.host))?
            .json()?;
        let creator = page
            .memos
            .first()
            .and_then(|m| m.creator.clone())
            .context("作成者の情報（creator）が取得できません")?;
        let user_id = creator.rsplit('/').next().unwrap_or("").to_string();
        let stats: StatsResponse = self
            .get(&format!("{}/api/users/{}:getStats", self.host, user_id))?
            .json()?;
        let mut tags: Vec<(String, usize)> = stats.tag_counts.into_iter().collect();
        tags.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(tags)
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
